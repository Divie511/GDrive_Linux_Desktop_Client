use crate::rclone::Cancellation;
use anyhow::{Context, Result, bail, ensure};
use oauth2::{AuthorizationCode, CsrfToken, url::form_urlencoded};
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

const CALLBACK_PATH: &str = "/oauth/callback";

pub(super) struct Listener(TcpListener);

impl Listener {
    pub(super) fn bind() -> Result<Self> {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("Could not start the local Google sign-in listener.")?;
        socket.set_nonblocking(true)?;
        Ok(Self(socket))
    }

    pub(super) fn redirect_uri(&self) -> Result<String> {
        Ok(format!("http://{}{CALLBACK_PATH}", self.0.local_addr()?))
    }

    pub(super) fn wait(
        self,
        state: &CsrfToken,
        cancel: &Cancellation,
    ) -> Result<AuthorizationCode> {
        let deadline = Instant::now() + Duration::from_secs(180);
        while Instant::now() < deadline {
            ensure!(!cancel.requested(), "Sign-in cancelled.");
            let mut stream = match self.0.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(40));
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => bail!("The local Google sign-in listener stopped."),
            };
            let callback = read_request(&mut stream, deadline, cancel)
                .ok()
                .and_then(|request| parse_request(&request, state));
            let (status, message) = match &callback {
                Some(Callback::Code(_)) => (
                    "200 OK",
                    "Return to Drive Linux to finish connecting your account.",
                ),
                Some(Callback::Rejected) => (
                    "200 OK",
                    "Google did not approve access. Return to Drive Linux to try again.",
                ),
                None => (
                    "400 Bad Request",
                    "This request did not match the current sign-in.",
                ),
            };
            let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}",
                message.len()
            );
            match callback {
                Some(Callback::Code(code)) => return Ok(code),
                Some(Callback::Rejected) => {
                    bail!("Google did not approve access. Sign in again when you’re ready.")
                }
                None => continue,
            }
        }
        bail!("Google sign-in timed out. Try again to open a new sign-in page.")
    }
}

fn read_request(
    stream: &mut TcpStream,
    deadline: Instant,
    cancel: &Cancellation,
) -> Result<Vec<u8>> {
    let deadline = deadline.min(Instant::now() + Duration::from_secs(1));
    let mut request = Vec::new();
    while request.len() < 8192 && !cancel.requested() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        stream.set_read_timeout(Some(remaining))?;
        let mut buffer = [0; 1024];
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") && request.len() <= 8192 {
            return Ok(request);
        }
    }
    bail!("Incomplete browser callback.")
}

enum Callback {
    Code(AuthorizationCode),
    Rejected,
}

fn parse_request(request: &[u8], expected: &CsrfToken) -> Option<Callback> {
    let line = std::str::from_utf8(request.split(|&b| b == b'\n').next()?).ok()?;
    let mut fields = line.split_ascii_whitespace();
    if fields.next()? != "GET" {
        return None;
    }
    let target = fields.next()?;
    if !matches!(fields.next()?, "HTTP/1.0" | "HTTP/1.1") || fields.next().is_some() {
        return None;
    }
    let (path, query) = target.split_once('?')?;
    if path != CALLBACK_PATH {
        return None;
    }
    let (mut state, mut code, mut error) = (None, None, None);
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        let slot = match key.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if value.is_empty() || slot.replace(value.into_owned()).is_some() {
            return None;
        }
    }
    if &CsrfToken::new(state?) != expected {
        return None;
    }
    match (code, error) {
        (Some(code), None) => Some(Callback::Code(AuthorizationCode::new(code))),
        (None, Some(_)) => Some(Callback::Rejected),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_accepts_only_matching_single_state_and_code() {
        let state = CsrfToken::new("attempt".into());
        let request = |target| format!("GET {target} HTTP/1.1\r\n\r\n");
        let valid = request("/oauth/callback?state=attempt&code=code%2B1");
        assert!(
            matches!(parse_request(valid.as_bytes(), &state), Some(Callback::Code(code)) if code.secret() == "code+1")
        );
        for invalid in [
            "/oauth/callback?state=wrong&code=code",
            "/oauth/callback?state=attempt&state=attempt&code=code",
            "/oauth/callback?state=attempt&code=code&error=access_denied",
            "/favicon.ico?state=attempt&code=code",
        ] {
            assert!(parse_request(request(invalid).as_bytes(), &state).is_none());
        }
        let denied = request("/oauth/callback?state=attempt&error=access_denied");
        assert!(matches!(
            parse_request(denied.as_bytes(), &state),
            Some(Callback::Rejected)
        ));
    }

    #[test]
    #[ignore = "requires a local TCP listener"]
    fn loopback_listener_ignores_unrelated_requests_and_returns_the_code() {
        let listener = Listener::bind().unwrap();
        let address = listener.0.local_addr().unwrap();
        assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let worker =
            thread::spawn(move || listener.wait(&CsrfToken::new("state".into()), &worker_cancel));
        let request = |target: &str| {
            let mut browser = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
            browser
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            write!(browser, "GET {target} HTTP/1.1\r\nHost: {address}\r\n\r\n").unwrap();
            let mut response = String::new();
            browser.read_to_string(&mut response).unwrap();
            response
        };
        assert!(request("/oauth/callback?state=wrong&code=unrelated").starts_with("HTTP/1.1 400"));
        assert!(request("/oauth/callback?state=state&code=verified").starts_with("HTTP/1.1 200"));
        cancel.request();
        assert_eq!(worker.join().unwrap().unwrap().secret(), "verified");
    }
}
