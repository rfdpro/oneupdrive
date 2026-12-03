//! The resumable, read-only scanner.
//!
//! ## How it works
//! 1. The root folder is opened by path once, to learn its identity (volume
//!    serial + 128-bit file ID) and normalized path.
//! 2. Every folder to list sits in `local_scan_queue`. A *step* takes up to
//!    [`Config::batch_dirs`] of them (deepest first), opens each **by file
//!    ID**, lists it in large batched reads, and writes the children, the
//!    newly found subfolders and the dequeue of the listed folders in **one
//!    transaction**. A crash or Ctrl-C therefore loses at most one step, and a
//!    re-listed folder just upserts the same rows again.
//! 3. Opening by ID (rather than by path) makes the scan immune to the
//!    260-character path limit and to folders being renamed while it runs.
//! 4. Excluded folders, links, unpopulated cloud folders and unreadable
//!    folders are stored as single rows that say why they weren't listed;
//!    nothing below them is visited.
//!
//! ## Consistency
//! A scan of a live folder is not an atomic snapshot: things can change
//! while it runs. The change-journal position is recorded *before* the scan
//! starts, so the observer can replay everything that happened during it.
//! A scan that may outlast the journal's history (a whole drive) applies
//! the journal between steps instead ([`Scan::follow_journal`]).
//!
//! ## Cost
//! Memory is bounded by [`Config::flush_entries`] (plus the single largest
//! folder, which is listed in one go) and the store's page cache. Spike 0001
//! measured this listing method at ~13k entries/s cold and ~48k warm.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oneup_ntfs::FileId;
use oneup_ntfs::dirent::DirEntry;
use oneup_ntfs::win::{self, Volume};
use oneup_rules::ExcludeSet;
use oneup_store::{LocalKind, LocalRoot, LocalRow, LocalStats, PutOutcome, Skip, Store};

use crate::classify;
use crate::coexist::{self, OtherEngine};
use crate::observe::{Changes, JournalPump, Reader, Tree, apply_pumped};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] oneup_store::Error),
    #[error("{0}")]
    Io(#[from] win::Error),
    #[error("{} is not a folder", .0.display())]
    NotAFolder(PathBuf),
    #[error("{} is a link to another location; scan the folder it points to instead", .0.display())]
    RootIsLink(PathBuf),
    #[error("the scanned folder is gone or was replaced")]
    RootChanged,
    #[error(
        "can't scan {}: only folders on local NTFS or ReFS drives are supported for now ({source})",
        path.display()
    )]
    Unsupported { path: PathBuf, source: win::Error },
    #[error(transparent)]
    Placeholders(#[from] oneup_cfapi::PlaceholderModeError),
    #[error("couldn't start reading the change journal: {0}")]
    Journal(#[source] Box<crate::observe::Error>),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Tuning knobs. The defaults suit every memory profile: the scan's memory
/// use is dominated by the store's page cache, which the caller sizes.
#[derive(Debug, Clone)]
pub struct Config {
    /// Folders the scan does not descend into (stored as one row each).
    pub rules: ExcludeSet,
    /// Folders listed per step (and so per transaction).
    pub batch_dirs: usize,
    /// A step ends early once this many entries are waiting to be written.
    pub flush_entries: usize,
    /// Listing buffer. 256 KiB is what the enumeration speed was measured with.
    pub buffer_bytes: usize,
    /// The store's page cache while the scan runs, put back when it hands
    /// the store back. `None`: [`scan_cache_kib`] of the cache it has.
    pub cache_kib: Option<u32>,
    /// A step stops listing after this long, whatever it has listed: a scan
    /// that follows the journal between steps ([`Scan::follow_journal`])
    /// then reads it at least this often, even on a slow or busy disk.
    /// `None`: no limit.
    pub list_budget: Option<Duration>,
    /// The Synced tree uses plaintext hashes that journal-observed writes can invalidate.
    pub check_plaintext_writes: bool,
}

/// The page cache a scan raises the store's to: 8 times what the memory
/// profile gave it (4, 16 or 64 MiB), from 32 MiB to 512 MiB. A scan writes
/// every row of a tree that can outgrow any cache: measured with
/// `oneup-store`'s `scan_order_cost`, 5 million rows took 383 s with 128 MiB
/// and 4,096-folder steps against 657 s with 4 MiB and 256-folder steps.
pub fn scan_cache_kib(normal_kib: u32) -> u32 {
    normal_kib.saturating_mul(8).clamp(32 << 10, 512 << 10)
}

impl Config {
    /// Defaults from measurement:
    /// the store's cost is dominated by per-commit WAL work and checkpoints,
    /// so steps are large. 4,096 folders per transaction wrote 600k rows 6.5×
    /// faster than 256. A step still takes well under a second, which is all
    /// an interruption can lose.
    pub fn new(rules: ExcludeSet) -> Self {
        Self {
            rules,
            batch_dirs: 4096,
            flush_entries: 32_768,
            buffer_bytes: 256 * 1024,
            cache_kib: None,
            list_budget: None,
            check_plaintext_writes: false,
        }
    }
}

/// Live counters for progress display (this run only, not cumulative across resumes).
#[derive(Debug, Default)]
pub struct Progress {
    pub folders_listed: AtomicU64,
    pub entries: AtomicU64,
    pub excluded: AtomicU64,
    pub unpopulated: AtomicU64,
    pub unreadable: AtomicU64,
    pub links: AtomicU64,
    /// File IDs seen under a second name: hard links, or entries moved mid-scan.
    pub duplicates: AtomicU64,
    /// Time spent opening and listing folders vs. writing to the store, in
    /// microseconds. Shows which side limits a scan's speed.
    pub list_us: AtomicU64,
    pub store_us: AtomicU64,
}

/// What happened to a previously stored scan when this one was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replaced {
    /// It was complete; a scan always starts over once finished.
    Finished,
    /// It was of a different folder (or the folder was replaced: same path,
    /// different identity, e.g. deleted and recreated or another disk).
    OtherFolder,
    /// The exclusion rules changed; mixing two rule sets in one tree would
    /// make it wrong, so it starts over.
    RulesChanged,
    /// It was made by an older scanner whose rows can't be trusted (see
    /// `oneup_store::LOCAL_SCAN_FORMAT`), so it starts over.
    OlderScanner,
    /// Another sync app held the folder when the unfinished scan started and
    /// doesn't now, or the other way round (an unlinking happened between):
    /// the half already listed doesn't describe the folder, so it starts over.
    ManagerChanged,
    /// The change journal lost records the unfinished scan still had to
    /// apply (it wrapped or was reset while the scan ran or waited), so what
    /// was listed can't be brought up to date ([`Scan::restart`]).
    JournalLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// No earlier scan was stored.
    Fresh,
    /// Continues an unfinished scan of the same folder with the same rules.
    Resumed,
    /// An earlier scan was discarded.
    Replaced(Replaced),
}

#[derive(Debug, Clone)]
pub struct Summary {
    /// False if cancelled before the queue emptied (run again to resume).
    pub finished: bool,
    pub start: Start,
    pub root: LocalRoot,
    pub stats: LocalStats,
    pub duplicates: u64,
    pub elapsed: Duration,
}

/// A scan in progress. Created by [`Scan::open`], driven by [`Scan::run`]
/// (or [`Scan::step`] for fine-grained control).
pub struct Scan {
    store: Store,
    volume: Volume,
    cfg: Config,
    root: LocalRoot,
    start: Start,
    other_engine: Option<OtherEngine>,
    buf: Vec<u8>,
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    /// The journal position applied up to, once [`Scan::follow_journal`] runs.
    reader: Option<Reader>,
    /// The store's page cache before the scan raised it ([`Config::cache_kib`]).
    normal_cache_kib: u32,
}

/// How [`Scan::open_with`] treats a stored scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opening {
    /// Resume or replace it, whatever folder it was of.
    Any,
    /// Only the same folder's, which it resumes or replaces.
    Existing,
    /// Only the same folder's, which it replaces.
    Restart,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl Scan {
    /// Opens `path` for scanning: resumes a matching unfinished scan, or
    /// starts a new one (discarding whatever was stored before).
    pub fn open(store: Store, path: &Path, cfg: Config) -> Result<Self> {
        Self::open_with(store, path, cfg, Opening::Any, false).map(|(scan, _)| scan)
    }

    /// Like [`Self::open`], but refuses a different root before changing
    /// the stored tree. Automatic recovery must never adopt another folder.
    pub fn open_existing(store: Store, path: &Path, cfg: Config) -> Result<Self> {
        Self::open_with(store, path, cfg, Opening::Existing, false).map(|(scan, _)| scan)
    }

    /// Starts the journal reader before rebuilding the local index, which can
    /// itself take long enough for the journal to wrap.
    pub fn open_recovery(store: Store, path: &Path, cfg: Config) -> Result<(Self, Option<JournalPump>)> {
        Self::open_with(store, path, cfg, Opening::Existing, true)
    }

    /// Starts this scan over, from a new journal bookmark: after
    /// [`Scan::follow_journal`] found that the journal lost records. Refuses
    /// a different folder at the stored path, as [`Self::open_existing`] does.
    pub fn restart(self) -> Result<Self> {
        let path = PathBuf::from(&self.root.path);
        let cfg = self.cfg.clone();
        Self::open_with(self.into_store(), &path, cfg, Opening::Restart, false).map(|(scan, _)| scan)
    }

    fn open_with(
        mut store: Store,
        path: &Path,
        cfg: Config,
        opening: Opening,
        recover: bool,
    ) -> Result<(Self, Option<JournalPump>)> {
        // Before anything is looked at: otherwise Windows may disguise cloud
        // placeholders as ordinary files, in listings and on handles alike.
        oneup_cfapi::expose_placeholders()?;
        let handle = win::open_dir(path)?;
        let (attributes, reparse_tag) = win::attribute_tag(&handle)?;
        let as_entry = DirEntry {
            file_id: FileId::default(),
            name: String::new(),
            name_lossy: false,
            size: 0,
            attributes,
            reparse_tag,
            created: 0,
            modified: 0,
            changed: 0,
        };
        if !as_entry.is_dir() {
            return Err(Error::NotAFolder(path.to_path_buf()));
        }
        if classify::kind_of(&as_entry) == LocalKind::Link {
            return Err(Error::RootIsLink(path.to_path_buf()));
        }
        let (volume_serial, root_id) = win::file_id(&handle)?;
        let normalized = win::final_path(&handle)?;
        drop(handle);
        let volume = Volume::open_containing(&normalized).map_err(|source| {
            if source.is_busy() { Error::Io(source) } else { Error::Unsupported { path: normalized.clone(), source } }
        })?;
        let other_engine = coexist::other_engine(&normalized);

        let rules = cfg.rules.fingerprint();
        let previous = store.read(|o| o.local_root())?;
        if opening != Opening::Any
            && previous.as_ref().is_none_or(|p| p.volume_serial != volume_serial || p.root_file_id != root_id.0)
        {
            return Err(Error::RootChanged);
        }
        let journal = if recover { Some(volume.query_journal()?) } else { None };
        let start = match &previous {
            None => Start::Fresh,
            Some(p) if p.volume_serial != volume_serial || p.root_file_id != root_id.0 => {
                Start::Replaced(Replaced::OtherFolder)
            }
            Some(_) if opening == Opening::Restart => Start::Replaced(Replaced::JournalLost),
            Some(p) if p.rules != rules => Start::Replaced(Replaced::RulesChanged),
            Some(_) if !store.read(|o| o.local_scan_is_current())? => Start::Replaced(Replaced::OlderScanner),
            Some(p)
                if p.finished_at_ms.is_none()
                    && p.sync_root_provider != other_engine.as_ref().map(OtherEngine::label) =>
            {
                Start::Replaced(Replaced::ManagerChanged)
            }
            Some(p) if p.finished_at_ms.is_some() => Start::Replaced(Replaced::Finished),
            Some(p)
                if journal.as_ref().is_some_and(|j| {
                    p.journal.is_none_or(|(id, usn)| {
                        id != j.journal_id || usn < j.first_usn.max(j.lowest_valid_usn) || usn > j.next_usn
                    })
                }) =>
            {
                Start::Replaced(Replaced::JournalLost)
            }
            Some(_) => Start::Resumed,
        };

        let root = if let (Start::Resumed, Some(p)) = (start, previous) {
            p
        } else {
            // Take the journal position *first*, so every change made during
            // the scan is still in the journal afterwards (if it doesn't wrap).
            // Take a fresh bookmark after the checks on the previous scan.
            let journal = if recover { Some(volume.query_journal()?) } else { volume.query_journal().ok() };
            let journal = journal.map(|j| (j.journal_id, j.next_usn));
            LocalRoot {
                path: normalized.to_string_lossy().into_owned(),
                volume_serial,
                root_file_id: root_id.0,
                rules,
                journal,
                started_at_ms: now_ms(),
                finished_at_ms: None,
                sync_root_provider: other_engine.as_ref().map(OtherEngine::label),
            }
        };
        let normal_cache_kib = store.cache_kib()?;
        let pump = if recover {
            root.journal
                .map(|from| {
                    JournalPump::start(Path::new(&root.path), from, JournalPump::records_for_cache(normal_cache_kib))
                })
                .transpose()
                .map_err(|e| Error::Journal(Box::new(e)))?
        } else {
            None
        };
        if start != Start::Resumed {
            let root_row = LocalRow {
                file_id: root_id.0,
                parent_id: None,
                name: String::new(),
                name_lossy: false,
                kind: LocalKind::Root,
                size: 0,
                mtime: 0,
                attributes,
                reparse_tag,
                skip: Skip::None,
            };
            store.write(|o| {
                o.local_begin(&root, &root_row)?;
                if recover {
                    o.local_recovery_begin()?;
                }
                // Scanning an online-only folder would make its provider
                // download the folder's listing, so the root stays unlisted.
                if classify::is_unpopulated(attributes, reparse_tag) {
                    o.local_set_skip(root_id.0, Skip::Unpopulated)?;
                    o.local_dequeue(root_id.0)?;
                }
                Ok(())
            })?;
        } else if recover && !store.read(|o| o.local_recovery_pending())? {
            store.write(|o| o.local_recovery_begin())?;
        }
        tracing::info!(?start, "local scan opened");
        tracing::debug!(path = %root.path, "local scan root");
        let scan_cache = cfg.cache_kib.unwrap_or_else(|| scan_cache_kib(normal_cache_kib));
        if scan_cache != normal_cache_kib {
            store.set_cache_kib(scan_cache)?;
        }

        Ok((
            Self {
                store,
                volume,
                buf: vec![0u8; cfg.buffer_bytes.max(4096)],
                cfg,
                root,
                start,
                other_engine,
                progress: Arc::default(),
                cancel: Arc::default(),
                reader: None,
                normal_cache_kib,
            },
            pump,
        ))
    }

    pub fn start(&self) -> Start {
        self.start
    }

    pub fn root(&self) -> &LocalRoot {
        &self.root
    }

    /// Another sync engine that manages (part of) this folder, if any.
    pub fn other_engine(&self) -> Option<&OtherEngine> {
        self.other_engine.as_ref()
    }

    pub fn progress(&self) -> Arc<Progress> {
        Arc::clone(&self.progress)
    }

    /// Setting this flag stops [`Scan::run`] after the current step.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Lists one batch of queued folders and commits the result.
    /// Returns `false` once the queue is empty and the scan is marked finished.
    pub fn step(&mut self) -> Result<bool> {
        if list_queued(&mut self.store, &self.volume, &self.cfg, &mut self.buf, &self.progress)? == 0 {
            self.store.write(|o| o.local_finish(now_ms()))?;
            self.root.finished_at_ms = self.store.read(|o| o.local_root())?.and_then(|r| r.finished_at_ms);
            return Ok(false);
        }
        Ok(true)
    }

    /// Applies what the change journal recorded since the scan's bookmark to
    /// the folders listed so far, and moves the bookmark up. Folders still
    /// queued are left to the scan ([`crate::observe`] § While a scan runs).
    /// Called between steps, it keeps the bookmark inside the history the
    /// journal keeps, however long the scan takes, so the observer can carry
    /// on from it once the scan ends. `NeedsRescan` when the journal lost
    /// records meanwhile: only [`Scan::restart`] helps then. A scan without
    /// a journal has nothing to follow.
    pub fn follow_journal(&mut self, keep_going: impl Fn() -> bool) -> crate::observe::Result<Changes> {
        let mut ch = Changes::default();
        let Some(bookmark) = self.root.journal else { return Ok(ch) };
        let reader = self.reader.get_or_insert_with(|| Reader::new(bookmark));
        let target = reader.end(&self.volume)?;
        while reader.cursor < target && keep_going() {
            let tree = Tree::new(self.root.root_file_id, &self.cfg, true);
            if !reader.apply_next(&mut self.store, &self.volume, tree, &mut self.buf, &mut ch)? {
                break;
            }
            ch.dirty.clear();
        }
        self.root.journal = Some((reader.journal_id, reader.cursor));
        Ok(ch)
    }

    /// Like [`Scan::follow_journal`], but applies what `pump` has read,
    /// without asking the journal: `pump` reads it on a thread of its own as
    /// its records are written, started at this scan's bookmark
    /// ([`Scan::root`]'s `journal`), so a step can take longer than a burst
    /// of changes needs to turn the journal over. Journal loss then shows
    /// only as the pump finding records gone. For a scan that may run for
    /// hours on a busy drive (the search catalogs).
    pub fn follow_pumped(
        &mut self,
        pump: &JournalPump,
        keep_going: impl Fn() -> bool,
    ) -> crate::observe::Result<Changes> {
        let mut ch = Changes::default();
        let Some(bookmark) = self.root.journal else { return Ok(ch) };
        let reader = self.reader.get_or_insert_with(|| Reader::new(bookmark));
        let tree = Tree::new(self.root.root_file_id, &self.cfg, true);
        let applied = apply_pumped(
            pump,
            reader,
            &mut self.store,
            &self.volume,
            tree,
            &mut self.buf,
            &mut ch,
            &keep_going,
            None,
            |_, _| Ok(()),
        );
        self.root.journal = Some((reader.journal_id, reader.cursor));
        applied.map(|()| ch)
    }

    /// Runs steps until the scan finishes or the cancel flag is set.
    pub fn run(&mut self) -> Result<Summary> {
        let started = Instant::now();
        let mut finished = false;
        while !self.cancel.load(Relaxed) {
            if !self.step()? {
                finished = true;
                break;
            }
        }
        let stats = self.store.read(|o| o.local_stats())?;
        Ok(Summary {
            finished,
            start: self.start,
            root: self.root.clone(),
            stats,
            duplicates: self.progress.duplicates.load(Relaxed),
            elapsed: started.elapsed(),
        })
    }

    /// Gives the store back (e.g. to inspect it after a run in tests), with
    /// its page cache as it was before the scan.
    pub fn into_store(self) -> Store {
        // Only the cache's size: a failure leaves it larger, never wrong.
        if let Err(e) = self.store.set_cache_kib(self.normal_cache_kib) {
            tracing::debug!(error = %e, "scan cache not put back");
        }
        self.store
    }
}

/// Lists one batch of queued folders and commits the result. Returns how
/// many folders were taken off the queue (0 = the queue is empty). Shared
/// by the scan and by the change-journal observer, which queues folders
/// that appear in the tree (created, or moved in from elsewhere).
pub(crate) fn list_queued(
    store: &mut Store,
    volume: &Volume,
    cfg: &Config,
    buf: &mut [u8],
    p: &Progress,
) -> Result<usize> {
    let batch = store.read(|o| o.local_next_dirs(cfg.batch_dirs))?;
    if batch.is_empty() {
        return Ok(0);
    }

    // List first (I/O, no transaction open), then write everything at once.
    let t_list = Instant::now();
    let mut listed: Vec<(u128, u32, Option<Vec<DirEntry>>)> = Vec::new();
    let mut pending = 0usize;
    for (id, depth) in batch {
        let mut entries = Vec::new();
        let result = volume.open_dir_by_id(FileId(id)).and_then(|h| win::list_dir(&h, buf, &mut entries));
        match result {
            Ok(()) => {
                pending += entries.len();
                listed.push((id, depth, Some(entries)));
            }
            Err(e) if e.is_busy() => return Err(e.into()),
            Err(e) => {
                // Usually access denied; also a folder deleted since it was
                // queued. Either way: record it, count it, move on.
                tracing::debug!(error = %e, access_denied = e.is_access_denied(), "folder could not be listed");
                listed.push((id, depth, None));
            }
        }
        if pending >= cfg.flush_entries || cfg.list_budget.is_some_and(|budget| t_list.elapsed() >= budget) {
            break;
        }
    }

    let rules = &cfg.rules;
    let taken = listed.len();
    p.list_us.fetch_add(t_list.elapsed().as_micros() as u64, Relaxed);
    let t_store = Instant::now();
    store.write(|o| {
        for (id, depth, entries) in &listed {
            match entries {
                None => {
                    o.local_set_skip(*id, Skip::Unreadable)?;
                    p.unreadable.fetch_add(1, Relaxed);
                }
                Some(entries) => {
                    for e in entries {
                        // Only the scanned folder itself is queued at depth 0.
                        let row = classify::to_row(e, *id, *depth == 0, rules);
                        if o.local_put(&row)? == PutOutcome::Duplicate {
                            p.duplicates.fetch_add(1, Relaxed);
                            continue;
                        }
                        match (row.kind, row.skip) {
                            (LocalKind::Folder, Skip::None) => o.local_enqueue(row.file_id, depth + 1)?,
                            (LocalKind::Folder, Skip::Excluded) => _ = p.excluded.fetch_add(1, Relaxed),
                            (LocalKind::Folder, Skip::Unpopulated) => _ = p.unpopulated.fetch_add(1, Relaxed),
                            (LocalKind::Link, _) => _ = p.links.fetch_add(1, Relaxed),
                            _ => {}
                        }
                    }
                    p.entries.fetch_add(entries.len() as u64, Relaxed);
                    p.folders_listed.fetch_add(1, Relaxed);
                }
            }
            o.local_dequeue(*id)?;
        }
        Ok(())
    })?;
    p.store_us.fetch_add(t_store.elapsed().as_micros() as u64, Relaxed);
    Ok(taken)
}
