//! The change-journal observer: keeps the Local tree current after a scan,
//! and records **deletion evidence** for the reconciler.
//!
//! ## How it works
//! The scan stored the journal position taken *before* it started. The
//! observer reads the volume's USN journal from there, in batches, and for
//! each batch applies the **last** record of every file ID it mentions:
//!
//! * A `FILE_DELETE` record removes the item. For an item the Synced tree
//!   links, that's recorded as evidence (`note_local_deleted`); it is the
//!   only thing that ever is. The item's own record is required: a folder
//!   delete is evidence for that folder, not for rows still stored below it.
//! * Any other record means "look again". Its parent comes from the
//!   record, but unprivileged records carry no names (measured), so the
//!   item is read from its parent's listing without being opened ([`Lookup`]:
//!   while a file is open, some programs can't save it by renaming another
//!   file over it, see `win::Volume`). The lone changed item of a folder is
//!   looked up there under its stored name, then under names other items of
//!   that folder gave up in the same batch (a save by rename leaves the new
//!   file with the old one's name), each one lookup in the folder's index;
//!   failing those, a folder of at most [`LIST_WHOLE_MAX`] entries is
//!   listed whole, once per batch (stopping past that many: the folder may
//!   have filled since). A folder with several changed items is listed
//!   whole once for all of them, up to [`LIST_WHOLE_MAX`] entries per item,
//!   and each is found there by ID; their names are tried only if the
//!   listing stopped past that bound. Only an item with a new name in a
//!   larger folder is opened, by file ID
//!   ([`Volume::stat_in`]), and only if still in the record's folder. Not
//!   in the record's folder any more: it moved or went since, it's left as
//!   it was (never taken for deleted), and its later record says so. Then:
//!   - parent in the tree (a listed folder): the item is stored or updated,
//!     which covers creates, edits, renames and moves within the tree;
//!     a folder that is new to the tree is queued and listed with the
//!     scanner's code, so a folder moved in from elsewhere arrives whole;
//!   - parent not in the tree: the item left it (moved out, or into an
//!     excluded folder), and its rows are dropped **without** evidence.
//!     The reconciler sees that as Missing and holds it.
//!
//! The journal position advances in the same transaction as the batch's
//! changes, so a crash replays at most one batch, and replaying is
//! harmless: every step reads the current state rather than trusting the
//! record's history. Folders queued for listing survive a crash in
//! `local_scan_queue` and are listed first on the next run.
//!
//! ## When a rescan is required
//! The journal was deleted and re-created (new journal ID), or it wrapped
//! past our position, or the scan is unfinished, older, or used other
//! rules. Then changes may have been missed, and only a new scan can
//! rebuild the tree. A rescan records **no** evidence: whatever disappeared
//! meanwhile reads as Missing (`data-safety.md` invariant 3).
//!
//! ## While a scan runs ([`crate::Scan::follow_journal`])
//! Listing a whole drive can take longer than its journal keeps history (32
//! MiB by default: a few hours on a quiet system drive, minutes during a
//! build). A scan that only replays the journal once it ends would then
//! always find it wrapped and start over. A scan can instead apply the
//! journal as it lists, so its bookmark stays recent. Records then only
//! touch folders already listed: a folder still queued counts as outside the
//! tree, since the scan stores what it holds when it lists it. An item moved
//! into a queued folder leaves the tree until that listing finds it again.
//!
//! ## Delete records read ahead ([`SeenDeletes`])
//! The agent's journal watcher reads every record as it's written, while
//! the observer only runs between rounds. A long round on a busy disk (a
//! build tree or a dependency folder deleted: hundreds of thousands of
//! records) can wrap a small journal before the observer reads it, losing
//! the delete records of synced items deleted meanwhile, so they would be
//! held instead of deleted in OneDrive. The watcher keeps the delete
//! records of items in the trees ([`remember_deletes`]), and after a
//! rescan they're noted as evidence for the items the rescan didn't find
//! ([`note_seen_deletes`]). They are the same USN delete records the
//! observer would have applied; nothing is inferred from absence.
//!
//! ## Cost
//! Proportional to the journal's records, not the tree: a few indexed
//! lookups per mentioned ID, and per item inside the tree a lookup or two
//! in its folder's index (or a share of one whole listing of its folder per
//! batch, of at most [`LIST_WHOLE_MAX`] entries per item read there).
//! Folders are listed only when they enter the tree or for such a lookup. The journal is volume-wide, so
//! activity elsewhere on the disk costs a lookup per record and nothing more.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Mutex;

use oneup_ntfs::FileId;
use oneup_ntfs::dirent::DirEntry;
use oneup_ntfs::record::{UsnRecord, reason};
use oneup_rules::ExcludeSet;
use oneup_store::{LocalKind, Ops, Skip, Store};

use crate::classify;

/// Why the stored Local tree can't be brought up to date from the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rescan {
    NoScan,
    ScanUnfinished,
    /// Made by an older scanner whose rows can't be trusted.
    OlderScanner,
    /// The exclusion rules differ from the ones the scan used.
    RulesChanged,
    /// The file system has no change journal (e.g. FAT, network shares).
    NoJournal,
    /// The journal was deleted and re-created since the scan.
    JournalReplaced,
    /// The journal no longer reaches back to our position.
    JournalWrapped,
    /// The scanned folder itself is gone, or another folder or disk is now
    /// at its place.
    RootGone,
}

impl std::fmt::Display for Rescan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Rescan::NoScan => "no folder has been scanned yet",
            Rescan::ScanUnfinished => "the scan hasn't finished",
            Rescan::OlderScanner => "the scan was made by an older version",
            Rescan::RulesChanged => "the exclusion rules changed since the scan",
            Rescan::NoJournal => "the drive has no change journal",
            Rescan::JournalReplaced => "the drive's change journal was reset since the scan",
            Rescan::JournalWrapped => "the drive's change journal no longer reaches back to the last update",
            Rescan::RootGone => "the scanned folder is gone or was replaced",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] oneup_store::Error),
    #[cfg(windows)]
    #[error(transparent)]
    Io(#[from] oneup_ntfs::win::Error),
    #[error(transparent)]
    Parse(#[from] oneup_ntfs::record::ParseError),
    #[cfg(windows)]
    #[error(transparent)]
    Scan(#[from] crate::scan::Error),
    #[error("scan again ({0}): `oneup scan <folder>`")]
    NeedsRescan(Rescan),
    #[error("a file or folder needed to apply changes is busy")]
    Busy,
    /// The thread that reads the journal for a scan couldn't start.
    #[error("the change journal's reader couldn't start: {0}")]
    Thread(std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// What one catch-up did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Changes {
    /// Journal records read (whole volume).
    pub records: u64,
    /// Items new to the tree.
    pub created: u64,
    /// Items in the tree that changed: content, attributes, name or place.
    pub updated: u64,
    /// Rows dropped because their items left the tree (no evidence).
    pub left: u64,
    /// Items deleted, per a USN delete record.
    pub deleted: u64,
    /// Of those, Synced items whose deletion was recorded as evidence.
    pub evidence: u64,
    /// Items that couldn't be read (usually access denied); left as they were.
    pub unreadable: u64,
    /// Folders queued for listing because they entered the tree.
    pub folders_queued: u64,
    /// Items that had to be opened by ID to be read: a new name in a
    /// folder too large to list whole (see the module docs).
    pub opened_by_id: u64,
    /// Folders whose children changed (old and new parents, and folders
    /// that entered the tree). The sync engine plans exactly these.
    pub dirty: BTreeSet<u128>,
}

/// What reading an item a record mentions found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stat {
    Found(DirEntry),
    /// No such item (any more), or not in the record's folder now. If it
    /// was deleted, its delete record follows; if it moved, its record of
    /// the move does.
    Gone,
    /// It exists but couldn't be read.
    Unreadable,
    /// A temporary Windows sharing or lock refusal.
    Busy,
}

/// An item to read, with what the store knows that lets it be read from
/// its folder's listing, without opening it (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lookup {
    pub id: FileId,
    /// The folder the record places it in (a listed folder of the tree).
    pub parent: FileId,
    /// Names to look up in `parent`, most likely first: its stored name,
    /// then names that items of `parent` gave up in the same batch (a save
    /// that renames a new file over the old one, or moves the old one
    /// aside first, leaves the new file with the old one's name).
    pub names: Vec<String>,
    /// The most entries `parent` may hold to be listed whole when no name
    /// finds the item; 0: it isn't listed ([`LIST_WHOLE_MAX`]).
    pub list_upto: usize,
    /// `parent`'s listing serves several items of the batch: it's read
    /// first, and finds each of them by ID. Its names are tried only if the
    /// folder outgrew the bound since the store counted it.
    pub listing_first: bool,
}

/// The most entries a folder may hold, per item of a batch read in it, to
/// be listed whole: once per batch, for all of them. One listing call
/// returns a couple of thousand entries, about what one lookup by name
/// costs, and an item with a new name costs up to [`NAMES_MAX`] lookups
/// before it's opened. A lone item first tries its names. Several items
/// are read from the listing alone: a build that writes each output anew
/// next to the old one and deletes that one costs a whole listing per batch
/// rather than eight failed lookups per output (measured on 5,000 outputs
/// in one folder: 9.5 s to follow by names, 0.3 s from shared listings;
/// 5,000 edits there, 0.7 s and 0.2 s). The live listing stops past the
/// bound too (the store's count can be behind). A larger folder's item is opened by ID instead:
/// listing it per batch would cost more than its changes, and that open is
/// brief.
pub const LIST_WHOLE_MAX: usize = 4096;

/// At most this many [`Lookup::names`] are tried: each is one lookup in the
/// folder's index.
const NAMES_MAX: usize = 8;

/// Whether `id` is a stored folder whose contents are listed, i.e. a place
/// in the tree that children can occupy.
fn listed_folder(o: &Ops<'_>, id: u128) -> Result<bool> {
    Ok(o.local_get(id)?.is_some_and(|r| matches!(r.kind, LocalKind::Folder | LocalKind::Root) && r.skip == Skip::None))
}

/// Whether records for children of `id` apply: a [`listed_folder`], and
/// while a scan runs one it has listed already (see the module docs).
fn in_tree(o: &Ops<'_>, id: u128, scanning: bool) -> Result<bool> {
    Ok(listed_folder(o, id)? && !(scanning && o.local_is_queued(id)?))
}

/// What [`reapply_rules`] changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reapplied {
    /// Folders newly excluded: their stored contents were dropped.
    pub excluded: usize,
    /// Folders no longer excluded: queued to be listed.
    pub included: usize,
}

/// Brings a finished scan in line with changed folder rules, by name or by
/// folder ID, without a rescan (`docs/architecture/rules.md`): a folder that is now
/// excluded keeps its own row, marked excluded, and loses what was stored
/// below it; one that no longer is gets unmarked and queued, and the
/// observer lists it at its next catch-up. Database only. Dropping rows is
/// not deletion evidence (synced items there are hidden by planning, whose
/// rules include these). One pass over the stored folders: rule changes are
/// rare. Returns `None` when nothing needed doing (the rules are the ones
/// stored, or there's no finished current scan to adjust).
pub fn reapply_rules(o: &Ops<'_>, rules: &ExcludeSet) -> oneup_store::Result<Option<Reapplied>> {
    let Some(root) = o.local_root()? else { return Ok(None) };
    let fp = rules.fingerprint();
    if root.rules == fp || root.finished_at_ms.is_none() || !o.local_scan_is_current()? {
        return Ok(None);
    }
    let top = root.root_file_id;
    let mut flip = Vec::new();
    o.for_each_local_folder(|id, parent, name, skip| {
        // By ID as well (a drive catalog's vaults and data folders): a
        // folder left out by ID must not come back for its name.
        let want = (parent == Some(top) && oneup_rules::is_engine_dir(name))
            || rules.excludes_folder(name)
            || rules.excludes_folder_id(id);
        match (skip, want) {
            (Skip::None, true) => flip.push((id, true)),
            (Skip::Excluded, false) => flip.push((id, false)),
            _ => {}
        }
    })?;
    let mut done = Reapplied::default();
    for (id, exclude) in flip {
        // Gone already: inside a folder excluded earlier in this loop.
        let Some(row) = o.local_get(id)? else { continue };
        if exclude {
            o.local_remove_children(id)?;
            o.local_set_skip(id, Skip::Excluded)?;
            o.local_dequeue(id)?;
            done.excluded += 1;
        } else if row.skip == Skip::Excluded {
            o.local_set_skip(id, Skip::None)?;
            let depth = o.local_path_of(id)?.map_or(1, |p| p.matches('/').count());
            o.local_enqueue(id, u32::try_from(depth).unwrap_or(u32::MAX))?;
            done.included += 1;
        }
    }
    o.local_set_rules(&fp)?;
    Ok(Some(done))
}

/// `FILE_ATTRIBUTE_PINNED` and `FILE_ATTRIBUTE_UNPINNED`: the only
/// attributes of the scanned folder itself that the tree keeps up to date.
const PIN_MARKS: u32 = 0x0008_0000 | 0x0010_0000;

/// Applies one batch of journal records to the Local tree (see the module
/// docs). Pure apart from `stat`, which reads an item's current metadata,
/// so it can be tested with made-up records.
pub fn apply_records(
    o: &Ops<'_>,
    root_id: u128,
    rules: &ExcludeSet,
    records: &[UsnRecord],
    stat: &mut dyn FnMut(&Lookup) -> Stat,
    ch: &mut Changes,
) -> Result<()> {
    apply(o, Tree { root_id, rules, scanning: false, check_plaintext_writes: true }, records, stat, ch)
}

/// The tree a batch of records is applied to.
#[derive(Clone, Copy)]
pub(crate) struct Tree<'a> {
    pub(crate) root_id: u128,
    pub(crate) rules: &'a ExcludeSet,
    /// A scan is still listing it (see the module docs).
    pub(crate) scanning: bool,
    check_plaintext_writes: bool,
}

#[cfg(windows)]
impl<'a> Tree<'a> {
    pub(crate) fn new(root_id: u128, cfg: &'a crate::Config, scanning: bool) -> Self {
        Self { root_id, rules: &cfg.rules, scanning, check_plaintext_writes: cfg.check_plaintext_writes }
    }
}

fn apply(
    o: &Ops<'_>,
    Tree { root_id, rules, scanning, check_plaintext_writes }: Tree<'_>,
    records: &[UsnRecord],
    stat: &mut dyn FnMut(&Lookup) -> Stat,
    ch: &mut Changes,
) -> Result<()> {
    // Last record per ID, in the order those last records were written:
    // that's each item's most recent known parent, and keeps parents that
    // settled earlier ahead of children that settled later.
    let mut last: HashMap<u128, usize> = HashMap::new();
    for (i, r) in records.iter().enumerate() {
        last.insert(r.file_id.0, i);
    }
    let mut order: Vec<usize> = last.into_values().collect();
    order.sort_unstable();
    let freed = freed_names(o, records)?;
    let busy_retries = o.retry_busy_any()?;
    // Items each folder's listing may serve: the ones read below (all but
    // deletes and the scanned folder itself), counted before any is read.
    let mut to_read: HashMap<u128, usize> = HashMap::new();
    for r in order.iter().map(|&i| &records[i]) {
        if r.file_id.0 != root_id && !r.has(reason::FILE_DELETE) {
            *to_read.entry(r.parent_id.0).or_default() += 1;
        }
    }
    // How large each folder may be to be listed whole, once per batch.
    let mut list_upto: HashMap<u128, usize> = HashMap::new();
    // A write to a file's data: a hash of it made for finding duplicates no
    // longer stands, even if the write kept its size and put its time back.
    let data = reason::DATA_OVERWRITE | reason::DATA_EXTEND | reason::DATA_TRUNCATION;
    let mut written = std::collections::HashSet::new();
    for r in records.iter().filter(|r| r.reason & data != 0) {
        if written.insert(r.file_id.0) {
            o.local_only_hash_forget(r.file_id.0)?;
            o.forget_upload_recheck(r.file_id.0)?;
        }
    }

    for r in order.into_iter().map(|i| &records[i]) {
        let id = r.file_id.0;
        if id == root_id {
            // Renaming or moving the scanned folder doesn't change its
            // contents (it's tracked by ID). Deleting it is not evidence for
            // anything inside: stop and require a rescan.
            if r.has(reason::FILE_DELETE) {
                return Err(Error::NeedsRescan(Rescan::RootGone));
            }
            // Its Files On-Demand marks do count: "Free up space" or "Always
            // keep on this device" on the synced folder itself sets them,
            // and pin rules read them to tell a folder-level request from a
            // file's own. The record carries the attributes as they were
            // when it was written.
            if let Some(mut root) = o.local_get(id)? {
                let marks = (root.attributes & !PIN_MARKS) | (r.attributes & PIN_MARKS);
                if marks != root.attributes {
                    root.attributes = marks;
                    o.local_update(&root)?;
                }
            }
            continue;
        }
        let known = o.local_get(id)?;

        if r.has(reason::FILE_DELETE) {
            if let Some(old) = &known {
                if busy_retries {
                    hint_released_companion(o, old, r.timestamp, true)?;
                }
                ch.dirty.extend(old.parent_id);
                o.local_remove_subtree(id)?;
                ch.deleted += 1;
            }
            // Recorded even if the item already left the tree: with POSIX
            // delete semantics (the default since Windows 10 1809), a file
            // that another program still has open is first moved to the
            // hidden `$Extend\$Deleted` folder, which looks like a move out,
            // and its delete record only follows when the last handle
            // closes. Synced rows outlive Local rows, so the evidence still
            // reaches the item. (`note_local_deleted` ignores IDs no Synced
            // row links.)
            if o.note_local_deleted(id)? {
                ch.evidence += 1;
            }
            continue;
        }

        let parent = r.parent_id.0;
        if !in_tree(o, parent, scanning)? {
            if let Some(old) = known {
                ch.dirty.extend(old.parent_id);
                ch.left += o.local_remove_subtree(id)? as u64;
            }
            continue;
        }
        // Counted once per folder and batch, and never past the bound.
        let sharing = to_read.get(&parent).copied().unwrap_or(1).max(1);
        let upto = match list_upto.get(&parent) {
            Some(&u) => u,
            None => {
                let bound = LIST_WHOLE_MAX.saturating_mul(sharing);
                let u = if o.local_child_count_upto(parent, bound.saturating_add(1))? <= bound { bound } else { 0 };
                list_upto.insert(parent, u);
                u
            }
        };
        let mut names: Vec<String> = known.iter().map(|k| k.name.clone()).collect();
        for n in freed.get(&parent).into_iter().flatten().rev() {
            if names.len() >= NAMES_MAX {
                break;
            }
            if !names.contains(n) {
                names.push(n.clone());
            }
        }
        let listing_first = sharing > 1 && upto > 0;
        let lookup = Lookup { id: r.file_id, parent: r.parent_id, names, list_upto: upto, listing_first };
        let entry = match stat(&lookup) {
            Stat::Found(e) if !e.name.is_empty() => e,
            Stat::Busy => return Err(Error::Busy),
            Stat::Found(_) | Stat::Unreadable => {
                ch.unreadable += 1;
                continue;
            }
            Stat::Gone => continue,
        };
        let row = classify::to_row(&entry, parent, parent == root_id, rules);
        if busy_retries && row.kind == LocalKind::File {
            if r.has(reason::CLOSE) {
                o.retry_busy_hint(oneup_store::retry::BusyTarget::File(oneup_sync::LocalId(id)), unix_ms(r.timestamp))?;
            }
            if row.size == 0 && known.as_ref().is_some_and(|old| old.size > 0) {
                hint_released_companion(o, &row, r.timestamp, false)?;
            }
        }
        if check_plaintext_writes && row.kind == LocalKind::File && written.contains(&id) {
            o.invalidate_same_stamp(id, row.size, row.mtime)?;
        }
        ch.dirty.insert(parent);
        let was_listed = match &known {
            None => {
                ch.created += 1;
                false
            }
            Some(old) => {
                if old.parent_id != row.parent_id {
                    ch.dirty.extend(old.parent_id);
                }
                if *old != row {
                    ch.updated += 1;
                }
                let listed = old.kind == LocalKind::Folder && old.skip == Skip::None;
                if listed && row.skip != Skip::None {
                    // Renamed to an excluded name (or otherwise no longer
                    // listable): its contents leave the tree, no evidence.
                    ch.left += o.local_remove_children(id)? as u64;
                }
                listed
            }
        };
        o.local_update(&row)?;
        let listable = row.kind == LocalKind::Folder && row.skip == Skip::None;
        if scanning && row.kind == LocalKind::Folder && !listable {
            // A queued folder renamed to an excluded name: the scan must not
            // list it.
            o.local_dequeue(id)?;
        }
        if listable && !was_listed {
            o.local_enqueue(id, 1)?;
            ch.folders_queued += 1;
            ch.dirty.insert(id);
        }
    }
    Ok(())
}

fn unix_ms(filetime: i64) -> i64 {
    filetime / 10_000 - 11_644_473_600_000
}

/// Retry from a drained SQLite working file or a removed Access lock file.
/// The executor checks whether the database can actually be transferred.
fn hint_released_companion(o: &Ops<'_>, row: &oneup_store::LocalRow, timestamp: i64, removed: bool) -> Result<()> {
    use oneup_rules::database::Companion;
    use oneup_store::retry::BusyTarget;
    use oneup_sync::LocalId;
    if row.kind != LocalKind::File {
        return Ok(());
    }
    let Some(parent) = row.parent_id else { return Ok(()) };
    let hint = |name: &str| -> Result<()> {
        o.retry_busy_hint(BusyTarget::Place(LocalId(parent), name), unix_ms(timestamp))?;
        Ok(())
    };
    if let Some((Companion::Wal | Companion::Journal, base)) = Companion::of_name(&row.name) {
        hint(base)?;
    } else if removed && let Some((stem, ext)) = row.name.rsplit_once('.') {
        let extensions: &[_] = if ext.eq_ignore_ascii_case("ldb") {
            &["mdb", "mde"]
        } else if ext.eq_ignore_ascii_case("laccdb") {
            &["accdb", "accde"]
        } else {
            &[]
        };
        for extension in extensions {
            hint(&format!("{stem}.{extension}"))?;
        }
    }
    Ok(())
}

/// The stored names that items deleted or renamed in `records` gave up, by
/// folder, in record order: as the store had them before the batch. One
/// indexed lookup per such item.
fn freed_names(o: &Ops<'_>, records: &[UsnRecord]) -> Result<HashMap<u128, Vec<String>>> {
    let mut freed: HashMap<u128, Vec<String>> = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for r in records.iter().filter(|r| r.has(reason::FILE_DELETE) || r.has(reason::RENAME_OLD_NAME)) {
        if !seen.insert(r.file_id.0) {
            continue;
        }
        if let Some(row) = o.local_get(r.file_id.0)?
            && let Some(parent) = row.parent_id
        {
            freed.entry(parent).or_default().push(row.name);
        }
    }
    Ok(freed)
}

/// The most delete records [`SeenDeletes`] keeps (32 bytes each, so at most
/// 8 MiB). Only records of items in the trees are kept, and only until the
/// observer has read past them; past this, the oldest go, and their items
/// are held after a rescan as they would be without the log.
const SEEN_MAX: usize = 1 << 18;
const RECENT_DELETES_MAX: usize = 1 << 15;

/// Delete records of items in the trees, read by the journal watcher ahead
/// of the observer (see the module docs). One per watched root. File IDs
/// belong to the volume, so records from its previous journal are eligible.
#[derive(Debug, Default)]
pub struct SeenDeletes {
    inner: Mutex<VecDeque<Segment>>,
    recent: Mutex<VecDeque<(u64, i64, u128)>>,
}

/// One journal's records, oldest journal first.
#[derive(Debug)]
struct Segment {
    journal_id: u64,
    /// Where the observer has read this journal up to: older records are
    /// its already.
    floor: i64,
    /// (USN of the record, file ID), oldest first.
    ids: VecDeque<(i64, u128)>,
}

impl SeenDeletes {
    pub const fn new() -> Self {
        Self { inner: Mutex::new(VecDeque::new()), recent: Mutex::new(VecDeque::new()) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Segment>> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Keeps recent raw deletes while the worker looks up synced items.
    /// Recovery can still verify them if the worker is delayed or full.
    pub fn capture(&self, journal_id: u64, records: &[UsnRecord]) {
        if records.is_empty() {
            return;
        }
        let mut recent = self.recent.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        recent.extend(records.iter().filter(|r| r.has(reason::FILE_DELETE)).map(|r| (journal_id, r.usn, r.file_id.0)));
        let excess = recent.len().saturating_sub(RECENT_DELETES_MAX);
        recent.drain(..excess);
    }

    /// Records that journal `journal_id` holds a delete record for `id` at
    /// `usn`. A record the observer has read past already (a watcher's read
    /// that lost the race with the observer) is refused.
    pub fn saw(&self, journal_id: u64, usn: i64, id: u128) {
        let mut s = self.lock();
        let seg = segment(&mut s, journal_id);
        if usn < seg.floor {
            return;
        }
        seg.ids.push_back((usn, id));
        // Past the bound, the oldest go first.
        let mut total: usize = s.iter().map(|g| g.ids.len()).sum();
        while total > SEEN_MAX {
            let Some(oldest) = s.front_mut() else { break };
            if oldest.ids.pop_front().is_none() && s.len() > 1 {
                s.pop_front();
                continue;
            }
            total -= 1;
        }
    }

    /// Forgets journal `journal_id`'s records before `cursor`, and refuses
    /// them from now on: the observer has read them.
    pub fn trim(&self, journal_id: u64, cursor: i64) {
        let mut s = self.lock();
        let seg = segment(&mut s, journal_id);
        seg.floor = seg.floor.max(cursor);
        while seg.ids.front().is_some_and(|&(usn, _)| usn < seg.floor) {
            seg.ids.pop_front();
        }
        self.recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|&(id, usn, _)| id != journal_id || usn >= seg.floor);
    }

    /// Every record held, keyed by journal, USN, and file ID.
    pub fn pending(&self) -> Vec<(u64, i64, u128)> {
        let s = self.lock();
        let mut pending: Vec<_> =
            s.iter().flat_map(|g| g.ids.iter().map(|&(usn, id)| (g.journal_id, usn, id))).collect();
        pending.extend(self.recent.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().copied());
        pending.sort_unstable();
        pending.dedup();
        pending
    }

    /// Forgets `done` (from [`SeenDeletes::pending`]) once acted on, and
    /// whatever came before them in their journals; what the watcher added
    /// since stays. The floors stay too, so a late read of the same records
    /// is still refused.
    pub fn acknowledge(&self, done: &[(u64, i64, u128)]) {
        let mut s = self.lock();
        let mut last_by_journal = HashMap::<u64, i64>::new();
        for &(id, usn, _) in done {
            let last = last_by_journal.entry(id).or_insert(usn);
            *last = (*last).max(usn);
        }
        for g in s.iter_mut() {
            let Some(&last) = last_by_journal.get(&g.journal_id) else { continue };
            while g.ids.front().is_some_and(|&(usn, _)| usn <= last) {
                g.ids.pop_front();
            }
        }
        self.recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|&(id, usn, _)| last_by_journal.get(&id).is_none_or(|&last| usn > last));
    }

    /// The IDs held from journal `journal_id`.
    pub fn ids(&self, journal_id: u64) -> Vec<u128> {
        let s = self.lock();
        s.iter().filter(|g| g.journal_id == journal_id).flat_map(|g| g.ids.iter().map(|&(_, id)| id)).collect()
    }

    pub fn len(&self) -> usize {
        self.lock().iter().map(|g| g.ids.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0 && self.recent.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty()
    }
}

/// Journal `journal_id`'s segment, made (as the newest) if there's none.
/// Journals are replaced rarely; a handful of segments at most.
fn segment(s: &mut VecDeque<Segment>, journal_id: u64) -> &mut Segment {
    let i = match s.iter().position(|g| g.journal_id == journal_id) {
        Some(i) => i,
        None => {
            s.push_back(Segment { journal_id, floor: 0, ids: VecDeque::new() });
            s.len() - 1
        }
    };
    &mut s[i]
}

/// Keeps, in `seen`, the delete records among `records` (journal
/// `journal_id`) of items in the Local or the Synced tree: evidence is only
/// ever recorded for Synced items, but an item just uploaded is in the
/// Local tree before its Synced row is written. One indexed lookup or two
/// per delete record, in one read. Returns how many were kept.
pub fn remember_deletes(
    store: &Store,
    seen: &SeenDeletes,
    journal_id: u64,
    records: &[UsnRecord],
) -> oneup_store::Result<usize> {
    let deletes: Vec<&UsnRecord> = records.iter().filter(|r| r.has(reason::FILE_DELETE)).collect();
    if deletes.is_empty() {
        return Ok(0);
    }
    let known = store.read(|o| {
        let mut keep = Vec::new();
        for r in deletes {
            let id = r.file_id.0;
            if o.synced_by_local(id)?.is_some() || o.local_get(id)?.is_some() {
                keep.push((r.usn, id));
            }
        }
        Ok(keep)
    })?;
    for &(usn, id) in &known {
        seen.saw(journal_id, usn, id);
    }
    Ok(known.len())
}

/// After a rescan: notes deletion evidence for the items `seen` holds delete
/// records of and that the rescan didn't find, then forgets those records
/// (kept if the write fails, for the next rescan). An item it found is left
/// alone: it's there. Only Synced items get evidence
/// (`Ops::note_local_deleted`). Returns how many did.
pub fn note_seen_deletes(store: &mut Store, seen: &SeenDeletes) -> oneup_store::Result<u64> {
    let Some(root) = store.read(|o| o.local_root())? else { return Ok(0) };
    let mut pending = seen.pending();
    if let Some((journal, cursor)) = root.journal {
        // The watcher can read beyond what the rescan replayed. Keep those
        // records for the observer or the next recovery.
        pending.retain(|&(id, usn, _)| id != journal || usn < cursor);
    }
    if pending.is_empty() {
        return Ok(0);
    }
    let noted = store.write(|o| {
        let mut noted = 0;
        for &(_, _, id) in &pending {
            // The root's own delete record isn't evidence for anything
            // (a rescan wouldn't have opened without it anyway).
            if id != root.root_file_id && o.local_get(id)?.is_none() && o.note_local_deleted(id)? {
                noted += 1;
            }
        }
        Ok(noted)
    })?;
    seen.acknowledge(&pending);
    Ok(noted)
}

#[cfg(windows)]
pub use driver::Observer;
#[cfg(windows)]
pub use driver::{JournalFeed, JournalPump, JournalTail, Tailed};
#[cfg(windows)]
pub(crate) use driver::{Reader, apply_pumped};

#[cfg(windows)]
mod driver {
    use std::collections::VecDeque;
    use std::path::Path;

    use oneup_ntfs::FileId;
    use oneup_ntfs::dirent::DirEntry;
    use oneup_ntfs::record::UsnRecord;
    use oneup_ntfs::win::{self, Volume};
    use oneup_store::{LocalRoot, Store};

    use super::{Changes, Error, Lookup, Rescan, Result, Stat, Tree, apply};
    use crate::classify;
    use crate::scan::{Config, Progress, list_queued};
    use std::collections::HashMap;

    /// A journal position, read from and applied to a tree: the observer's,
    /// and a scan's that follows the journal ([`crate::Scan::follow_journal`]).
    pub(crate) struct Reader {
        pub(crate) journal_id: u64,
        pub(crate) cursor: i64,
        /// Journal read buffer. 64 KiB holds several hundred records.
        jbuf: Vec<u8>,
    }

    impl Reader {
        pub(crate) fn new((journal_id, cursor): (u64, i64)) -> Self {
            Self { journal_id, cursor, jbuf: vec![0u8; 64 * 1024] }
        }

        /// Where the journal ends now. A rescan is needed if it was replaced
        /// or no longer reaches back to the position.
        pub(crate) fn end(&self, volume: &Volume) -> Result<i64> {
            let j = volume.query_journal()?;
            if j.journal_id != self.journal_id || self.cursor > j.next_usn {
                return Err(Error::NeedsRescan(Rescan::JournalReplaced));
            }
            if self.cursor < oldest(&j) {
                return Err(Error::NeedsRescan(Rescan::JournalWrapped));
            }
            Ok(j.next_usn)
        }

        /// Reads one batch from the position and applies it to `tree` in
        /// `store`, in one transaction with the new position. Returns `false`
        /// when there was nothing more to read.
        pub(crate) fn apply_next(
            &mut self,
            store: &mut Store,
            volume: &Volume,
            tree: Tree<'_>,
            buf: &mut [u8],
            ch: &mut Changes,
        ) -> Result<bool> {
            let (next, records) = match volume.read_journal(self.journal_id, self.cursor, false, &mut self.jbuf) {
                Ok((next, recs)) => (next, recs.collect::<std::result::Result<Vec<UsnRecord>, _>>()?),
                // A read can fail because the journal wrapped or was reset
                // meanwhile; say so rather than just failing.
                Err(e) => {
                    self.end(volume)?;
                    return Err(e.into());
                }
            };
            if next <= self.cursor {
                return Ok(false);
            }
            self.apply_batch(store, volume, tree, buf, ch, &records, next)?;
            Ok(true)
        }

        /// Applies `records`, read up to `next`, to `tree` in `store`, in one
        /// transaction with the new position.
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn apply_batch(
            &mut self,
            store: &mut Store,
            volume: &Volume,
            tree: Tree<'_>,
            buf: &mut [u8],
            ch: &mut Changes,
            records: &[UsnRecord],
            next: i64,
        ) -> Result<()> {
            ch.records += records.len() as u64;
            // Whole listings, per folder, for this batch only.
            let mut listings: HashMap<u128, Option<Vec<DirEntry>>> = HashMap::new();
            let mut stat = |l: &Lookup| read_item(volume, l, &mut listings, buf);
            store.try_write(|o| {
                apply(o, tree, records, &mut stat, ch)?;
                o.local_set_journal_cursor(next)?;
                Ok::<_, Error>(())
            })?;
            self.cursor = next;
            Ok(())
        }
    }

    /// How long a [`JournalPump`]'s thread waits after a read found no new
    /// record. It reads without blocking: a read that blocks in the kernel
    /// waits for the next record however long that takes (its time limit
    /// doesn't apply when none comes, measured), holding the volume open
    /// after its pump is gone. Dropping the pump wakes the thread at once.
    const PUMP_IDLE: std::time::Duration = std::time::Duration::from_secs(1);

    /// The longest an observer's catch-up from a [`JournalPump`] waits for
    /// the pump to read up to the journal's end.
    const PUMP_CATCH_UP: std::time::Duration = std::time::Duration::from_secs(10);

    /// The most records a scan or an observer applies in one transaction
    /// from a [`JournalPump`].
    const PUMP_CHUNK: usize = 4096;

    /// Some records of a [`JournalPump`]: where they start, and the
    /// position after them.
    pub(crate) struct Pumped {
        pub(crate) records: Vec<UsnRecord>,
        journal_id: u64,
        pub(crate) start: i64,
        pub(crate) next: i64,
    }

    /// What a [`JournalPump`]'s thread has read and its owner not yet taken.
    struct Queue {
        records: VecDeque<UsnRecord>,
        journal_id: u64,
        /// The position of the first queued record (of the next read's,
        /// when none is queued).
        start: i64,
        /// The position after the last queued record.
        next: i64,
        /// Direct replay can commit past the watcher without a contiguous queue.
        applied: Option<(u64, i64)>,
        /// Records were lost: the journal turned over before they were read,
        /// or was replaced.
        lost: bool,
        /// The thread couldn't read on.
        failed: Option<win::Error>,
        /// The pump was dropped: the thread ends.
        closed: bool,
    }

    type Shared = std::sync::Arc<(std::sync::Mutex<Queue>, std::sync::Condvar)>;

    /// Reads a volume's change journal on a thread of its own, from a
    /// position on, as its records are written, and queues them until a scan
    /// or an observer applies them ([`crate::Scan::follow_pumped`],
    /// [`Observer::catch_up_pumped`]), which must have their position where
    /// the pump started. Applying waits for a scan's steps (a minute or more
    /// each on a large catalog) or a compaction, while a burst of changes (a
    /// Python environment being installed: 300,000 records in a minute,
    /// measured) can turn a 32 MiB journal over in about that long. Reading
    /// keeps up with any such burst. Every read goes to one queue of
    /// records (a blocking read returns as soon as one exists, so reads are
    /// often small), capped at the number the owner gives (about 100 bytes
    /// of memory each), past which the thread waits for room. Journal loss
    /// shows only as the thread finding records gone, or its failing as an
    /// error, both reported before anything more is applied. Dropped, the
    /// pump's thread ends at once.
    pub struct JournalPump {
        shared: Shared,
        thread: Option<std::thread::JoinHandle<()>>,
        high_water: Option<usize>,
    }

    /// Publishes records from the agent's existing blocking journal watcher.
    pub struct JournalFeed {
        shared: std::sync::Weak<(std::sync::Mutex<Queue>, std::sync::Condvar)>,
        max_records: usize,
    }

    impl Drop for JournalFeed {
        fn drop(&mut self) {
            if let Some(shared) = self.shared.upgrade() {
                let (lock, wake) = &*shared;
                lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).closed = true;
                wake.notify_all();
            }
        }
    }

    impl JournalFeed {
        /// Keeps the newest contiguous records. The watcher must keep going
        /// even when sync has no room for older records.
        pub fn publish(&self, read: &Tailed) {
            let Some(shared) = self.shared.upgrade() else { return };
            let (lock, wake) = &*shared;
            let mut q = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let from = read.start;
            if read.lost || (q.journal_id, q.next) != from {
                q.records.clear();
                (q.journal_id, q.start) = from;
            }
            let floor = q.applied.filter(|&(id, _)| id == from.0).map_or(q.start, |(_, cursor)| cursor);
            let unapplied = &read.records[read.records.partition_point(|r| r.usn < floor)..];
            let skip = unapplied.len().saturating_sub(self.max_records);
            let incoming = &unapplied[skip..];
            let excess = (q.records.len() + incoming.len()).saturating_sub(self.max_records);
            q.records.drain(..excess);
            q.records.extend(incoming.iter().cloned());
            q.next = read.end;
            if excess > 0 || skip > 0 {
                q.start = q.records.front().map_or(q.next, |r| r.usn);
            }
            q.start = q.start.max(floor.min(q.next));
            wake.notify_all();
        }
    }

    impl Drop for JournalPump {
        fn drop(&mut self) {
            self.queue().closed = true;
            self.shared.1.notify_all();
        }
    }

    impl JournalPump {
        /// A bounded backlog fed by the existing watcher, without a second
        /// reader or a timer. A missed range is detectable at replay.
        pub fn live(max_records: usize) -> (Self, JournalFeed) {
            let shared = Self::queue_at((0, 0));
            let max_records = max_records.max(1);
            let feed = JournalFeed { shared: std::sync::Arc::downgrade(&shared), max_records };
            (Self { shared, thread: None, high_water: Some(max_records.div_ceil(2)) }, feed)
        }

        /// Leave half the live buffer available while operations already under way settle.
        pub fn needs_replay(&self) -> bool {
            self.high_water.is_some_and(|limit| self.waiting() >= limit)
        }

        /// Bounds the queue by the configured database cache. A record
        /// takes about 100 bytes, including its place in the queue.
        pub fn records_for_cache(cache_kib: u32) -> usize {
            (cache_kib as usize * 1024 / 100).clamp(1 << 18, 1 << 22)
        }

        /// Starts reading at `from`, on the volume holding `path`, queueing
        /// at most `max_records`. `NeedsRescan` if the journal no longer
        /// reaches back that far, or was replaced.
        pub fn start(path: &Path, from: (u64, i64), max_records: usize) -> Result<Self> {
            let mut tail = JournalTail::open(path, Some(from))?;
            let at = tail.position();
            if at.0 != from.0 {
                return Err(Error::NeedsRescan(Rescan::JournalReplaced));
            }
            if at.1 != from.1 {
                return Err(Error::NeedsRescan(Rescan::JournalWrapped));
            }
            let shared = Self::queue_at(from);
            let theirs = std::sync::Arc::clone(&shared);
            let max_records = max_records.max(PUMP_CHUNK);
            let thread = std::thread::Builder::new()
                .name("journal-pump".into())
                .spawn(move || pump(&theirs, &mut tail, max_records))
                .map_err(Error::Thread)?;
            Ok(Self { shared, thread: Some(thread), high_water: None })
        }

        fn queue_at(from: (u64, i64)) -> Shared {
            let queue = Queue {
                records: VecDeque::new(),
                journal_id: from.0,
                start: from.1,
                next: from.1,
                applied: None,
                lost: false,
                failed: None,
                closed: false,
            };
            std::sync::Arc::new((std::sync::Mutex::new(queue), std::sync::Condvar::new()))
        }

        /// A direct journal read or recovery may have applied part of the
        /// backlog already. Leave just the records from its committed cursor.
        fn align(&self, (id, cursor): (u64, i64)) -> bool {
            let mut q = self.queue();
            if id != q.journal_id || !(q.start..=q.next).contains(&cursor) {
                return false;
            }
            while q.records.front().is_some_and(|r| r.usn < cursor) {
                q.records.pop_front();
            }
            q.start = cursor;
            // A burst's queue gives its memory back once applied.
            if q.records.is_empty() && q.records.capacity() > 4 * PUMP_CHUNK {
                q.records.shrink_to(PUMP_CHUNK);
            }
            self.shared.1.notify_all();
            true
        }

        fn acknowledge_direct(&self, (id, cursor): (u64, i64), previous_feed: u64) {
            let mut q = self.queue();
            q.applied = Some((id, cursor));
            if q.journal_id == id {
                while q.records.front().is_some_and(|r| r.usn < cursor) {
                    q.records.pop_front();
                }
                q.start = q.start.max(cursor.min(q.next));
            } else if q.journal_id == previous_feed {
                // This was already a different journal when direct replay
                // began. Windows just confirmed that the observer's ID is current.
                q.records.clear();
                q.start = q.next;
            }
        }

        /// Whether the thread lost records or stopped: reported before
        /// anything more is applied, whatever is still queued.
        fn check(&self) -> Result<()> {
            let mut q = self.queue();
            if q.lost {
                return Err(Error::NeedsRescan(Rescan::JournalWrapped));
            }
            if let Some(e) = q.failed.take() {
                q.lost = true;
                return Err(e.into());
            }
            if self.thread.as_ref().is_some_and(std::thread::JoinHandle::is_finished) {
                q.lost = true;
                return Err(Error::Thread(std::io::Error::other("the change journal's reader stopped")));
            }
            Ok(())
        }

        /// Waits until the thread has read the journal up to `usn` (its end
        /// when asked, say), lost records or failed, for at most `limit`.
        /// Wakes the thread if it's idle.
        pub fn read_up_to(&self, usn: i64, limit: std::time::Duration) {
            let deadline = std::time::Instant::now() + limit;
            let mut q = self.queue();
            self.shared.1.notify_all();
            while !q.closed
                && q.next < usn
                && !q.lost
                && q.failed.is_none()
                && !self.thread.as_ref().is_some_and(std::thread::JoinHandle::is_finished)
            {
                let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else { break };
                q = self.shared.1.wait_timeout(q, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
            }
        }

        /// How many records are read and not yet applied.
        pub fn waiting(&self) -> usize {
            self.queue().records.len()
        }

        fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
            self.shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        /// Copies up to `max` records from the queue. Keep them until their
        /// cursor is committed. SQLite or a file lookup can fail while the
        /// volume no longer has the records.
        fn peek(&self, max: usize, through: Option<i64>) -> Result<Option<Pumped>> {
            self.check()?;
            let q = self.queue();
            if through.is_some_and(|target| q.start > target) {
                return Err(Error::NeedsRescan(Rescan::JournalWrapped));
            }
            if q.records.is_empty() && q.start == q.next {
                return Ok(None);
            }
            let end = through.map_or(q.next, |target| q.next.min(target));
            if end <= q.start {
                return Ok(None);
            }
            let n = q.records.partition_point(|r| r.usn < end).min(max.max(1));
            let records = q.records.iter().take(n).cloned().collect();
            let journal_id = q.journal_id;
            let start = q.start;
            // Records follow each other: the position after these is where
            // the next one starts.
            let next = q.records.get(n).map_or(end, |r| r.usn.min(end));
            Ok(Some(Pumped { records, journal_id, start, next }))
        }
    }

    /// A [`JournalPump`]'s thread: reads until the pump is dropped or a
    /// read fails, waiting [`PUMP_IDLE`] when there's nothing new and for
    /// room when the queue is full.
    fn pump(shared: &Shared, tail: &mut JournalTail, max_records: usize) {
        let (lock, wake) = &**shared;
        let lock_queue = || lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            {
                let mut q = lock_queue();
                while q.records.len() >= max_records && !q.closed {
                    q = wake.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if q.closed {
                    return;
                }
            }
            let read = tail.next(false);
            let mut q = lock_queue();
            match read {
                Ok(t) => {
                    if t.lost {
                        q.lost = true;
                        wake.notify_all();
                        return;
                    }
                    let idle = t.records.is_empty();
                    q.records.extend(t.records);
                    q.next = tail.position().1;
                    // For an owner waiting until it has read far enough.
                    wake.notify_all();
                    if idle && !q.closed {
                        drop(wake.wait_timeout(q, PUMP_IDLE).unwrap_or_else(std::sync::PoisonError::into_inner));
                    }
                }
                Err(e) => {
                    q.failed = Some(e);
                    wake.notify_all();
                    return;
                }
            }
        }
    }

    /// Applies, from `pump`, at most the records queued when it's called
    /// (so a drive that stays busy can't keep the caller here), in chunks of
    /// [`PUMP_CHUNK`], each in one transaction with the new position, and
    /// `after_each` after each. The pump must have started where `reader`
    /// is, and every chunk must start there too.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_pumped(
        pump: &JournalPump,
        reader: &mut Reader,
        store: &mut Store,
        volume: &Volume,
        tree: Tree<'_>,
        buf: &mut [u8],
        ch: &mut Changes,
        keep_going: &impl Fn() -> bool,
        through: Option<i64>,
        mut after_each: impl FnMut(&mut Store, &mut [u8]) -> Result<()>,
    ) -> Result<()> {
        pump.check()?;
        let mut budget = pump.waiting().max(1);
        while budget > 0 && through.is_none_or(|end| reader.cursor < end) && keep_going() {
            let Some(batch) = pump.peek(budget.min(PUMP_CHUNK), through)? else { break };
            if batch.journal_id != reader.journal_id {
                return Err(Error::NeedsRescan(Rescan::JournalReplaced));
            }
            if batch.start != reader.cursor {
                // Not where this tree is: what lies between would be missed.
                return Err(Error::NeedsRescan(Rescan::JournalWrapped));
            }
            budget = budget.saturating_sub(batch.records.len());
            let empty = batch.records.is_empty();
            reader.apply_batch(store, volume, tree, buf, ch, &batch.records, batch.next)?;
            // The live feed may have already moved past this batch. In
            // that case leave its newer records untouched.
            pump.align((batch.journal_id, batch.next));
            ch.dirty.clear();
            after_each(store, buf)?;
            if empty {
                break;
            }
        }
        Ok(())
    }

    /// Brings a finished scan up to date from the change journal.
    pub struct Observer {
        store: Store,
        volume: Volume,
        cfg: Config,
        root: LocalRoot,
        reader: Reader,
        /// Directory-listing buffer (for folders entering the tree).
        buf: Vec<u8>,
        progress: Progress,
    }

    impl Observer {
        /// Checks that the stored scan can be continued from the journal:
        /// finished, current, made with `cfg`'s rules, and of the same
        /// folder (identity: volume serial + root file ID).
        pub fn open(store: Store, cfg: Config) -> Result<Self> {
            // As for the scan: otherwise Windows disguises placeholders.
            oneup_cfapi::expose_placeholders().map_err(crate::scan::Error::from)?;
            let root = store.read(|o| o.local_root())?.ok_or(Error::NeedsRescan(Rescan::NoScan))?;
            if root.finished_at_ms.is_none() {
                return Err(Error::NeedsRescan(Rescan::ScanUnfinished));
            }
            if !store.read(|o| o.local_scan_is_current())? {
                return Err(Error::NeedsRescan(Rescan::OlderScanner));
            }
            if root.rules != cfg.rules.fingerprint() {
                return Err(Error::NeedsRescan(Rescan::RulesChanged));
            }
            let bookmark = root.journal.ok_or(Error::NeedsRescan(Rescan::NoJournal))?;
            // The folder may have been renamed since (it's tracked by ID), but
            // its volume is found through the stored path.
            let volume = Volume::open_containing(Path::new(&root.path)).map_err(root_lookup_error)?;
            let (serial, id) = volume
                .open_dir_by_id(FileId(root.root_file_id))
                .and_then(|h| win::file_id(&h))
                .map_err(root_lookup_error)?;
            if serial != root.volume_serial || id.0 != root.root_file_id {
                return Err(Error::NeedsRescan(Rescan::RootGone));
            }
            Ok(Self {
                store,
                volume,
                buf: vec![0u8; cfg.buffer_bytes.max(4096)],
                cfg,
                root,
                reader: Reader::new(bookmark),
                progress: Progress::default(),
            })
        }

        /// Applies everything the journal recorded up to now, then lists
        /// the folders that entered the tree. Returns what changed.
        pub fn catch_up(&mut self) -> Result<Changes> {
            self.catch_up_with(|| true, true)
        }

        /// Apply journal changes to a search catalog without accumulating its dirty folders.
        pub fn catch_up_while(&mut self, keep_going: impl Fn() -> bool) -> Result<Changes> {
            self.catch_up_with(keep_going, false)
        }

        /// Applies what `pump` has read (started at this observer's
        /// position), up to the journal's end as it is when called, without
        /// reading the journal itself: a catch-up after a long stop, such as
        /// a compaction, whose records the journal may no longer hold. Then
        /// lists the folders that entered the tree.
        pub fn catch_up_pumped(&mut self, pump: &JournalPump, keep_going: impl Fn() -> bool) -> Result<Changes> {
            self.drain_queue(&keep_going)?;
            // Up to the journal's end as it is now, as `catch_up` reads:
            // the pump reads on its own time, and may not have yet.
            let end = self.volume.query_journal()?.next_usn;
            pump.read_up_to(end, PUMP_CATCH_UP);
            self.apply_queued(pump, end, &keep_going)
        }

        /// Replays the live backlog through a fixed position. If the watcher
        /// fell behind or evicted records, the journal itself may still have
        /// the gap. Only an actual gap there requires rebuilding the tree.
        pub fn catch_up_live(&mut self, pump: &JournalPump) -> Result<()> {
            if pump.align(self.position()) {
                match self.finish_recovery(pump) {
                    Ok(()) => return Ok(()),
                    Err(Error::NeedsRescan(Rescan::JournalWrapped | Rescan::JournalReplaced) | Error::Thread(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            let previous_feed = pump.queue().journal_id;
            self.catch_up_while(|| true)?;
            pump.acknowledge_direct(self.position(), previous_feed);
            Ok(())
        }

        /// Covers a fixed end position before the sync engine can use the
        /// recovered tree. Drain a full queue before waiting for the reader.
        pub fn finish_recovery(&mut self, pump: &JournalPump) -> Result<()> {
            let journal = self.volume.query_journal()?;
            if journal.journal_id != self.reader.journal_id || self.reader.cursor > journal.next_usn {
                return Err(Error::NeedsRescan(Rescan::JournalReplaced));
            }
            self.drain_queue(&|| true)?;
            while self.reader.cursor < journal.next_usn {
                let before = self.reader.cursor;
                self.apply_queued(pump, journal.next_usn, &|| true)?;
                if self.reader.cursor == before {
                    pump.read_up_to(journal.next_usn, PUMP_CATCH_UP);
                    self.apply_queued(pump, journal.next_usn, &|| true)?;
                    if self.reader.cursor == before {
                        return Err(Error::Thread(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "the change journal's reader did not catch up",
                        )));
                    }
                }
            }
            pump.check()
        }

        fn apply_queued(&mut self, pump: &JournalPump, end: i64, keep_going: &impl Fn() -> bool) -> Result<Changes> {
            let mut ch = Changes::default();
            let tree = Tree::new(self.root.root_file_id, &self.cfg, false);
            let (volume, cfg, progress) = (&self.volume, &self.cfg, &self.progress);
            apply_pumped(
                pump,
                &mut self.reader,
                &mut self.store,
                volume,
                tree,
                &mut self.buf,
                &mut ch,
                keep_going,
                Some(end),
                |store, buf| {
                    // Folders that entered the tree, listed as a catch-up does.
                    while keep_going() && list_queued(store, volume, cfg, buf, progress)? > 0 {}
                    Ok(())
                },
            )?;
            Ok(ch)
        }

        fn catch_up_with(&mut self, keep_going: impl Fn() -> bool, retain_dirty: bool) -> Result<Changes> {
            let mut ch = Changes::default();
            self.drain_queue(&keep_going)?;
            if !keep_going() {
                return Ok(ch);
            }
            let target = self.reader.end(&self.volume)?;
            while self.reader.cursor < target && keep_going() {
                let by_id = self.volume.opened_by_id();
                let tree = Tree::new(self.root.root_file_id, &self.cfg, false);
                if !self.reader.apply_next(&mut self.store, &self.volume, tree, &mut self.buf, &mut ch)? {
                    break;
                }
                ch.opened_by_id += self.volume.opened_by_id() - by_id;
                if !retain_dirty {
                    ch.dirty.clear();
                }
                self.drain_queue(&keep_going)?;
            }
            tracing::debug!(records = ch.records, dirty = ch.dirty.len(), "local tree caught up");
            Ok(ch)
        }

        fn drain_queue(&mut self, keep_going: &impl Fn() -> bool) -> Result<()> {
            while keep_going()
                && list_queued(&mut self.store, &self.volume, &self.cfg, &mut self.buf, &self.progress)? > 0
            {
            }
            Ok(())
        }

        /// The journal (id, USN) the tree is current up to.
        pub fn position(&self) -> (u64, i64) {
            (self.reader.journal_id, self.reader.cursor)
        }

        pub fn store(&self) -> &Store {
            &self.store
        }

        /// For the executor, which records what it did in the same store.
        pub fn store_mut(&mut self) -> &mut Store {
            &mut self.store
        }

        pub fn into_store(self) -> Store {
            self.store
        }
    }

    fn root_lookup_error(error: win::Error) -> Error {
        if error.is_busy() { Error::Busy } else { Error::NeedsRescan(Rescan::RootGone) }
    }

    /// Reads a volume's change journal record by record from a position
    /// on, for the agent's journal watcher. It never skips ahead by choice.
    /// When the journal wrapped past its position anyway (the disk wrote
    /// faster than it read), it goes on from the oldest record still kept;
    /// when the journal was replaced, from the new journal's start. Either
    /// way it says so ([`Tailed::lost`]): what was lost is held, as after
    /// any journal loss.
    #[derive(Debug)]
    pub struct JournalTail {
        volume: Volume,
        journal_id: u64,
        cursor: i64,
        /// 64 KiB holds several hundred records.
        buf: Vec<u8>,
    }

    /// One read of a [`JournalTail`].
    #[derive(Debug, Default)]
    pub struct Tailed {
        /// Journal ID and the position this batch was actually read from,
        /// including when the reader had to resume at the oldest record.
        pub start: (u64, i64),
        /// Position immediately after the batch, in the same journal.
        pub end: i64,
        pub records: Vec<UsnRecord>,
        /// Records were lost before these (the journal wrapped past the
        /// position, or was replaced).
        pub lost: bool,
    }

    impl JournalTail {
        /// Opens the journal of the volume holding `path` at `from` (a
        /// journal ID and position, e.g. the observer's), or at the oldest
        /// record kept if the journal no longer reaches back that far or
        /// was replaced since. Without `from`, at its end.
        pub fn open(path: &Path, from: Option<(u64, i64)>) -> win::Result<Self> {
            Self::on_volume(Volume::open_containing(path)?, from)
        }

        /// Binds a watcher reopening by mount path to the verified volume.
        pub fn open_on_volume(path: &Path, from: Option<(u64, i64)>, serial: u64) -> Result<Self> {
            let volume = Volume::open_containing(path)?;
            if volume.serial()? != serial {
                return Err(Error::NeedsRescan(Rescan::RootGone));
            }
            Ok(Self::on_volume(volume, from)?)
        }

        fn on_volume(volume: Volume, from: Option<(u64, i64)>) -> win::Result<Self> {
            let j = volume.query_journal()?;
            let cursor = match from {
                Some((id, usn)) if id == j.journal_id => usn.clamp(oldest(&j), j.next_usn),
                // The journal was replaced since: all of the new one.
                Some(_) => oldest(&j),
                None => j.next_usn,
            };
            Ok(Self { volume, journal_id: j.journal_id, cursor, buf: vec![0u8; 64 * 1024] })
        }

        /// The journal and position the next read starts from.
        pub fn position(&self) -> (u64, i64) {
            (self.journal_id, self.cursor)
        }

        /// How many bytes of records are waiting to be read.
        pub fn behind(&self) -> win::Result<i64> {
            Ok(self.volume.query_journal()?.next_usn.saturating_sub(self.cursor))
        }

        /// The next records, up to a buffer's worth. With `wait`, blocks in
        /// the kernel until there's at least one.
        pub fn next(&mut self, wait: bool) -> win::Result<Tailed> {
            // Checked first as well: a read from before the oldest record
            // fails, but one from position 0 reads from the start silently.
            let j = self.volume.query_journal()?;
            let mut lost = false;
            if j.journal_id != self.journal_id || self.cursor < oldest(&j) || self.cursor > j.next_usn {
                (self.journal_id, self.cursor, lost) = (j.journal_id, oldest(&j), true);
            }
            let mut retried = false;
            let (next, records) = loop {
                match self.volume.read_journal(self.journal_id, self.cursor, wait, &mut self.buf) {
                    // A record that doesn't parse stops the read (and the
                    // position) there, as it does the observer's.
                    Ok((next, records)) => {
                        let records = records.collect::<std::result::Result<Vec<_>, _>>()?;
                        break (next, records);
                    }
                    // Wrapped or replaced meanwhile (a wait can be long):
                    // once more from the oldest record. Anything else, or a
                    // second failure, is the caller's.
                    Err(e) => {
                        let j = self.volume.query_journal()?;
                        if retried
                            || (j.journal_id == self.journal_id && (oldest(&j)..=j.next_usn).contains(&self.cursor))
                        {
                            return Err(e);
                        }
                        (self.journal_id, self.cursor, lost, retried) = (j.journal_id, oldest(&j), true, true);
                    }
                }
            };
            let start = self.position();
            self.cursor = self.cursor.max(next);
            Ok(Tailed { records, lost, start, end: self.cursor })
        }
    }

    fn oldest(j: &win::JournalInfo) -> i64 {
        j.first_usn.max(j.lowest_valid_usn)
    }

    /// Reads the item `l` names from its folder's listing, so the item
    /// itself is never opened: while a file is open, some programs can't
    /// save it by renaming another file over it (`win::Volume`'s docs).
    /// First its likely names, each one lookup in the folder's index
    /// (`Volume::listed_in`), then the whole listing of a small folder
    /// (once per batch, in `listings`). Only an item with a new name in a
    /// large folder is opened, by ID: nothing else tells its name.
    fn read_item(
        volume: &Volume,
        l: &Lookup,
        listings: &mut HashMap<u128, Option<Vec<DirEntry>>>,
        buf: &mut [u8],
    ) -> Stat {
        if l.listing_first
            && let Some(read) = from_listing(volume, l, listings, buf)
        {
            return read;
        }
        for name in &l.names {
            match volume.listed_in(l.parent, name, l.id) {
                Ok(Some(e)) => return Stat::Found(e),
                Ok(None) => {}
                // The folder itself went: so did the item, from there.
                Err(e) if e.is_not_found() => return Stat::Gone,
                Err(e) if e.is_busy() => return Stat::Busy,
                Err(e) => {
                    tracing::debug!(error = %e, "a changed item's folder could not be read");
                    return Stat::Unreadable;
                }
            }
        }
        if !l.listing_first
            && let Some(read) = from_listing(volume, l, listings, buf)
        {
            return read;
        }
        // Only if it's still in the record's folder: one that moved since
        // has a later record, which places it; stored here, it would be
        // planned in the wrong folder meanwhile.
        match volume.stat_in(l.id, l.parent) {
            Ok(Some(e)) => as_listed(volume, l.parent, e),
            Ok(None) => Stat::Gone,
            Err(e) if e.is_busy() => Stat::Busy,
            Err(e) => {
                tracing::debug!(error = %e, "changed item could not be read");
                Stat::Unreadable
            }
        }
    }

    /// The item as `l.parent`'s whole listing has it, listed once per batch
    /// (in `listings`); `None` when the folder isn't to be listed, or its
    /// listing stopped past `l.list_upto` entries: the store's count can be
    /// behind the folder (filled since), and the folder then counts as large
    /// for the rest of the batch.
    fn from_listing(
        volume: &Volume,
        l: &Lookup,
        listings: &mut HashMap<u128, Option<Vec<DirEntry>>>,
        buf: &mut [u8],
    ) -> Option<Stat> {
        if l.list_upto == 0 {
            return None;
        }
        let listed = match listings.entry(l.parent.0) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut out = Vec::new();
                let read =
                    volume.open_dir_by_id(l.parent).and_then(|h| win::list_dir_upto(&h, buf, &mut out, l.list_upto));
                entry.insert(match read {
                    Ok(true) => Some(out),
                    Ok(false) => None,
                    Err(e) if e.is_busy() => return Some(Stat::Busy),
                    Err(e) => {
                        tracing::debug!(error = %e, "a changed item's folder could not be listed");
                        None
                    }
                })
            }
        };
        let entries = listed.as_ref()?;
        Some(entries.iter().find(|e| e.file_id == l.id).map_or(Stat::Gone, |e| Stat::Found(e.clone())))
    }

    /// A cloud placeholder folder read by ID, with the attributes its
    /// parent's listing gives it. The handle may lack the recall flags that
    /// mark it unpopulated (Microsoft documents `FILE_ATTRIBUTE_RECALL_ON_OPEN`
    /// only for listings), and a folder judged populated is listed, which
    /// would make its provider fetch its contents. Only the parent is asked,
    /// for this one name. Unconfirmed (moved again, or unreadable), it's left
    /// unread: its next record, or a rescan, reads it.
    fn as_listed(volume: &Volume, parent: FileId, e: DirEntry) -> Stat {
        if !e.is_dir()
            || !classify::is_cloud_tag(e.reparse_tag)
            || classify::is_unpopulated(e.attributes, e.reparse_tag)
        {
            return Stat::Found(e);
        }
        match volume.listed_in(parent, &e.name, e.file_id) {
            Ok(Some(l)) => Stat::Found(DirEntry { attributes: l.attributes, reparse_tag: l.reparse_tag, ..e }),
            Ok(None) => Stat::Unreadable,
            Err(e) if e.is_busy() => Stat::Busy,
            Err(err) => {
                tracing::debug!(error = %err, "a cloud folder's listing entry could not be read");
                Stat::Unreadable
            }
        }
    }

    /// The temp folder's volume journal; temp folders only.
    #[cfg(test)]
    mod tests {
        #![allow(clippy::unwrap_used)]
        use super::*;
        use oneup_ntfs::record::reason;

        #[test]
        fn the_live_backlog_bounds_the_queue_and_rejects_gaps_and_old_journals() {
            let (pump, feed) = JournalPump::live(2);
            assert!(!pump.needs_replay());
            let record = |usn| UsnRecord {
                major_version: 2,
                file_id: FileId(1),
                parent_id: FileId(2),
                usn,
                timestamp: 0,
                reason: reason::FILE_CREATE,
                source_info: 0,
                attributes: 0,
                name: None,
                name_lossy: false,
            };
            feed.publish(&Tailed {
                start: (7, 10),
                end: 40,
                records: vec![record(10), record(20), record(30)],
                lost: false,
            });
            assert_eq!(pump.waiting(), 2);
            assert!(pump.needs_replay());
            assert!(!pump.align((7, 10)), "the earliest record was evicted");
            assert!(pump.align((7, 30)), "recovery can advance the committed position");
            let batch = pump.peek(1, None).unwrap().unwrap();
            assert_eq!((batch.journal_id, batch.start, batch.next), (7, 30, 40));
            assert_eq!(batch.records, [record(30)]);
            assert!(pump.align((7, 30)), "a failed commit can retry from its original position");
            assert_eq!(pump.peek(1, None).unwrap().unwrap().records, [record(30)]);
            assert!(pump.peek(1, Some(30)).unwrap().is_none(), "records at the fixed end wait");

            feed.publish(&Tailed { start: (8, 10), end: 20, records: vec![record(10)], lost: true });
            assert!(!pump.align((7, 40)), "an in-flight commit cannot discard the replacement journal");
            assert!(!pump.align((8, 9)), "the missing records cannot be replayed");
            assert!(pump.align((8, 10)));
            assert_eq!(pump.peek(2, None).unwrap().unwrap().records, [record(10)], "keep the first valid batch");
            assert!(pump.align((8, 20)));
            assert!(pump.peek(2, None).unwrap().is_none(), "a committed batch can be discarded");
            assert!(!pump.needs_replay());
            feed.publish(&Tailed { start: (8, 20), end: 30, records: vec![record(20)], lost: false });
            let batch = pump.peek(2, None).unwrap().unwrap();
            assert_eq!((batch.journal_id, batch.start, batch.next), (8, 20, 30));
            assert!(pump.needs_replay(), "prioritize reads while there's still room");
            pump.acknowledge_direct((8, 50), 8);
            assert!(!pump.needs_replay(), "direct replay committed beyond the delayed feed");
            feed.publish(&Tailed { start: (8, 30), end: 40, records: vec![record(30)], lost: false });
            assert!(!pump.needs_replay(), "the delayed feed cannot refill the queue with applied records");
            feed.publish(&Tailed { start: (8, 40), end: 60, records: vec![record(40), record(50)], lost: false });
            let batch = pump.peek(2, None).unwrap().unwrap();
            assert_eq!((batch.start, batch.next, batch.records), (50, 60, vec![record(50)]));
        }

        fn temp(name: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!("oneup-tail-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// Reads until caught up; the deleted IDs, and whether any read lost records.
        fn drain(tail: &mut JournalTail) -> (Vec<u128>, bool) {
            let (mut deleted, mut lost) = (Vec::new(), false);
            while tail.behind().unwrap() > 0 {
                let read = tail.next(false).unwrap();
                lost |= read.lost;
                deleted.extend(read.records.iter().filter(|r| r.has(reason::FILE_DELETE)).map(|r| r.file_id.0));
                if read.records.is_empty() {
                    break;
                }
            }
            (deleted, lost)
        }

        fn file_id(path: &Path) -> u128 {
            let dir = win::open_dir(path.parent().unwrap()).unwrap();
            let (mut buf, mut out) = (vec![0u8; 64 * 1024], Vec::new());
            win::list_dir(&dir, &mut buf, &mut out).unwrap();
            let name = path.file_name().unwrap().to_string_lossy();
            out.iter().find(|e| e.name == name).unwrap().file_id.0
        }

        #[test]
        fn a_backlog_larger_than_a_buffer_is_read_whole() {
            let dir = temp("backlog");
            let mut tail = JournalTail::open(&dir, None).unwrap();
            // Hundreds of KiB of records ahead of the one that matters.
            for i in 0..3000 {
                let p = dir.join(format!("f{i}"));
                std::fs::write(&p, b"x").unwrap();
                std::fs::remove_file(&p).unwrap();
            }
            let last = dir.join("last.txt");
            std::fs::write(&last, b"x").unwrap();
            let id = file_id(&last);
            std::fs::remove_file(&last).unwrap();
            assert!(tail.behind().unwrap() > 64 * 1024, "more than one read waiting");
            let (deleted, lost) = drain(&mut tail);
            assert!(!lost);
            assert!(deleted.contains(&id));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn a_position_the_journal_wrapped_past_goes_on_from_the_oldest_record() {
            let dir = temp("wrapped");
            let mut tail = JournalTail::open(&dir, None).unwrap();
            let (journal_id, _) = tail.position();
            // As if the disk outran the reads: a position before the oldest
            // record kept.
            tail.cursor = 8;
            let read = tail.next(false).unwrap();
            assert!(read.lost);
            assert!(tail.position().1 > 8);
            assert_eq!(tail.position().0, journal_id);
            // Opening at such a position starts at the oldest record instead.
            let tail = JournalTail::open(&dir, Some((journal_id, 8))).unwrap();
            assert!(tail.position().1 > 8);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// An item opened by ID (a new name in a large folder) that moved
        /// to another folder after its record was written is not taken to
        /// be in the record's folder: its later record places it.
        #[test]
        fn an_item_read_by_id_counts_only_in_the_records_folder() {
            let dir = temp("moved");
            std::fs::create_dir_all(dir.join("a")).unwrap();
            std::fs::create_dir_all(dir.join("b")).unwrap();
            std::fs::write(dir.join("b").join("new.txt"), b"x").unwrap();
            let volume = Volume::open_containing(&dir).unwrap();
            let (a, b) = (FileId(file_id(&dir.join("a"))), FileId(file_id(&dir.join("b"))));
            let id = FileId(file_id(&dir.join("b").join("new.txt")));
            let read = |parent| {
                let l = Lookup { id, parent, names: Vec::new(), list_upto: 0, listing_first: false };
                read_item(&volume, &l, &mut HashMap::new(), &mut vec![0u8; 64 * 1024])
            };
            // The record said `a`; it's in `b` now. Opened by ID, it's
            // found, but not in `a`: not stored there, and not deleted.
            assert!(volume.stat_by_id(id).unwrap().is_some());
            assert_eq!(read(a), Stat::Gone);
            assert!(matches!(read(b), Stat::Found(e) if e.name == "new.txt"));
            assert_eq!(volume.opened_by_id(), 3);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// A folder that holds more than a lookup's bound (it filled since
        /// the store last counted it) isn't read from a listing: the listing
        /// stops past the bound, then the item's names are tried, and only
        /// an item none of them finds is opened by ID.
        #[test]
        fn a_listing_stops_past_its_bound() {
            let dir = temp("bound");
            for i in 0..10 {
                std::fs::write(dir.join(format!("f{i}")), b"x").unwrap();
            }
            let volume = Volume::open_containing(&dir).unwrap();
            let (parent, id) = (FileId(file_id(&dir)), FileId(file_id(&dir.join("f3"))));
            let read = |list_upto, names: &[&str]| {
                let names = names.iter().map(|n| n.to_string()).collect();
                let l = Lookup { id, parent, names, list_upto, listing_first: true };
                read_item(&volume, &l, &mut HashMap::new(), &mut vec![0u8; 64 * 1024])
            };
            assert!(matches!(read(64, &[]), Stat::Found(e) if e.name == "f3"));
            assert_eq!(volume.opened_by_id(), 0, "found in the listing");
            assert!(matches!(read(2, &["f3"]), Stat::Found(e) if e.name == "f3"));
            assert_eq!(volume.opened_by_id(), 0, "past the bound: found by its name");
            assert!(matches!(read(2, &[]), Stat::Found(e) if e.name == "f3"));
            assert_eq!(volume.opened_by_id(), 1, "past the bound, no name: opened by ID");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn a_replaced_journal_is_read_from_its_oldest_record() {
            let dir = temp("other");
            // Deleted before the tail opens, after the position it's given.
            let f = dir.join("gone.txt");
            std::fs::write(&f, b"x").unwrap();
            let id = file_id(&f);
            std::fs::remove_file(&f).unwrap();
            let now = JournalTail::open(&dir, None).unwrap().position();
            let mut tail = JournalTail::open(&dir, Some((now.0.wrapping_add(1), now.1))).unwrap();
            assert_eq!(tail.position().0, now.0);
            assert!(tail.position().1 < now.1, "{:?} {now:?}", tail.position());
            let (deleted, _) = drain(&mut tail);
            assert!(deleted.contains(&id), "the new journal's records are read");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oneup_store::{LocalRow, Store};
    use oneup_sync::{Base, LocalId, NodeKind, ROOT, RemoteId, Seen, Trees};

    const ROOT_ID: u128 = 1;
    const DIR: u32 = 0x10;

    fn rec(id: u128, parent: u128, reason: u32) -> UsnRecord {
        UsnRecord {
            major_version: 3,
            file_id: FileId(id),
            parent_id: FileId(parent),
            usn: 0,
            timestamp: 0,
            reason,
            source_info: 0,
            attributes: 0,
            name: None,
            name_lossy: false,
        }
    }

    fn entry(id: u128, name: &str, attributes: u32, size: u64) -> DirEntry {
        DirEntry {
            file_id: FileId(id),
            name: name.into(),
            name_lossy: false,
            size,
            attributes,
            reparse_tag: 0,
            created: 0,
            modified: 5,
            changed: 0,
        }
    }

    fn row(id: u128, parent: u128, name: &str, kind: LocalKind) -> LocalRow {
        LocalRow {
            file_id: id,
            parent_id: (kind != LocalKind::Root).then_some(parent),
            name: name.into(),
            name_lossy: false,
            kind,
            size: 0,
            mtime: 5,
            attributes: if kind == LocalKind::File { 0 } else { DIR },
            reparse_tag: 0,
            skip: Skip::None,
        }
    }

    /// root(1) / { docs(2) / a.txt(3), b.txt(4) }, with b.txt synced.
    fn tree() -> Store {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|o| {
            o.local_update(&row(ROOT_ID, 0, "", LocalKind::Root))?;
            o.local_update(&row(2, ROOT_ID, "docs", LocalKind::Folder))?;
            o.local_update(&row(3, 2, "a.txt", LocalKind::File))?;
            o.local_update(&row(4, ROOT_ID, "b.txt", LocalKind::File))?;
            let base = |sid, parent, name: &str, local| Base {
                sid,
                parent,
                name: name.into(),
                kind: NodeKind::File,
                size: 0,
                hash: None,
                local: Some(LocalId(local)),
                local_mtime: 5,
                remote: Some(RemoteId(format!("r{local}"))),
                remote_etag: String::new(),
            };
            o.synced_put(&Base { kind: NodeKind::Folder, ..base(ROOT, None, "", ROOT_ID) })?;
            o.synced_put(&base(1, Some(ROOT), "b.txt", 4))?;
            Ok(())
        })
        .unwrap();
        s
    }

    #[test]
    fn a_close_or_released_companion_only_brings_forward_its_blocked_file() {
        use oneup_store::retry::{BUSY_FILE, BusyTarget, DATABASE_WAIT, Item};
        let mut s = tree();
        let files = [
            (5, "ledger.sqlite", 20, DATABASE_WAIT),
            (6, "contacts.accdb", 20, DATABASE_WAIT),
            (9, "other.db", 20, DATABASE_WAIT),
            (10, "file.txt", 20, BUSY_FILE),
        ];
        s.write(|o| {
            for (id, name, size, reason) in files {
                o.local_update(&LocalRow { size, ..row(id, ROOT_ID, name, LocalKind::File) })?;
                for at in [0, 60_000, 180_000, 420_000] {
                    o.retry_busy(Item::Local(LocalId(id)), "version", reason, Some(BusyTarget::File(LocalId(id))), at)?;
                }
            }
            o.local_update(&LocalRow { size: 100, ..row(7, ROOT_ID, "ledger.sqlite-wal", LocalKind::File) })?;
            o.local_update(&LocalRow { size: 100, ..row(8, ROOT_ID, "contacts.LACCDB", LocalKind::File) })?;
            o.local_update(&LocalRow { size: 100, ..row(11, ROOT_ID, "incoming.db-wal", LocalKind::File) })?;
            o.retry_busy(
                Item::Remote(&RemoteId("incoming".into())),
                "new download",
                DATABASE_WAIT,
                Some(BusyTarget::Place(LocalId(ROOT_ID), "Incoming.db")),
                420_000,
            )?;
            Ok(())
        })
        .unwrap();
        let record =
            |id, reason| UsnRecord { timestamp: (11_644_473_600_000 + 510_000) * 10_000, ..rec(id, ROOT_ID, reason) };
        let dirty_before = s.read(|o| o.dirty_last()).unwrap();
        apply(&mut s, &[record(10, reason::CLOSE)], &[entry(10, "file.txt", 0, 20)]);
        assert!(
            s.read(|o| o.dirty_last()).unwrap() > dirty_before,
            "a close wakes sync even without a metadata change"
        );
        apply(
            &mut s,
            &[record(7, reason::DATA_TRUNCATION), record(8, reason::FILE_DELETE)],
            &[entry(7, "ledger.sqlite-wal", 0, 0)],
        );
        // A new download has no file ID until it is placed.
        s.write(|o| {
            let remote = RemoteId("incoming".into());
            o.retry_busy(
                Item::Remote(&remote),
                "new download",
                DATABASE_WAIT,
                Some(BusyTarget::Place(LocalId(ROOT_ID), "Incoming.db")),
                480_000,
            )?;
            Ok(())
        })
        .unwrap();
        apply(&mut s, &[record(11, reason::FILE_DELETE)], &[]);
        let incoming = s.read(|o| o.retry_get(Item::Remote(&RemoteId("incoming".into())))).unwrap().unwrap();
        assert_eq!(incoming.until_ms, 540_000, "the unused destination's blocker was released");
        for (id, _, _, _) in files {
            let retry = s.read(|o| o.retry_get(Item::Local(LocalId(id)))).unwrap().unwrap();
            assert_eq!(retry.until_ms == 510_000, id != 9);
            assert_eq!(retry.failures, 4);
        }
    }

    /// Applies `records` with a fake file system holding `live` entries.
    fn apply(s: &mut Store, records: &[UsnRecord], live: &[DirEntry]) -> Changes {
        apply_seen(s, records, live).0
    }

    /// [`apply`], also returning what each read was told.
    fn apply_seen(s: &mut Store, records: &[UsnRecord], live: &[DirEntry]) -> (Changes, Vec<Lookup>) {
        let mut ch = Changes::default();
        let mut asked = Vec::new();
        let mut stat = |l: &Lookup| {
            asked.push(l.clone());
            match live.iter().find(|e| e.file_id == l.id) {
                Some(e) => Stat::Found(e.clone()),
                None => Stat::Gone,
            }
        };
        s.try_write(|o| apply_records(o, ROOT_ID, &ExcludeSet::dev(), records, &mut stat, &mut ch)).unwrap();
        assert!(s.read(|o| o.check_invariants()).unwrap().is_empty());
        (ch, asked)
    }

    fn path(s: &Store, id: u128) -> Option<String> {
        s.read(|o| o.local_path_of(id)).unwrap()
    }

    /// A write to a file's data drops its duplicates hash, even when the
    /// file keeps its size and time; a rename doesn't.
    #[test]
    fn a_data_write_drops_the_duplicates_hash() {
        let mut s = tree();
        s.write(|o| {
            o.local_only_hash_put(3, 0, 5, &[1; 20])?;
            o.local_only_hash_put(4, 0, 5, &[1; 20]).map(|_| ())
        })
        .unwrap();
        let live = [entry(3, "a.txt", 0, 0), entry(4, "b.txt", 0, 0)];
        apply(
            &mut s,
            &[rec(3, 2, reason::DATA_OVERWRITE | reason::CLOSE), rec(4, ROOT_ID, reason::BASIC_INFO_CHANGE)],
            &live,
        );
        assert!(s.read(|o| o.local_only_hash_get(3, 0, 5)).unwrap().is_none(), "written");
        assert!(s.read(|o| o.local_only_hash_get(4, 0, 5)).unwrap().is_some(), "only its attributes");
    }

    #[test]
    fn a_data_write_with_the_same_stamp_invalidates_a_pending_upload_recheck() {
        let mut s = tree();
        s.write(|o| {
            let b = o.synced_get(1)?.unwrap();
            o.synced_put(&Base { local_mtime: oneup_sync::STAMP_UNKNOWN, ..b })?;
            o.local_hash_put(4, 0, 5, &[1; 20])
        })
        .unwrap();
        apply(&mut s, &[rec(4, ROOT_ID, reason::DATA_OVERWRITE)], &[entry(4, "b.txt", 0, 0)]);
        assert_eq!(s.read(|o| o.local_hash_get(4, 0, 5)).unwrap(), None);
    }

    #[test]
    fn rebuilding_after_a_gap_invalidates_a_pending_upload_recheck() {
        let mut s = rescanned(&[]);
        s.write(|o| {
            let b = o.synced_get(1)?.unwrap();
            o.synced_put(&Base { local_mtime: oneup_sync::STAMP_UNKNOWN, ..b })?;
            o.local_hash_put(4, 0, 5, &[1; 20])?;
            let root = o.local_root()?.unwrap();
            o.local_begin(&root, &row(ROOT_ID, 0, "", LocalKind::Root))
        })
        .unwrap();
        assert_eq!(s.read(|o| o.local_hash_get(4, 0, 5)).unwrap(), None);
    }

    /// "Free up space" or "Always keep on this device" on the synced
    /// folder itself reaches its row; its other attributes and the rest
    /// of the tree stay as they were.
    #[test]
    fn the_synced_folders_own_pin_marks_reach_its_row() {
        const PINNED: u32 = 0x0008_0000;
        const UNPINNED: u32 = 0x0010_0000;
        let mut s = tree();
        let root = |s: &Store| s.read(|o| o.local_get(ROOT_ID)).unwrap().unwrap();
        let mut r = rec(ROOT_ID, 0, reason::BASIC_INFO_CHANGE | reason::CLOSE);
        r.attributes = DIR | UNPINNED | 0x2;
        let ch = apply(&mut s, &[r.clone()], &[]);
        assert_eq!(root(&s).attributes, DIR | UNPINNED, "only the marks are taken");
        assert_eq!((ch.created, ch.updated, ch.deleted), (0, 0, 0));
        assert_eq!(path(&s, 3).as_deref(), Some("/docs/a.txt"));
        r.attributes = DIR | PINNED;
        apply(&mut s, &[r.clone()], &[]);
        assert_eq!(root(&s).attributes, DIR | PINNED);
        r.attributes = DIR;
        apply(&mut s, &[r], &[]);
        assert_eq!(root(&s).attributes, DIR);
    }

    #[test]
    fn creates_edits_and_moves_follow_the_last_record() {
        let mut s = tree();
        let ch = apply(
            &mut s,
            &[
                rec(5, 2, reason::FILE_CREATE),
                rec(3, 2, reason::RENAME_OLD_NAME),
                rec(3, ROOT_ID, reason::RENAME_NEW_NAME),
                rec(4, ROOT_ID, reason::DATA_EXTEND | reason::CLOSE),
            ],
            &[entry(5, "new.txt", 0, 1), entry(3, "moved.txt", 0, 0), entry(4, "b.txt", 0, 9)],
        );
        assert_eq!(path(&s, 5).as_deref(), Some("/docs/new.txt"));
        assert_eq!(path(&s, 3).as_deref(), Some("/moved.txt"));
        assert_eq!(s.read(|o| o.local_get(4)).unwrap().map(|r| r.size), Some(9));
        assert_eq!((ch.created, ch.updated, ch.deleted), (1, 2, 0));
        assert_eq!(ch.dirty, [ROOT_ID, 2].into());
    }

    #[test]
    fn items_are_looked_up_under_their_stored_and_freed_names() {
        let mut s = tree();
        let names = |asked: &[Lookup], id: u128| asked.iter().find(|l| l.id.0 == id).map(|l| l.names.clone()).unwrap();
        // One item to read per folder in each batch: its names come first.
        // An edit:
        let (_, asked) = apply_seen(&mut s, &[rec(2, ROOT_ID, reason::BASIC_INFO_CHANGE)], &[entry(2, "docs", DIR, 0)]);
        assert_eq!(names(&asked, 2)[0], "docs", "its stored name first");
        // A save that renamed new file 6 over b.txt (4):
        let (_, asked) = apply_seen(
            &mut s,
            &[
                rec(6, ROOT_ID, reason::FILE_CREATE),
                rec(4, ROOT_ID, reason::FILE_DELETE),
                rec(6, ROOT_ID, reason::RENAME_NEW_NAME),
            ],
            &[entry(2, "docs", DIR, 0), entry(6, "b.txt", 0, 2)],
        );
        assert_eq!(names(&asked, 6), ["b.txt"], "the name b.txt gave up");
        // A save that moved a.txt (3) aside to `~old` first, then renamed 7 in:
        let (_, asked) = apply_seen(
            &mut s,
            &[
                rec(3, 2, reason::RENAME_OLD_NAME),
                rec(3, 2, reason::RENAME_NEW_NAME),
                rec(7, 2, reason::RENAME_NEW_NAME),
                rec(3, 2, reason::FILE_DELETE),
            ],
            &[entry(2, "docs", DIR, 0), entry(6, "b.txt", 0, 2), entry(7, "a.txt", 0, 3)],
        );
        assert_eq!(names(&asked, 7), ["a.txt"]);
        assert!(asked.iter().all(|l| l.list_upto == LIST_WHOLE_MAX && !l.listing_first));
        assert_eq!(path(&s, 6).as_deref(), Some("/b.txt"));
        assert_eq!(path(&s, 7).as_deref(), Some("/docs/a.txt"));
    }

    /// A build writes each output anew beside the old one and deletes that
    /// one: the folder's listing serves all its new items, by ID, rather
    /// than each trying the names the old outputs gave up.
    #[test]
    fn several_items_of_a_folder_are_read_from_one_listing() {
        let mut s = tree();
        s.write(|o| {
            for i in 0..3 {
                o.local_update(&row(100 + i, 2, &format!("old{i}.rlib"), LocalKind::File))?;
            }
            Ok(())
        })
        .unwrap();
        let mut records = Vec::new();
        for i in 0..3 {
            records.push(rec(200 + i, 2, reason::FILE_CREATE | reason::DATA_EXTEND | reason::CLOSE));
            records.push(rec(100 + i, 2, reason::FILE_DELETE | reason::CLOSE));
        }
        let live: Vec<DirEntry> = (0..3).map(|i| entry(200 + i, &format!("new{i}.rlib"), 0, 1)).collect();
        let (ch, asked) = apply_seen(&mut s, &records, &live);
        assert_eq!(asked.len(), 3);
        assert!(asked.iter().all(|l| l.listing_first && l.list_upto == 3 * LIST_WHOLE_MAX), "{asked:?}");
        assert_eq!((ch.created, ch.deleted), (3, 3));
        assert_eq!(path(&s, 202).as_deref(), Some("/docs/new2.rlib"));
    }

    /// A folder too large for one item's listing is listed for several.
    #[test]
    fn a_large_folder_with_several_changes_is_listed_once() {
        let mut s = tree();
        s.write(|o| {
            for i in 0..=LIST_WHOLE_MAX as u128 {
                o.local_update(&row(1000 + i, 2, &format!("f{i}"), LocalKind::File))?;
            }
            Ok(())
        })
        .unwrap();
        let (_, asked) = apply_seen(
            &mut s,
            &[rec(9, 2, reason::FILE_CREATE), rec(10, 2, reason::FILE_CREATE)],
            &[entry(9, "n9", 0, 1), entry(10, "n10", 0, 1)],
        );
        assert!(asked.iter().all(|l| l.listing_first && l.list_upto == 2 * LIST_WHOLE_MAX), "{asked:?}");
    }

    #[test]
    fn a_large_folder_is_not_listed_whole() {
        let mut s = tree();
        s.write(|o| {
            for i in 0..=LIST_WHOLE_MAX as u128 {
                o.local_update(&row(1000 + i, 2, &format!("f{i}"), LocalKind::File))?;
            }
            Ok(())
        })
        .unwrap();
        let (_, asked) = apply_seen(
            &mut s,
            &[rec(9, 2, reason::FILE_CREATE), rec(10, ROOT_ID, reason::FILE_CREATE)],
            &[entry(9, "n9", 0, 1), entry(10, "n10", 0, 1)],
        );
        assert_eq!(asked.iter().map(|l| (l.id.0, l.list_upto)).collect::<Vec<_>>(), [(9, 0), (10, LIST_WHOLE_MAX)]);
    }

    #[test]
    fn only_a_delete_record_is_evidence() {
        let mut s = tree();
        // b.txt deleted (atomic save: a new file takes its name); a.txt's
        // folder moved out of the tree: gone too, but without evidence.
        let ch = apply(
            &mut s,
            &[
                rec(4, ROOT_ID, reason::FILE_DELETE | reason::CLOSE),
                rec(6, ROOT_ID, reason::RENAME_NEW_NAME),
                rec(2, 999, reason::RENAME_NEW_NAME),
            ],
            &[entry(6, "b.txt", 0, 3)],
        );
        assert_eq!((ch.deleted, ch.evidence, ch.left), (1, 1, 2));
        s.read(|o| {
            assert_eq!(o.local(LocalId(4))?, Seen::Deleted);
            assert_eq!(o.local(LocalId(3))?, Seen::Missing, "moved out is not deleted");
            assert!(o.local(LocalId(6))?.present().is_some());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_delete_after_leaving_the_tree_is_still_evidence() {
        let mut s = tree();
        // POSIX delete of an open file: first a move into `$Extend\$Deleted`
        // (outside the tree), then, in a later batch, the delete itself.
        let ch = apply(&mut s, &[rec(4, 999, reason::RENAME_NEW_NAME)], &[]);
        assert_eq!((ch.left, ch.evidence), (1, 0));
        assert_eq!(s.read(|o| o.local(LocalId(4))).unwrap(), Seen::Missing);
        let ch = apply(&mut s, &[rec(4, 999, reason::FILE_DELETE | reason::CLOSE)], &[]);
        assert_eq!((ch.deleted, ch.evidence), (0, 1));
        assert_eq!(s.read(|o| o.local(LocalId(4))).unwrap(), Seen::Deleted);
    }

    #[test]
    fn folders_entering_the_tree_are_queued_and_excluded_ones_emptied() {
        let mut s = tree();
        // A folder moved in from elsewhere; its child's record came first
        // (parent not in the tree yet), so the listing must pick it up.
        let ch = apply(
            &mut s,
            &[
                rec(8, 7, reason::RENAME_NEW_NAME),
                rec(7, ROOT_ID, reason::RENAME_NEW_NAME),
                rec(2, ROOT_ID, reason::RENAME_NEW_NAME),
            ],
            &[entry(7, "incoming", DIR, 0), entry(8, "inner.txt", 0, 1), entry(2, "node_modules", DIR, 0)],
        );
        assert_eq!(ch.folders_queued, 1);
        assert_eq!(path(&s, 8), None, "listed later, with the folder");
        s.read(|o| {
            assert_eq!(o.local_next_dirs(10)?, vec![(7, 1)]);
            // docs was renamed to an excluded name: its contents leave the tree.
            assert_eq!(o.local_get(2)?.map(|r| r.skip), Some(Skip::Excluded));
            assert!(o.local_get(3)?.is_none());
            Ok(())
        })
        .unwrap();
        assert_eq!(ch.left, 1);
    }

    /// A drive catalog leaves vaults and data folders out by ID. Changed
    /// name rules must not bring one back, and a folder that becomes
    /// protected leaves the tree without a rescan.
    #[test]
    fn reapplied_rules_keep_folders_left_out_by_id() {
        let mut s = Store::open_in_memory().unwrap();
        let root = oneup_store::LocalRoot {
            path: r"\\?\T:\".into(),
            volume_serial: 1,
            root_file_id: ROOT_ID,
            rules: ExcludeSet::none().with_folder_ids(vec![2]).fingerprint(),
            journal: Some((1, 0)),
            started_at_ms: 0,
            finished_at_ms: None,
            sync_root_provider: None,
        };
        s.write(|o| {
            o.local_begin(&root, &row(ROOT_ID, 0, "", LocalKind::Root))?;
            o.local_update(&LocalRow { skip: Skip::Excluded, ..row(2, ROOT_ID, "Vault", LocalKind::Folder) })?;
            o.local_update(&row(5, ROOT_ID, "Work", LocalKind::Folder))?;
            o.local_update(&row(6, 5, "plan.txt", LocalKind::File))?;
            o.local_dequeue(ROOT_ID)?;
            o.local_finish(1)
        })
        .unwrap();
        // Another name rule, the vault still protected, and Work newly so.
        let rules = ExcludeSet::from_names(["node_modules"]).with_folder_ids(vec![2, 5]);
        let done = s.write(|o| reapply_rules(o, &rules)).unwrap().unwrap();
        assert_eq!((done.excluded, done.included), (1, 0));
        s.read(|o| {
            assert_eq!(o.local_get(2)?.map(|r| r.skip), Some(Skip::Excluded));
            assert_eq!(o.local_get(5)?.map(|r| r.skip), Some(Skip::Excluded));
            assert!(o.local_get(6)?.is_none(), "what was below a protected folder goes");
            assert!(!o.local_is_queued(2)?);
            assert_eq!(o.local_root()?.map(|r| r.rules), Some(rules.fingerprint()));
            Ok(())
        })
        .unwrap();
    }

    /// [`apply`] while a scan runs that still has `queued` to list.
    fn apply_scanning(s: &mut Store, queued: &[u128], records: &[UsnRecord], live: &[DirEntry]) -> Changes {
        s.write(|o| queued.iter().try_for_each(|&id| o.local_enqueue(id, 1))).unwrap();
        let mut ch = Changes::default();
        let mut stat = |l: &Lookup| live.iter().find(|e| e.file_id == l.id).cloned().map_or(Stat::Gone, Stat::Found);
        let tree = Tree { root_id: ROOT_ID, rules: &ExcludeSet::dev(), scanning: true, check_plaintext_writes: true };
        s.try_write(|o| super::apply(o, tree, records, &mut stat, &mut ch)).unwrap();
        assert!(s.read(|o| o.check_invariants()).unwrap().is_empty());
        ch
    }

    #[test]
    fn while_scanning_records_change_only_folders_already_listed() {
        let mut s = tree();
        // docs is still queued. Created in it: new.txt. Moved into it from
        // the listed root: b.txt. Created in the root: c.txt.
        let ch = apply_scanning(
            &mut s,
            &[2],
            &[rec(5, 2, reason::FILE_CREATE), rec(4, 2, reason::RENAME_NEW_NAME), rec(6, ROOT_ID, reason::FILE_CREATE)],
            &[entry(5, "new.txt", 0, 1), entry(4, "b.txt", 0, 0), entry(6, "c.txt", 0, 1)],
        );
        assert_eq!(path(&s, 5), None, "the scan stores it when it lists docs");
        assert_eq!(path(&s, 4), None, "out of the listed part until the scan lists docs");
        assert_eq!(path(&s, 6).as_deref(), Some("/c.txt"));
        assert_eq!((ch.created, ch.left, ch.evidence), (1, 1, 0));
        assert!(s.read(|o| o.local_is_queued(2)).unwrap(), "docs is still the scan's to list");
    }

    #[test]
    fn while_scanning_a_queued_folder_renamed_to_an_excluded_name_is_not_listed() {
        let mut s = tree();
        apply_scanning(&mut s, &[2], &[rec(2, ROOT_ID, reason::RENAME_NEW_NAME)], &[entry(2, "node_modules", DIR, 0)]);
        s.read(|o| {
            assert_eq!(o.local_get(2)?.map(|r| r.skip), Some(Skip::Excluded));
            assert!(!o.local_is_queued(2)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn deleting_the_root_requires_a_rescan_and_changes_nothing() {
        let mut s = tree();
        let mut ch = Changes::default();
        let records = [rec(4, ROOT_ID, reason::FILE_DELETE), rec(ROOT_ID, 0, reason::FILE_DELETE)];
        let r = s.try_write(|o| apply_records(o, ROOT_ID, &ExcludeSet::dev(), &records, &mut |_| Stat::Gone, &mut ch));
        assert!(matches!(r, Err(Error::NeedsRescan(Rescan::RootGone))));
        assert!(s.read(|o| o.local_get(4)).unwrap().is_some(), "the batch was rolled back");
    }

    #[test]
    fn a_busy_item_rolls_back_its_journal_batch() {
        let mut s = tree();
        let mut ch = Changes::default();
        let records = [rec(4, ROOT_ID, reason::FILE_DELETE), rec(10, ROOT_ID, reason::FILE_CREATE)];
        let r = s.try_write(|o| apply_records(o, ROOT_ID, &ExcludeSet::dev(), &records, &mut |_| Stat::Busy, &mut ch));
        assert!(matches!(r, Err(Error::Busy)));
        assert!(s.read(|o| o.local_get(4)).unwrap().is_some(), "the previous record rolled back too");
    }

    const JOURNAL: u64 = 7;

    /// [`tree`] as a rescan of journal [`JOURNAL`] leaves it after `gone`
    /// were deleted while nothing read the journal: their rows dropped,
    /// without evidence.
    fn rescanned(gone: &[u128]) -> Store {
        let mut s = tree();
        s.write(|o| {
            let root = oneup_store::LocalRoot {
                path: r"C:\t".into(),
                volume_serial: 1,
                root_file_id: ROOT_ID,
                rules: String::new(),
                journal: Some((JOURNAL, 1000)),
                started_at_ms: 0,
                finished_at_ms: Some(1),
                sync_root_provider: None,
            };
            // `local_begin` starts the Local tree over; what's left goes back.
            o.local_begin(&root, &row(ROOT_ID, 0, "", LocalKind::Root))?;
            let rows = [
                row(2, ROOT_ID, "docs", LocalKind::Folder),
                row(3, 2, "a.txt", LocalKind::File),
                row(4, ROOT_ID, "b.txt", LocalKind::File),
            ];
            for r in rows.iter().filter(|r| !gone.contains(&r.file_id)) {
                o.local_update(r)?;
            }
            Ok(())
        })
        .unwrap();
        s
    }

    fn seen(s: &Store, id: u128) -> Seen<oneup_sync::LocalNode> {
        s.read(|o| o.local(LocalId(id))).unwrap()
    }

    #[test]
    fn delete_records_read_ahead_are_evidence_after_a_rescan() {
        // b.txt (synced) was deleted; the journal wrapped before the
        // observer read it, but the watcher had.
        let mut s = rescanned(&[4]);
        assert_eq!(seen(&s, 4), Seen::Missing, "without the record: held");
        let log = SeenDeletes::new();
        let kept = remember_deletes(&s, &log, JOURNAL, &[rec(4, ROOT_ID, reason::FILE_DELETE | reason::CLOSE)]);
        assert_eq!(kept.unwrap(), 1);
        assert_eq!(note_seen_deletes(&mut s, &log).unwrap(), 1);
        assert_eq!(seen(&s, 4), Seen::Deleted);
        assert!(s.read(|o| o.check_invariants()).unwrap().is_empty());
    }

    #[test]
    fn only_synced_items_absent_after_the_rescan_get_evidence() {
        let mut s = rescanned(&[3]);
        let log = SeenDeletes::new();
        let records = [
            // a.txt: deleted, never synced, and gone from the trees.
            rec(3, 2, reason::FILE_DELETE),
            // Elsewhere on the disk.
            rec(50, 49, reason::FILE_DELETE),
            // Not a delete.
            rec(4, ROOT_ID, reason::DATA_EXTEND | reason::CLOSE),
            // docs: in the Local tree (kept), but not synced (no evidence).
            rec(2, ROOT_ID, reason::FILE_DELETE),
        ];
        assert_eq!(remember_deletes(&s, &log, JOURNAL, &records).unwrap(), 1);
        assert_eq!(log.ids(JOURNAL), [2]);
        // Even if a record of a present item got in, the item is there.
        log.saw(JOURNAL, 10, 4);
        log.saw(JOURNAL, 11, ROOT_ID);
        assert_eq!(note_seen_deletes(&mut s, &log).unwrap(), 0);
        assert!(seen(&s, 4).present().is_some());
        assert!(s.read(|o| o.check_invariants()).unwrap().is_empty());
    }

    #[test]
    fn deletions_recorded_by_a_journal_since_replaced_are_evidence() {
        // Read from the old journal; the rescan continues a new one. File
        // IDs belong to the volume.
        let mut s = rescanned(&[4]);
        let log = SeenDeletes::new();
        log.saw(JOURNAL - 1, 10, 4);
        assert_eq!(note_seen_deletes(&mut s, &log).unwrap(), 1);
        assert_eq!(seen(&s, 4), Seen::Deleted);
        assert!(log.is_empty(), "acted on");
    }

    #[test]
    fn recovery_keeps_the_watchers_deletes_beyond_its_cursor() {
        let mut store = rescanned(&[4]);
        let log = SeenDeletes::new();
        log.saw(JOURNAL, 1100, 4);
        assert_eq!(note_seen_deletes(&mut store, &log).unwrap(), 0);
        assert_eq!(seen(&store, 4), Seen::Missing);
        assert_eq!(log.ids(JOURNAL), [4]);
        store.write(|o| o.local_set_journal_cursor(1200)).unwrap();
        assert_eq!(note_seen_deletes(&mut store, &log).unwrap(), 1);
        assert_eq!(seen(&store, 4), Seen::Deleted);
    }

    #[test]
    fn recent_deletes_are_recovered_before_the_lookup_worker_finishes() {
        let mut store = rescanned(&[4]);
        let log = SeenDeletes::new();
        let records = [rec(4, ROOT_ID, reason::FILE_DELETE), rec(40, ROOT_ID, reason::FILE_DELETE)];
        log.capture(JOURNAL, &records);
        assert!(log.ids(JOURNAL).is_empty(), "the worker has not checked any IDs");
        assert_eq!(note_seen_deletes(&mut store, &log).unwrap(), 1);
        assert_eq!(seen(&store, 4), Seen::Deleted);
        assert!(log.is_empty());
    }

    #[test]
    fn a_file_deleted_while_its_upload_is_recorded_gets_evidence() {
        // new.txt was uploaded; the user deleted it before the executor
        // wrote its Synced row, and the journal wrapped before the observer
        // read the delete.
        let mut s = tree();
        s.write(|o| o.local_update(&row(5, ROOT_ID, "new.txt", LocalKind::File))).unwrap();
        let log = SeenDeletes::new();
        assert_eq!(remember_deletes(&s, &log, JOURNAL, &[rec(5, ROOT_ID, reason::FILE_DELETE)]).unwrap(), 1);
        // Then the Synced row, and a rescan that doesn't find it.
        let mut s = rescanned(&[]);
        let base = Base {
            sid: 9,
            parent: Some(ROOT),
            name: "new.txt".into(),
            kind: NodeKind::File,
            size: 0,
            hash: None,
            local: Some(LocalId(5)),
            local_mtime: 5,
            remote: Some(RemoteId("r5".into())),
            remote_etag: String::new(),
        };
        s.write(|o| o.synced_put(&base)).unwrap();
        assert_eq!(seen(&s, 5), Seen::Missing);
        assert_eq!(note_seen_deletes(&mut s, &log).unwrap(), 1);
        assert_eq!(seen(&s, 5), Seen::Deleted);
    }

    #[test]
    fn the_log_forgets_what_the_observer_read_and_stays_bounded() {
        let log = SeenDeletes::new();
        for usn in 0..10 {
            log.saw(JOURNAL, usn, usn as u128);
        }
        log.trim(JOURNAL, 6);
        assert_eq!(log.ids(JOURNAL), [6, 7, 8, 9]);
        // A watcher's read that lost the race with the observer.
        log.saw(JOURNAL, 5, 99);
        assert_eq!(log.ids(JOURNAL), [6, 7, 8, 9], "already read by the observer");
        for usn in 10..(SEEN_MAX as i64 + 10) {
            log.saw(JOURNAL, usn, 1);
        }
        assert_eq!(log.len(), SEEN_MAX);
        assert_eq!(log.ids(JOURNAL)[0], 1, "the oldest went first");
        // Another journal keeps its own position; the bound is over all.
        log.trim(JOURNAL + 1, 100);
        log.saw(JOURNAL + 1, 50, 7);
        assert!(log.ids(JOURNAL + 1).is_empty(), "before the observer's position there");
        log.saw(JOURNAL + 1, 150, 8);
        assert_eq!(log.len(), SEEN_MAX);
        assert_eq!(log.ids(JOURNAL + 1), [8]);
        let pending = log.pending();
        assert_eq!(pending.len(), SEEN_MAX);
        log.saw(JOURNAL + 1, 160, 9);
        log.acknowledge(&pending);
        assert_eq!(log.ids(JOURNAL + 1), [9], "added after the snapshot: kept");
        log.acknowledge(&log.pending());
        assert!(log.is_empty());
        log.saw(JOURNAL, 5, 99);
        assert!(log.is_empty(), "the positions outlive a take");
    }

    #[test]
    fn records_outside_the_tree_and_unreadable_items_are_ignored() {
        let mut s = tree();
        let ch = apply(&mut s, &[rec(50, 49, reason::FILE_CREATE), rec(51, 2, reason::FILE_CREATE)], &[]);
        assert_eq!((ch.created, ch.dirty.len()), (0, 0));
        let mut ch = Changes::default();
        s.try_write(|o| {
            apply_records(
                o,
                ROOT_ID,
                &ExcludeSet::dev(),
                &[rec(3, 2, reason::CLOSE)],
                &mut |_| Stat::Unreadable,
                &mut ch,
            )
        })
        .unwrap();
        assert_eq!(ch.unreadable, 1);
        assert_eq!(path(&s, 3).as_deref(), Some("/docs/a.txt"), "left as it was");
    }
}
