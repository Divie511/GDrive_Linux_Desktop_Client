//! Crash tests run separate supervisors, never kill the test runner or user processes.
use drive_desktop::rclone::{Cancellation, Engine, LocalPair, PairState};
use std::{
    fs::{self, File},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::PermissionsExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

// Serializes generated executable writes against fork/exec in these tests.
static CRASH_TEST_LOCK: Mutex<()> = Mutex::new(());

struct Supervisor(Child);
impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// pidfd keeps cleanup tied to the actual child even if its numeric PID is reused.
struct TrackedChild(File);
impl TrackedChild {
    fn open(pid: i32) -> Self {
        // SAFETY: pidfd_open returns a newly owned descriptor or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 };
        assert!(fd >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
        Self(unsafe { File::from_raw_fd(fd) })
    }
    fn exited(&self) -> bool {
        let mut descriptor = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, nonblocking poll.
        unsafe { libc::poll(&mut descriptor, 1, 0) > 0 }
    }
    fn kill(&self) {
        // SAFETY: signals only the process represented by this owned pidfd.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
    }
}
impl Drop for TrackedChild {
    fn drop(&mut self) {
        self.kill();
    }
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for crash-test state"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn setup() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    for name in ["source", "destination", "work"] {
        fs::create_dir(root.path().join(name)).unwrap();
    }
    fs::write(root.path().join("source/file.txt"), b"disposable contents").unwrap();
    root
}

fn fake_engine(root: &Path, survivor: bool) -> PathBuf {
    let path = root.join("engine");
    let body = if survivor {
        let script = root.join("survivor.py");
        fs::write(&script, format!(
            "import ctypes,os,pathlib,time\nassert ctypes.CDLL(None).prctl(1,0)==0\npathlib.Path({:?}).write_text(str(os.getpid()))\ntime.sleep(15)\n",
            root.join("child.pid").to_str().unwrap()
        )).unwrap();
        format!("exec python3 '{}'", script.display())
    } else {
        format!(
            "printf '%s' \"$$\" > '{}'; while :; do :; done",
            root.join("child.pid").display()
        )
    };
    fs::write(&path, format!("#!/bin/sh\nif [ \"$1\" = version ]; then printf 'rclone v1.76.0\\n'; exit 0; fi\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn supervisor(root: &Path, engine: &Path) -> Supervisor {
    Supervisor(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_worker", "--nocapture"])
            .env("DRIVE_CRASH_TEST_ROOT", root)
            .env("DRIVE_CRASH_TEST_ENGINE", engine)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    )
}

fn verify_hold(engine: &Path, work: &Path) {
    let mut pair = LocalPair::reopen_for_testing(Engine::open(engine).unwrap(), work).unwrap();
    assert_eq!(pair.state(), PairState::NeedsAttention);
    let runs = pair.recent_runs().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].mode, "initialize");
    assert_eq!(runs[0].outcome, "unknown");
    assert!(runs[0].finished_at.is_none());
    assert!(pair.initialize(&Cancellation::default()).is_err());
    assert!(pair.sync(&Cancellation::default()).is_err());
}

#[test]
fn crash_worker() {
    // Invoked only in an isolated subprocess by tests below.
    let Some(root) = std::env::var_os("DRIVE_CRASH_TEST_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let engine = Engine::open(Path::new(
        &std::env::var_os("DRIVE_CRASH_TEST_ENGINE").unwrap(),
    ))
    .unwrap();
    let mut pair = LocalPair::create_for_testing(
        engine,
        &root.join("source"),
        &root.join("destination"),
        &root.join("work"),
    )
    .unwrap();
    let _ = pair.initialize(&Cancellation::default());
}

#[test]
fn killing_supervisor_stops_child_and_holds_unfinished_initialization() {
    let _guard = CRASH_TEST_LOCK.lock().unwrap();
    let root = setup();
    let engine = fake_engine(root.path(), false);
    let mut worker = supervisor(root.path(), &engine);
    let marker = root.path().join("child.pid");
    wait_until(|| fs::read_to_string(&marker).is_ok_and(|text| text.parse::<i32>().is_ok()));
    let child = TrackedChild::open(fs::read_to_string(marker).unwrap().parse().unwrap());
    assert!(!child.exited());
    worker.0.kill().unwrap();
    worker.0.wait().unwrap();
    wait_until(|| child.exited());
    verify_hold(&engine, &root.path().join("work"));
}

#[test]
fn inherited_lease_blocks_restart_even_if_child_disables_parent_death_signal() {
    let _guard = CRASH_TEST_LOCK.lock().unwrap();
    let root = setup();
    let engine = fake_engine(root.path(), true);
    let mut worker = supervisor(root.path(), &engine);
    let marker = root.path().join("child.pid");
    wait_until(|| fs::read_to_string(&marker).is_ok_and(|text| text.parse::<i32>().is_ok()));
    let child = TrackedChild::open(fs::read_to_string(marker).unwrap().parse().unwrap());
    worker.0.kill().unwrap();
    worker.0.wait().unwrap();
    assert!(!child.exited());
    let error =
        LocalPair::reopen_for_testing(Engine::open(&engine).unwrap(), &root.path().join("work"))
            .err()
            .expect("survivor must retain the lease");
    assert!(error.to_string().contains("already using"), "{error:#}");
    child.kill();
    wait_until(|| child.exited());
    verify_hold(&engine, &root.path().join("work"));
}

#[test]
#[ignore = "requires the pinned rclone binary; interrupts a disposable initial transfer"]
fn real_rclone_parent_death_holds_partial_initialization() {
    let _guard = CRASH_TEST_LOCK.lock().unwrap();
    let root = setup();
    for i in 0..4000 {
        fs::write(
            root.path().join(format!("source/file-{i}.txt")),
            b"disposable test file contents",
        )
        .unwrap();
    }
    let engine = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/rclone");
    let mut worker = supervisor(root.path(), &engine);
    let mut pid = None;
    wait_until(|| {
        // Observe the child of the actual helper test thread; never guess a PID.
        for task in fs::read_dir(format!("/proc/{}/task", worker.0.id()))
            .unwrap()
            .flatten()
        {
            if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                for child in children.split_whitespace() {
                    if fs::read_link(format!("/proc/{child}/exe")).is_ok_and(|path| path == engine)
                        && fs::read_dir(root.path().join("destination"))
                            .unwrap()
                            .next()
                            .is_some()
                    {
                        pid = child.parse::<i32>().ok();
                        return pid.is_some();
                    }
                }
            }
        }
        false
    });
    let child = TrackedChild::open(pid.unwrap());
    worker.0.kill().unwrap();
    worker.0.wait().unwrap();
    wait_until(|| child.exited());
    verify_hold(&engine, &root.path().join("work"));
}
