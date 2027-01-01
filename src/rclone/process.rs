use super::TransferProgress;
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    ffi::OsString,
    fs::File,
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const OUTPUT_LIMIT: usize = 128 * 1024;
const RECORD_LIMIT: usize = 16 * 1024;

#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn request(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failed,
    InvalidInvocation,
    NeedsAttention,
    Cancelled,
    TimedOut,
    Interrupted,
}

#[derive(Debug)]
pub struct RunResult {
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub forced_stop: bool,
    /// Bounded diagnostic tails; may contain file paths. Never export by default.
    pub stdout: String,
    pub stderr: String,
    pub output_truncated: bool,
    pub deletion_safety_stop: bool,
}

/// Own and reap the child even when an I/O error unwinds the operation.
struct ManagedChild(Child, bool);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if !self.1 {
            signal_group(&self.0, libc::SIGKILL);
            let _ = self.0.wait();
        }
    }
}

fn signal_group(child: &Child, signal: i32) {
    // SAFETY: process_group(0) creates a group with the child's PID.
    unsafe {
        libc::kill(-(child.id() as i32), signal);
    }
}

struct Output {
    bytes: VecDeque<u8>,
    truncated: bool,
    record: Vec<u8>,
    oversized_record: bool,
    deletion_safety_stop: bool,
    latest: Option<TransferProgress>,
}

impl Output {
    fn new() -> Self {
        Self {
            bytes: VecDeque::new(),
            truncated: false,
            record: Vec::new(),
            oversized_record: false,
            deletion_safety_stop: false,
            latest: None,
        }
    }

    fn drain(&mut self, pipe: &mut impl Read) -> io::Result<()> {
        let mut buffer = [0; 8192];
        // Bound each turn so continuous output cannot starve cancellation.
        for _ in 0..8 {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    for &byte in &buffer[..count] {
                        self.observe(byte);
                    }
                    let overflow = (self.bytes.len() + count).saturating_sub(OUTPUT_LIMIT);
                    if overflow > 0 {
                        self.bytes.drain(..overflow);
                        self.truncated = true;
                    }
                    self.bytes.extend(&buffer[..count]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn text(self) -> String {
        String::from_utf8_lossy(&self.bytes.into_iter().collect::<Vec<_>>()).into_owned()
    }

    fn observe(&mut self, byte: u8) {
        if byte == b'\n' {
            if !self.oversized_record
                && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&self.record)
            {
                self.deletion_safety_stop |= is_deletion_stop(&value);
                if let Some(progress) = transfer_progress(&value) {
                    self.latest = Some(progress);
                }
            }
            self.record.clear();
            self.oversized_record = false;
        } else if !self.oversized_record {
            if self.record.len() == RECORD_LIMIT {
                self.record.clear();
                self.oversized_record = true;
            } else {
                self.record.push(byte);
            }
        }
    }
}

fn transfer_progress(value: &serde_json::Value) -> Option<TransferProgress> {
    // rclone 1.76 emits aggregate stats beside a message and per-file details.
    // Never forward those strings, or derive counters from their display text.
    let stats = &value["stats"];
    let bytes = stats["bytes"].as_u64()?;
    let total_bytes = stats["totalBytes"]
        .as_u64()
        .filter(|&total| total > 0 && total >= bytes);
    Some(TransferProgress { bytes, total_bytes })
}

fn is_deletion_stop(value: &serde_json::Value) -> bool {
    value["level"] == "error"
        && value["object"] == "Safety abort"
        && value["msg"]
            .as_str()
            .is_some_and(|msg| msg.starts_with("too many deletes ("))
        && value["source"]
            .as_str()
            .is_some_and(|source| source.starts_with("bisync/deltas.go:"))
}

fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    // SAFETY: these calls only read/update flags on a live pipe descriptor.
    let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
fn run(
    executable: &Path,
    args: &[OsString],
    timeout: Duration,
    grace: Duration,
    cancel: &Cancellation,
) -> Result<RunResult> {
    run_with_lease(executable, args, timeout, grace, cancel, None, |_| {})
}

pub(super) fn run_with_lease(
    executable: &Path,
    args: &[OsString],
    timeout: Duration,
    grace: Duration,
    cancel: &Cancellation,
    lease: Option<&File>,
    mut progress: impl FnMut(TransferProgress),
) -> Result<RunResult> {
    if cancel.requested() {
        return Ok(RunResult {
            outcome: Outcome::Cancelled,
            exit_code: None,
            signal: None,
            forced_stop: false,
            stdout: String::new(),
            stderr: String::new(),
            output_truncated: false,
            deletion_safety_stop: false,
        });
    }
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .env_clear();
    // OAuth/browser environment requirements are a separate integration step.
    for key in [
        "HOME",
        "PATH",
        "LANG",
        "LC_ALL",
        "TZ",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let parent_pid = std::process::id() as libc::pid_t;
    let lease_fd = lease.map(AsRawFd::as_raw_fd);
    // SAFETY: after fork this closure only invokes async-signal-safe libc calls,
    // uses copied scalars, and constructs OS errors. No allocation or locks.
    // PDEATHSIG follows the spawning worker thread, which owns this entire run.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(io::Error::last_os_error());
            }
            // Close the race where the parent died before prctl was installed.
            if libc::getppid() != parent_pid {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            if let Some(fd) = lease_fd {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags == -1 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = ManagedChild(
        command
            .spawn()
            .context("The sync engine could not start.")?,
        false,
    );
    let mut stdout = child
        .0
        .stdout
        .take()
        .context("Missing engine output pipe.")?;
    let mut stderr = child
        .0
        .stderr
        .take()
        .context("Missing engine error pipe.")?;
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    let mut out = Output::new();
    let mut err = Output::new();
    let started = Instant::now();
    let mut stop: Option<(Instant, Outcome)> = None;
    let mut forced = false;
    let status: ExitStatus = loop {
        out.drain(&mut stdout)?;
        err.drain(&mut stderr)?;
        if let Some(status) = child.0.try_wait()? {
            child.1 = true;
            break status;
        }
        if stop.is_none() && (cancel.requested() || started.elapsed() >= timeout) {
            let reason = if cancel.requested() {
                Outcome::Cancelled
            } else {
                Outcome::TimedOut
            };
            signal_group(&child.0, libc::SIGINT);
            stop = Some((Instant::now(), reason));
        }
        if !forced && stop.as_ref().is_some_and(|(at, _)| at.elapsed() >= grace) {
            signal_group(&child.0, libc::SIGKILL);
            forced = true;
        }
        // --stats 1s normally produces one record per second on stderr.
        // Coalesce bursts within a drain and never wait for another sample.
        if stop.is_none()
            && let Some(sample) = err.latest.take()
        {
            progress(sample);
        }
        thread::sleep(Duration::from_millis(10));
    };
    // Read buffered bytes without waiting for EOF from descendants.
    out.drain(&mut stdout)?;
    err.drain(&mut stderr)?;
    if stop.is_none()
        && let Some(sample) = err.latest.take()
    {
        progress(sample);
    }
    let outcome = stop
        .map(|(_, reason)| reason)
        .unwrap_or_else(|| match status.code() {
            _ if err.deletion_safety_stop => Outcome::NeedsAttention,
            Some(0) => Outcome::Success,
            Some(2) => Outcome::InvalidInvocation,
            Some(7) => Outcome::NeedsAttention,
            Some(_) => Outcome::Failed,
            None => Outcome::Interrupted,
        });
    let truncated = out.truncated || err.truncated;
    let deletion_safety_stop = err.deletion_safety_stop;
    Ok(RunResult {
        outcome,
        exit_code: status.code(),
        signal: status.signal(),
        forced_stop: forced,
        stdout: out.text(),
        stderr: err.text(),
        output_truncated: truncated,
        deletion_safety_stop,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bounded_stats_records_coalesce_and_discard_file_details() {
        // Reduced from a rate-limited local bisync with rclone 1.76.0.
        let record = br#"{"level":"info","stats":{"bytes":524288,"totalBytes":900000,"transferring":[{"bytes":12,"name":"sample","percentage":58}]},"source":"accounting/stats.go:554"}"#;
        let mut output = Output::new();
        output.drain(&mut record.as_slice()).unwrap();
        assert_eq!(output.latest, None);
        output.drain(&mut &b"\n"[..]).unwrap();
        assert_eq!(
            output.latest.take(),
            Some(TransferProgress {
                bytes: 524288,
                total_bytes: Some(900000)
            })
        );

        // An oversized line cannot inject a valid JSON suffix, and the next
        // line can still be read.
        let mut data = vec![b' '; RECORD_LIMIT + 1];
        data.extend(record);
        data.push(b'\n');
        output.drain(&mut data.as_slice()).unwrap();
        assert_eq!(output.latest, None);
        output
            .drain(&mut &b"{\"stats\":{\"bytes\":1}}\ninvalid\n{\"stats\":{\"bytes\":2}}\n"[..])
            .unwrap();
        assert_eq!(
            output.latest,
            Some(TransferProgress {
                bytes: 2,
                total_bytes: None
            })
        );
    }

    #[test]
    fn stats_require_unsigned_bytes_and_treat_unusable_totals_as_unknown() {
        use serde_json::json;
        for stats in [
            json!({}),
            json!({"bytes":-1}),
            json!({"bytes":"4"}),
            json!({"bytes":1.5}),
        ] {
            assert_eq!(transfer_progress(&json!({"stats":stats})), None);
        }
        for total in [
            json!(null),
            json!(0),
            json!(-1),
            json!(3),
            json!("5"),
            json!(5.5),
        ] {
            assert_eq!(
                transfer_progress(&json!({"stats":{"bytes":4,"totalBytes":total}})),
                Some(TransferProgress {
                    bytes: 4,
                    total_bytes: None
                })
            );
        }
        assert_eq!(
            transfer_progress(&json!({"stats":{"bytes":0,"totalBytes":0}})),
            Some(TransferProgress {
                bytes: 0,
                total_bytes: None
            })
        );
    }

    #[test]
    fn only_stderr_reports_progress_and_final_stats_do_not_override_failure() {
        let _test_guard = super::super::TEST_EXEC_LOCK.lock().unwrap();
        let (_dir, path) = script(
            r#"echo '{"stats":{"bytes":99}}'
echo '{"stats":{"bytes":4,"totalBytes":4}}' >&2
exit 1"#,
        );
        let mut samples = Vec::new();
        let result = run_with_lease(
            &path,
            &[],
            Duration::from_secs(2),
            Duration::ZERO,
            &Cancellation::default(),
            None,
            |sample| samples.push(sample),
        )
        .unwrap();
        assert_eq!(result.outcome, Outcome::Failed);
        assert_eq!(
            samples,
            [TransferProgress {
                bytes: 4,
                total_bytes: Some(4)
            }]
        );
    }

    #[test]
    fn safety_observation_survives_truncation_and_rejects_unstructured_text() {
        let record = br#"{"level":"error","object":"Safety abort","msg":"too many deletes (>50%, 6 of 8) on Path2","source":"bisync/deltas.go:572"}"#;
        assert!(is_deletion_stop(&serde_json::from_slice(record).unwrap()));
        assert!(!is_deletion_stop(&serde_json::json!(
            "Safety abort: too many deletes"
        )));
        let mut output = Output::new();
        for byte in record.iter().copied().chain(*b"\n") {
            output.observe(byte);
        }
        let padding = vec![b'x'; OUTPUT_LIMIT * 2];
        let mut reader = padding.as_slice();
        while !reader.is_empty() {
            output.drain(&mut reader).unwrap();
        }
        assert!(output.truncated);
        assert!(output.deletion_safety_stop);
        assert!(output.record.len() <= RECORD_LIMIT);
        assert!(output.oversized_record);
    }

    #[test]
    fn failed_exits_never_report_success() {
        let _test_guard = super::super::TEST_EXEC_LOCK.lock().unwrap();
        for (code, expected) in [
            (1, Outcome::Failed),
            (2, Outcome::InvalidInvocation),
            (7, Outcome::NeedsAttention),
        ] {
            let (_dir, path) = script(&format!("exit {code}"));
            let result = run(
                &path,
                &[],
                Duration::from_secs(2),
                Duration::ZERO,
                &Cancellation::default(),
            )
            .unwrap();
            assert_eq!(result.outcome, expected);
            assert_eq!(result.exit_code, Some(code));
        }
    }

    fn script(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake engine");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, path)
    }

    #[test]
    fn drains_both_streams_and_bounds_diagnostics() {
        let _test_guard = super::super::TEST_EXEC_LOCK.lock().unwrap();
        let (_dir, path) = script(
            "i=0; while [ $i -lt 20000 ]; do printf 'stdout 0123456789\\n'; printf 'stderr 0123456789\\n' >&2; i=$((i+1)); done",
        );
        let result = run(
            &path,
            &[],
            Duration::from_secs(10),
            Duration::from_millis(50),
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(result.outcome, Outcome::Success);
        assert!(result.output_truncated);
        assert_eq!(result.stdout.len(), OUTPUT_LIMIT);
        assert_eq!(result.stderr.len(), OUTPUT_LIMIT);
    }

    #[test]
    fn stalled_child_is_killed_and_reaped() {
        let _test_guard = super::super::TEST_EXEC_LOCK.lock().unwrap();
        let (_dir, path) = script("trap '' INT; while :; do :; done");
        let started = Instant::now();
        let result = run(
            &path,
            &[],
            Duration::from_millis(100),
            Duration::from_millis(50),
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(result.outcome, Outcome::TimedOut);
        assert!(result.forced_stop);
        assert_eq!(result.signal, Some(libc::SIGKILL));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn cancellation_does_not_turn_a_clean_exit_into_success() {
        let _test_guard = super::super::TEST_EXEC_LOCK.lock().unwrap();
        let (_dir, path) = script("trap 'exit 0' INT; while :; do :; done");
        let cancel = Cancellation::default();
        let requested = cancel.clone();
        let requester = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            requested.request();
        });
        let result = run(
            &path,
            &[],
            Duration::from_secs(5),
            Duration::from_secs(1),
            &cancel,
        )
        .unwrap();
        requester.join().unwrap();
        assert_eq!(result.outcome, Outcome::Cancelled);
        assert_eq!(result.exit_code, Some(0));
        assert!(!result.forced_stop);
    }

    #[test]
    fn passes_arguments_literally_and_removes_unapproved_environment() {
        let _test_guard = super::super::TEST_EXEC_LOCK.lock().unwrap();
        let (_dir, path) = script("printf '%s\\n' \"$1\"; printf '%s' \"${XDG_DATA_HOME-unset}\"");
        let literal = "space ' quote ; $(touch should-not-exist)";
        let result = run(
            &path,
            &[literal.into()],
            Duration::from_secs(2),
            Duration::from_millis(50),
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(result.stdout, format!("{literal}\nunset"));
    }

    #[test]
    fn cancelled_before_start_never_spawns() {
        let cancel = Cancellation::default();
        cancel.request();
        let result = run(
            Path::new("/does/not/exist"),
            &[],
            Duration::from_secs(1),
            Duration::ZERO,
            &cancel,
        )
        .unwrap();
        assert_eq!(result.outcome, Outcome::Cancelled);
        assert_eq!(result.exit_code, None);
    }
}
