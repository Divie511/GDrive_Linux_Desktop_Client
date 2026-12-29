use crate::{
    rclone::{Outcome, PairState, RunResult},
    state::Store,
};
use anyhow::{Result, bail, ensure};
use rusqlite::params;

pub(crate) const SCHEMA: &str = "
CREATE TABLE sync_pairs (
    id INTEGER PRIMARY KEY,
    definition TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('new','ready','running','attention')),
    last_success INTEGER
);
CREATE TABLE sync_runs (
    id INTEGER PRIMARY KEY,
    pair_id INTEGER NOT NULL REFERENCES sync_pairs(id),
    mode TEXT NOT NULL CHECK(mode IN ('initialize','normal')),
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    outcome TEXT NOT NULL CHECK(outcome IN ('running','success','failed','invalid','attention','cancelled','timeout','interrupted','unknown','not_started')),
    exit_code INTEGER,
    signal INTEGER,
    forced_stop INTEGER NOT NULL DEFAULT 0 CHECK(forced_stop IN (0,1))
);
CREATE UNIQUE INDEX one_running_job ON sync_runs((1)) WHERE outcome = 'running';
PRAGMA user_version = 2;
";

#[derive(Debug)]
pub struct RunSummary {
    pub id: i64,
    pub pair_id: i64,
    pub mode: String,
    pub started_at: i64,
    /// Unknown outcomes have no asserted finish time.
    pub finished_at: Option<i64>,
    pub outcome: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub forced_stop: bool,
}

impl Store {
    pub(crate) fn ensure_setup_editable(&self) -> Result<()> {
        let exists: bool =
            self.connection
                .query_row("SELECT EXISTS(SELECT 1 FROM sync_pairs)", [], |row| {
                    row.get(0)
                })?;
        ensure!(
            !exists,
            "These folders are reserved by the first sync. Review the sync status before changing them."
        );
        Ok(())
    }

    /// Commit the reservation and its run together, before the first transfer.
    pub(crate) fn reserve_initial_run(&mut self, definition: &str) -> Result<i64> {
        let transaction = self.connection.transaction()?;
        let inserted = transaction.execute(
            "INSERT INTO sync_pairs(definition, state) SELECT ?1, 'running' WHERE NOT EXISTS(SELECT 1 FROM sync_pairs)",
            [definition],
        )?;
        ensure!(
            inserted == 1,
            "A first sync has already been recorded for this setup."
        );
        let pair = transaction.last_insert_rowid();
        transaction.execute(
            "INSERT INTO sync_runs(pair_id, mode, started_at, outcome) VALUES (?1, 'initialize', unixepoch(), 'running')",
            [pair],
        )?;
        let run = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(run)
    }
    pub(crate) fn create_pair(&self, definition: &str) -> Result<i64> {
        self.connection.execute(
            "INSERT INTO sync_pairs(definition, state) VALUES (?1, 'new')",
            [definition],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    /// The local feasibility harness currently owns one pair per private store.
    pub(crate) fn load_single_pair(&self) -> Result<(i64, String, PairState)> {
        let mut query = self
            .connection
            .prepare("SELECT id, definition, state FROM sync_pairs LIMIT 2")?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.len() != 1 {
            bail!("The saved folder pair is missing or ambiguous.");
        }
        let (id, definition, state) = rows.into_iter().next().unwrap();
        let state = match state.as_str() {
            "new" => PairState::New,
            "ready" => PairState::Ready,
            "running" => PairState::Running,
            "attention" => PairState::NeedsAttention,
            _ => bail!("The saved folder status is unsupported."),
        };
        Ok((id, definition, state))
    }

    pub(crate) fn begin_run(&mut self, pair_id: i64, initialize: bool) -> Result<i64> {
        let transaction = self.connection.transaction()?;
        let expected = if initialize { "new" } else { "ready" };
        let changed = transaction.execute(
            "UPDATE sync_pairs SET state = 'running' WHERE id = ?1 AND state = ?2",
            params![pair_id, expected],
        )?;
        if changed != 1 {
            bail!("This pair needs review before another run can start.");
        }
        transaction.execute(
            "INSERT INTO sync_runs(pair_id, mode, started_at, outcome) VALUES (?1, ?2, unixepoch(), 'running')",
            params![pair_id, if initialize { "initialize" } else { "normal" }],
        )?;
        let id = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(id)
    }

    pub(crate) fn finish_run(
        &mut self,
        id: i64,
        result: Option<&RunResult>,
        spawned: bool,
    ) -> Result<()> {
        let outcome = match result.map(|result| &result.outcome) {
            Some(Outcome::Success) => "success",
            Some(Outcome::Failed) => "failed",
            Some(Outcome::InvalidInvocation) => "invalid",
            Some(Outcome::NeedsAttention) => "attention",
            Some(Outcome::Cancelled) => "cancelled",
            Some(Outcome::TimedOut) => "timeout",
            Some(Outcome::Interrupted) => "interrupted",
            None if spawned => "unknown",
            None => "not_started",
        };
        let transaction = self.connection.transaction()?;
        let changed = transaction.execute(
            "UPDATE sync_runs SET outcome = ?2, finished_at = CASE WHEN ?2 = 'unknown' THEN NULL ELSE unixepoch() END,
             exit_code = ?3, signal = ?4, forced_stop = ?5 WHERE id = ?1 AND outcome = 'running'",
            params![id, outcome, result.and_then(|r| r.exit_code), result.and_then(|r| r.signal), result.is_some_and(|r| r.forced_stop)],
        )?;
        if changed != 1 {
            bail!("The run record is no longer active.");
        }
        let cancelled_before_spawn = !spawned && outcome == "cancelled";
        let changed = transaction.execute(
            "UPDATE sync_pairs SET state = CASE
                 WHEN ?2 = 'success' THEN 'ready'
                 WHEN ?3 AND (SELECT mode FROM sync_runs WHERE id = ?1) = 'normal' THEN 'ready'
                 ELSE 'attention' END,
             last_success = CASE WHEN ?2 = 'success' THEN unixepoch() ELSE last_success END
             WHERE id = (SELECT pair_id FROM sync_runs WHERE id = ?1) AND state = 'running'",
            params![id, outcome, cancelled_before_spawn],
        )?;
        if changed != 1 {
            bail!("The folder status could not be saved.");
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn attention_count(&self) -> Result<u64> {
        Ok(self.connection.query_row(
            "SELECT COUNT(*) FROM sync_pairs WHERE state = 'attention'",
            [],
            |row| row.get(0),
        )?)
    }

    /// Bounded view of recent jobs; never contains raw logs or credentials.
    pub fn recent_runs(&self) -> Result<Vec<RunSummary>> {
        let mut query = self.connection.prepare(
            "SELECT id, pair_id, mode, started_at, finished_at, outcome, exit_code, signal, forced_stop FROM sync_runs ORDER BY id DESC LIMIT 100"
        )?;
        let rows = query
            .query_map([], |row| {
                Ok(RunSummary {
                    id: row.get(0)?,
                    pair_id: row.get(1)?,
                    mode: row.get(2)?,
                    started_at: row.get(3)?,
                    finished_at: row.get(4)?,
                    outcome: row.get(5)?,
                    exit_code: row.get(6)?,
                    signal: row.get(7)?,
                    forced_stop: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_sync_reservation_is_atomic_and_never_reinitialized_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.connection.execute_batch("CREATE TRIGGER fail_run BEFORE INSERT ON sync_runs BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        assert!(store.reserve_initial_run("first pair").is_err());
        assert!(store.ensure_setup_editable().is_ok());
        store
            .connection
            .execute_batch("DROP TRIGGER fail_run")
            .unwrap();
        let run = store.reserve_initial_run("first pair").unwrap();
        assert!(store.reserve_initial_run("another pair").is_err());
        drop(store);
        let mut store = Store::open(dir.path()).unwrap();
        assert!(store.ensure_setup_editable().is_err());
        assert_eq!(
            store.load_single_pair().unwrap().2,
            PairState::NeedsAttention
        );
        assert_eq!(store.recent_runs().unwrap()[0].id, run);
        assert_eq!(store.recent_runs().unwrap()[0].outcome, "unknown");
        assert!(store.reserve_initial_run("another pair").is_err());
    }

    fn success() -> RunResult {
        RunResult {
            outcome: Outcome::Success,
            exit_code: Some(0),
            signal: None,
            forced_stop: false,
            stdout: String::new(),
            stderr: String::new(),
            output_truncated: false,
            deletion_safety_stop: false,
        }
    }

    #[test]
    fn unfinished_run_remains_unknown_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let id = store.create_pair("{}").unwrap();
        store.begin_run(id, true).unwrap();
        drop(store);
        for _ in 0..2 {
            let mut store = Store::open(dir.path()).unwrap();
            let runs = store.recent_runs().unwrap();
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].outcome, "unknown");
            assert!(runs[0].finished_at.is_none());
            assert_eq!(store.attention_count().unwrap(), 1);
            assert!(store.begin_run(id, true).is_err());
            assert!(store.begin_run(id, false).is_err());
        }
    }

    #[test]
    fn successful_pair_can_run_normally_but_never_initialize_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let pair = store.create_pair("{}").unwrap();
        let run = store.begin_run(pair, true).unwrap();
        assert!(store.begin_run(pair, true).is_err());
        store.finish_run(run, Some(&success()), true).unwrap();
        assert!(store.finish_run(run, Some(&success()), true).is_err());
        drop(store);
        let mut store = Store::open(dir.path()).unwrap();
        assert!(store.begin_run(pair, true).is_err());
        let next = store.begin_run(pair, false).unwrap();
        store.finish_run(next, None, false).unwrap();
        assert_eq!(store.recent_runs().unwrap()[0].outcome, "not_started");
        assert_eq!(store.attention_count().unwrap(), 1);
    }

    #[test]
    fn finish_transaction_rolls_back_if_pair_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let pair = store.create_pair("{}").unwrap();
        let run = store.begin_run(pair, true).unwrap();
        store.connection.execute_batch("CREATE TRIGGER fail_finish BEFORE UPDATE ON sync_pairs BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        assert!(store.finish_run(run, Some(&success()), true).is_err());
        assert_eq!(store.recent_runs().unwrap()[0].outcome, "running");
        assert_eq!(store.load_single_pair().unwrap().2, PairState::Running);
    }

    #[test]
    fn only_one_run_can_be_active_per_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let a = store.create_pair("{}").unwrap();
        let b = store.create_pair("{}").unwrap();
        store.begin_run(a, true).unwrap();
        assert!(store.begin_run(b, true).is_err());
        let state: String = store
            .connection
            .query_row("SELECT state FROM sync_pairs WHERE id=?1", [b], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(state, "new");
    }

    #[test]
    fn interrupted_normal_pass_preserves_previous_success_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let pair = store.create_pair("{}").unwrap();
        let run = store.begin_run(pair, true).unwrap();
        store.finish_run(run, Some(&success()), true).unwrap();
        let last: i64 = store
            .connection
            .query_row("SELECT last_success FROM sync_pairs", [], |row| row.get(0))
            .unwrap();
        store.begin_run(pair, false).unwrap();
        drop(store);
        let mut store = Store::open(dir.path()).unwrap();
        let after: i64 = store
            .connection
            .query_row("SELECT last_success FROM sync_pairs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(last, after);
        assert_eq!(store.recent_runs().unwrap()[0].mode, "normal");
        assert_eq!(store.recent_runs().unwrap()[0].outcome, "unknown");
        assert!(store.begin_run(pair, false).is_err());
    }
}
