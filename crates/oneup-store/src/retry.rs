//! When failed operations are tried again (schema v17).
//!
//! A failed operation keeps its folder marked (`dirty`), so it isn't
//! forgotten; without a record of when to try it again, every round (any
//! change in the folder, every timed check) ran it again at once. Each
//! failure now records when its item may be tried next: [`FIRST_MS`] after
//! the first failure, twice as long after each further one in a row, at most
//! [`MAX_MS`].
//!
//! The record names the operation as it was planned (`version`, which covers
//! the item's local stamp and cloud eTag). An operation planned differently
//! (the file changed on either side) normally starts over at [`FIRST_MS`].
//! A sharing or database wait follows the same local file across edits.
//! Success removes the record.
//!
//! Bounded by the items failing: records go on success, or [`STALE_MS`] after
//! their time if the item was never tried again (it went away). Every query
//! is by key or by the `until_ms` index, never a scan.

use oneup_sync::{LocalId, RemoteId};
use rusqlite::OptionalExtension as _;

use crate::{Ops, Result};

/// The wait after the first failure.
pub const FIRST_MS: i64 = 60_000;
/// The longest wait.
pub const MAX_MS: i64 = 3_600_000;
/// Fallback when Windows misses the connection's return.
pub const MAX_CONNECTION_MS: i64 = 120_000;
/// Spread longer probes out so files deferred in the same round don't all
/// become due at once. A close can be silent, so every wait has a deadline.
const BUSY_JITTER_MS: i64 = 300_000;
pub const BUSY_FILE: &str = "file is busy";
pub const DATABASE_WAIT: &str = "waiting for a consistent database";
/// How long after its time a record is kept for an item not tried again.
pub const STALE_MS: i64 = 24 * 3_600_000;
/// The most of an error message a record keeps (for `oneup explain`).
const MAX_ERROR: usize = 500;

pub(crate) const MIGRATE_V17: &str = "
CREATE TABLE retry (
    item     TEXT PRIMARY KEY,
    version  TEXT NOT NULL,
    failures INTEGER NOT NULL,
    until_ms INTEGER NOT NULL,
    error    TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX retry_until ON retry(until_ms);
";
pub(crate) const V30_COLUMN: (&str, &str, &str) = ("retry", "connection", "INTEGER NOT NULL DEFAULT 0");
pub(crate) const MIGRATE_V30: &str = "CREATE INDEX IF NOT EXISTS retry_connection ON retry(item) WHERE connection = 1;";
pub(crate) const V31_COLUMNS: [(&str, &str, &str); 5] = [
    ("retry", "busy_target", "TEXT"),
    ("retry", "busy_place", "TEXT"),
    ("retry", "busy_destination", "TEXT"),
    ("retry", "since_ms", "INTEGER"),
    ("retry", "last_ms", "INTEGER"),
];
pub(crate) const MIGRATE_V31: &str = "
CREATE INDEX IF NOT EXISTS retry_busy_target ON retry(busy_target) WHERE busy_target IS NOT NULL;
CREATE INDEX IF NOT EXISTS retry_busy_place ON retry(busy_place) WHERE busy_place IS NOT NULL;
CREATE INDEX IF NOT EXISTS retry_busy_destination ON retry(busy_destination) WHERE busy_destination IS NOT NULL;";

/// The item an operation acts on: a file or folder on this PC, or in OneDrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item<'a> {
    Local(LocalId),
    Remote(&'a RemoteId),
}

impl Item<'_> {
    fn key(self) -> String {
        match self {
            Item::Local(id) => format!("l:{:032x}", id.0),
            Item::Remote(id) => format!("r:{}", id.0),
        }
    }
}

/// A local file or the name an incoming item needs in a local folder.
#[derive(Debug, Clone, Copy)]
pub enum BusyTarget<'a> {
    File(LocalId),
    Place(LocalId, &'a str),
}

impl BusyTarget<'_> {
    fn key(self) -> String {
        match self {
            Self::File(id) => Item::Local(id).key(),
            Self::Place(parent, name) => format!("d:{:032x}:{}", parent.0, oneup_sync::fold(name)),
        }
    }
}

/// An item's failures in a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retry {
    /// The operation that failed, as planned.
    pub version: String,
    pub failures: u32,
    /// When it may be tried again (Unix ms).
    pub until_ms: i64,
    /// Why it last failed.
    pub error: String,
    pub connection: bool,
    pub since_ms: Option<i64>,
    pub busy_target: Option<String>,
}

impl Retry {
    pub fn is_busy(&self) -> bool {
        matches!(self.error.as_str(), BUSY_FILE | DATABASE_WAIT)
    }

    /// Whether operation `version` waits at `now_ms`: it's the one that
    /// failed, and its time hasn't come.
    pub fn holds(&self, version: &str, now_ms: i64) -> bool {
        self.version == version && self.until_ms > now_ms
    }

    pub fn holds_target(&self, target: BusyTarget<'_>, now_ms: i64) -> bool {
        self.until_ms > now_ms && self.busy_target.as_ref().is_some_and(|key| *key == target.key())
    }
}

/// The wait after `failures` failures in a row: [`FIRST_MS`], doubling, at
/// most [`MAX_MS`].
pub fn wait_ms(failures: u32) -> i64 {
    let doublings = failures.saturating_sub(1).min(16);
    (FIRST_MS << doublings).min(MAX_MS)
}

fn bounded(error: &str) -> &str {
    if error.len() <= MAX_ERROR {
        return error;
    }
    let mut end = MAX_ERROR;
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    &error[..end]
}

fn busy_wait_ms(failures: u32, item: &str) -> i64 {
    if failures <= 3 {
        return wait_ms(failures);
    }
    let base = match failures {
        4 => 15 * 60_000,
        5 => 30 * 60_000,
        _ => MAX_MS - BUSY_JITTER_MS,
    };
    let hash = item.bytes().fold(0u64, |hash, byte| hash.wrapping_mul(31).wrapping_add(u64::from(byte)));
    base + (hash % (BUSY_JITTER_MS as u64 + 1)) as i64
}

impl Ops<'_> {
    pub fn retry_get(&self, item: Item<'_>) -> Result<Option<Retry>> {
        Ok(self
            .c
            .prepare_cached(
                "SELECT version, failures, until_ms, error, connection, since_ms, busy_target FROM retry WHERE item = ?1",
            )?
            .query_row([item.key()], |r| {
                Ok(Retry {
                    version: r.get(0)?,
                    failures: u32::try_from(r.get::<_, i64>(1)?).unwrap_or(u32::MAX),
                    until_ms: r.get(2)?,
                    error: r.get(3)?,
                    connection: r.get(4)?,
                    since_ms: r.get(5)?,
                    busy_target: r.get(6)?,
                })
            })
            .optional()?)
    }

    /// Records that `item`'s operation `version` failed at `now_ms` with
    /// `error`, and returns when it may be tried again. Another failure of
    /// the same operation doubles the wait; a different operation starts
    /// over.
    pub fn retry_failed(
        &self,
        item: Item<'_>,
        version: &str,
        error: &str,
        connection: bool,
        now_ms: i64,
    ) -> Result<Retry> {
        self.record_retry(item, version, error, connection, None, now_ms)
    }

    pub fn retry_busy(
        &self,
        item: Item<'_>,
        version: &str,
        error: &str,
        target: Option<BusyTarget<'_>>,
        now_ms: i64,
    ) -> Result<Retry> {
        self.record_retry(item, version, error, false, target, now_ms)
    }

    fn record_retry(
        &self,
        item: Item<'_>,
        version: &str,
        error: &str,
        connection: bool,
        target: Option<BusyTarget<'_>>,
        now_ms: i64,
    ) -> Result<Retry> {
        let busy = matches!(error, BUSY_FILE | DATABASE_WAIT);
        let busy_target = target.map(BusyTarget::key);
        let busy_place = match target {
            Some(BusyTarget::File(id)) => self.local_get(id.0)?.and_then(|row| {
                let parent = row.parent_id?;
                Some(BusyTarget::Place(LocalId(parent), &row.name).key())
            }),
            Some(place @ BusyTarget::Place(..)) => Some(place.key()),
            None => None,
        };
        let previous = self.retry_get(item)?.filter(|r| {
            r.connection == connection
                && if busy {
                    r.is_busy()
                        && (r.busy_target.as_ref().zip(busy_target.as_ref()).is_some_and(|(old, new)| old == new)
                            || (r.version == version && (r.busy_target.is_none() || busy_target.is_none())))
                } else {
                    r.version == version && !r.is_busy()
                }
        });
        let failures = previous.as_ref().map_or(1, |r| r.failures.saturating_add(1));
        let key = item.key();
        let wait = if connection {
            wait_ms(failures).min(MAX_CONNECTION_MS)
        } else if busy {
            busy_wait_ms(failures, &key)
        } else {
            wait_ms(failures)
        };
        let r = Retry {
            version: version.to_string(),
            failures,
            until_ms: now_ms.saturating_add(wait),
            error: bounded(error).to_string(),
            connection,
            since_ms: busy.then(|| previous.and_then(|r| r.since_ms).unwrap_or(now_ms)),
            busy_target,
        };
        self.c
            .prepare_cached(
                "INSERT INTO retry(item, version, failures, until_ms, error, connection, since_ms, busy_target, last_ms, busy_place)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(item) DO UPDATE SET version = ?2, failures = ?3, until_ms = ?4, error = ?5,
                     connection = ?6, since_ms = ?7, busy_target = ?8, last_ms = ?9, busy_place = ?10,
                     busy_destination = NULL",
            )?
            .execute(rusqlite::params![
                key,
                r.version,
                i64::from(r.failures),
                r.until_ms,
                r.error,
                r.connection,
                r.since_ms,
                r.busy_target,
                now_ms,
                busy_place,
            ])?;
        Ok(r)
    }

    /// A move can be refused by companion files beside either name.
    pub fn retry_busy_destination(&self, item: Item<'_>, folder: LocalId, name: &str) -> Result<()> {
        self.c
            .prepare_cached("UPDATE retry SET busy_destination = ?2 WHERE item = ?1")?
            .execute(rusqlite::params![item.key(), BusyTarget::Place(folder, name).key()])?;
        Ok(())
    }

    /// A possible release earns an earlier probe. Ignore events from before
    /// the last attempt and keep at least a minute between automatic probes.
    pub fn retry_busy_hint(&self, target: BusyTarget<'_>, observed_ms: i64) -> Result<()> {
        let matches = match target {
            BusyTarget::File(_) => "busy_target = ?1",
            BusyTarget::Place(..) => "(busy_place = ?1 OR busy_destination = ?1)",
        };
        let advanced = self
            .c
            .prepare_cached(&format!(
                "UPDATE retry SET until_ms = max(?2, last_ms + ?3)
             WHERE {matches} AND last_ms <= ?2 AND until_ms > max(?2, last_ms + ?3)"
            ))?
            .execute(rusqlite::params![target.key(), observed_ms, FIRST_MS])?;
        if advanced > 0 {
            let folder = match target {
                BusyTarget::File(file) => self.local_get(file.0)?.and_then(|row| row.parent_id).map(LocalId),
                BusyTarget::Place(folder, _) => Some(folder),
            };
            if let Some(folder) = folder {
                self.dirty_mark_local_folder(folder)?;
            }
        }
        Ok(())
    }

    pub fn retry_busy_any(&self) -> Result<bool> {
        Ok(self
            .c
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM retry WHERE busy_target IS NOT NULL)")?
            .query_row([], |r| r.get(0))?)
    }

    /// A targeted check's prerequisite finished. Let the operation it was
    /// preparing run in the next round without losing its blocker history.
    pub fn retry_busy_due(&self, item: Item<'_>, now_ms: i64) -> Result<()> {
        self.c
            .prepare_cached(
                "UPDATE retry SET until_ms = min(until_ms, ?2) WHERE item = ?1 AND error IN (?3, ?4) AND until_ms > ?2",
            )?
            .execute(rusqlite::params![item.key(), now_ms, BUSY_FILE, DATABASE_WAIT])?;
        Ok(())
    }

    /// The connection returned. The dirty marks still drive ordinary planning.
    pub fn retry_connection_clear(&self) -> Result<usize> {
        Ok(self.c.prepare_cached("DELETE FROM retry WHERE connection = 1")?.execute([])?)
    }

    /// `item` synced: its failures are over.
    pub fn retry_clear(&self, item: Item<'_>) -> Result<()> {
        self.c.prepare_cached("DELETE FROM retry WHERE item = ?1")?.execute([item.key()])?;
        Ok(())
    }

    /// Whether any item has failures recorded (read through the index).
    pub fn retry_any(&self) -> Result<bool> {
        let first: Option<i64> =
            self.c.prepare_cached("SELECT min(until_ms) FROM retry")?.query_row([], |r| r.get(0))?;
        Ok(first.is_some())
    }

    /// The items still waiting at `now_ms`: how many, and when the first one
    /// may be tried again.
    pub fn retry_waiting(&self, now_ms: i64) -> Result<(u64, Option<i64>)> {
        let (n, first): (i64, Option<i64>) = self
            .c
            .prepare_cached("SELECT count(*), min(until_ms) FROM retry WHERE until_ms > ?1")?
            .query_row([now_ms], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((u64::try_from(n).unwrap_or(0), first))
    }

    /// Forgets the items whose time came more than [`STALE_MS`] before
    /// `now_ms` and that weren't tried since (they went away, or the agent
    /// was off: the next failure starts over). Returns how many.
    pub fn retry_expire(&self, now_ms: i64) -> Result<usize> {
        Ok(self
            .c
            .prepare_cached("DELETE FROM retry WHERE until_ms < ?1")?
            .execute([now_ms.saturating_sub(STALE_MS)])?)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::Store;

    #[test]
    fn busy_hints_only_advance_the_matching_file_and_never_reset_the_wait_history() {
        let mut store = Store::open_in_memory().unwrap();
        let remote = RemoteId("cloud-item".into());
        let item = Item::Remote(&remote);
        let local = LocalId(77);
        for at in [0, 60_000, 180_000, 420_000] {
            store.write(|o| o.retry_busy(item, "plan", DATABASE_WAIT, Some(BusyTarget::File(local)), at)).unwrap();
        }
        let before = store.read(|o| o.retry_get(item)).unwrap().unwrap();
        store.write(|o| o.retry_busy_hint(BusyTarget::File(LocalId(78)), 435_000)).unwrap();
        store.write(|o| o.retry_busy_hint(BusyTarget::File(local), 419_999)).unwrap();
        assert_eq!(store.read(|o| o.retry_get(item)).unwrap(), Some(before));
        store.write(|o| o.retry_busy_hint(BusyTarget::File(local), 435_000)).unwrap();
        let ready = store.read(|o| o.retry_get(item)).unwrap().unwrap();
        assert_eq!((ready.until_ms, ready.since_ms, ready.failures), (480_000, Some(0), 4));
        let again =
            store.write(|o| o.retry_busy(item, "new plan", BUSY_FILE, Some(BusyTarget::File(local)), 480_000)).unwrap();
        assert_eq!((again.since_ms, again.failures), (Some(0), 5));
        let replacement = store
            .write(|o| o.retry_busy(item, "replacement", BUSY_FILE, Some(BusyTarget::File(LocalId(79))), 600_000))
            .unwrap();
        assert_eq!((replacement.since_ms, replacement.failures, replacement.until_ms), (Some(600_000), 1, 660_000));
    }

    #[test]
    fn the_wait_doubles_from_a_minute_to_an_hour() {
        let waits: Vec<i64> = (1..=9).map(|n| wait_ms(n) / 60_000).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(wait_ms(u32::MAX), MAX_MS);
    }

    #[test]
    fn connection_failures_have_a_short_fallback() {
        let mut store = Store::open_in_memory().unwrap();
        let item = Item::Local(LocalId(1));
        let mut at = 0;
        for _ in 0..8 {
            let retry = store.write(|o| o.retry_failed(item, "upload", "network error", true, at)).unwrap();
            assert!(retry.until_ms <= at + MAX_CONNECTION_MS);
            at = retry.until_ms;
        }
        let retry = store.write(|o| o.retry_failed(item, "upload", "HTTP 500", false, at)).unwrap();
        assert_eq!(retry.until_ms, at + FIRST_MS, "a new failure cause starts at the first wait");
        assert_eq!(store.write(|o| o.retry_connection_clear()).unwrap(), 0);
    }

    #[test]
    fn upgrade_keeps_a_legacy_retry_deadline() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch(
                "DROP INDEX retry_busy_target;
                 DROP INDEX retry_busy_place;
                 DROP INDEX retry_busy_destination;
                 ALTER TABLE retry DROP COLUMN busy_target;
                 ALTER TABLE retry DROP COLUMN busy_place;
                 ALTER TABLE retry DROP COLUMN busy_destination;
                 ALTER TABLE retry DROP COLUMN since_ms;
                 ALTER TABLE retry DROP COLUMN last_ms;
                 DROP INDEX retry_connection;
                 ALTER TABLE retry DROP COLUMN connection;
                 PRAGMA user_version = 29;",
            )
            .unwrap();
        let item = Item::Local(LocalId(7));
        store.conn.execute("INSERT INTO retry VALUES (?1, 'upload', 5, 9000, 'legacy')", [item.key()]).unwrap();

        crate::migrate(&mut store.conn).unwrap();
        assert_eq!(store.write(|o| o.retry_connection_clear()).unwrap(), 0);
        assert_eq!(store.read(|o| o.retry_get(item)).unwrap().unwrap().until_ms, 9000);
    }

    #[test]
    fn failures_in_a_row_wait_longer_and_success_or_a_change_starts_over() {
        let mut s = Store::open_in_memory().unwrap();
        let file = Item::Local(LocalId(7));
        let r = s.write(|o| o.retry_failed(file, "upload v1", "HTTP 500", false, 1_000)).unwrap();
        assert_eq!((r.failures, r.until_ms), (1, 61_000));
        assert!(r.holds("upload v1", 60_999) && !r.holds("upload v1", 61_000), "until its time");
        assert!(!r.holds("upload v2", 2_000), "the file changed: not held");
        let r = s.write(|o| o.retry_failed(file, "upload v1", "HTTP 500", false, 61_000)).unwrap();
        assert_eq!((r.failures, r.until_ms), (2, 181_000), "twice as long");
        // The file changed (a new stamp or eTag): its first failure again.
        let r = s.write(|o| o.retry_failed(file, "upload v2", "HTTP 500", false, 200_000)).unwrap();
        assert_eq!((r.failures, r.until_ms), (1, 260_000));
        assert_eq!(s.read(|o| o.retry_get(file)).unwrap(), Some(r));
        // Another item is unaffected, and success removes the record.
        let other = RemoteId("r!1".into());
        assert_eq!(s.read(|o| o.retry_get(Item::Remote(&other))).unwrap(), None);
        s.write(|o| o.retry_clear(file)).unwrap();
        assert_eq!(s.read(|o| o.retry_get(file)).unwrap(), None);
        assert!(!s.read(|o| o.retry_any()).unwrap());
    }

    #[test]
    fn waiting_items_are_counted_and_stale_ones_forgotten() {
        let mut s = Store::open_in_memory().unwrap();
        let (a, b) = (RemoteId("a".into()), RemoteId("b".into()));
        s.write(|o| {
            o.retry_failed(Item::Remote(&a), "download", "x", false, 0)?;
            o.retry_failed(Item::Local(LocalId(1)), "upload", &"é".repeat(400), false, 30_000)
        })
        .unwrap();
        assert_eq!(s.read(|o| o.retry_waiting(1_000)).unwrap(), (2, Some(60_000)));
        assert_eq!(s.read(|o| o.retry_waiting(70_000)).unwrap(), (1, Some(90_000)), "a's time came");
        let kept = s.read(|o| o.retry_get(Item::Local(LocalId(1)))).unwrap().unwrap().error;
        assert!(kept.len() <= MAX_ERROR && kept.starts_with('é'), "bounded, on a character boundary");
        // b never failed; a was never tried again and goes a day after its time.
        assert_eq!(s.write(|o| o.retry_expire(60_000 + STALE_MS)).unwrap(), 0);
        assert_eq!(s.write(|o| o.retry_expire(60_001 + STALE_MS)).unwrap(), 1);
        assert_eq!(s.read(|o| o.retry_get(Item::Remote(&a))).unwrap(), None);
        assert_eq!(s.read(|o| o.retry_get(Item::Remote(&b))).unwrap(), None);
        assert!(s.read(|o| o.retry_any()).unwrap());
    }

    /// Kept across restarts: it's in the database.
    #[test]
    fn the_wait_survives_a_restart() {
        let path = std::env::temp_dir().join(format!("oneup-store-retry-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut s = Store::open(&path, 1024).unwrap();
        s.write(|o| o.retry_failed(Item::Local(LocalId(9)), "v", "x", false, 5)).unwrap();
        drop(s);
        let s = Store::open(&path, 1024).unwrap();
        assert_eq!(s.read(|o| o.retry_get(Item::Local(LocalId(9)))).unwrap().map(|r| r.until_ms), Some(60_005));
        drop(s);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// Every query reads by key or through the `until_ms` index, so a round
    /// costs the same however many items failed.
    #[cfg(feature = "statement-log")]
    #[test]
    fn no_query_scans_the_table() {
        let mut s = Store::open_in_memory().unwrap();
        let sql = [
            "SELECT version, failures, until_ms, error FROM retry WHERE item = ?1",
            "SELECT min(until_ms) FROM retry",
            "SELECT count(*), min(until_ms) FROM retry WHERE until_ms > ?1",
            "DELETE FROM retry WHERE until_ms < ?1",
            "DELETE FROM retry WHERE item = ?1",
            "SELECT item FROM retry WHERE busy_target = ?1",
            "SELECT item FROM retry WHERE busy_place = ?1",
            "SELECT item FROM retry WHERE busy_place = ?1 OR busy_destination = ?1",
        ];
        let scans = s.tree_scans(&sql.map(String::from)).unwrap();
        assert!(scans.is_empty(), "{scans:?}");
        // The guard sees this table.
        assert_eq!(s.tree_scans(&["SELECT count(*) FROM retry".to_string()]).unwrap().len(), 1);
        s.write(|o| o.retry_clear(Item::Local(LocalId(1)))).unwrap();
    }
}
