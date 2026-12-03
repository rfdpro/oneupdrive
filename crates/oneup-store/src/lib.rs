//! OneUpDrive's local state database.
//!
//! It holds the **Remote tree**, a metadata mirror of the OneDrive drive,
//! plus the bookkeeping that keeps it correct and resumable:
//!
//! * `remote_item`: every *included* item, plus excluded folders as single
//!   opaque rows (`is_excluded = 1`) whose contents are never stored.
//! * `remote_pruned`: tombstones (id, parent) for folders found *inside*
//!   excluded subtrees, so later delta entries beneath them are recognised
//!   and dropped regardless of arrival order.
//! * `remote_orphan`: items whose parent hasn't been seen yet (out-of-order
//!   delivery); resolved once the parent arrives or is fetched.
//! * `enum_unit`: resumable progress of the initial enumeration.
//! * `cursor`: the delta cursor (deltaLink).
//!
//! Since schema v3 it also holds the **Local tree**, a read-only scan of a
//! local folder (see [`local`]), and since v4 the **Synced tree** with the
//! deletion evidence the reconciler relies on (see [`synced`]), and since v5
//! the marks of folders that need planning again (see [`dirty`]), since
//! v17 when failed operations are tried again (see [`retry`]), since v18
//! an index of the Remote tree's names for search (see [`search`]), since
//! v19 the cloud folders by size, for rule suggestions (see [`choose`]),
//! since v20 the hashes of local-only files made for finding duplicates
//! (see [`dupes`]), and since v21 which cloud items are shared (see
//! [`shared`]), and since v22 what applying pin rules keeps
//! (see [`pins`]).
//!
//! The Remote and Local trees are *derived metadata*: rows can always be
//! rebuilt from OneDrive or by rescanning. The Synced tree is not: it is the
//! record of what both sides agreed on, so rebuilds and rescans never touch
//! it. User file content is never touched by this crate.
//!
//! Remote-tree invariants (checked by [`Ops::check_invariants`] and in tests,
//! together with the Local tree's own):
//! 1. at most one root row;
//! 2. every non-root row's parent exists in `remote_item` and is not excluded;
//! 3. no id is both stored and pruned;
//! 4. only folders are marked excluded.

use std::path::Path;

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};

pub mod initial;
pub mod local;
pub use local::{KeyOrder, LOCAL_SCAN_FORMAT, LocalKind, LocalRoot, LocalRow, LocalStats, PutOutcome, Skip};
pub mod synced;
pub use synced::SyncedStats;
pub mod dirty;
pub use dirty::DirtyScope;
pub mod activity;
pub mod choose;
pub mod pins;
pub use choose::Totals;
pub mod drive_search;
pub mod dupes;
pub mod history;
pub mod retry;
mod rulefile;
pub mod search;
mod share_search;
pub mod shared;
pub mod treemap;
pub mod usage;
pub use activity::{Entry as ActivityEntry, Outcome as ActivityOutcome};
pub use dupes::{DupCursor, DupGroup, DupSummary};
pub use retry::{Item as RetryItem, Retry};
pub use search::{Found, Hit, IndexState};
pub use shared::{IntendedChange, Intent, MarkPage, SharedRow};
pub use usage::{AppFile, AppUse, UseKind};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("database schema version {found} is newer than this build supports ({supported})")]
    TooNew { found: i64, supported: i64 },
    #[error("corrupt row: {0}")]
    Corrupt(String),
    /// A write that must outlive its effect ([`Ops::require_durable`])
    /// outside a durable transaction ([`Store::write_durable`]): a bug,
    /// refused before anything is committed.
    #[error("a write ahead of an effect outside a durable transaction")]
    NotDurable,
    /// [`Store::use_ordered_keys`] on a database that holds file IDs already.
    #[error("file ID keys can only change in an empty Local tree")]
    KeysInUse,
}

impl Error {
    /// Another connection (the agent's hydration service, the settings
    /// window, a command) held the database longer than [`BUSY_WAIT`]:
    /// nothing was changed, and trying again soon is the cure.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Error::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                if matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        )
    }

    /// The database itself is damaged, or doesn't fit this build.
    pub fn is_damaged(&self) -> bool {
        match self {
            Error::Corrupt(_) | Error::TooNew { .. } => true,
            Error::Sqlite(rusqlite::Error::SqliteFailure(e, _)) => {
                matches!(e.code, rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
            }
            _ => false,
        }
    }

    /// The disk the database is on is full.
    pub fn is_disk_full(&self) -> bool {
        matches!(self, Error::Sqlite(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::DiskFull)
    }
}

/// How long a connection waits for another one's write to finish before
/// giving up with "database is locked". Several processes share the
/// database (the agent, its hydration service, the settings window, the
/// CLI), and some writes are long (applying changed rules to a big tree).
pub const BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

pub type Result<T> = std::result::Result<T, Error>;

/// Meta keys of a vault pair's overwrites under way: `vault.wipe.<file id>`
/// ([`Ops::wipe_pending`]).
pub const WIPE_PREFIX: &str = "vault.wipe";

const SCHEMA_VERSION: i64 = 30;

/// v1 -> v2: orphans remember whether they arrived during catch-up. Existing
/// orphans default to "yes", the conservative choice (their folders get
/// fully enumerated when placed).
const MIGRATE_V2: &str = "ALTER TABLE remote_orphan ADD COLUMN catch_up INTEGER NOT NULL DEFAULT 1;";

/// v2 -> v3: the Local tree (a read-only scan of a local folder).
///
/// * `local_root`: the one scanned folder and its identity (volume serial +
///   root file ID, `data-safety.md` invariant 4), the rules it was scanned with,
///   and the change-journal position taken *before* the scan started, so a
///   later observer can replay everything that changed during the scan.
/// * `local_item`: one row per entry, keyed by the 128-bit file ID (a
///   16-byte BLOB, little-endian in sync databases, MFT order in drive
///   catalogs: [`KeyOrder`]). Folders whose contents were not listed say why in
///   `skip` (excluded, unpopulated placeholder, unreadable).
/// * `local_scan_queue`: folders still to be listed; a scan resumes from it.
const MIGRATE_V3: &str = "
CREATE TABLE local_root (
    id                 INTEGER PRIMARY KEY CHECK (id = 1),
    path               TEXT NOT NULL,
    volume_serial      INTEGER NOT NULL,
    root_file_id       BLOB NOT NULL,
    rules              TEXT NOT NULL,
    journal_id         INTEGER,
    start_usn          INTEGER,
    started_at         INTEGER NOT NULL,
    finished_at        INTEGER,
    sync_root_provider TEXT
);

CREATE TABLE local_item (
    file_id     BLOB PRIMARY KEY,
    parent_id   BLOB,
    name        TEXT NOT NULL,
    name_lossy  INTEGER NOT NULL DEFAULT 0,
    kind        INTEGER NOT NULL,
    size        INTEGER NOT NULL DEFAULT 0,
    mtime       INTEGER NOT NULL DEFAULT 0,
    attributes  INTEGER NOT NULL DEFAULT 0,
    reparse_tag INTEGER NOT NULL DEFAULT 0,
    skip        INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX local_item_parent ON local_item(parent_id);

CREATE TABLE local_scan_queue (
    file_id BLOB PRIMARY KEY,
    depth   INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX local_scan_queue_depth ON local_scan_queue(depth);
";

const SCHEMA_V1: &str = "
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE remote_item (
    id          TEXT PRIMARY KEY,
    parent_id   TEXT,
    name        TEXT NOT NULL,
    kind        INTEGER NOT NULL,
    size        INTEGER NOT NULL DEFAULT 0,
    etag        TEXT,
    qxh         BLOB,
    mtime       INTEGER,
    is_excluded INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX remote_item_parent ON remote_item(parent_id);

CREATE TABLE remote_pruned (
    id        TEXT PRIMARY KEY,
    parent_id TEXT
) WITHOUT ROWID;
CREATE INDEX remote_pruned_parent ON remote_pruned(parent_id);

CREATE TABLE remote_orphan (
    id        TEXT PRIMARY KEY,
    parent_id TEXT NOT NULL,
    name      TEXT NOT NULL,
    kind      INTEGER NOT NULL,
    size      INTEGER NOT NULL DEFAULT 0,
    etag      TEXT,
    qxh       BLOB,
    mtime     INTEGER
) WITHOUT ROWID;
CREATE INDEX remote_orphan_parent ON remote_orphan(parent_id);

CREATE TABLE enum_unit (
    folder_id TEXT PRIMARY KEY,
    path      TEXT NOT NULL,
    kind      INTEGER NOT NULL,
    depth     INTEGER NOT NULL,
    state     INTEGER NOT NULL,
    next_link TEXT,
    items     INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

CREATE TABLE cursor (
    scope      TEXT PRIMARY KEY,
    delta_link TEXT NOT NULL,
    taken_at   INTEGER NOT NULL,
    state      INTEGER NOT NULL
) WITHOUT ROWID;
";

/// What a remote item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    File = 0,
    Folder = 1,
    Root = 2,
    /// A package such as a OneNote notebook: opaque, never descended into.
    Package = 3,
}

impl TryFrom<i64> for Kind {
    type Error = Error;
    fn try_from(v: i64) -> Result<Self> {
        Ok(match v {
            0 => Kind::File,
            1 => Kind::Folder,
            2 => Kind::Root,
            3 => Kind::Package,
            _ => return Err(Error::Corrupt(format!("kind {v}"))),
        })
    }
}

/// One remote item's metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRow {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub kind: Kind,
    pub size: i64,
    pub etag: Option<String>,
    /// QuickXorHash (files only).
    pub qxh: Option<[u8; 20]>,
    /// Last modified, Unix milliseconds.
    pub mtime_ms: Option<i64>,
}

impl RemoteRow {
    fn from_row(r: &Row<'_>) -> rusqlite::Result<(i64, Self)> {
        let qxh: Option<Vec<u8>> = r.get("qxh")?;
        let kind: i64 = r.get("kind")?;
        Ok((
            kind,
            Self {
                id: r.get("id")?,
                parent_id: r.get("parent_id")?,
                name: r.get("name")?,
                kind: Kind::File, // replaced by the caller after validation
                size: r.get("size")?,
                etag: r.get("etag")?,
                qxh: qxh.and_then(|v| <[u8; 20]>::try_from(v.as_slice()).ok()),
                mtime_ms: r.get("mtime")?,
            },
        ))
    }
}

/// Where an id currently stands in the mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    Absent,
    /// Stored and included.
    Included,
    /// Stored as an excluded folder (contents not stored).
    Excluded,
    /// Known to be inside an excluded subtree.
    Pruned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitKind {
    /// List the folder's direct children (shallow levels of the initial enumeration).
    List = 0,
    /// Folder-scoped delta over the whole subtree.
    Delta = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub folder_id: String,
    pub path: String,
    pub kind: UnitKind,
    pub depth: u32,
    pub next_link: Option<String>,
    pub items: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorState {
    /// Taken before the initial enumeration; must still be replayed.
    Pending = 0,
    /// The mirror is consistent with this cursor.
    Current = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub delta_link: String,
    pub taken_at_ms: i64,
    pub state: CursorState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub files: i64,
    pub folders: i64,
    pub packages: i64,
    pub excluded_folders: i64,
    pub pruned_folders: i64,
    pub orphans: i64,
    pub units_pending: i64,
    pub units_done: i64,
    pub file_bytes: i64,
    pub db_bytes: i64,
}

pub struct Store {
    conn: Connection,
    keys: KeyOrder,
}

/// A lab inventory has the same schema as a sync store but a distinct file type.
pub const QUALIFICATION_INVENTORY_APP_ID: [u8; 4] = *b"O1QI";

/// Free pages [`Space::worth_compacting`] leaves alone: compacting costs a
/// full copy, worth it only for a lot of space.
pub const COMPACT_MIN_FREE: u64 = 64 << 20;

/// How the database file's pages are used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// All pages, in bytes.
    pub total: u64,
    /// Pages deleted rows left free, in bytes.
    pub free: u64,
}

impl Space {
    /// Free pages are kept inside the file, which then stays at its largest
    /// size for good (one was 80% free). Compacting is worth its full copy
    /// when at least [`COMPACT_MIN_FREE`] and a quarter of the file are
    /// free.
    pub fn worth_compacting(self) -> bool {
        self.free >= COMPACT_MIN_FREE && self.free * 4 >= self.total
    }

    /// What a compacted copy holds.
    pub fn used(self) -> u64 {
        self.total - self.free
    }
}

/// What [`Store::compact`] did: the file's size on disk before and after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compacted {
    pub before: u64,
    pub after: u64,
    /// Another connection was reading, so the rewrite is still in the WAL:
    /// the file shrinks at a later checkpoint, once nobody reads the old
    /// pages.
    pub pending: bool,
}

/// What connections with [`Store::log_statements`] on have run.
#[cfg(feature = "statement-log")]
static STATEMENTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Tables small enough to read whole at every round: what a round may
/// scan ([`Store::tree_scans`]). Everything else grows with the tree.
/// (`remote_name_config` holds the name index's few settings, which FTS5
/// reads once per connection.)
#[cfg(feature = "statement-log")]
const SMALL_TABLES: &[&str] = &[
    "meta",
    "cursor",
    "enum_unit",
    "local_root",
    "remote_orphan",
    "dirty",
    // Records whose items wait to sync: as few as what waits.
    "synced_unsettled",
    "t_sub",
    "search_queue",
    "remote_name_config",
    "sharing_intent",
];

#[cfg(feature = "statement-log")]
impl Store {
    /// Test support: records every statement this connection runs from now
    /// on (as written, parameters unbound), until [`Store::take_statements`].
    pub fn log_statements(&mut self) -> Result<()> {
        self.conn.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|e: rusqlite::trace::TraceEvent<'_>| {
                if let rusqlite::trace::TraceEvent::Stmt(_, sql) = e {
                    let mut all = STATEMENTS.lock().unwrap_or_else(|p| p.into_inner());
                    if !all.iter().any(|s| s == sql) {
                        all.push(sql.to_string());
                    }
                }
            }),
        )?;
        Ok(())
    }

    /// The statements recorded so far (by every logging connection),
    /// clearing the record.
    pub fn take_statements() -> Vec<String> {
        std::mem::take(&mut *STATEMENTS.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// The steps of `statements`' query plans that read a whole table other
    /// than the [`SMALL_TABLES`], each with its statement: what makes a
    /// query's cost follow the size of the tree instead of the changes.
    /// Parameters are bound to NULL, which doesn't change a plan's shape. A
    /// statement that can't be explained is an error, not skipped.
    pub fn tree_scans(&self, statements: &[String]) -> Result<Vec<String>> {
        let mut out = Vec::new();
        // Trigger bodies are logged as comments; their plans aren't shown.
        for sql in statements.iter().filter(|s| !s.trim_start().starts_with("--")) {
            let mut st = self.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let nulls = std::iter::repeat_n(rusqlite::types::Null, st.parameter_count());
            let steps: Vec<String> =
                st.query_map(rusqlite::params_from_iter(nulls), |r| r.get(3))?.collect::<rusqlite::Result<_>>()?;
            for step in steps {
                let Some(name) = step.strip_prefix("SCAN ").and_then(|t| t.split(' ').next()) else { continue };
                let table = table_of(sql, name);
                let table = table.strip_prefix("main.").unwrap_or(table);
                if !SMALL_TABLES.contains(&table) && !step.contains("CONSTANT ROW") {
                    out.push(format!("{step}  <-  {sql}"));
                }
            }
        }
        Ok(out)
    }
}

/// The table `name` stands for in `sql`: itself, or the table it's an alias
/// of (`FROM remote_orphan o`, `JOIN remote_item AS r`).
#[cfg(feature = "statement-log")]
fn table_of<'a>(sql: &'a str, name: &'a str) -> &'a str {
    let words: Vec<&str> =
        sql.split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')').filter(|w| !w.is_empty()).collect();
    for i in 0..words.len().saturating_sub(2) {
        if !(words[i].eq_ignore_ascii_case("FROM") || words[i].eq_ignore_ascii_case("JOIN")) {
            continue;
        }
        let alias = if words[i + 2].eq_ignore_ascii_case("AS") { words.get(i + 3) } else { words.get(i + 2) };
        if alias == Some(&name) {
            return words[i + 1];
        }
    }
    name
}

fn space_of(conn: &Connection) -> Result<Space> {
    let pages =
        |sql: &str| -> Result<u64> { Ok(u64::try_from(conn.query_row(sql, [], |r| r.get::<_, i64>(0))?).unwrap_or(0)) };
    let size = pages("PRAGMA page_size")?;
    Ok(Space { total: pages("PRAGMA page_count")? * size, free: pages("PRAGMA freelist_count")? * size })
}

/// A read-only connection to the database at `path`, which must exist:
/// never upgraded, never written.
fn peek(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(BUSY_WAIT)?;
    Ok(conn)
}

fn open_existing_inventory(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    Ok(Connection::open_with_flags(path, flags)?)
}

impl Store {
    /// Opens (creating if needed) the database. `cache_kib` bounds SQLite's
    /// page cache, which is how the memory profile reaches the store.
    pub fn open(path: &Path, cache_kib: u32) -> Result<Self> {
        Self::init(Connection::open(path)?, cache_kib)
    }

    /// Initializes an inventory in a reserved, empty file at an unpublished path. Close it so SQLite
    /// writes the application ID into the main database header before publication.
    pub fn provision_inventory(path: &Path, cache_kib: u32) -> Result<()> {
        let store = Self::init(open_existing_inventory(path)?, cache_kib)?;
        store.conn.pragma_update(None, "application_id", i32::from_be_bytes(QUALIFICATION_INVENTORY_APP_ID))?;
        Ok(())
    }

    /// Opens an already provisioned qualification inventory. Its caller pins and
    /// verifies ownership of the database and both WAL files before opening it.
    /// Keep those files at their provisioned identities across clean exits, too.
    pub fn open_claimed_inventory(path: &Path, cache_kib: u32) -> Result<Self> {
        let conn = open_existing_inventory(path)?;
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        Self::init(conn, cache_kib)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, 2048)
    }

    /// The ID of the cloud root the database at `path` mirrors, if it has
    /// one, read without opening it as a store: read-only, never upgraded,
    /// whatever its version. For a look at another data folder's database
    /// (the test-account guard reads the default one's drive): opening it
    /// would upgrade it under the agent using it, an older build that then
    /// writes to a schema it doesn't know.
    pub fn peek_remote_root_id(path: &Path) -> Result<Option<String>> {
        // `remote_item` and its root (kind 2) are there since v1.
        Ok(peek(path)?.query_row("SELECT id FROM remote_item WHERE kind = 2 LIMIT 1", [], |r| r.get(0)).optional()?)
    }

    /// `key` in the `meta` table (there since v1) of the database at
    /// `path`, read as [`Store::peek_remote_root_id`] reads: for which
    /// folder another data folder syncs.
    pub fn peek_meta(path: &Path, key: &str) -> Result<Option<String>> {
        Ok(peek(path)?.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    }

    /// How the pages of the database at `path` are used ([`Store::space`]),
    /// read as [`Store::peek_meta`] reads: for showing what compacting
    /// another program's database would free.
    pub fn peek_space(path: &Path) -> Result<Space> {
        space_of(&peek(path)?)
    }

    /// Another connection to the same database file, for a reader on
    /// another thread. `None` for an in-memory database, which no other
    /// connection can reach.
    pub fn reopen(&self, cache_kib: u32) -> Result<Option<Self>> {
        match self.conn.path() {
            Some(p) if !p.is_empty() => Ok(Some(Self::open(Path::new(p), cache_kib)?)),
            _ => Ok(None),
        }
    }

    fn init(mut conn: Connection, cache_kib: u32) -> Result<Self> {
        conn.busy_timeout(BUSY_WAIT)?;
        // Names compared the way the rest of the engine compares them
        // (`oneup_sync::fold`); SQLite's own `lower()` folds ASCII only. For
        // queries only: the schema (triggers, indexes) must stay usable by
        // every program that opens the file, which won't have it.
        conn.create_scalar_function(
            "oneup_fold",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| Ok(ctx.get::<Option<String>>(0)?.map(|s| oneup_sync::fold(&s))),
        )?;
        // NORMAL: a commit survives the process dying but not a power cut
        // or an OS crash, which may roll back the last commits (WAL keeps
        // them in order, so it's always the newest that go). Enough for the
        // mirror and everything the next round finds again. Write-ahead
        // records must outlive their effect, so they commit at FULL
        // (`Store::write_durable`).
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = OFF;
             PRAGMA cache_size = -{cache_kib};
             PRAGMA temp_store = FILE;"
        ))?;
        let version = user_version(&conn)?;
        if version > SCHEMA_VERSION {
            return Err(Error::TooNew { found: version, supported: SCHEMA_VERSION });
        }
        if version < SCHEMA_VERSION {
            migrate(&mut conn)?;
        }
        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS t_sub (id TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TEMP TABLE IF NOT EXISTS t_local_sub (id BLOB PRIMARY KEY) WITHOUT ROWID;",
        )?;
        let ordered = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [KEY_ORDER], |r| r.get::<_, String>(0))
            .optional()?
            .is_some_and(|v| v == "ordered");
        Ok(Self { conn, keys: if ordered { KeyOrder::Ordered } else { KeyOrder::Native } })
    }

    /// How this database writes file IDs.
    pub fn key_order(&self) -> KeyOrder {
        self.keys
    }

    /// Makes this database write file IDs as [`KeyOrder::Ordered`] keys, for
    /// good. Only an empty Local tree can switch: rows written the other way
    /// would no longer be found.
    pub fn use_ordered_keys(&mut self) -> Result<()> {
        if self.keys == KeyOrder::Ordered {
            return Ok(());
        }
        let rows: i64 = self.conn.query_row(
            "SELECT (SELECT count(*) FROM local_item) + (SELECT count(*) FROM local_root)",
            [],
            |r| r.get(0),
        )?;
        if rows != 0 {
            return Err(Error::KeysInUse);
        }
        self.write(|o| o.meta_set(KEY_ORDER, "ordered"))?;
        self.keys = KeyOrder::Ordered;
        Ok(())
    }

    /// Sets this connection's page cache from now on: a scan raises it while
    /// it fills the tree, then puts it back.
    pub fn set_cache_kib(&self, cache_kib: u32) -> Result<()> {
        self.conn.execute_batch(&format!("PRAGMA cache_size = -{cache_kib};"))?;
        Ok(())
    }

    /// This connection's page cache, in KiB.
    pub fn cache_kib(&self) -> Result<u32> {
        let size: i64 = self.conn.query_row("PRAGMA cache_size", [], |r| r.get(0))?;
        let page: i64 = self.conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        // Negative: KiB; positive: pages.
        let kib = if size < 0 { -size } else { size * page / 1024 };
        Ok(u32::try_from(kib).unwrap_or(u32::MAX))
    }

    /// Runs `f` in one transaction; commits only if it returns `Ok`.
    ///
    /// The transaction takes the write lock when it starts (`IMMEDIATE`),
    /// waiting up to [`BUSY_WAIT`] for another connection's write. A
    /// deferred one would read first and only then ask for the lock, and in
    /// WAL mode SQLite fails that at once ("database is locked", without
    /// waiting) when another connection committed in between, which has
    /// stopped the agent.
    ///
    /// Changes to the Remote tree reach the name index ([`search`]) just
    /// before the commit.
    pub fn write<T>(&mut self, f: impl FnOnce(&Ops<'_>) -> Result<T>) -> Result<T> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&Ops { c: &tx, keys: self.keys })?;
        commit(tx)?;
        Ok(out)
    }

    /// [`Store::write`] for callers with their own error type: any `Err`
    /// (theirs or the store's) rolls the whole transaction back.
    pub fn try_write<T, E: From<Error>>(
        &mut self,
        f: impl FnOnce(&Ops<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(Error::from)?;
        let out = f(&Ops { c: &tx, keys: self.keys })?;
        commit(tx)?;
        Ok(out)
    }

    /// [`Store::try_write`] without waiting for another connection's write:
    /// if one holds the database now, nothing runs and `Err` hands `f` back
    /// with the busy error ([`Error::is_busy`]), so the caller can wait its
    /// own way. The executor waits without holding up the operations under
    /// way, which [`BUSY_WAIT`] inside SQLite would.
    pub fn try_write_now<T, E, F>(&mut self, f: F) -> std::result::Result<std::result::Result<T, E>, (F, Error)>
    where
        E: From<Error>,
        F: FnOnce(&Ops<'_>) -> std::result::Result<T, E>,
    {
        self.try_write_now_as(false, f)
    }

    /// [`Store::try_write_now`]; `durable`: the transaction counts itself
    /// first ([`Store::write_durable`]), the caller having set FULL.
    fn try_write_now_as<T, E, F>(
        &mut self,
        durable: bool,
        f: F,
    ) -> std::result::Result<std::result::Result<T, E>, (F, Error)>
    where
        E: From<Error>,
        F: FnOnce(&Ops<'_>) -> std::result::Result<T, E>,
    {
        let begun = self
            .conn
            .busy_timeout(std::time::Duration::ZERO)
            .and_then(|()| rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate));
        // Back before anything else runs on this connection.
        let restored = self.conn.busy_timeout(BUSY_WAIT);
        let tx = match (begun, restored) {
            (Ok(tx), Ok(())) => tx,
            (Err(e), _) => {
                let e = Error::from(e);
                return if e.is_busy() { Err((f, e)) } else { Ok(Err(e.into())) };
            }
            (Ok(_), Err(e)) => return Ok(Err(Error::from(e).into())),
        };
        if durable && let Err(e) = (Ops { c: &tx, keys: self.keys }).count_durable() {
            return Ok(Err(e.into()));
        }
        let out = match f(&Ops { c: &tx, keys: self.keys }) {
            Ok(out) => out,
            Err(e) => return Ok(Err(e)),
        };
        Ok(commit(tx).map(|()| out).map_err(Into::into))
    }

    /// [`Store::write`], committed durably (`synchronous = FULL`): on disk,
    /// the WAL flushed, before it returns, so it survives a power cut or an
    /// OS crash, and so does every commit before it. For a transaction that
    /// must outlive the effect that follows it (`data-safety.md` invariant
    /// 7): a record written ahead of the effect, or state whose rollback
    /// would make the next round undo what the effect did. Everything else
    /// commits at NORMAL, which skips the flush.
    ///
    /// Each also counts itself in `meta` ([`Ops::durable_commits`]). SQLite
    /// flushes only a commit that changed a page (one that rewrites a row as
    /// it was changes none), so without it a durable commit could leave the
    /// commits before it unflushed.
    pub fn write_durable<T>(&mut self, f: impl FnOnce(&Ops<'_>) -> Result<T>) -> Result<T> {
        self.try_write_durable(f)
    }

    /// [`Store::write_durable`] with a caller-defined rollback error.
    pub fn try_write_durable<T, E: From<Error>>(
        &mut self,
        f: impl FnOnce(&Ops<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        self.durably(|s| {
            s.try_write(|ops| {
                ops.count_durable()?;
                f(ops)
            })
        })?
    }

    /// [`Store::try_write_now`], committed durably ([`Store::write_durable`]).
    pub fn try_write_now_durable<T, E, F>(&mut self, f: F) -> std::result::Result<std::result::Result<T, E>, (F, Error)>
    where
        E: From<Error>,
        F: FnOnce(&Ops<'_>) -> std::result::Result<T, E>,
    {
        match self.durably(|s| s.try_write_now_as(true, f)) {
            Ok(r) => r,
            Err(e) => Ok(Err(e.into())),
        }
    }

    /// Runs `f` with the connection at `synchronous = FULL`, and puts it
    /// back to NORMAL afterwards, whatever `f` returned. Should that fail,
    /// the connection stays at FULL: slower, never less safe.
    fn durably<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> Result<R> {
        // SQLite refuses this inside a transaction, and none is open here:
        // every one is begun and ended within a call.
        self.conn.pragma_update(None, "synchronous", "FULL")?;
        let out = f(self);
        let _ = self.conn.pragma_update(None, "synchronous", "NORMAL");
        Ok(out)
    }

    /// Reads this connection's pages through a memory map of up to `bytes`
    /// of the file, instead of one system call per 4 KiB page: a walk of a
    /// large tree measured no read calls and a fifth less time this way.
    /// For the agent's own connection only. Windows can't shrink a file
    /// another process has mapped, so the other connections (the tray, the
    /// settings window, the CLI) don't map, and [`Store::compact`] can
    /// return the space. A disk error in a mapped page ends the process
    /// instead of failing a query.
    pub fn map_memory(&self, bytes: u64) -> Result<()> {
        self.conn.execute_batch(&format!("PRAGMA mmap_size = {bytes};"))?;
        Ok(())
    }

    /// How the file's pages are used.
    pub fn space(&self) -> Result<Space> {
        space_of(&self.conn)
    }

    /// Rewrites the database without its free pages, and returns the file's
    /// size on disk before and after. The file shrinks only once the rewrite
    /// is checkpointed ([`Compacted::pending`] otherwise) and no other
    /// process has the file mapped; until then `after` is no smaller
    /// (nothing is lost either way: SQLite reuses the space). Needs room on
    /// the disk for up to twice the file ([`Store::files_size`]).
    pub fn compact(&self) -> Result<Compacted> {
        let on_disk = || self.conn.path().and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len());
        let before = on_disk();
        self.conn.execute_batch("PRAGMA mmap_size = 0; VACUUM;")?;
        let pending = !self.checkpoint()?;
        Ok(Compacted { before, after: on_disk(), pending })
    }

    /// The database's files on disk: the database and its WAL.
    pub fn files_size(&self) -> u64 {
        let Some(path) = self.conn.path() else { return 0 };
        let len = |p: &str| std::fs::metadata(p).map_or(0, |m| m.len());
        len(path) + len(&format!("{path}-wal"))
    }

    /// Folds the write-ahead log into the database and empties it, as far
    /// as other connections' reads allow (they keep what they still read).
    /// Returns whether it all went (`false`: a reader held some back).
    pub fn checkpoint(&self) -> Result<bool> {
        let busy: i64 = self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        Ok(busy == 0)
    }

    /// Reads in one transaction: everything `f` reads is the same snapshot
    /// of the database, whatever other connections write meanwhile.
    pub fn snapshot<T>(&mut self, f: impl FnOnce(&Ops<'_>) -> Result<T>) -> Result<T> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let out = f(&Ops { c: &tx, keys: self.keys })?;
        tx.rollback()?;
        Ok(out)
    }

    /// Read-only access outside an explicit transaction.
    pub fn read<T>(&self, f: impl FnOnce(&Ops<'_>) -> Result<T>) -> Result<T> {
        f(&Ops { c: &self.conn, keys: self.keys })
    }
}

/// Commits a write transaction: every write path ends here, so changes to
/// the Remote tree always reach the name index ([`search`]) before the
/// commit, whichever way the transaction was opened.
fn commit(tx: rusqlite::Transaction<'_>) -> Result<()> {
    Ops { c: &tx, keys: KeyOrder::Native }.search_apply()?;
    tx.commit()?;
    Ok(())
}

fn user_version(c: &Connection) -> Result<i64> {
    Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Brings the schema up to [`SCHEMA_VERSION`]. Each step runs in its own
/// transaction, so an interrupted upgrade resumes from the last completed
/// version. A step takes the write lock first and reads the version again
/// under it: another process opening the same old database at the same
/// moment (the agent and the settings window, say) has then either applied
/// the step, which is skipped, or waits for this one to finish. A version
/// read outside the lock can be stale, and replaying a step fails ("table
/// already exists").
fn migrate(conn: &mut Connection) -> Result<()> {
    let steps: [(i64, String); 30] = [
        (1, SCHEMA_V1.into()),
        (2, MIGRATE_V2.into()),
        (3, MIGRATE_V3.into()),
        (4, synced::MIGRATE_V4.into()),
        (5, dirty::migrate_v5()),
        (6, activity::MIGRATE_V6.into()),
        (7, rulefile::MIGRATE_V7.into()),
        (8, rulefile::MIGRATE_V8.into()),
        (9, MIGRATE_V9.into()),
        (10, usage::MIGRATE_V10.into()),
        (11, usage::MIGRATE_V11.into()),
        (12, synced::MIGRATE_V12.into()),
        (13, dirty::migrate_v13()),
        (14, rulefile::MIGRATE_V14.into()),
        (15, synced::MIGRATE_V15.into()),
        (16, format!("{} {MIGRATE_V16}", synced::MIGRATE_V16)),
        (17, retry::MIGRATE_V17.into()),
        (18, search::MIGRATE_V18.into()),
        (19, choose::MIGRATE_V19.into()),
        (20, dupes::MIGRATE_V20.into()),
        (21, shared::MIGRATE_V21.into()),
        (22, pins::migrate_v22()),
        (23, history::migrate_v23()),
        (24, history::MIGRATE_V24.into()),
        (25, String::new()),
        (26, initial::MIGRATE_V26.into()),
        (27, usage::MIGRATE_V27.into()),
        (28, synced::MIGRATE_V28.into()),
        (
            29,
            "CREATE INDEX IF NOT EXISTS remote_item_ascii_name ON remote_item(parent_id, name COLLATE NOCASE);".into(),
        ),
        (30, retry::MIGRATE_V30.into()),
    ];
    for (to, sql) in steps {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at = user_version(&tx)?;
        if at > SCHEMA_VERSION {
            return Err(Error::TooNew { found: at, supported: SCHEMA_VERSION });
        }
        if at < to {
            if to == 24 {
                settle_v23(&tx)?;
            }
            if to == 25 && add_column(&tx, synced::V25_COLUMN)? {
                // Evidence from before can't be told apart: an answer given
                // under an older build, not carried out yet, may be among it.
                // Counted as answered, those copies are kept.
                tx.execute_batch("UPDATE remote_gone SET answered = 1;")?;
            }
            if to == 30 {
                add_column(&tx, retry::V30_COLUMN)?;
            }
            tx.execute_batch(&format!("{sql} PRAGMA user_version = {to};"))?;
        }
        tx.commit()?;
    }
    Ok(())
}

/// Adds `(table, column, definition)` unless the table has it already, so
/// the step can run again over a store that has it (an upgrade replayed).
/// Whether it added it.
fn add_column(tx: &Connection, (table, column, def): (&str, &str, &str)) -> Result<bool> {
    let has: bool =
        tx.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)", [table, column], |r| {
            r.get(0)
        })?;
    if !has {
        tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {def};"))?;
    }
    Ok(!has)
}

/// Before v24's refold: a store that a pre-release build marked v23 with
/// an earlier shape of v20 to v23 (tables, indexes, triggers or columns
/// missing) gets what it lacks, from the same definitions. A v23 store that
/// has them all is left as it is. The columns come first, so the indexes
/// and triggers on them can be made.
///
/// Such a store's history is stopped (`Ops::history_stop`): the draft
/// started it at the upgrade, maybe in the middle of a first sync, whose
/// records would read to a rewind as items created since. The next
/// settled round starts it again.
fn settle_v23(tx: &Connection) -> Result<()> {
    let objects =
        |tx: &Connection| -> Result<i64> { Ok(tx.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?) };
    let before = objects(tx)?;
    let mut earlier = false;
    for (table, column, def) in [
        ("pin_changed", "seen", "INTEGER NOT NULL DEFAULT 0"),
        ("pin_user", "created", "INTEGER"),
        ("synced_item", "fold", "TEXT"),
    ] {
        let (exists, has): (bool, bool) = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1),
                    EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
            [table, column],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if exists && !has {
            tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {def};"))?;
            earlier = true;
        }
    }
    // The steps' own SQL, making only what isn't there; their column
    // additions and fills are the loop above and v24.
    let missing = |sql: &str| {
        sql.lines()
            .filter(|l| !l.starts_with("ALTER TABLE") && !l.starts_with("UPDATE "))
            .collect::<Vec<_>>()
            .join(
                "
",
            )
            .replace("CREATE TABLE ", "CREATE TABLE IF NOT EXISTS ")
            .replace("CREATE INDEX ", "CREATE INDEX IF NOT EXISTS ")
            .replace("CREATE TRIGGER ", "CREATE TRIGGER IF NOT EXISTS ")
    };
    for sql in [dupes::MIGRATE_V20.to_string(), pins::migrate_v22(), history::migrate_v23()] {
        tx.execute_batch(&missing(&sql))?;
    }
    if earlier || objects(tx)? != before {
        Ops { c: tx, keys: KeyOrder::Native }.history_stop()?;
    }
    Ok(())
}

/// Operations on an open connection or transaction.
pub struct Ops<'a> {
    c: &'a Connection,
    /// How this database writes file IDs.
    keys: KeyOrder,
}

/// In `meta`: `ordered` once the database writes [`KeyOrder::Ordered`] keys.
const KEY_ORDER: &str = "store.key_order";

/// In `meta`: the number of durable commits ([`Store::write_durable`]).
const DURABLE_COMMITS: &str = "store.durable_commits";

pub(crate) const ITEM_COLS: &str = "id, parent_id, name, kind, size, etag, qxh, mtime";

const INCLUDED_FILE_OR_FOLDER_CHILDREN: &str = "FROM remote_item INDEXED BY remote_item_parent
    WHERE parent_id = ?1 AND kind IN (0, 1) AND is_excluded = 0";

fn remote_children_page_sql(after: bool) -> String {
    // The parent index on this WITHOUT ROWID table ends with the primary key, id.
    let range = if after { " AND id > ?3" } else { "" };
    format!("SELECT {ITEM_COLS} {INCLUDED_FILE_OR_FOLDER_CHILDREN}{range} ORDER BY id LIMIT ?2")
}

/// Cloud files at least this large are worth copying in OneDrive instead of
/// uploading when a new local file has the same content (server-side
/// copy). Smaller ones upload in about the time a copy takes.
pub const COPY_MIN: i64 = 1 << 20;

/// v9: cloud files by size, for finding content OneDrive already has
/// (only files of at least [`COPY_MIN`] with a hash, so the index stays
/// a fraction of the table).
const MIGRATE_V9: &str = "
CREATE INDEX remote_item_copyable ON remote_item(size)
    WHERE kind = 0 AND size >= 1048576 AND qxh IS NOT NULL;
";

/// v16 (with [`synced::MIGRATE_V16`]): the enumeration's next units
/// without reading every unit (finished ones stay, and a large drive has
/// many), and the drive's root without reading the whole Remote tree.
const MIGRATE_V16: &str = "
CREATE INDEX enum_unit_pending ON enum_unit(state, depth, path);
CREATE INDEX remote_item_root ON remote_item(kind) WHERE kind = 2;
";

const PENDING_UNITS: &str = "SELECT folder_id, path, kind, depth, next_link, items FROM enum_unit
     WHERE state = 0 ORDER BY depth, path LIMIT ?1";
const PENDING_COUNT: &str = "SELECT count(*) FROM enum_unit WHERE state = 0";

/// Children of `?1` named `?3` (folded), whose names are `?2` characters
/// long. The fold maps each character to one, so a name of another length
/// can't match: that cheap check spares folding most names.
fn remote_named_sql() -> String {
    format!("SELECT {ITEM_COLS} FROM remote_item WHERE parent_id = ?1 AND length(name) = ?2 AND oneup_fold(name) = ?3")
}

fn remote_ascii_named_sql() -> String {
    format!("SELECT {ITEM_COLS} FROM remote_item WHERE parent_id = ?1 AND name = ?2 COLLATE NOCASE ORDER BY id LIMIT 1")
}

/// A name's length as SQLite's `length()` counts it: in characters.
pub(crate) fn char_count(name: &str) -> i64 {
    i64::try_from(name.chars().count()).unwrap_or(i64::MAX)
}

const REMOTE_ROOT: &str =
    "SELECT id, parent_id, name, kind, size, etag, qxh, mtime FROM remote_item WHERE kind = 2 LIMIT 1";

/// The folders of the subtree in `t_sub` become tombstones.
const PRUNE_TOMBSTONES: &str = "
INSERT OR REPLACE INTO remote_pruned(id, parent_id)
SELECT r.id, r.parent_id FROM remote_item r
WHERE r.id IN (SELECT id FROM t_sub) AND r.kind = 1";

impl Ops<'_> {
    // ------------------------------------------------------------ meta

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn meta_has(&self, key: &str) -> Result<bool> {
        Ok(self.c.prepare_cached("SELECT 1 FROM meta WHERE key = ?1")?.exists([key])?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.c.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    /// [`Ops::meta_set`] for a record written ahead of an effect, which
    /// must be on disk before the effect starts (`data-safety.md`
    /// invariant 7): refused ([`Error::NotDurable`]) unless the transaction
    /// commits durably ([`Store::write_durable`]).
    pub fn meta_set_ahead(&self, key: &str, value: &str) -> Result<()> {
        self.require_durable()?;
        self.meta_set(key, value)
    }

    /// Refuses ([`Error::NotDurable`]) unless this transaction commits
    /// durably ([`Store::write_durable`]). For a transaction that must
    /// outlive the effect after it, so one written the fast way fails in
    /// every test that runs it instead of only after a power cut.
    pub fn require_durable(&self) -> Result<()> {
        // 2 is FULL, 3 EXTRA.
        let level: i64 = self.c.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
        if level < 2 {
            return Err(Error::NotDurable);
        }
        Ok(())
    }

    /// How many durable commits this database has had
    /// ([`Store::write_durable`]).
    pub fn durable_commits(&self) -> Result<u64> {
        Ok(self.meta_get(DURABLE_COMMITS)?.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    /// Counts a durable commit: a page it is sure to change, so SQLite
    /// flushes it.
    fn count_durable(&self) -> Result<()> {
        self.require_durable()?;
        let n = self.durable_commits()?.wrapping_add(1);
        self.meta_set(DURABLE_COMMITS, &n.to_string())
    }

    pub fn meta_delete(&self, key: &str) -> Result<()> {
        self.c.execute("DELETE FROM meta WHERE key = ?1", [key])?;
        Ok(())
    }

    /// Whether local file `id` has an overwrite under way or cut short (a
    /// vault pair's, `oneup_app::vaultlock`): its content may be zeros, so
    /// nothing sends it until the record is finished.
    pub fn wipe_pending(&self, id: u128) -> Result<bool> {
        Ok(self.meta_get(&format!("{WIPE_PREFIX}.{id}"))?.is_some())
    }

    /// The entries whose key is `prefix` or starts with `prefix.`, by key.
    pub fn meta_under(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut st = self
            .c
            .prepare_cached("SELECT key, value FROM meta WHERE key = ?1 OR (key >= ?2 AND key < ?3) ORDER BY key")?;
        // `prefix.` up to `prefix/`, the character after `.`: a range on the key's index.
        let rows =
            st.query_map([prefix, &format!("{prefix}."), &format!("{prefix}/")], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ------------------------------------------------------------ items

    pub fn item_state(&self, id: &str) -> Result<ItemState> {
        let excluded: Option<i64> = self
            .c
            .prepare_cached("SELECT is_excluded FROM remote_item WHERE id = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?;
        if let Some(x) = excluded {
            return Ok(if x != 0 { ItemState::Excluded } else { ItemState::Included });
        }
        let pruned = self.c.prepare_cached("SELECT 1 FROM remote_pruned WHERE id = ?1")?.exists([id])?;
        Ok(if pruned { ItemState::Pruned } else { ItemState::Absent })
    }

    /// Up to `limit` cloud files of exactly `size` bytes (at least
    /// [`COPY_MIN`]) with a hash: candidates for a server-side copy.
    pub fn remote_files_of_size(&self, size: i64, limit: usize) -> Result<Vec<RemoteRow>> {
        if size < COPY_MIN {
            return Ok(Vec::new());
        }
        let rows = self
            .c
            .prepare_cached(&format!(
                "SELECT {ITEM_COLS} FROM remote_item
                 WHERE kind = 0 AND size >= 1048576 AND qxh IS NOT NULL AND size = ?1 LIMIT ?2"
            ))?
            .query_map(params![size, limit as i64], RemoteRow::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(fix_kind).collect()
    }

    pub fn get_item(&self, id: &str) -> Result<Option<RemoteRow>> {
        let row = self
            .c
            .prepare_cached(&format!("SELECT {ITEM_COLS} FROM remote_item WHERE id = ?1"))?
            .query_row([id], RemoteRow::from_row)
            .optional()?;
        row.map(fix_kind).transpose()
    }

    /// Inserts or replaces an item (idempotent: delta may repeat entries).
    pub fn upsert_item(&self, row: &RemoteRow, excluded: bool) -> Result<()> {
        debug_assert!(!excluded || row.kind == Kind::Folder, "only folders can be excluded");
        self.c
            .prepare_cached(
                "INSERT INTO remote_item (id, parent_id, name, kind, size, etag, qxh, mtime, is_excluded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                    parent_id = excluded.parent_id, name = excluded.name, kind = excluded.kind,
                    size = excluded.size, etag = excluded.etag, qxh = excluded.qxh,
                    mtime = excluded.mtime, is_excluded = excluded.is_excluded",
            )?
            .execute(params![
                row.id,
                row.parent_id,
                row.name,
                row.kind as i64,
                row.size,
                row.etag,
                row.qxh.map(|h| h.to_vec()),
                row.mtime_ms,
                excluded as i64
            ])?;
        Ok(())
    }

    /// Loads `id` and all its stored descendants into the temp `t_sub` table.
    /// How many items are stored below `id` (not counting it).
    pub fn remote_subtree_count(&self, id: &str) -> Result<u64> {
        self.load_subtree(id)?;
        let n: i64 = self.c.query_row("SELECT count(*) FROM t_sub", [], |r| r.get(0))?;
        Ok(u64::try_from(n - 1).unwrap_or(0))
    }

    /// [`Ops::remote_subtree_count`], and whether that's all of it: no
    /// folder below `id` was skipped by name when listing (`is_excluded`),
    /// whose contents the store never saw. Otherwise it's a lower bound.
    pub fn remote_subtree_known(&self, id: &str) -> Result<(u64, bool)> {
        self.load_subtree(id)?;
        let (n, skipped): (i64, i64) = self.c.query_row(
            "SELECT count(*), coalesce(sum(is_excluded != 0 AND id != ?1), 0)
             FROM remote_item WHERE id IN (SELECT id FROM t_sub)",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((u64::try_from(n - 1).unwrap_or(0), skipped == 0))
    }

    fn load_subtree(&self, id: &str) -> Result<()> {
        // Everything that reads `t_sub` back must look rows up from it (`IN`),
        // not join it: with no table statistics SQLite drives such a join
        // from the big table, a full scan per call (`subtree_queries_never_scan`).
        self.c.execute("DELETE FROM t_sub", [])?;
        self.c.execute(
            "INSERT INTO t_sub(id)
             WITH RECURSIVE sub(id) AS (
                 SELECT ?1
                 UNION
                 SELECT r.id FROM remote_item r JOIN sub ON r.parent_id = sub.id
             ) SELECT id FROM sub",
            [id],
        )?;
        Ok(())
    }

    /// Removes `id` and everything below it (stored rows, tombstones,
    /// orphans waiting on them). Used for remote deletions only: it records
    /// the deletion as evidence for every Synced item in the subtree, so it
    /// must never be used to "tidy up" rows that are merely unaccounted for.
    /// Returns the number of stored rows removed.
    pub fn delete_subtree(&self, id: &str) -> Result<usize> {
        self.load_subtree(id)?;
        self.note_remote_subtree_deleted()?;
        self.note_gone_subtree()?;
        self.remove_loaded_remote_rows()
    }

    /// Removes a subtree from the mirror when the feed lost visibility of it.
    /// Synced records retain their linkage without deletion or restore evidence.
    pub fn forget_remote_subtree(&self, id: &str) -> Result<usize> {
        self.load_subtree(id)?;
        self.remove_loaded_remote_rows()
    }

    fn remove_loaded_remote_rows(&self) -> Result<usize> {
        self.c.execute(
            "DELETE FROM remote_pruned WHERE id IN (
                 WITH RECURSIVE ps(id) AS (
                     SELECT id FROM t_sub
                     UNION
                     SELECT p.id FROM remote_pruned p JOIN ps ON p.parent_id = ps.id
                 ) SELECT id FROM ps)",
            [],
        )?;
        self.c.execute("DELETE FROM remote_orphan WHERE id IN (SELECT id FROM t_sub)", [])?;
        self.unmark_shared_subtree()?;
        Ok(self.c.execute("DELETE FROM remote_item WHERE id IN (SELECT id FROM t_sub)", [])?)
    }

    /// Moves `id`'s stored subtree into tombstones: folders become
    /// `remote_pruned` rows and all stored rows are removed. With
    /// `include_self = false`, `id` itself stays stored (it is becoming an
    /// excluded folder). Returns the number of stored rows removed.
    pub fn prune_subtree(&self, id: &str, include_self: bool) -> Result<usize> {
        self.load_subtree(id)?;
        if !include_self {
            self.c.execute("DELETE FROM t_sub WHERE id = ?1", [id])?;
        }
        self.c.execute(PRUNE_TOMBSTONES, [])?;
        self.unmark_shared_subtree()?;
        Ok(self.c.execute("DELETE FROM remote_item WHERE id IN (SELECT id FROM t_sub)", [])?)
    }

    pub fn add_pruned(&self, id: &str, parent_id: &str) -> Result<()> {
        self.c
            .prepare_cached("INSERT OR REPLACE INTO remote_pruned(id, parent_id) VALUES (?1, ?2)")?
            .execute([id, parent_id])?;
        Ok(())
    }

    /// Forgets the tombstones for `id` and everything recorded below it.
    pub fn unprune_subtree(&self, id: &str) -> Result<usize> {
        Ok(self.c.execute(
            "DELETE FROM remote_pruned WHERE id IN (
                 WITH RECURSIVE ps(id) AS (
                     SELECT ?1
                     UNION
                     SELECT p.id FROM remote_pruned p JOIN ps ON p.parent_id = ps.id
                 ) SELECT id FROM ps)",
            [id],
        )?)
    }

    /// Forgets the tombstone for `id` alone (its descendants' tombstones stay).
    pub fn remove_pruned_one(&self, id: &str) -> Result<()> {
        self.c.prepare_cached("DELETE FROM remote_pruned WHERE id = ?1")?.execute([id])?;
        Ok(())
    }

    /// Every stored item with its excluded flag, ordered by id. Intended for
    /// verification and tests; it reads the whole table.
    pub fn all_items(&self) -> Result<Vec<(RemoteRow, bool)>> {
        let mut st = self.c.prepare(&format!("SELECT {ITEM_COLS}, is_excluded FROM remote_item ORDER BY id"))?;
        let rows = st.query_map([], |r| Ok((RemoteRow::from_row(r)?, r.get::<_, i64>("is_excluded")? != 0)))?;
        rows.map(|r| {
            let (row, x) = r?;
            Ok((fix_kind(row)?, x))
        })
        .collect()
    }

    /// The drive's root row, if the mirror has one.
    pub fn remote_root(&self) -> Result<Option<RemoteRow>> {
        let row = self.c.prepare_cached(REMOTE_ROOT)?.query_row([], RemoteRow::from_row).optional()?;
        row.map(fix_kind).transpose()
    }

    /// Check for another root or parentless entry using the root and parent indexes.
    pub fn has_other_remote_root(&self, id: &str) -> Result<bool> {
        Ok(self.c.query_row(
            "SELECT EXISTS (SELECT 1 FROM remote_item WHERE kind = 2 AND id != ?1)
                 OR EXISTS (SELECT 1 FROM remote_item WHERE parent_id IS NULL AND id != ?1)",
            [id],
            |row| row.get(0),
        )?)
    }

    /// Search on demand with bounded result memory, including for regexes.
    pub fn remote_find_matching(
        &self,
        query: &crate::search::NameQuery<'_>,
        folder: Option<bool>,
        limit: usize,
    ) -> Result<Vec<RemoteRow>> {
        let mut st = self.c.prepare_cached(&format!(
            "SELECT {ITEM_COLS} FROM remote_item
             WHERE kind != 2 AND (?1 IS NULL OR name LIKE ?1 ESCAPE '\\')
             AND (?2 IS NULL OR (kind = 1) = ?2) LIMIT ?3"
        ))?;
        let (pattern, sql_limit) = query.sql_args(limit);
        let mut rows = st.query(rusqlite::params![pattern, folder, sql_limit])?;
        let mut found = Vec::new();
        while found.len() < limit {
            let Some(row) = rows.next()? else { break };
            if query.matches(row.get::<_, String>("name")?.as_str()) {
                found.push(fix_kind(RemoteRow::from_row(row)?)?);
            }
        }
        Ok(found)
    }

    /// For each folder directly in cloud folder `parent_id`: the total size
    /// of the files anywhere inside it, as listed (see
    /// [`Ops::local_folder_totals`]).
    pub fn remote_folder_totals(&self, parent_id: &str) -> Result<Vec<(String, i64)>> {
        let mut st = self.c.prepare_cached(
            "WITH RECURSIVE t(top, id) AS (
                 SELECT id, id FROM remote_item WHERE parent_id = ?1 AND kind = 1
                 UNION ALL
                 SELECT t.top, c.id FROM remote_item c JOIN t ON c.parent_id = t.id WHERE c.kind = 1)
             SELECT t.top, COALESCE(SUM(f.size), 0) FROM t
             LEFT JOIN remote_item f ON f.parent_id = t.id AND f.kind IN (0, 3)
             GROUP BY t.top",
        )?;
        let rows = st.query_map([parent_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// The stored children of a remote folder with their excluded flags (unordered).
    pub fn remote_children(&self, parent_id: &str) -> Result<Vec<(RemoteRow, bool)>> {
        let mut st =
            self.c.prepare_cached(&format!("SELECT {ITEM_COLS}, is_excluded FROM remote_item WHERE parent_id = ?1"))?;
        let rows =
            st.query_map([parent_id], |r| Ok((RemoteRow::from_row(r)?, r.get::<_, i64>("is_excluded")? != 0)))?;
        rows.map(|r| {
            let (row, x) = r?;
            Ok((fix_kind(row)?, x))
        })
        .collect()
    }

    /// Count direct children eligible for [`Ops::remote_children_page`].
    pub fn remote_child_count(&self, parent_id: &str) -> Result<u64> {
        let count: i64 = self
            .c
            .prepare_cached(&format!("SELECT count(*) {INCLUDED_FILE_OR_FOLDER_CHILDREN}"))?
            .query_row([parent_id], |row| row.get(0))?;
        u64::try_from(count).map_err(|_| Error::Corrupt("negative remote child count".into()))
    }

    /// Up to `limit` included files and folders, ordered by remote ID.
    /// With `after`, resume strictly after that ID.
    pub fn remote_children_page(&self, parent_id: &str, after: Option<&str>, limit: usize) -> Result<Vec<RemoteRow>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut st = self.c.prepare_cached(&remote_children_page_sql(after.is_some()))?;
        let rows = match after {
            Some(id) => st.query_map(params![parent_id, limit, id], RemoteRow::from_row)?,
            None => st.query_map(params![parent_id, limit], RemoteRow::from_row)?,
        };
        rows.map(|r| fix_kind(r?)).collect()
    }

    /// [`Ops::local_children_first`] for a cloud folder (with whether each
    /// is excluded).
    pub fn remote_children_first(&self, parent_id: &str, limit: usize) -> Result<(usize, Vec<(RemoteRow, bool)>)> {
        let total: i64 = self
            .c
            .prepare_cached("SELECT count(*) FROM remote_item WHERE parent_id = ?1")?
            .query_row([parent_id], |r| r.get(0))?;
        let mut st = self.c.prepare_cached(&format!(
            "SELECT {ITEM_COLS}, is_excluded FROM remote_item WHERE parent_id = ?1 ORDER BY name LIMIT ?2"
        ))?;
        let rows = st.query_map(rusqlite::params![parent_id, limit as i64], |r| {
            Ok((RemoteRow::from_row(r)?, r.get::<_, i64>("is_excluded")? != 0))
        })?;
        let rows = rows
            .map(|r| {
                let (row, x) = r?;
                Ok((fix_kind(row)?, x))
            })
            .collect::<Result<_>>()?;
        Ok((usize::try_from(total).unwrap_or(0), rows))
    }

    /// The stored children of cloud folder `parent_id` whose name is `name`
    /// as Windows and OneDrive compare names ([`oneup_sync::fold`]): one, or
    /// several where names that fold alike coexist in OneDrive. Read through
    /// the parent index, and only the matches are loaded, however many
    /// children the folder has.
    pub fn remote_named(&self, parent_id: &str, name: &str) -> Result<Vec<RemoteRow>> {
        let mut st = self.c.prepare_cached(&remote_named_sql())?;
        let params = rusqlite::params![parent_id, char_count(name), oneup_sync::fold(name)];
        let rows = st.query_map(params, RemoteRow::from_row)?;
        rows.map(|r| fix_kind(r?)).collect()
    }

    /// First child by ID whose name matches with ASCII case folding.
    /// Uses both columns of the name index, even in very wide folders.
    /// For ASCII storage names, not Windows' Unicode name comparison.
    pub fn remote_ascii_named(&self, parent_id: &str, name: &str) -> Result<Option<RemoteRow>> {
        let row = self
            .c
            .prepare_cached(&remote_ascii_named_sql())?
            .query_row(params![parent_id, name], RemoteRow::from_row)
            .optional()?;
        row.map(fix_kind).transpose()
    }

    /// Calls `f(id, name, is_excluded)` for every stored folder.
    pub fn for_each_folder(&self, mut f: impl FnMut(&str, &str, bool)) -> Result<()> {
        let mut st = self.c.prepare("SELECT id, name, is_excluded FROM remote_item WHERE kind = 1")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let (id, name, x): (String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
            f(&id, &name, x != 0);
        }
        Ok(())
    }

    // ------------------------------------------------------------ orphans

    /// Whether any placed or pruned remote entries are present.
    pub fn has_remote_entries(&self) -> Result<bool> {
        Ok(self.c.query_row(
            "SELECT EXISTS (SELECT 1 FROM remote_item) OR EXISTS (SELECT 1 FROM remote_pruned)",
            [],
            |row| row.get(0),
        )?)
    }

    /// Whether the database contains sync state disallowed in a dedicated inventory.
    pub fn has_sync_state(&self) -> Result<bool> {
        Ok(self.c.query_row(
            "SELECT EXISTS (SELECT 1 FROM cursor) OR EXISTS (SELECT 1 FROM enum_unit)
                 OR EXISTS (SELECT 1 FROM local_root) OR EXISTS (SELECT 1 FROM local_item)
                 OR EXISTS (SELECT 1 FROM synced_item) OR EXISTS (SELECT 1 FROM remote_gone)
                 OR EXISTS (SELECT 1 FROM local_gone) OR EXISTS (SELECT 1 FROM remote_deleted_from)
                 OR EXISTS (SELECT 1 FROM sharing_intent)",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn has_remote_orphans(&self) -> Result<bool> {
        Ok(self.c.prepare_cached("SELECT 1 FROM remote_orphan")?.exists([])?)
    }

    /// One buffered child of a newly available parent, using the parent index.
    pub fn first_remote_orphan_child(&self, parent_id: &str) -> Result<Option<RemoteRow>> {
        let row = self
            .c
            .prepare_cached(&format!("SELECT {ITEM_COLS} FROM remote_orphan WHERE parent_id = ?1 LIMIT 1"))?
            .query_row([parent_id], RemoteRow::from_row)
            .optional()?;
        row.map(fix_kind).transpose()
    }

    /// Follow a known folder's parent, even if the folder was pruned.
    pub fn remote_parent_id(&self, id: &str) -> Result<Option<String>> {
        let parent = self
            .c
            .prepare_cached(
                "SELECT parent_id FROM remote_item WHERE id = ?1
             UNION ALL SELECT parent_id FROM remote_pruned WHERE id = ?1 LIMIT 1",
            )?
            .query_row([id], |row| row.get::<_, Option<String>>(0))
            .optional()?;
        Ok(parent.flatten())
    }

    /// Removes buffered metadata for an item superseded by a newer feed entry.
    pub fn forget_orphan(&self, id: &str) -> Result<()> {
        self.c.prepare_cached("DELETE FROM remote_orphan WHERE id = ?1")?.execute([id])?;
        Ok(())
    }

    /// Buffers an entry whose parent is unknown. `catch_up` records whether
    /// it came from the incremental feed (where a folder's contents are *not*
    /// delivered alongside it).
    pub fn put_orphan(&self, row: &RemoteRow, catch_up: bool) -> Result<()> {
        let parent = row.parent_id.as_deref().ok_or_else(|| Error::Corrupt("orphan without parent".into()))?;
        self.c
            .prepare_cached(
                "INSERT OR REPLACE INTO remote_orphan (id, parent_id, name, kind, size, etag, qxh, mtime, catch_up)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![
                row.id,
                parent,
                row.name,
                row.kind as i64,
                row.size,
                row.etag,
                row.qxh.map(|h| h.to_vec()),
                row.mtime_ms,
                catch_up as i64
            ])?;
        Ok(())
    }

    /// Removes and returns orphans whose parent is now known (stored or
    /// pruned), each with its `catch_up` flag.
    pub fn take_resolvable_orphans(&self) -> Result<Vec<(RemoteRow, bool)>> {
        let rows: Vec<(RemoteRow, bool)> = {
            let mut st = self.c.prepare(&format!(
                "SELECT {ITEM_COLS}, catch_up FROM remote_orphan o
                 WHERE EXISTS (SELECT 1 FROM remote_item r WHERE r.id = o.parent_id)
                    OR EXISTS (SELECT 1 FROM remote_pruned p WHERE p.id = o.parent_id)"
            ))?;
            st.query_map([], |r| Ok((RemoteRow::from_row(r)?, r.get::<_, i64>("catch_up")? != 0)))?
                .map(|r| {
                    let (row, cu) = r?;
                    Ok((fix_kind(row)?, cu))
                })
                .collect::<Result<_>>()?
        };
        for (r, _) in &rows {
            self.c.prepare_cached("DELETE FROM remote_orphan WHERE id = ?1")?.execute([&r.id])?;
        }
        Ok(rows)
    }

    /// Parents that nothing in the mirror (or orphan buffer) knows about:
    /// they must be fetched to place the orphans waiting on them.
    pub fn orphan_missing_parents(&self) -> Result<Vec<String>> {
        let mut st = self.c.prepare(
            "SELECT DISTINCT o.parent_id FROM remote_orphan o
             WHERE NOT EXISTS (SELECT 1 FROM remote_orphan x WHERE x.id = o.parent_id)
               AND NOT EXISTS (SELECT 1 FROM remote_item r WHERE r.id = o.parent_id)
               AND NOT EXISTS (SELECT 1 FROM remote_pruned p WHERE p.id = o.parent_id)",
        )?;
        let v = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Drops orphans waiting on `parent_id` (used when the parent turns out
    /// to no longer exist). Returns how many were dropped.
    pub fn drop_orphans_of(&self, parent_id: &str) -> Result<usize> {
        // Their shared marks go too: they'll never be placed.
        self.c.execute(
            "DELETE FROM remote_shared WHERE id IN (SELECT id FROM remote_orphan WHERE parent_id = ?1)",
            [parent_id],
        )?;
        Ok(self.c.execute("DELETE FROM remote_orphan WHERE parent_id = ?1", [parent_id])?)
    }

    // ------------------------------------------------------------ enumeration units

    /// Adds a unit unless one already exists for that folder.
    pub fn put_unit(&self, u: &Unit) -> Result<()> {
        self.c
            .prepare_cached(
                "INSERT OR IGNORE INTO enum_unit (folder_id, path, kind, depth, state, next_link, items)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
            )?
            .execute(params![u.folder_id, u.path, u.kind as i64, u.depth, u.next_link, u.items])?;
        Ok(())
    }

    /// Adds a unit, or resets an existing one (finished or not) to start over.
    pub fn requeue_unit(&self, u: &Unit) -> Result<()> {
        self.c
            .prepare_cached(
                "INSERT INTO enum_unit (folder_id, path, kind, depth, state, next_link, items)
                 VALUES (?1, ?2, ?3, ?4, 0, NULL, 0)
                 ON CONFLICT(folder_id) DO UPDATE SET path = excluded.path, kind = excluded.kind,
                     depth = excluded.depth, state = 0, next_link = NULL",
            )?
            .execute(params![u.folder_id, u.path, u.kind as i64, u.depth])?;
        Ok(())
    }

    pub fn set_unit_progress(&self, folder_id: &str, next_link: &str, added: i64) -> Result<()> {
        self.c
            .prepare_cached("UPDATE enum_unit SET next_link = ?2, items = items + ?3 WHERE folder_id = ?1")?
            .execute(params![folder_id, next_link, added])?;
        Ok(())
    }

    pub fn finish_unit(&self, folder_id: &str, added: i64) -> Result<()> {
        self.c
            .prepare_cached(
                "UPDATE enum_unit SET state = 1, next_link = NULL, items = items + ?2 WHERE folder_id = ?1",
            )?
            .execute(params![folder_id, added])?;
        Ok(())
    }

    /// Finished units with the most downloaded entries, largest first
    /// (diagnostics: shows where enumeration cost goes).
    pub fn heaviest_units(&self, limit: usize) -> Result<Vec<Unit>> {
        let mut st = self.c.prepare(
            "SELECT folder_id, path, kind, depth, next_link, items FROM enum_unit ORDER BY items DESC LIMIT ?1",
        )?;
        let v = st
            .query_map([limit as i64], |r| {
                let kind: i64 = r.get(2)?;
                Ok(Unit {
                    folder_id: r.get(0)?,
                    path: r.get(1)?,
                    kind: if kind == 0 { UnitKind::List } else { UnitKind::Delta },
                    depth: r.get(3)?,
                    next_link: r.get(4)?,
                    items: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Total entries downloaded per unit kind: (list, delta).
    pub fn unit_totals(&self) -> Result<(i64, i64)> {
        Ok(self.c.query_row(
            "SELECT coalesce(sum(CASE WHEN kind = 0 THEN items END), 0),
                    coalesce(sum(CASE WHEN kind = 1 THEN items END), 0) FROM enum_unit",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// The first `limit` unfinished units, shallowest first (then by path).
    /// Read in that order from an index, so it costs `limit` rows however
    /// many units the enumeration has finished.
    pub fn pending_units(&self, limit: usize) -> Result<Vec<Unit>> {
        let mut st = self.c.prepare_cached(PENDING_UNITS)?;
        let v = st
            .query_map([limit as i64], |r| {
                let kind: i64 = r.get(2)?;
                Ok(Unit {
                    folder_id: r.get(0)?,
                    path: r.get(1)?,
                    kind: if kind == 0 { UnitKind::List } else { UnitKind::Delta },
                    depth: r.get(3)?,
                    next_link: r.get(4)?,
                    items: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// How many units are unfinished (counted in the pending units' index).
    pub fn pending_unit_count(&self) -> Result<u64> {
        let n: i64 = self.c.query_row(PENDING_COUNT, [], |r| r.get(0))?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    pub fn clear_units(&self) -> Result<()> {
        self.c.execute("DELETE FROM enum_unit", [])?;
        Ok(())
    }

    /// Forgets the whole Remote tree (items, tombstones, orphans, units, the
    /// cursor and the rules it was built with), so the next mirror run starts
    /// from scratch. The Local tree and user settings in `meta` are kept.
    pub fn clear_remote(&self) -> Result<()> {
        // The name index is emptied at once, not one queued removal per item.
        self.search_clear_with(|| {
            self.c.execute_batch(
                "DELETE FROM remote_item; DELETE FROM remote_pruned; DELETE FROM remote_orphan;
                 DELETE FROM enum_unit; DELETE FROM cursor; DELETE FROM meta WHERE key = 'rules';
                 DELETE FROM remote_shared;",
            )?;
            Ok(())
        })
    }

    // ------------------------------------------------------------ cursor

    pub fn cursor(&self) -> Result<Option<Cursor>> {
        let row: Option<(String, i64, i64)> = self
            .c
            .query_row("SELECT delta_link, taken_at, state FROM cursor WHERE scope = 'root'", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        Ok(row.map(|(delta_link, taken_at_ms, s)| Cursor {
            delta_link,
            taken_at_ms,
            state: if s == 1 { CursorState::Current } else { CursorState::Pending },
        }))
    }

    pub fn set_cursor(&self, c: &Cursor) -> Result<()> {
        self.c.execute(
            "INSERT INTO cursor(scope, delta_link, taken_at, state) VALUES ('root', ?1, ?2, ?3)
             ON CONFLICT(scope) DO UPDATE SET delta_link = excluded.delta_link,
                 taken_at = excluded.taken_at, state = excluded.state",
            params![c.delta_link, c.taken_at_ms, c.state as i64],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------ queries

    /// Full path of a stored item, built from parent links (root = "/").
    pub fn path_of(&self, id: &str) -> Result<Option<String>> {
        let mut parts = Vec::new();
        let mut cur = id.to_string();
        for _ in 0..4096 {
            let row: Option<(Option<String>, String, i64)> = self
                .c
                .prepare_cached("SELECT parent_id, name, kind FROM remote_item WHERE id = ?1")?
                .query_row([&cur], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            match row {
                None => return Ok(None),
                Some((_, _, 2)) => {
                    parts.reverse();
                    return Ok(Some(format!("/{}", parts.join("/"))));
                }
                Some((Some(p), name, _)) => {
                    parts.push(name);
                    cur = p;
                }
                Some((None, _, _)) => return Ok(None),
            }
        }
        Err(Error::Corrupt(format!("parent chain of {id} too deep or cyclic")))
    }

    /// Drive paths ("/Code/app/node_modules") of every excluded folder in the
    /// mirror, sorted. Used as an enumeration hint before a rebuild discards
    /// them. One recursive pass over folders only.
    pub fn remote_excluded_paths(&self) -> Result<Vec<String>> {
        let mut st = self.c.prepare(
            "WITH RECURSIVE t(id, path, x) AS (
                 SELECT id, '', is_excluded FROM remote_item WHERE kind = 2
                 UNION ALL
                 SELECT c.id, t.path || '/' || c.name, c.is_excluded
                 FROM remote_item c JOIN t ON c.parent_id = t.id
                 WHERE c.kind = 1 AND t.x = 0
             )
             SELECT path FROM t WHERE x = 1 ORDER BY path",
        )?;
        let v = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    /// Whether enumeration units are still waiting, for every round: it reads
    /// only the small `enum_unit` table (unlike [`Ops::stats`], which counts
    /// whole trees).
    pub fn units_pending(&self) -> Result<bool> {
        Ok(self.c.query_row("SELECT EXISTS (SELECT 1 FROM enum_unit WHERE state = 0)", [], |r| r.get(0))?)
    }

    pub fn stats(&self) -> Result<Stats> {
        let one = |sql: &str| -> Result<i64> { Ok(self.c.query_row(sql, [], |r| r.get(0))?) };
        Ok(Stats {
            files: one("SELECT count(*) FROM remote_item WHERE kind = 0")?,
            folders: one("SELECT count(*) FROM remote_item WHERE kind IN (1, 2)")?,
            packages: one("SELECT count(*) FROM remote_item WHERE kind = 3")?,
            excluded_folders: one("SELECT count(*) FROM remote_item WHERE is_excluded = 1")?,
            pruned_folders: one("SELECT count(*) FROM remote_pruned")?,
            orphans: one("SELECT count(*) FROM remote_orphan")?,
            units_pending: one("SELECT count(*) FROM enum_unit WHERE state = 0")?,
            units_done: one("SELECT count(*) FROM enum_unit WHERE state = 1")?,
            file_bytes: one("SELECT coalesce(sum(size), 0) FROM remote_item WHERE kind = 0")?,
            db_bytes: one("SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()")?,
        })
    }

    /// Returns a description of every violated invariant (empty = healthy).
    pub fn check_invariants(&self) -> Result<Vec<String>> {
        let one = |sql: &str| -> Result<i64> { Ok(self.c.query_row(sql, [], |r| r.get(0))?) };
        let mut problems = Vec::new();
        let roots = one("SELECT count(*) FROM remote_item WHERE kind = 2")?;
        if roots > 1 {
            problems.push(format!("{roots} root rows"));
        }
        let dangling = one("SELECT count(*) FROM remote_item c LEFT JOIN remote_item p ON p.id = c.parent_id
             WHERE c.kind != 2 AND (p.id IS NULL OR p.is_excluded = 1)")?;
        if dangling > 0 {
            problems.push(format!("{dangling} rows whose parent is missing or excluded"));
        }
        let both = one("SELECT count(*) FROM remote_item r JOIN remote_pruned p ON p.id = r.id")?;
        if both > 0 {
            problems.push(format!("{both} ids both stored and pruned"));
        }
        let bad_excl = one("SELECT count(*) FROM remote_item WHERE is_excluded = 1 AND kind != 1")?;
        if bad_excl > 0 {
            problems.push(format!("{bad_excl} non-folders marked excluded"));
        }
        problems.extend(self.local_problems()?);
        problems.extend(self.synced_problems()?);
        Ok(problems)
    }
}

pub(crate) fn fix_kind((kind, mut row): (i64, RemoteRow)) -> Result<RemoteRow> {
    row.kind = Kind::try_from(kind)?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn compacting_is_worth_it_for_a_lot_of_space_that_is_a_quarter_of_the_file() {
        let mib = 1 << 20;
        let worth = |total: u64, free: u64| Space { total: total * mib, free: free * mib }.worth_compacting();
        assert!(worth(1_400, 1_100));
        assert!(worth(256, 64), "exactly a quarter and the minimum");
        assert!(!worth(257, 64), "just under a quarter");
        assert!(!worth(200, 63), "a quarter, but too little to be worth a copy");
        assert!(!worth(0, 0));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn meta_under_a_prefix_is_the_key_itself_and_its_dotted_children() {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|o| {
            for k in
                ["exec.pending", "exec.pending.b", "exec.pending.a", "exec.pendingx", "exec", "other.exec.pending.c"]
            {
                o.meta_set(k, "v")?;
            }
            Ok(())
        })
        .unwrap();
        let keys: Vec<String> = s.read(|o| o.meta_under("exec.pending")).unwrap().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["exec.pending", "exec.pending.a", "exec.pending.b"]);
    }

    fn synchronous(s: &Store) -> i64 {
        s.conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap()
    }

    /// A write-ahead record's transaction commits at FULL (2), and the
    /// connection is back at NORMAL (1) afterwards, also after the
    /// transaction failed or the busy path handed the closure back.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn durable_writes_commit_at_full_and_go_back_to_normal() {
        let path = std::env::temp_dir().join(format!("oneup-store-durable-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut s = Store::open(&path, 1024).unwrap();
        assert_eq!(synchronous(&s), 1);
        s.write_durable(|o| {
            assert_eq!(o.c.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?, 2);
            o.meta_set_ahead("exec.pending.1", "evidence 1")
        })
        .unwrap();
        assert_eq!(synchronous(&s), 1);
        assert_eq!(s.read(|o| o.meta_get("exec.pending.1")).unwrap().as_deref(), Some("evidence 1"));

        let failed = s.write_durable(|o| {
            o.meta_set_ahead("exec.pending.2", "evidence 2")?;
            Err::<(), _>(Error::Corrupt("injected".into()))
        });
        assert!(matches!(failed, Err(Error::Corrupt(_))));
        assert_eq!(synchronous(&s), 1, "back to NORMAL after an error");
        assert_eq!(s.read(|o| o.meta_get("exec.pending.2")).unwrap(), None, "rolled back");

        // The executor's way in: without waiting, the closure handed back.
        let other = Store::open(&path, 1024).unwrap();
        other.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let busy = s.try_write_now_durable(|o| o.meta_set_ahead("exec.pending.3", "x"));
        assert!(matches!(busy, Err((_, ref e)) if e.is_busy()));
        assert_eq!(synchronous(&s), 1, "back to NORMAL after a busy try");
        other.conn.execute_batch("ROLLBACK").unwrap();
        s.try_write_now_durable(|o| o.meta_set_ahead("exec.pending.3", "x")).map_err(|(_, e)| e).unwrap().unwrap();
        assert_eq!(synchronous(&s), 1);
        assert_eq!(s.read(|o| o.durable_commits()).unwrap(), 2, "the failed and the busy ones don't count");

        // A durable commit that changes nothing else still changes a page,
        // so SQLite flushes it, and every commit before it.
        s.write(|o| o.meta_set("plain", "1")).unwrap();
        s.write_durable(|o| o.require_durable()).unwrap();
        assert_eq!(s.read(|o| o.durable_commits()).unwrap(), 3);
        drop((s, other));
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// A write-ahead record outside a durable transaction is a bug: refused,
    /// and nothing of the transaction is kept.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_write_ahead_record_outside_a_durable_transaction_is_refused() {
        let mut s = Store::open_in_memory().unwrap();
        let r = s.write(|o| {
            o.meta_set("other", "1")?;
            o.meta_set_ahead("exec.pending.1", "evidence 1")
        });
        assert!(matches!(r, Err(Error::NotDurable)), "{r:?}");
        assert_eq!(s.read(|o| o.meta_under("exec.pending")).unwrap(), vec![]);
        assert_eq!(s.read(|o| o.meta_get("other")).unwrap(), None);
    }

    /// What a durable write-ahead record costs: `n` operations' records,
    /// each written (at NORMAL, or durably at FULL) and then cleared at
    /// NORMAL as the final record does, on a file in the temp folder. A
    /// measurement, not a check: `cargo test -p oneup-store --release --lib
    /// -- --ignored --nocapture durable_commit_cost`.
    #[test]
    #[ignore = "measurement"]
    #[allow(clippy::unwrap_used)]
    fn durable_commit_cost() {
        let n: u32 = 1_000;
        let path = std::env::temp_dir().join(format!("oneup-store-cost-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut s = Store::open(&path, 1024).unwrap();
        let mut run = |durable: bool| {
            let started = std::time::Instant::now();
            for i in 0..n {
                // A new key each time, as a record is: rewriting an unchanged
                // row writes no page, so would commit without a flush.
                let key = format!("exec.pending.{i:x}");
                let value = format!("evidence {i:x}");
                if durable {
                    s.write_durable(|o| o.meta_set_ahead(&key, &value)).unwrap();
                } else {
                    s.write(|o| o.meta_set(&key, &value)).unwrap();
                }
                s.write(|o| o.meta_delete(&key)).unwrap();
            }
            started.elapsed()
        };
        run(false);
        let (mut normal, mut full) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        // Alternated, so neither has a quieter disk to itself.
        for _ in 0..3 {
            normal += run(false);
            full += run(true);
        }
        let per = |d: std::time::Duration| d.as_secs_f64() * 1e6 / f64::from(3 * n);
        println!(
            "record + clear, per operation: NORMAL {:.0} us, FULL {:.0} us ({} operations each)",
            per(normal),
            per(full),
            3 * n
        );
        drop(s);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn compacting_returns_the_free_space_to_the_disk_and_keeps_the_rest() {
        let path = std::env::temp_dir().join(format!("oneup-store-compact-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut s = Store::open(&path, 1024).unwrap();
        // The agent's connection maps the file; compacting still shrinks it
        // (it unmaps first).
        s.map_memory(64 << 20).unwrap();
        s.write(|o| {
            for i in 0..4_000 {
                o.meta_set(&format!("k{i}"), &"x".repeat(1_000))?;
            }
            Ok(())
        })
        .unwrap();
        assert!(s.checkpoint().unwrap());
        assert_eq!(s.space().unwrap().free, 0);
        s.write(|o| Ok(o.c.execute("DELETE FROM meta WHERE key >= 'k1'", [])?)).unwrap();
        assert!(s.checkpoint().unwrap());
        let space = s.space().unwrap();
        assert!(space.free * 2 > space.total, "{space:?}");
        let on_disk = std::fs::metadata(&path).unwrap().len();
        assert!(s.files_size() >= on_disk);
        let c = s.compact().unwrap();
        assert_eq!(c.before, on_disk, "measured on disk");
        assert!(!c.pending);
        assert!(c.after * 2 < c.before, "{c:?}");
        assert_eq!(c.after, std::fs::metadata(&path).unwrap().len());
        assert_eq!(s.space().unwrap().free, 0);
        assert_eq!(s.read(|o| o.meta_get("k0")).unwrap().map(|v| v.len()), Some(1_000), "what's left is kept");
        drop(s);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// Another connection in the middle of a read keeps the rewrite in the
    /// WAL: the compaction says so, and the file shrinks at the next
    /// checkpoint once the read is over.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_reader_leaves_the_compaction_pending_until_it_is_done() {
        let path = std::env::temp_dir().join(format!("oneup-store-compact-read-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut s = Store::open(&path, 1024).unwrap();
        s.write(|o| {
            for i in 0..4_000 {
                o.meta_set(&format!("k{i}"), &"x".repeat(1_000))?;
            }
            Ok(())
        })
        .unwrap();
        s.write(|o| Ok(o.c.execute("DELETE FROM meta WHERE key >= 'k1'", [])?)).unwrap();
        assert!(s.checkpoint().unwrap());
        let reader = Store::open(&path, 1024).unwrap();
        reader.conn.execute_batch("BEGIN; SELECT count(*) FROM meta;").unwrap();
        s.conn.busy_timeout(std::time::Duration::from_millis(50)).unwrap();
        let c = s.compact().unwrap();
        assert!(c.pending, "{c:?}");
        assert!(c.after >= c.before, "not shrunk yet: {c:?}");
        reader.conn.execute_batch("COMMIT").unwrap();
        drop(reader);
        assert!(s.checkpoint().unwrap());
        assert!(std::fs::metadata(&path).unwrap().len() * 2 < c.before, "shrunk at the next checkpoint");
        assert_eq!(s.read(|o| o.meta_get("k0")).unwrap().map(|v| v.len()), Some(1_000));
        drop(s);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// The guard behind `an_update_reads_no_whole_table` (oneup-remote)
    /// sees through parameters and aliases, and leaves small tables and
    /// indexed lookups alone.
    #[cfg(feature = "statement-log")]
    #[test]
    fn tree_scans_are_found_with_parameters_and_aliases() {
        let mut s = Store::open_in_memory().unwrap();
        s.log_statements().unwrap();
        let scans = |sql: &str| s.tree_scans(&[sql.to_string()]).unwrap();
        assert_eq!(scans("SELECT count(*) FROM remote_item WHERE size > ?1").len(), 1);
        assert_eq!(scans("SELECT 1 FROM remote_item r WHERE r.size = ?1 AND r.kind = ?2").len(), 1);
        assert_eq!(scans("SELECT * FROM synced_item AS s JOIN meta m ON m.key = s.name").len(), 1);
        assert!(scans("SELECT * FROM remote_item WHERE id = ?1").is_empty(), "indexed");
        assert!(scans("SELECT * FROM remote_item WHERE parent_id = ?1").is_empty(), "indexed");
        assert!(scans("SELECT * FROM enum_unit WHERE state = ?1").is_empty(), "small table");
        assert!(s.tree_scans(&["SELECT * FROM no_such_table".to_string()]).is_err(), "not skipped");
        assert!(scans("-- TRIGGER t").is_empty());
    }

    /// A snapshot reads one state of the database: another connection's
    /// write in between doesn't show in its later reads.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_snapshot_reads_one_state() {
        let path = std::env::temp_dir().join(format!("oneup-store-snapshot-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut a = Store::open(&path, 1024).unwrap();
        let mut b = Store::open(&path, 1024).unwrap();
        a.write(|o| o.meta_set("k", "1")).unwrap();
        let (first, second) = a
            .snapshot(|o| {
                let first = o.meta_get("k")?;
                b.write(|o| o.meta_set("k", "2")).unwrap();
                Ok((first, o.meta_get("k")?))
            })
            .unwrap();
        assert_eq!((first.as_deref(), second.as_deref()), (Some("1"), Some("1")));
        assert_eq!(a.read(|o| o.meta_get("k")).unwrap().as_deref(), Some("2"));
        drop((a, b));
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// Two connections that each read and then write, at the same time (the
    /// agent and its hydration service, say): every write waits its turn.
    /// With deferred transactions, some failed at once with "database is
    /// locked" (checked: this test fails that way without `IMMEDIATE`).
    #[test]
    #[allow(clippy::unwrap_used)]
    fn concurrent_writers_wait_for_each_other_instead_of_failing() {
        let path = std::env::temp_dir().join(format!("oneup-store-busy-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path, 1024).unwrap());
        let writer = |key: &'static str| {
            let path = path.clone();
            std::thread::spawn(move || {
                let mut s = Store::open(&path, 1024).unwrap();
                for _ in 0..300 {
                    s.write(|o| {
                        let n: u64 = o.meta_get(key)?.and_then(|v| v.parse().ok()).unwrap_or(0);
                        o.meta_set(key, &(n + 1).to_string())
                    })
                    .unwrap();
                }
            })
        };
        let (a, b) = (writer("a"), writer("b"));
        a.join().unwrap();
        b.join().unwrap();
        let s = Store::open(&path, 1024).unwrap();
        assert_eq!(s.read(|o| o.meta_get("a")).unwrap().as_deref(), Some("300"));
        assert_eq!(s.read(|o| o.meta_get("b")).unwrap().as_deref(), Some("300"));
        drop(s);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// While another connection writes, a write that doesn't wait runs
    /// nothing and hands its work back at once; reads go on meanwhile, and
    /// the connection still waits its full time for ordinary writes.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_write_that_doesnt_wait_hands_its_work_back_while_another_writes() {
        let path = std::env::temp_dir().join(format!("oneup-store-now-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut s = Store::open(&path, 1024).unwrap();
        let other = Store::open(&path, 1024).unwrap();
        other.conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO meta (key, value) VALUES ('other', '1');").unwrap();
        let started = std::time::Instant::now();
        let ran = std::cell::Cell::new(false);
        let work = |o: &Ops<'_>| -> Result<()> {
            ran.set(true);
            o.meta_set("mine", "1")
        };
        let Err((work, e)) = s.try_write_now(work) else { panic!("the database is held") };
        assert!(e.is_busy(), "{e}");
        assert!(!ran.get());
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "didn't wait");
        assert_eq!(s.read(|o| o.meta_get("mine")).unwrap(), None, "reads go on");
        other.conn.execute_batch("COMMIT").unwrap();
        s.try_write_now(work).ok().unwrap().unwrap();
        assert!(ran.get());
        assert_eq!(s.read(|o| o.meta_get("other")).unwrap().as_deref(), Some("1"));
        let waits: i64 = s.conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap();
        assert_eq!(waits, i64::try_from(BUSY_WAIT.as_millis()).unwrap(), "ordinary writes still wait");
        drop((s, other));
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// Pruning or deleting a subtree costs what the subtree holds, not what
    /// the mirror holds. As joins, these walked every row of the big table
    /// once per call: newly excluded folders kept a 2.8M-item agent at
    /// "starting" for hours (checked: this test fails that way).
    #[test]
    #[allow(clippy::unwrap_used)]
    fn subtree_queries_never_scan() {
        let s = Store::open_in_memory().unwrap();
        for sql in [PRUNE_TOMBSTONES, synced::NOTE_SUBTREE_GONE] {
            let mut st = s.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let plan: Vec<String> = st.query_map([], |r| r.get(3)).unwrap().map(|r| r.unwrap()).collect();
            assert!(!plan.iter().any(|step| step.starts_with("SCAN")), "{sql}\n{plan:#?}");
        }
    }

    /// Finding a child by name reads the folder's rows from the parent
    /// index, never the whole table: a conflict name is chosen this way in
    /// folders that can hold millions of items.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn by_name_queries_use_the_parent_indexes() {
        let s = Store::open_in_memory().unwrap();
        for sql in [remote_named_sql(), local::local_named_sql()] {
            let mut st = s.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let nulls = std::iter::repeat_n(rusqlite::types::Null, st.parameter_count());
            let plan: Vec<String> =
                st.query_map(rusqlite::params_from_iter(nulls), |r| r.get(3)).unwrap().map(|r| r.unwrap()).collect();
            assert!(!plan.iter().any(|step| step.starts_with("SCAN")), "{sql}\n{plan:#?}");
            // SQLite may use the parent prefix of the ASCII-name index too.
            assert!(plan.iter().any(|step| step.contains("(parent_id=?)")), "{sql}\n{plan:#?}");
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn remote_children_page_seeks_in_parent_index_order() {
        let s = Store::open_in_memory().unwrap();
        for (after, args, seek) in [
            (false, params!["parent", 20], "parent_id=?"),
            (true, params!["parent", 20, "child"], "parent_id=? AND id>?"),
        ] {
            let sql = remote_children_page_sql(after);
            let mut plan = s.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let steps: Vec<String> = plan.query_map(args, |r| r.get(3)).unwrap().map(|step| step.unwrap()).collect();
            assert!(steps.iter().any(|step| step.contains("remote_item_parent") && step.contains(seek)), "{steps:?}");
            assert!(!steps.iter().any(|step| step.contains("SCAN") || step.contains("TEMP B-TREE")), "{steps:?}");
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn ascii_storage_lookup_seeks_both_index_columns() {
        let mut s = Store::open_in_memory().unwrap();
        // Exercise upgrading an existing mirror as well as fresh creation.
        s.conn.execute_batch("DROP INDEX remote_item_ascii_name; PRAGMA user_version = 28;").unwrap();
        migrate(&mut s.conn).unwrap();
        s.write(|o| {
            for i in 0..10_000 {
                o.upsert_item(&row(&format!("z{i:05}"), Some("p"), &format!("HASH{i:05}"), Kind::Folder), false)?;
            }
            o.upsert_item(&row("a", Some("p"), "AbC234", Kind::File), false)?;
            o.upsert_item(&row("b", Some("p"), "aBc234", Kind::Folder), false)?;
            o.upsert_item(&row("c", Some("q"), "ABC234", Kind::Folder), false)?;
            o.upsert_item(&row("unicode", Some("p"), "\u{212a}", Kind::Folder), false)?;
            Ok(())
        })
        .unwrap();
        let sql = remote_ascii_named_sql();
        let mut plan = s.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let detail: Vec<String> = plan.query_map(["p", "abc234"], |r| r.get(3)).unwrap().map(|r| r.unwrap()).collect();
        assert!(
            detail.iter().any(|s| s.contains("remote_item_ascii_name") && s.contains("parent_id=? AND name=?")),
            "{detail:?}"
        );
        assert!(!detail.iter().any(|s| s.contains("SCAN") || s.contains("TEMP B-TREE")), "{detail:?}");
        for name in ["abc234", "missing"] {
            let mut st = s.conn.prepare(&sql).unwrap();
            let found = st.query_row(["p", name], RemoteRow::from_row).optional().unwrap();
            assert!(st.get_status(rusqlite::StatementStatus::VmStep) < 100, "lookup visited siblings");
            assert_eq!(found.is_some(), name == "abc234");
        }
        let first = s.read(|o| o.remote_ascii_named("p", "ABC234")).unwrap().unwrap();
        assert_eq!((first.id.as_str(), first.kind), ("a", Kind::File), "kind must not change first-match selection");
        assert!(s.read(|o| o.remote_ascii_named("p", "k")).unwrap().is_none(), "ASCII folding only");
    }

    /// Names match as the planner compares them: per character, through
    /// its simple upper case.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn children_are_found_by_name_as_windows_compares_names() {
        let mut s = Store::open_in_memory().unwrap();
        let item = |id: &str, parent: &str, name: &str| RemoteRow {
            id: id.into(),
            parent_id: Some(parent.into()),
            name: name.into(),
            kind: Kind::File,
            size: 1,
            etag: Some("e".into()),
            qxh: None,
            mtime_ms: None,
        };
        s.write(|o| {
            o.upsert_item(&item("a", "p", "ΟΔΟΣ.txt"), false)?;
            o.upsert_item(&item("b", "p", "\u{212A}.txt"), false)?;
            o.upsert_item(&item("c", "q", "οδοσ.txt"), false)?;
            Ok(())
        })
        .unwrap();
        let ids = |name: &str| -> Vec<String> {
            s.read(|o| o.remote_named("p", name)).unwrap().into_iter().map(|r| r.id).collect()
        };
        assert_eq!(ids("οδοσ.TXT"), ["a"]);
        assert_eq!(ids("\u{212A}.TXT"), ["b"]);
        assert!(ids("k.txt").is_empty(), "the Kelvin sign isn't k");
        assert!(ids("ΟΔΟ.txt").is_empty());
    }

    /// Picking the next enumeration units and finding the drive's root read
    /// only what they return: the enumeration keeps every unit it finished,
    /// and the Remote tree holds millions of rows.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn unit_scheduling_and_the_root_are_read_from_indexes() {
        let s = Store::open_in_memory().unwrap();
        for sql in [PENDING_UNITS, PENDING_COUNT, REMOTE_ROOT] {
            let mut st = s.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let nulls = std::iter::repeat_n(rusqlite::types::Null, st.parameter_count());
            let plan: Vec<String> =
                st.query_map(rusqlite::params_from_iter(nulls), |r| r.get(3)).unwrap().map(|r| r.unwrap()).collect();
            let full = |step: &String| step.starts_with("SCAN") || step.contains("TEMP B-TREE");
            assert!(!plan.iter().any(full), "{sql}\n{plan:#?}");
        }
    }

    #[test]
    fn pending_units_come_shallowest_first_up_to_the_limit() {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|o| {
            for (id, depth) in [("c", 2), ("a", 1), ("b", 1), ("d", 3)] {
                o.put_unit(&Unit {
                    folder_id: id.into(),
                    path: format!("/{id}"),
                    kind: UnitKind::Delta,
                    depth,
                    next_link: None,
                    items: 0,
                })?;
            }
            o.finish_unit("a", 0)?;
            let ids: Vec<String> = o.pending_units(2)?.into_iter().map(|u| u.folder_id).collect();
            assert_eq!(ids, ["b", "c"]);
            assert_eq!(o.pending_unit_count()?, 3);
            Ok(())
        })
        .unwrap();
    }

    fn row(id: &str, parent: Option<&str>, name: &str, kind: Kind) -> RemoteRow {
        RemoteRow {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            kind,
            size: 1,
            etag: Some(format!("e-{id}")),
            qxh: None,
            mtime_ms: Some(0),
        }
    }

    fn tree(s: &mut Store) {
        s.write(|o| {
            o.upsert_item(&row("r", None, "root", Kind::Root), false)?;
            o.upsert_item(&row("a", Some("r"), "a", Kind::Folder), false)?;
            o.upsert_item(&row("b", Some("a"), "b", Kind::Folder), false)?;
            o.upsert_item(&row("f1", Some("b"), "f1.txt", Kind::File), false)?;
            o.upsert_item(&row("f2", Some("a"), "f2.txt", Kind::File), false)
        })
        .unwrap();
    }

    #[test]
    fn upsert_is_idempotent_and_updates() {
        let mut s = Store::open_in_memory().unwrap();
        tree(&mut s);
        tree(&mut s);
        s.write(|o| o.upsert_item(&row("f2", Some("b"), "renamed.txt", Kind::File), false)).unwrap();
        s.read(|o| {
            assert_eq!(o.stats()?.files, 2);
            assert_eq!(o.remote_root()?.map(|r| r.id).as_deref(), Some("r"));
            let mut kids: Vec<String> = o.remote_children("b")?.into_iter().map(|(r, _)| r.name).collect();
            kids.sort();
            assert_eq!(kids, ["f1.txt", "renamed.txt"]);
            assert_eq!(o.path_of("f2")?.as_deref(), Some("/a/b/renamed.txt"));
            assert!(o.check_invariants()?.is_empty());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn folder_totals_count_files_at_any_depth() {
        let mut s = Store::open_in_memory().unwrap();
        tree(&mut s);
        s.write(|o| o.upsert_item(&row("e", Some("r"), "empty", Kind::Folder), false)).unwrap();
        let mut t = s.read(|o| o.remote_folder_totals("r")).unwrap();
        t.sort();
        // a holds f2 and, inside b, f1 (1 byte each); "empty" holds nothing.
        assert_eq!(t, [("a".to_string(), 2), ("e".to_string(), 0)]);
        assert_eq!(s.read(|o| o.remote_folder_totals("b")).unwrap(), []);
    }

    #[test]
    fn delete_subtree_removes_rows_and_tombstones() {
        let mut s = Store::open_in_memory().unwrap();
        tree(&mut s);
        s.write(|o| {
            o.add_pruned("junk", "b")?;
            o.add_pruned("junk2", "junk")?;
            assert_eq!(o.delete_subtree("a")?, 4);
            Ok(())
        })
        .unwrap();
        s.read(|o| {
            let st = o.stats()?;
            assert_eq!((st.files, st.folders, st.pruned_folders), (0, 1, 0));
            assert!(o.check_invariants()?.is_empty());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn prune_keeps_self_as_excluded_and_tombstones_folders() {
        let mut s = Store::open_in_memory().unwrap();
        tree(&mut s);
        s.write(|o| {
            assert_eq!(o.prune_subtree("a", false)?, 3);
            o.upsert_item(&row("a", Some("r"), "a", Kind::Folder), true)
        })
        .unwrap();
        s.read(|o| {
            assert_eq!(o.item_state("a")?, ItemState::Excluded);
            assert_eq!(o.item_state("b")?, ItemState::Pruned);
            assert_eq!(o.item_state("f1")?, ItemState::Absent);
            assert_eq!(o.remote_excluded_paths()?, ["/a"]);
            assert!(o.check_invariants()?.is_empty());
            Ok(())
        })
        .unwrap();
        s.write(|o| o.unprune_subtree("b").map(|_| ())).unwrap();
        s.read(|o| {
            assert_eq!(o.item_state("b")?, ItemState::Absent);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn orphans_resolve_when_parent_arrives() {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|o| {
            o.upsert_item(&row("r", None, "root", Kind::Root), false)?;
            o.put_orphan(&row("c", Some("p2"), "c", Kind::File), false)?;
            o.put_orphan(&row("p2", Some("p1"), "p2", Kind::Folder), true)?;
            assert_eq!(o.orphan_missing_parents()?, vec!["p1".to_string()]);
            assert!(o.take_resolvable_orphans()?.is_empty());
            o.upsert_item(&row("p1", Some("r"), "p1", Kind::Folder), false)?;
            let first = o.take_resolvable_orphans()?;
            assert_eq!(first.len(), 1);
            assert_eq!(first[0].0.id, "p2");
            assert!(first[0].1, "catch-up flag is kept");
            o.upsert_item(&first[0].0, false)?;
            assert_eq!(o.take_resolvable_orphans()?.len(), 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn clear_remote_keeps_local_tree_and_settings() {
        let mut s = Store::open_in_memory().unwrap();
        tree(&mut s);
        s.write(|o| {
            o.add_pruned("junk", "b")?;
            o.set_cursor(&Cursor { delta_link: "dl".into(), taken_at_ms: 1, state: CursorState::Current })?;
            o.meta_set("rules", "v1:folders=x")?;
            o.meta_set("exclude_preset", "dev")?;
            let root = LocalRoot {
                path: "C:\\x".into(),
                volume_serial: 1,
                root_file_id: 1,
                rules: "r".into(),
                journal: None,
                started_at_ms: 0,
                finished_at_ms: None,
                sync_root_provider: None,
            };
            let row = LocalRow {
                file_id: 1,
                parent_id: None,
                name: String::new(),
                name_lossy: false,
                kind: LocalKind::Root,
                size: 0,
                mtime: 0,
                attributes: 0,
                reparse_tag: 0,
                skip: Skip::None,
            };
            o.local_begin(&root, &row)?;
            o.clear_remote()
        })
        .unwrap();
        s.read(|o| {
            let st = o.stats()?;
            assert_eq!((st.files, st.folders, st.pruned_folders), (0, 0, 0));
            assert!(o.cursor()?.is_none());
            assert_eq!(o.meta_get("rules")?, None);
            assert_eq!(o.meta_get("exclude_preset")?.as_deref(), Some("dev"));
            assert_eq!(o.local_stats()?.folders, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn invariant_violations_are_reported() {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|o| {
            o.upsert_item(&row("r", None, "root", Kind::Root), false)?;
            o.upsert_item(&row("x", Some("missing"), "x", Kind::File), false)?;
            o.upsert_item(&row("e", Some("r"), "e", Kind::Folder), true)?;
            o.upsert_item(&row("y", Some("e"), "y", Kind::File), false)?;
            o.add_pruned("e", "r")
        })
        .unwrap();
        let problems = s.read(|o| o.check_invariants()).unwrap();
        assert_eq!(problems.len(), 2, "{problems:?}");
    }

    #[test]
    fn units_and_cursor_roundtrip() {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|o| {
            let u = Unit {
                folder_id: "a".into(),
                path: "/a".into(),
                kind: UnitKind::Delta,
                depth: 2,
                next_link: None,
                items: 0,
            };
            o.put_unit(&u)?;
            o.put_unit(&u)?;
            o.set_unit_progress("a", "next", 10)?;
            assert_eq!(o.pending_units(10)?[0].next_link.as_deref(), Some("next"));
            o.finish_unit("a", 5)?;
            assert!(o.pending_units(10)?.is_empty());
            o.set_cursor(&Cursor { delta_link: "dl".into(), taken_at_ms: 7, state: CursorState::Pending })?;
            o.set_cursor(&Cursor { delta_link: "dl2".into(), taken_at_ms: 8, state: CursorState::Current })?;
            assert_eq!(o.cursor()?.unwrap().state, CursorState::Current);
            assert_eq!(o.stats()?.units_done, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn migrates_v1_database() {
        let dir = std::env::temp_dir().join(format!("oneup-store-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(&format!("{SCHEMA_V1} PRAGMA user_version = 1;")).unwrap();
            c.execute("INSERT INTO remote_orphan (id, parent_id, name, kind) VALUES ('o', 'p', 'o', 1)", []).unwrap();
        }
        let mut s = Store::open(&path, 1024).unwrap();
        s.write(|o| {
            o.upsert_item(&row("p", None, "root", Kind::Root), false)?;
            let got = o.take_resolvable_orphans()?;
            assert_eq!(got.len(), 1);
            assert!(got[0].1, "pre-v2 orphans default to catch-up (conservative)");
            Ok(())
        })
        .unwrap();
        let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        // v3's Local tree exists and starts empty.
        assert_eq!(s.read(|o| o.local_root()).unwrap(), None);
        assert_eq!(s.read(|o| o.local_stats()).unwrap(), LocalStats::default());
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A store a pre-release build marked v23 with an earlier shape of v20
    /// to v23 (no duplicates table, older pin tables, no record of where
    /// deleted items went, no folded names) ends up as a new store is.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_store_marked_v23_in_an_earlier_shape_is_settled() {
        let dir = std::env::temp_dir().join(format!("oneup-store-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (fresh, earlier) = (dir.join("fresh.db"), dir.join("earlier.db"));
        drop(Store::open(&fresh, 1024).unwrap());
        drop(Store::open(&earlier, 1024).unwrap());
        Connection::open(&earlier)
            .unwrap()
            .execute_batch(&format!(
                "{} DROP TABLE pin_user_hold; DROP TRIGGER pin_user_folder; DROP TRIGGER pin_user_folder_lost;
                 ALTER TABLE pin_changed DROP COLUMN seen; ALTER TABLE pin_user DROP COLUMN created;
                 DROP INDEX remote_deleted_from_at; DROP TABLE remote_deleted_from;
                 DROP INDEX synced_item_fold; ALTER TABLE synced_item DROP COLUMN fold;
                 PRAGMA user_version = 23;",
                dupes::UNDO_V20
            ))
            .unwrap();
        // The draft started the history at the upgrade.
        let started = "INSERT INTO meta(key, value) VALUES ('history.on', '1'), ('history.since', '5');
             INSERT INTO synced_history(at_ms, sid, change) VALUES (6, 1, 0);
             INSERT INTO synced_unsettled(sid) VALUES (1);";
        Connection::open(&earlier).unwrap().execute_batch(started).unwrap();
        assert_ne!(shape(&earlier), shape(&fresh));
        drop(Store::open(&earlier, 1024).unwrap());
        assert_eq!(shape(&earlier), shape(&fresh));
        assert_eq!(history_kept(&earlier), (0, 0, 0), "the draft's history is stopped");
        // A v23 store in the final shape: v24 changes nothing but the
        // version, and a history it keeps stays.
        Connection::open(&fresh).unwrap().execute_batch(&format!("{started} PRAGMA user_version = 23;")).unwrap();
        let before = shape(&fresh);
        drop(Store::open(&fresh, 1024).unwrap());
        assert_eq!(shape(&fresh).1, before.1);
        assert_eq!(history_kept(&fresh), (2, 1, 1), "kept");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The history's keys in `meta`, its rows and its marks.
    #[allow(clippy::unwrap_used)]
    fn history_kept(path: &Path) -> (i64, i64, i64) {
        let c = Connection::open(path).unwrap();
        let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        (
            n("SELECT count(*) FROM meta WHERE key IN ('history.on', 'history.since')"),
            n("SELECT count(*) FROM synced_history"),
            n("SELECT count(*) FROM synced_unsettled"),
        )
    }

    /// Every table's columns, and every index's and trigger's definition,
    /// spaced alike, with the schema version.
    #[allow(clippy::unwrap_used)]
    fn shape(path: &Path) -> (i64, Vec<(String, String, String)>) {
        let c = Connection::open(path).unwrap();
        let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        let mut st = c
            .prepare("SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name")
            .unwrap();
        let rows: Vec<(String, String, Option<String>)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect();
        let out = rows
            .into_iter()
            .map(|(t, n, sql)| {
                let what = if t == "table" {
                    let mut cols = c
                        .prepare(&format!(
                            "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('{n}')"
                        ))
                        .unwrap();
                    let cols: Vec<String> = cols
                        .query_map([], |r| {
                            Ok(format!(
                                "{} {} {} {:?} {}",
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, Option<String>>(3)?,
                                r.get::<_, i64>(4)?
                            ))
                        })
                        .unwrap()
                        .map(|r| r.unwrap())
                        .collect();
                    cols.join(", ")
                } else {
                    sql.unwrap_or_default()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .replace(" IF NOT EXISTS", "")
                };
                (t, n, what)
            })
            .collect();
        (v, out)
    }

    /// A look at another data folder's database reads its cloud root and
    /// leaves it at its version, older or newer than this build's: no
    /// upgrade under an agent of another build, no refusal of a newer one.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_peek_reads_the_cloud_root_and_never_upgrades() {
        let dir = std::env::temp_dir().join(format!("oneup-store-peek-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (n, version) in [(0, 1), (1, SCHEMA_VERSION - 1), (2, SCHEMA_VERSION + 1)] {
            let path = dir.join(format!("state{n}.db"));
            {
                let c = Connection::open(&path).unwrap();
                c.execute_batch(&format!(
                    "PRAGMA journal_mode = WAL; {SCHEMA_V1}
                     INSERT INTO remote_item(id, parent_id, name, kind) VALUES ('d1!101', NULL, 'root', 2);
                     INSERT INTO meta(key, value) VALUES ('sync.local_path', 'C:/Sync');
                     PRAGMA user_version = {version};"
                ))
                .unwrap();
            }
            assert_eq!(Store::peek_remote_root_id(&path).unwrap().as_deref(), Some("d1!101"), "v{version}");
            assert_eq!(Store::peek_meta(&path, "sync.local_path").unwrap().as_deref(), Some("C:/Sync"));
            assert_eq!(Store::peek_meta(&path, "none").unwrap(), None);
            let c = Connection::open(&path).unwrap();
            let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(v, version, "left at its version");
        }
        assert!(Store::peek_remote_root_id(&dir.join("none.db")).is_err(), "never made");
        assert!(!dir.join("none.db").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Processes opening an old database at the same moment (the agent and
    /// the settings window, say) all get the upgraded schema: a step another
    /// one applied in the meantime is skipped, not replayed ("trigger
    /// already exists") or refused as busy.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn concurrent_opens_of_an_old_database_all_upgrade_it() {
        for round in 0..10 {
            let path = std::env::temp_dir().join(format!("oneup-store-race-{}-{round}.db", std::process::id()));
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
            }
            {
                let c = Connection::open(&path).unwrap();
                c.execute_batch(&format!("PRAGMA journal_mode = WAL; {SCHEMA_V1} PRAGMA user_version = 1;")).unwrap();
            }
            let go = std::sync::Arc::new(std::sync::Barrier::new(4));
            let opens: Vec<_> = (0..4)
                .map(|_| {
                    let (path, go) = (path.clone(), std::sync::Arc::clone(&go));
                    std::thread::spawn(move || {
                        go.wait();
                        Store::open(&path, 1024).map(drop)
                    })
                })
                .collect();
            for o in opens {
                o.join().unwrap().unwrap();
            }
            let s = Store::open(&path, 1024).unwrap();
            let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(v, SCHEMA_VERSION);
            drop(s);
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
            }
        }
    }

    #[test]
    fn reopening_keeps_data() {
        let dir = std::env::temp_dir().join(format!("oneup-store-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        {
            let mut s = Store::open(&path, 1024).unwrap();
            tree(&mut s);
        }
        let s = Store::open(&path, 1024).unwrap();
        assert_eq!(s.read(|o| o.stats()).unwrap().files, 2);
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
