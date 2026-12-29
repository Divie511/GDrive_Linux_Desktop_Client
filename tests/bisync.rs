//! Real-engine tests use disposable local trees only, never a user's Drive/config.
use drive_desktop::rclone::{Cancellation, Engine, LocalPair, Outcome, PairState};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

struct Fixture {
    _temp: tempfile::TempDir,
    source: PathBuf,
    destination: PathBuf,
    work: PathBuf,
    pair: LocalPair,
}

fn engine() -> Engine {
    // A missing engine is an explicit failure when this opt-in suite is run.
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/rclone");
    Engine::open(&path).expect("Stage the pinned engine with python3 tools/fetch-rclone.py first")
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source with spaces ' & unicode é");
        let destination = temp.path().join("local mirror");
        let work = temp.path().join("private state");
        for path in [&source, &destination, &work] {
            fs::create_dir(path).unwrap();
        }
        // Several fixtures also exercise deletion percentages; retain enough unchanged files.
        for index in 0..8 {
            fs::write(
                source.join(format!("file-{index}.txt")),
                format!("original {index}"),
            )
            .unwrap();
        }
        let pair = LocalPair::create_for_testing(engine(), &source, &destination, &work).unwrap();
        Self {
            _temp: temp,
            source,
            destination,
            work,
            pair,
        }
    }

    fn initialize(&mut self) {
        let result = self.pair.initialize(&Cancellation::default()).unwrap();
        assert_eq!(result.outcome, Outcome::Success, "{result:?}");
        assert_eq!(self.pair.state(), PairState::Ready);
        assert_eq!(files(&self.source), files(&self.destination));
    }

    fn sync(&mut self) {
        let result = self.pair.sync(&Cancellation::default()).unwrap();
        assert_eq!(result.outcome, Outcome::Success, "{result:?}");
        assert_eq!(files(&self.source), files(&self.destination));
    }
}

fn files(path: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_str().unwrap().to_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

#[test]
#[ignore = "requires the pinned rclone binary; all data is disposable"]
fn initialization_edits_both_directions_and_deletion() {
    let mut f = Fixture::new();
    assert!(f.pair.sync(&Cancellation::default()).is_err());
    f.initialize();
    assert!(f.pair.initialize(&Cancellation::default()).is_err());
    fs::write(
        f.source.join("file-0.txt"),
        b"edited on source with a different size",
    )
    .unwrap();
    fs::write(f.destination.join("file-1.txt"), b"edited on destination").unwrap();
    fs::write(f.destination.join("new locally.txt"), b"new local work").unwrap();
    f.sync();
    assert_eq!(
        fs::read(f.source.join("file-1.txt")).unwrap(),
        b"edited on destination"
    );
    assert_eq!(
        fs::read(f.destination.join("file-0.txt")).unwrap(),
        b"edited on source with a different size"
    );
    fs::remove_file(f.destination.join("file-2.txt")).unwrap();
    f.sync();
    assert!(!f.source.join("file-2.txt").exists());
}

#[test]
#[ignore = "requires the pinned rclone binary; all data is disposable"]
fn conflict_preserves_both_versions_using_engine_names() {
    let mut f = Fixture::new();
    f.initialize();
    fs::write(f.source.join("file-0.txt"), b"source edit").unwrap();
    fs::write(f.destination.join("file-0.txt"), b"a different local edit").unwrap();
    f.sync();
    let copies = files(&f.destination);
    assert!(!copies.contains_key("file-0.txt"));
    assert!(copies.values().any(|bytes| bytes == b"source edit"));
    assert!(
        copies
            .values()
            .any(|bytes| bytes == b"a different local edit")
    );
    assert_eq!(copies.len(), 9);
}

#[test]
#[ignore = "requires the pinned rclone binary; all data is disposable"]
fn mass_deletion_stops_and_never_reinitializes() {
    let mut f = Fixture::new();
    f.initialize();
    for index in 0..6 {
        fs::remove_file(f.destination.join(format!("file-{index}.txt"))).unwrap();
    }
    let original = files(&f.source);
    let result = f.pair.sync(&Cancellation::default()).unwrap();
    assert_eq!(result.outcome, Outcome::NeedsAttention, "{result:?}");
    assert_eq!(f.pair.state(), PairState::NeedsAttention);
    assert_eq!(files(&f.source), original);
    assert!(f.pair.sync(&Cancellation::default()).is_err());
    assert!(f.pair.initialize(&Cancellation::default()).is_err());
}

#[test]
#[ignore = "requires the pinned rclone binary; all data is disposable"]
fn empty_tree_stops_without_deleting_the_other_side() {
    let mut f = Fixture::new();
    f.initialize();
    for entry in fs::read_dir(&f.destination).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let before = files(&f.source);
    let result = f.pair.sync(&Cancellation::default()).unwrap();
    assert_eq!(result.outcome, Outcome::NeedsAttention, "{result:?}");
    assert_eq!(files(&f.source), before);
}

#[test]
#[ignore = "requires the pinned rclone binary; all data is disposable"]
fn changed_roots_and_reused_state_are_rejected() {
    let mut f = Fixture::new();
    f.initialize();
    let moved = f.destination.with_file_name("moved mirror");
    fs::rename(&f.destination, &moved).unwrap();
    assert!(f.pair.sync(&Cancellation::default()).is_err());
    assert!(!f.destination.exists());
    fs::create_dir(&f.destination).unwrap();
    assert!(LocalPair::create_for_testing(engine(), &f.source, &f.destination, &f.work).is_err());
    let mut g = Fixture::new();
    g.initialize();
    fs::rename(&g.destination, g.destination.with_file_name("old mirror")).unwrap();
    fs::create_dir(&g.destination).unwrap();
    assert!(g.pair.sync(&Cancellation::default()).is_err());
    assert!(files(&g.destination).is_empty());
}

#[test]
#[ignore = "requires the pinned rclone binary; all data is disposable"]
fn overlapping_roots_and_destination_changed_before_start_are_rejected() {
    let mut f = Fixture::new();
    let nested = f.source.join("nested");
    let state = f._temp.path().join("other state");
    fs::create_dir(&nested).unwrap();
    fs::create_dir(&state).unwrap();
    assert!(LocalPair::create_for_testing(engine(), &f.source, &nested, &state).is_err());
    fs::write(f.destination.join("important.txt"), b"keep this").unwrap();
    assert!(f.pair.initialize(&Cancellation::default()).is_err());
    assert_eq!(
        fs::read(f.destination.join("important.txt")).unwrap(),
        b"keep this"
    );
}

#[test]
#[ignore = "requires the pinned rclone binary; all data is disposable"]
fn restart_preserves_history_and_runs_an_ordinary_pass() {
    let mut f = Fixture::new();
    f.initialize();
    assert_eq!(f.pair.recent_runs().unwrap()[0].outcome, "success");
    let Fixture {
        _temp,
        source,
        destination,
        work,
        pair,
    } = f;
    drop(pair);
    let mut reopened = LocalPair::reopen_for_testing(engine(), &work).unwrap();
    assert_eq!(reopened.state(), PairState::Ready);
    assert!(reopened.initialize(&Cancellation::default()).is_err());
    fs::write(destination.join("after restart.txt"), b"offline work").unwrap();
    let result = reopened.sync(&Cancellation::default()).unwrap();
    assert_eq!(result.outcome, Outcome::Success, "{result:?}");
    assert_eq!(files(&source), files(&destination));
    let runs = reopened.recent_runs().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].mode, "normal");
    assert_eq!(runs[0].outcome, "success");
    assert!(runs[0].finished_at.is_some());
}

#[test]
#[ignore = "requires the pinned rclone binary; all data is disposable"]
fn cancellation_and_safety_stop_remain_held_after_restart() {
    let mut f = Fixture::new();
    let cancel = Cancellation::default();
    cancel.request();
    let result = f.pair.initialize(&cancel).unwrap();
    assert_eq!(result.outcome, Outcome::Cancelled);
    let Fixture {
        _temp, work, pair, ..
    } = f;
    drop(pair);
    let mut reopened = LocalPair::reopen_for_testing(engine(), &work).unwrap();
    assert_eq!(reopened.state(), PairState::NeedsAttention);
    assert!(reopened.initialize(&Cancellation::default()).is_err());
    assert!(reopened.sync(&Cancellation::default()).is_err());
    assert_eq!(reopened.recent_runs().unwrap()[0].outcome, "cancelled");

    let mut f = Fixture::new();
    f.initialize();
    for i in 0..6 {
        fs::remove_file(f.destination.join(format!("file-{i}.txt"))).unwrap();
    }
    assert_eq!(
        f.pair.sync(&Cancellation::default()).unwrap().outcome,
        Outcome::NeedsAttention
    );
    let Fixture {
        _temp: _other,
        work,
        pair,
        ..
    } = f;
    drop(pair);
    let mut reopened = LocalPair::reopen_for_testing(engine(), &work).unwrap();
    assert_eq!(reopened.state(), PairState::NeedsAttention);
    assert_eq!(reopened.recent_runs().unwrap()[0].outcome, "attention");
    assert!(reopened.sync(&Cancellation::default()).is_err());
}
