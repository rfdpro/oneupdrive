//! Per-folder three-way merge: decide what to do with each child of one
//! Synced folder. The rules are tabulated in `docs/architecture/sync-engine.md`;
//! this module is their implementation and nothing else.
//!
//! Each item is decided exactly once per round:
//! * a **Synced** item in the context of its *agreed* parent, wherever it is
//!   now on either side (so a move is seen as a move, not as a deletion
//!   here plus a creation there);
//! * a **new** item (no Synced row) in the context of its current parent.
//!
//! Names chosen here (conflict copies) are only a first guess. The resolve
//! pass ([`crate::resolve`]) is the authority on whether a name is free.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::Flow;
use crate::model::{
    Base, LocalId, LocalNode, NodeKind, ROOT, RemoteId, RemoteNode, STAMP_UNKNOWN, Seen, Sid, Trees, fold, local_of,
    remote_of,
};
use crate::op::{HoldReason, Link, LocalPre, Op, RemotePre};

pub(crate) fn lpre(n: &LocalNode) -> LocalPre {
    LocalPre { id: n.id, stamp: (n.kind == NodeKind::File).then_some((n.size, n.mtime)) }
}

pub(crate) fn rpre(n: &RemoteNode) -> RemotePre {
    RemotePre { id: n.id.clone(), etag: n.etag.clone() }
}

/// How a local file compares with its Synced row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalChange {
    Same,
    /// Different stamp, but a fresh hash proves the content is what was
    /// synced (e.g. only the last-write time was touched).
    Touched,
    Changed,
}

fn local_change(b: &Base, l: &LocalNode) -> LocalChange {
    if b.local == Some(l.id) && l.size == b.size && b.local_mtime != STAMP_UNKNOWN && l.mtime == b.local_mtime {
        LocalChange::Same
    } else if l.hash.is_some() && l.hash == b.hash && l.size == b.size {
        LocalChange::Touched
    } else {
        LocalChange::Changed
    }
}

fn remote_changed(b: &Base, r: &RemoteNode) -> bool {
    match (r.hash, b.hash) {
        (Some(now), Some(then)) => now != then || r.size != b.size,
        // Without a hash (rare; Graph sometimes omits it), any eTag change
        // counts. False positives only cost a re-download, which the
        // executor recognises as identical.
        _ => r.size != b.size || r.etag != b.remote_etag,
    }
}

/// Where a local item is now, as an agreed location (parent `sid`, name).
/// `None` if its parent isn't synced yet (it was moved into a new folder).
pub(crate) fn local_loc<T: Trees + ?Sized>(t: &T, n: &LocalNode) -> Result<Option<(Sid, String)>, T::Error> {
    let Some(p) = n.parent else { return Ok(None) };
    Ok(t.base_by_local(p)?.filter(|b| b.kind == NodeKind::Folder).map(|b| (b.sid, n.name.clone())))
}

pub(crate) fn remote_loc<T: Trees + ?Sized>(t: &T, n: &RemoteNode) -> Result<Option<(Sid, String)>, T::Error> {
    let Some(p) = &n.parent else { return Ok(None) };
    Ok(t.base_by_remote(p)?.filter(|b| b.kind == NodeKind::Folder).map(|b| (b.sid, n.name.clone())))
}

/// The local folder linked to Synced folder `sid`, if it exists now.
fn local_dir<T: Trees + ?Sized>(t: &T, sid: Sid) -> Result<Option<LocalId>, T::Error> {
    let Some(b) = t.base(sid)? else { return Ok(None) };
    Ok(local_of(t, &b)?.present().filter(|n| n.kind == NodeKind::Folder).map(|n| n.id))
}

fn remote_dir<T: Trees + ?Sized>(t: &T, sid: Sid) -> Result<Option<RemoteId>, T::Error> {
    let Some(b) = t.base(sid)? else { return Ok(None) };
    Ok(remote_of(t, &b)?.present().filter(|n| n.kind == NodeKind::Folder).map(|n| n.id.clone()))
}

/// Whether local folder `dir` is `item` or inside it (moving `item` there
/// would create a cycle). Walks parents; depth is bounded by the tree.
fn local_within<T: Trees + ?Sized>(t: &T, dir: LocalId, item: LocalId) -> Result<bool, T::Error> {
    let mut cur = Some(dir);
    while let Some(id) = cur {
        if id == item {
            return Ok(true);
        }
        cur = t.local(id)?.present().and_then(|n| n.parent);
    }
    Ok(false)
}

fn remote_within<T: Trees + ?Sized>(t: &T, dir: &RemoteId, item: &RemoteId) -> Result<bool, T::Error> {
    let mut cur = Some(dir.clone());
    while let Some(id) = cur {
        if &id == item {
            return Ok(true);
        }
        cur = t.remote(&id)?.present().and_then(|n| n.parent.clone());
    }
    Ok(false)
}

/// Whether Synced folder `dir` is `item` or below it in the Synced tree.
/// Recording `item` in `dir` would make the Synced tree a loop, which no
/// plan from the top reaches again. The two trees can put a folder inside
/// one that is still below it in the Synced tree, when the other's own move
/// isn't recorded yet (refused this round, or waiting); the move waits for
/// it. A loop already there also answers yes.
fn base_within<T: Trees + ?Sized>(t: &T, dir: Sid, item: Sid) -> Result<bool, T::Error> {
    let mut cur = Some(dir);
    // Deeper than any path OneDrive takes (400 characters).
    for _ in 0..1024 {
        let Some(sid) = cur else { return Ok(false) };
        if sid == item {
            return Ok(true);
        }
        cur = t.base(sid)?.and_then(|b| b.parent);
    }
    Ok(true)
}

/// Suffix of the temporary names given to moves whose destination is being
/// vacated in the same round ([`crate::resolve`]).
pub(crate) const STAGING: &str = ".oneup-staging-";

/// The real name behind a staging name, if `name` is one.
fn unstaged(name: &str) -> Option<&str> {
    let i = name.rfind(STAGING)?;
    let n = &name[i + STAGING.len()..];
    (i > 0 && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| &name[..i])
}

/// `name` without any staging suffixes: the name the item is meant to have.
pub(crate) fn real_name(name: &str) -> &str {
    let mut n = name;
    while let Some(real) = unstaged(n) {
        n = real;
    }
    n
}

/// `name (conflict N).ext`, with N chosen so the folded result isn't in
/// `taken` (which it then joins).
pub fn conflict_name(name: &str, kind: NodeKind, taken: &mut BTreeSet<String>) -> String {
    let mut n = 1u32;
    loop {
        let candidate = conflict_candidate(name, kind, n);
        if taken.insert(fold(&candidate)) {
            return candidate;
        }
        n += 1;
    }
}

/// Inverse of [`conflict_candidate`] for file names.
pub fn conflict_original(name: &str) -> Option<String> {
    let (stem, rest) = name.rsplit_once(" (conflict ")?;
    let (n, ext) = rest.split_once(')')?;
    if stem.is_empty() || n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) || n.starts_with('0') {
        return None;
    }
    if !(ext.is_empty() || (ext.starts_with('.') && !ext.contains(['(', ')']))) {
        return None;
    }
    Some(format!("{stem}{ext}"))
}

/// The `n`th name [`conflict_name`] tries: `name (conflict N).ext`. For a
/// caller that asks whether each is taken instead of listing every name
/// in the folder first. An item under a staging name gets a conflict name
/// of its real name: the staging suffix isn't an extension.
pub fn conflict_candidate(name: &str, kind: NodeKind, n: u32) -> String {
    let name = real_name(name);
    let (stem, ext) = match (kind, name.rfind('.')) {
        // A leading dot (".gitignore") is part of the stem, not an extension.
        (NodeKind::File, Some(i)) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    format!("{stem} (conflict {n}){ext}")
}

struct Ctx<'t, T: Trees + ?Sized> {
    t: &'t T,
    /// One-way (backup): only this PC's changes travel ([`Flow::Backup`]).
    backup: bool,
    folder: Base,
    /// This folder on the local side, if it exists there now.
    local_dir: Option<LocalId>,
    /// Folded names present on either side, plus conflict names handed out.
    taken: BTreeSet<String>,
    out: Vec<Op>,
}

/// Decides every child of Synced folder `sid`. Returns no operations if the
/// row is gone or isn't a folder.
pub(crate) fn plan_folder<T: Trees + ?Sized>(t: &T, sid: Sid, flow: Flow) -> Result<Vec<Op>, T::Error> {
    let Some(folder) = t.base(sid)? else { return Ok(Vec::new()) };
    if folder.kind != NodeKind::Folder {
        return Ok(Vec::new());
    }
    let local = local_of(t, &folder)?;
    let remote = remote_of(t, &folder)?;
    let local_dir = local.present().filter(|n| n.kind == NodeKind::Folder).map(|n| n.id);
    let remote_dir = remote.present().filter(|n| n.kind == NodeKind::Folder).map(|n| n.id.clone());
    // Sorted by ID so the plan doesn't depend on the order a backend returns
    // rows in: SQLite and the simulation must plan identically (the
    // simulation checks this), and conflict names are handed out in order.
    let mut local_kids = match local_dir {
        Some(id) => t.local_children(id)?,
        None => Vec::new(),
    };
    local_kids.sort_by_key(|n| n.id);
    let mut remote_kids = match &remote_dir {
        Some(id) => t.remote_children(id)?,
        None => Vec::new(),
    };
    remote_kids.sort_by(|a, b| a.id.cmp(&b.id));
    let taken = local_kids.iter().map(|n| fold(&n.name)).chain(remote_kids.iter().map(|n| fold(&n.name))).collect();
    let mut cx = Ctx { t, backup: flow == Flow::Backup, folder, local_dir, taken, out: Vec::new() };

    let mut new_local = Vec::new();
    for n in local_kids {
        if t.base_by_local(n.id)?.is_none() {
            new_local.push(n);
        }
    }
    let mut new_remote = Vec::new();
    for n in remote_kids {
        if t.base_by_remote(&n.id)?.is_none() {
            new_remote.push(n);
        }
    }

    let mut new_local = LocalReplacements::new(new_local);
    // Atomic saves: the editor wrote a temp file and renamed it over the
    // original, so the original's file ID was deleted and a new one sits at
    // its name. That's an edit of the Synced file, not delete + create: the
    // cloud item keeps its ID and version history.
    let mut base_kids = t.base_children(sid)?;
    base_kids.sort_by_key(|b| b.sid);
    let mut adopted: HashMap<Sid, LocalNode> = HashMap::new();
    let mut remade = HashMap::new();
    for b in &base_kids {
        if b.kind == NodeKind::File
            && matches!(local_of(t, b)?, Seen::Deleted)
            && let Some(n) = new_local.take(NodeKind::File, &b.name)
        {
            adopted.insert(b.sid, n);
        } else if may_be_remade(t, b)?
            && let Some(n) = new_local.take(NodeKind::Folder, &b.name)
        {
            remade.insert(b.sid, n.id);
        }
    }

    for b in base_kids {
        if let Some(id) = remade.remove(&b.sid) {
            cx.out.push(Op::Record(Base { local: Some(id), ..b }));
            continue;
        }
        let adopted = adopted.remove(&b.sid);
        if same_file_again(&mut cx, &b, adopted.as_ref(), &mut new_remote)? {
            continue;
        }
        decide_synced(&mut cx, b, adopted)?;
    }
    decide_new(&mut cx, new_local.remaining(), new_remote)?;
    Ok(cx.out)
}

/// Atomic-save candidates in their original order. Name collisions consume
/// the first matching ID, without repeatedly scanning or shifting siblings.
struct LocalReplacements {
    nodes: Vec<Option<LocalNode>>,
    names: HashMap<(NodeKind, String), VecDeque<usize>>,
}

impl LocalReplacements {
    fn new(nodes: Vec<LocalNode>) -> Self {
        let mut names: HashMap<_, VecDeque<usize>> = HashMap::new();
        for (i, n) in nodes.iter().enumerate() {
            names.entry((n.kind, fold(&n.name))).or_default().push_back(i);
        }
        Self { nodes: nodes.into_iter().map(Some).collect(), names }
    }

    fn take(&mut self, kind: NodeKind, name: &str) -> Option<LocalNode> {
        let i = self.names.get_mut(&(kind, fold(name)))?.pop_front()?;
        self.nodes[i].take()
    }

    fn remaining(self) -> Vec<LocalNode> {
        self.nodes.into_iter().flatten().collect()
    }
}

#[cfg(test)]
#[path = "replacement_tests.rs"]
mod replacement_tests;

/// A Synced file deleted in the cloud, with a new cloud file of its name in the
/// same place (deleted and uploaded again), while this PC's file looks changed
/// (a new last-write time is enough). If the two have the same content there's
/// nothing to keep both of: the row takes the new item, and this returns true.
/// Different content takes the usual way, which keeps both.
fn same_file_again<T: Trees + ?Sized>(
    cx: &mut Ctx<'_, T>,
    b: &Base,
    adopted: Option<&LocalNode>,
    new_remote: &mut Vec<RemoteNode>,
) -> Result<bool, T::Error> {
    let t = cx.t;
    if b.kind != NodeKind::File || !matches!(remote_of(t, b)?, Seen::Deleted) {
        return Ok(false);
    }
    let l = match adopted {
        Some(n) => n.clone(),
        None => match local_of(t, b)? {
            Seen::Present(n) => n,
            _ => return Ok(false),
        },
    };
    if local_change(b, &l) != LocalChange::Changed
        || l.kind != NodeKind::File
        || local_loc(t, &l)? != b.parent.map(|p| (p, b.name.clone()))
    {
        return Ok(false);
    }
    let key = fold(&b.name);
    let Some(i) = new_remote.iter().position(|r| r.kind == NodeKind::File && fold(&r.name) == key) else {
        return Ok(false);
    };
    let r = &new_remote[i];
    if r.size != l.size || r.hash.is_none() {
        return Ok(false);
    }
    match l.hash {
        None => cx.out.push(Op::Hash(lpre(&l))),
        Some(h) if r.hash == Some(h) => cx.out.push(Op::Record(Base {
            local: Some(l.id),
            local_mtime: l.mtime,
            size: r.size,
            hash: r.hash,
            remote: Some(r.id.clone()),
            remote_etag: r.etag.clone(),
            ..b.clone()
        })),
        Some(_) => return Ok(false),
    }
    new_remote.remove(i);
    Ok(true)
}

/// Whether Synced folder `b` is deleted here while the cloud's is still where
/// it was. A new folder of its name in the same place is then the same folder,
/// deleted and made again (as build tools do). Like an atomic save, it keeps its
/// Synced row and its cloud item. Deletions under it still need their own evidence.
fn may_be_remade<T: Trees + ?Sized>(t: &T, b: &Base) -> Result<bool, T::Error> {
    if b.kind != NodeKind::Folder || b.local.is_none() || !matches!(local_of(t, b)?, Seen::Deleted) {
        return Ok(false);
    }
    let Some(parent) = b.parent else { return Ok(false) };
    let Seen::Present(r) = remote_of(t, b)? else { return Ok(false) };
    Ok(r.kind == NodeKind::Folder && remote_loc(t, &r)? == Some((parent, b.name.clone())))
}

/// Whether Synced folder `sid` is, or is under, one of the folders in `remade`
/// that a parent's plan links this round. Every folder between is deleted here
/// too. Its contents aren't deleted, they're in the new folder, which only the
/// next round sees: `Op::Record` marks them to be planned then.
pub(crate) fn under_remade<T: Trees + ?Sized>(t: &T, sid: Sid, remade: &HashSet<Sid>) -> Result<bool, T::Error> {
    let mut at = t.base(sid)?;
    while let Some(b) = at {
        if !matches!(local_of(t, &b)?, Seen::Deleted) {
            return Ok(false);
        }
        if remade.contains(&b.sid) {
            return Ok(true);
        }
        at = match b.parent {
            Some(p) => t.base(p)?,
            None => None,
        };
    }
    Ok(false)
}

fn hold(b: &Base, reason: HoldReason) -> Op {
    Op::Hold { sid: Some(b.sid), local: b.local, remote: b.remote.clone(), reason }
}

fn decide_synced<T: Trees + ?Sized>(cx: &mut Ctx<'_, T>, b: Base, adopted: Option<LocalNode>) -> Result<(), T::Error> {
    let t = cx.t;
    let l = match adopted {
        Some(n) => Seen::Present(n),
        None => local_of(t, &b)?,
    };
    let r = remote_of(t, &b)?;
    match (l, r) {
        (Seen::Present(l), Seen::Present(r)) => both(cx, &b, l, r),
        (Seen::Deleted, Seen::Present(r)) => local_gone(cx, &b, r),
        (Seen::Present(l), Seen::Deleted) => remote_gone(cx, &b, l),
        (Seen::Present(_), Seen::Missing) | (Seen::Missing, Seen::Present(_)) => {
            cx.out.push(hold(&b, HoldReason::MissingWithoutEvidence));
            Ok(())
        }
        // Deleted on both sides: nothing left to act on, only the record. A
        // folder's record goes last, once its children's records are gone.
        (Seen::Deleted, Seen::Deleted) => {
            if b.kind == NodeKind::File || !t.has_base_children(b.sid)? {
                cx.out.push(Op::Forget(b.sid));
            }
            Ok(())
        }
        // Missing on a side (hidden, or not found by a rescan or a mirror
        // rebuild): the record is kept, so an item that reappears is matched
        // with its history instead of looking new. Nothing to act on or hold.
        (Seen::Missing, _) | (_, Seen::Missing) => Ok(()),
    }
}

/// Present on both sides.
fn both<T: Trees + ?Sized>(cx: &mut Ctx<'_, T>, b: &Base, l: LocalNode, r: RemoteNode) -> Result<(), T::Error> {
    let t = cx.t;
    let file = b.kind == NodeKind::File && l.kind == NodeKind::File && r.kind == NodeKind::File;
    let lc = if file { local_change(b, &l) } else { LocalChange::Same };
    let rc = file && remote_changed(b, &r);

    // A backup settles location before content, even when both copies were
    // edited: the old agreed folder may already be gone.
    let here = b.parent.map(|p| (p, b.name.clone()));
    let lloc = local_loc(t, &l)?;
    let rloc = remote_loc(t, &r)?;
    let lm = lloc != here;
    // Moved here, and stepping aside in the cloud when a crash cut that short:
    // the cloud didn't move it anywhere, so this PC's move still goes up.
    let rm = rloc != here && !(lm && stepped_aside(&rloc, &here));
    if cx.backup && (lm || rm) {
        // One-way: the cloud follows this PC's layout, whoever moved it.
        if lm && rm && lloc == rloc {
            let Some((parent, _)) = lloc else { return Ok(()) };
            if b.kind == NodeKind::Folder && base_within(t, parent, b.sid)? {
                return Ok(());
            }
            cx.out.push(Op::Record(Base {
                parent: Some(parent),
                name: l.name.clone(),
                remote_etag: if rc { b.remote_etag.clone() } else { r.etag.clone() },
                ..b.clone()
            }));
            return Ok(());
        }
        if let Some((psid, _)) = &lloc
            && b.kind == NodeKind::Folder
            && let Some(to) = remote_dir(t, *psid)?
            && remote_within(t, &to, &r.id)?
        {
            // The cloud's layout would put the folder inside itself; wait
            // until this PC's moves settle it.
            return Ok(());
        }
        move_remote_to(cx, b, &r, lloc)?;
        return Ok(());
    }

    // Both changed content: identical edits are just recorded; otherwise
    // keep both (never last-writer-wins, `data-safety.md` invariant 9).
    if lc == LocalChange::Changed && rc {
        match l.hash {
            None => cx.out.push(Op::Hash(lpre(&l))),
            Some(h) if r.hash == Some(h) => cx.out.push(Op::Record(Base {
                local: Some(l.id),
                local_mtime: l.mtime,
                size: r.size,
                hash: r.hash,
                remote_etag: r.etag.clone(),
                ..b.clone()
            })),
            // One-way: this PC's version wins; the cloud's goes into its
            // version history.
            Some(_) if cx.backup => upload_over(cx, b, &l, &r)?,
            Some(_) => {
                let Some(dir) = l.parent else { return Ok(()) };
                let name = conflict_name(&l.name, NodeKind::File, &mut cx.taken);
                cx.out.push(Op::ConflictCopy { sid: b.sid, local: lpre(&l), dir, name });
            }
        }
        return Ok(());
    }

    if lm && rm && lloc == rloc {
        // Both moved to the same place. (Both "unknown" — moved into folders
        // not synced yet — is not the same place: wait for those folders.)
        let Some((parent, _)) = lloc else { return Ok(()) };
        if b.kind == NodeKind::Folder && base_within(t, parent, b.sid)? {
            return Ok(());
        }
        cx.out.push(Op::Record(Base {
            parent: Some(parent),
            name: l.name.clone(),
            // This records location only. Without a cloud hash, its old
            // agreed eTag must keep any pending content change visible.
            remote_etag: if rc { b.remote_etag.clone() } else { r.etag.clone() },
            ..b.clone()
        }));
        return Ok(());
    }
    if rm {
        // The cloud moved it (and if both moved, the cloud's location wins:
        // that's a move, not a loss).
        let Some((psid, name)) = rloc else { return Ok(()) };
        if b.kind == NodeKind::Folder && base_within(t, psid, b.sid)? {
            return Ok(());
        }
        let Some(to) = cx.local_dir_for(psid)? else { return Ok(()) };
        if b.kind == NodeKind::Folder && local_within(t, to, l.id)? {
            // Moved into each other on the two sides: following the cloud
            // would put the folder inside itself here, so undo the cloud's
            // move toward the local layout instead.
            move_remote_to(cx, b, &r, lloc)?;
        } else {
            cx.out.push(Op::MoveLocal { sid: b.sid, local: lpre(&l), to, parent: psid, name });
        }
        return Ok(());
    }
    if lm {
        let Some((psid, _)) = &lloc else { return Ok(()) };
        if b.kind == NodeKind::Folder
            && let Some(to) = remote_dir(t, *psid)?
            && remote_within(t, &to, &r.id)?
        {
            // Mirror case of the above: undo the local move, back to the
            // agreed location (where the cloud still has it).
            if let Some((psid, name)) = here
                && let Some(to) = cx.local_dir_for(psid)?
            {
                cx.out.push(Op::MoveLocal { sid: b.sid, local: lpre(&l), to, parent: psid, name });
            }
            return Ok(());
        }
        move_remote_to(cx, b, &r, lloc)?;
        return Ok(());
    }

    // Both sides settled on a staging name (its move's other half never
    // happened: the item was deleted on that side and then re-created from
    // this one, or a crash interrupted the round). Restore the real name
    // locally; the next round propagates it like any rename.
    if let Some(real) = unstaged(&b.name)
        && let Some(dir) = l.parent
        && !cx.backup
    {
        cx.out.push(Op::RenameLocal { local: lpre(&l), dir, name: real.to_owned() });
        return Ok(());
    }

    if file
        && b.local_mtime == STAMP_UNKNOWN
        && b.local == Some(l.id)
        && b.hash.is_some()
        && l.size == b.size
        && l.hash.is_none()
    {
        // An upload released its source before OneDrive answered. Hash
        // before planning another transfer of the same bytes.
        cx.out.push(Op::Hash(lpre(&l)));
        return Ok(());
    }
    // One-way: a file changed in the cloud gets this PC's version back (the
    // cloud's stays in OneDrive's version history).
    if cx.backup && rc {
        return upload_over(cx, b, &l, &r);
    }
    match (lc, rc) {
        (LocalChange::Changed, _) => {
            if let Some((psid, _)) = here
                && let Some(to) = cx.remote_dir_for(psid)?
            {
                cx.out.push(Op::Upload {
                    local: lpre(&l),
                    to,
                    parent: psid,
                    name: b.name.clone(),
                    replace: Some(rpre(&r)),
                    link: Link::Existing(b.sid),
                });
            }
        }
        (_, true) => {
            if let Some((psid, _)) = here
                && let Some(to) = cx.local_dir_for(psid)?
            {
                cx.out.push(Op::Download {
                    remote: rpre(&r),
                    to,
                    parent: psid,
                    name: b.name.clone(),
                    replace: Some(lpre(&l)),
                    link: Link::Existing(b.sid),
                });
            }
        }
        (LocalChange::Touched, false) => {
            cx.out.push(Op::Record(Base { local: Some(l.id), local_mtime: l.mtime, ..b.clone() }));
        }
        (LocalChange::Same, false) => {}
    }
    Ok(())
}

/// One-way: sends this PC's version of a synced file over the cloud's.
fn upload_over<T: Trees + ?Sized>(
    cx: &mut Ctx<'_, T>,
    b: &Base,
    l: &LocalNode,
    r: &RemoteNode,
) -> Result<(), T::Error> {
    if let Some(psid) = b.parent
        && let Some(to) = cx.remote_dir_for(psid)?
    {
        cx.out.push(Op::Upload {
            local: lpre(l),
            to,
            parent: psid,
            name: b.name.clone(),
            replace: Some(rpre(r)),
            link: Link::Existing(b.sid),
        });
    }
    Ok(())
}

/// Moves the cloud item to agreed location `loc` (once that folder exists
/// in the cloud).
fn move_remote_to<T: Trees + ?Sized>(
    cx: &mut Ctx<'_, T>,
    b: &Base,
    r: &RemoteNode,
    loc: Option<(Sid, String)>,
) -> Result<(), T::Error> {
    let Some((psid, name)) = loc else { return Ok(()) };
    if b.kind == NodeKind::Folder && base_within(cx.t, psid, b.sid)? {
        return Ok(());
    }
    let Some(to) = cx.remote_dir_for(psid)? else { return Ok(()) };
    cx.out.push(Op::MoveRemote { sid: b.sid, remote: rpre(r), to, parent: psid, name });
    Ok(())
}

/// Whether `at` is the agreed location `here` under a staging name of its name:
/// an item stepping aside (`resolve::step_aside`) whose row a crash kept from
/// being updated. That's no move anyone asked for.
fn stepped_aside(at: &Option<(Sid, String)>, here: &Option<(Sid, String)>) -> bool {
    match (at, here) {
        (Some((p, n)), Some((q, m))) => p == q && n != m && fold(real_name(n)) == fold(m),
        _ => false,
    }
}

/// Deleted locally (with evidence), present in the cloud.
fn local_gone<T: Trees + ?Sized>(cx: &mut Ctx<'_, T>, b: &Base, r: RemoteNode) -> Result<(), T::Error> {
    if cx.backup {
        // One-way: deletions on this PC never reach the cloud.
        return Ok(());
    }
    let t = cx.t;
    let here = b.parent.map(|p| (p, b.name.clone()));
    let rloc = remote_loc(t, &r)?;
    let rc = b.kind == NodeKind::File && remote_changed(b, &r);
    // Detached by a conflict copy: the file here was renamed aside, not
    // deleted, and the cloud's keeps its name. Unchanged there (the conflict
    // was planned from a listing behind the cloud), it still comes back.
    let detached = b.local.is_none();
    if rc || (rloc != here && !stepped_aside(&rloc, &here)) || detached {
        // Changed or moved in the cloud since: that change wins over the
        // deletion. Re-create it here at the cloud's location.
        let Some((psid, name)) = rloc else { return Ok(()) };
        if b.kind == NodeKind::Folder && base_within(t, psid, b.sid)? {
            return Ok(());
        }
        let Some(to) = cx.local_dir_for(psid)? else { return Ok(()) };
        let link = Link::Existing(b.sid);
        cx.out.push(match b.kind {
            NodeKind::File => Op::Download { remote: rpre(&r), to, parent: psid, name, replace: None, link },
            NodeKind::Folder => Op::MkdirLocal { remote: rpre(&r), to, parent: psid, name, link },
        });
        return Ok(());
    }
    // Deleting a cloud folder deletes everything in it, including anything
    // we haven't seen yet, so only empty folders are deleted: children go
    // first, each under its own preconditions. Their Synced rows must be
    // settled first too: deleting the folder drops its row, and a child row
    // left pointing at it would never be planned again.
    if b.kind == NodeKind::File || (!t.has_remote_children(&r.id)? && !t.has_base_children(b.sid)?) {
        cx.out.push(Op::DeleteRemote { sid: b.sid, remote: rpre(&r) });
    }
    Ok(())
}

/// Deleted in the cloud (with evidence), present locally.
fn remote_gone<T: Trees + ?Sized>(cx: &mut Ctx<'_, T>, b: &Base, l: LocalNode) -> Result<(), T::Error> {
    let t = cx.t;
    let here = b.parent.map(|p| (p, b.name.clone()));
    let lloc = local_loc(t, &l)?;
    // "Touched" counts as unchanged: the hash proved the content is what
    // was synced, so the cloud's recycle bin and version history hold it.
    let lc = b.kind == NodeKind::File && local_change(b, &l) == LocalChange::Changed;
    // One-way: what this PC has, the cloud gets back.
    if lc || (lloc != here && !stepped_aside(&lloc, &here)) || cx.backup {
        let Some((psid, name)) = lloc else { return Ok(()) };
        if b.kind == NodeKind::Folder && base_within(t, psid, b.sid)? {
            return Ok(());
        }
        let Some(to) = cx.remote_dir_for(psid)? else { return Ok(()) };
        let link = Link::Existing(b.sid);
        cx.out.push(match b.kind {
            NodeKind::File => Op::Upload { local: lpre(&l), to, parent: psid, name, replace: None, link },
            NodeKind::Folder => Op::MkdirRemote { local: lpre(&l), to, parent: psid, name, link },
        });
        return Ok(());
    }
    if b.kind == NodeKind::File || (!t.has_local_children(l.id)? && !t.has_base_children(b.sid)?) {
        cx.out.push(Op::RecycleLocal { sid: b.sid, local: lpre(&l) });
    }
    Ok(())
}

impl<T: Trees + ?Sized> Ctx<'_, T> {
    /// The local folder for agreed folder `psid`, as a destination. If it was
    /// deleted locally, something must now go into it, so it is re-created
    /// first ("resurrected", `sync-engine.md` § Folders) and the caller
    /// waits a round.
    fn local_dir_for(&mut self, psid: Sid) -> Result<Option<LocalId>, T::Error> {
        let t = self.t;
        if let Some(d) = local_dir(t, psid)? {
            return Ok(Some(d));
        }
        if self.backup {
            return Ok(None);
        }
        if let Some(pb) = t.base(psid)?
            && pb.sid != ROOT
            && matches!(local_of(t, &pb)?, Seen::Deleted)
            && let Seen::Present(pr) = remote_of(t, &pb)?
        {
            self.out.extend(resurrect_local(t, pb.sid, &pr)?);
        }
        Ok(None)
    }

    /// Mirror image of [`Self::local_dir_for`].
    fn remote_dir_for(&mut self, psid: Sid) -> Result<Option<RemoteId>, T::Error> {
        let t = self.t;
        if let Some(d) = remote_dir(t, psid)? {
            return Ok(Some(d));
        }
        if let Some(pb) = t.base(psid)?
            && pb.sid != ROOT
            && matches!(remote_of(t, &pb)?, Seen::Deleted)
            && let Seen::Present(pl) = local_of(t, &pb)?
        {
            self.out.extend(resurrect_remote(t, pb.sid, &pl)?);
        }
        Ok(None)
    }
}

/// Items without a Synced row, paired by folded name.
fn decide_new<T: Trees + ?Sized>(
    cx: &mut Ctx<'_, T>,
    new_local: Vec<LocalNode>,
    new_remote: Vec<RemoteNode>,
) -> Result<(), T::Error> {
    let mut groups: BTreeMap<String, (Vec<LocalNode>, Vec<RemoteNode>)> = BTreeMap::new();
    for n in new_local {
        groups.entry(fold(&n.name)).or_default().0.push(n);
    }
    for n in new_remote {
        groups.entry(fold(&n.name)).or_default().1.push(n);
    }
    let parent = cx.folder.sid;
    for (_, (mut locals, mut remotes)) in groups {
        if locals.len() > 1 {
            // Case-sensitive folder with names differing only in case.
            for l in locals {
                cx.out.push(Op::Hold { sid: None, local: Some(l.id), remote: None, reason: HoldReason::NameClash });
            }
            continue;
        }
        match (locals.pop(), remotes.pop()) {
            (Some(l), Some(r)) => pair_new(cx, l, r),
            (Some(l), None) => {
                let Some(to) = cx.remote_dir_for(parent)? else { continue };
                let (local, name, link) = (lpre(&l), l.name, Link::New);
                cx.out.push(match l.kind {
                    NodeKind::File => Op::Upload { local, to, parent, name, replace: None, link },
                    NodeKind::Folder => Op::MkdirRemote { local, to, parent, name, link },
                });
            }
            // One-way: what's only in the cloud stays there.
            (None, Some(_)) if cx.backup => {}
            (None, Some(r)) => {
                let Some(to) = cx.local_dir_for(parent)? else { continue };
                let (remote, name, link) = (rpre(&r), r.name, Link::New);
                cx.out.push(match r.kind {
                    NodeKind::File => Op::Download { remote, to, parent, name, replace: None, link },
                    NodeKind::Folder => Op::MkdirLocal { remote, to, parent, name, link },
                });
            }
            (None, None) => {}
        }
    }
    Ok(())
}

/// A new local item and a new cloud item with the same name: the first-sync
/// adoption case, or both sides created the same name independently.
fn pair_new<T: Trees + ?Sized>(cx: &mut Ctx<'_, T>, l: LocalNode, r: RemoteNode) {
    let parent = cx.folder.sid;
    // The Synced row takes the *local* name; if the cloud's differs in case,
    // the next round renames the local item to match the cloud.
    let pair = |kind, size, hash| Op::Pair {
        local: lpre(&l),
        remote: rpre(&r),
        parent,
        name: l.name.clone(),
        kind,
        size,
        hash,
    };
    let same = match (l.kind, r.kind) {
        (NodeKind::Folder, NodeKind::Folder) => {
            cx.out.push(pair(NodeKind::Folder, 0, None));
            return;
        }
        (NodeKind::File, NodeKind::File) if l.size == r.size && r.hash.is_some() => match l.hash {
            None => {
                cx.out.push(Op::Hash(lpre(&l)));
                return;
            }
            Some(h) => r.hash == Some(h),
        },
        _ => false,
    };
    if same {
        cx.out.push(pair(NodeKind::File, r.size, r.hash));
    } else if cx.backup {
        // One-way: this PC's file replaces the cloud's (kept in its version
        // history). A file and a folder can't replace each other: held.
        let to = cx.folder.remote.clone();
        match (l.kind, r.kind, to) {
            (NodeKind::File, NodeKind::File, Some(to)) => cx.out.push(Op::Upload {
                local: lpre(&l),
                to,
                parent,
                name: l.name.clone(),
                replace: Some(rpre(&r)),
                link: Link::New,
            }),
            _ => cx.out.push(Op::Hold {
                sid: None,
                local: Some(l.id),
                remote: Some(r.id.clone()),
                reason: HoldReason::OneWay,
            }),
        }
    } else if let Some(dir) = cx.local_dir {
        // Different content (or file vs folder): keep both. The local one
        // moves aside and is uploaded under its new name next round.
        // Two PCs can independently choose the same numbered copy. If
        // their original is still here, keep both edits beside it instead
        // of making a conflict copy of a conflict copy.
        let original = conflict_original(&l.name)
            .filter(|s| l.kind == NodeKind::File && r.kind == NodeKind::File && cx.taken.contains(&fold(s)));
        let name = conflict_name(original.as_deref().unwrap_or(&l.name), l.kind, &mut cx.taken);
        cx.out.push(Op::RenameLocal { local: lpre(&l), dir, name });
    }
}

/// Re-creates Synced folder `sid` locally (at the cloud's location `r`). If
/// its parent was deleted locally too, the parent goes first: the walk goes
/// up to the highest deleted ancestor, and later rounds work back down. The
/// depth is bounded by the tree's.
fn resurrect_local<T: Trees + ?Sized>(t: &T, sid: Sid, r: &RemoteNode) -> Result<Option<Op>, T::Error> {
    let Some((psid, name)) = remote_loc(t, r)? else { return Ok(None) };
    if base_within(t, psid, sid)? {
        return Ok(None);
    }
    if let Some(to) = local_dir(t, psid)? {
        return Ok(Some(Op::MkdirLocal { remote: rpre(r), to, parent: psid, name, link: Link::Existing(sid) }));
    }
    let Some(pb) = t.base(psid)? else { return Ok(None) };
    if pb.sid == ROOT || !matches!(local_of(t, &pb)?, Seen::Deleted) {
        return Ok(None);
    }
    match remote_of(t, &pb)? {
        Seen::Present(pr) => resurrect_local(t, pb.sid, &pr),
        _ => Ok(None),
    }
}

/// Mirror image of [`resurrect_local`].
fn resurrect_remote<T: Trees + ?Sized>(t: &T, sid: Sid, l: &LocalNode) -> Result<Option<Op>, T::Error> {
    let Some((psid, name)) = local_loc(t, l)? else { return Ok(None) };
    if base_within(t, psid, sid)? {
        return Ok(None);
    }
    if let Some(to) = remote_dir(t, psid)? {
        return Ok(Some(Op::MkdirRemote { local: lpre(l), to, parent: psid, name, link: Link::Existing(sid) }));
    }
    let Some(pb) = t.base(psid)? else { return Ok(None) };
    if pb.sid == ROOT || !matches!(remote_of(t, &pb)?, Seen::Deleted) {
        return Ok(None);
    }
    match local_of(t, &pb)? {
        Seen::Present(pl) => resurrect_remote(t, pb.sid, &pl),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_names_keep_the_extension_and_skip_taken_ones() {
        let mut taken: BTreeSet<String> = [fold("report (conflict 1).docx")].into();
        assert_eq!(conflict_name("Report.docx", NodeKind::File, &mut taken), "Report (conflict 2).docx");
        assert_eq!(conflict_name(".gitignore", NodeKind::File, &mut taken), ".gitignore (conflict 1)");
        assert_eq!(
            conflict_name("v1.2", NodeKind::Folder, &mut taken),
            "v1.2 (conflict 1)",
            "folders have no extension"
        );
        assert!(taken.contains(&fold("report (conflict 2).docx")), "handed-out names are reserved");
    }

    #[test]
    fn staging_names_are_recognised_exactly() {
        assert_eq!(unstaged("a.txt.oneup-staging-1"), Some("a.txt"));
        assert_eq!(unstaged("a.oneup-staging-12"), Some("a"));
        assert_eq!(unstaged("a.oneup-staging-"), None);
        assert_eq!(unstaged("a.oneup-staging-x"), None);
        assert_eq!(unstaged(".oneup-staging-1"), None, "no real name left");
        assert_eq!(unstaged("plain.txt"), None);
        assert_eq!(real_name("b.oneup-staging-1.oneup-staging-2"), "b");
        assert_eq!(real_name("plain.txt"), "plain.txt");
    }

    /// An item still under a staging name can need a conflict name (a
    /// listing behind the cloud moved it back and forth, simulation seed
    /// 3727). The name is the real one's: the staging suffix isn't taken for
    /// the extension, which would leave `Report.docx (conflict 1)` once the
    /// suffix is dropped, a file Windows no longer opens as a document.
    #[test]
    fn conflict_names_of_staging_names_are_the_real_names() {
        let mut taken = BTreeSet::new();
        let name = |n: &str, taken: &mut BTreeSet<String>| conflict_name(n, NodeKind::File, taken);
        assert_eq!(name("Report.docx.oneup-staging-1", &mut taken), "Report (conflict 1).docx");
        assert_eq!(name("b.oneup-staging-1.oneup-staging-2", &mut taken), "b (conflict 1)");
    }
}
