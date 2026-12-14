//! Conflicts: a file changed on both sides, kept as two copies (the file
//! and `name (conflict N).ext` beside it). `oneup conflicts` and the
//! settings window's **Recovery** page list them side by side, with which
//! is newer, and take the answer: keep this one, keep that one, or keep
//! both.
//!
//! Keeping one is queued in `meta` ([`KEY`]) for the agent, whose next
//! round adds the answer's steps (`oneup_exec::recover::conflict_ops`) to
//! its plan: the copy not kept goes into the version store as a deletion
//! made here, and OneDrive's copy into its recycle bin; keeping the
//! conflict copy also renames it to the file's name. They go through the
//! safety gate and the effects layer like any operation, each under its own
//! precondition, so a copy changed since the answer is left alone. Keeping
//! both changes nothing.

use anyhow::{Result, bail};
use oneup_exec::recover::{self, Conflict, Copy, Keep};
use oneup_store::{ActivityEntry, ActivityOutcome, LocalKind, LocalRow, Ops, Store};
use oneup_sync::{LocalId, Op};
use serde_json::{Value, json};

/// In `meta`: the answers waiting for the agent (JSON).
pub const KEY: &str = "conflicts.answer";

/// At most this many wait, and are listed.
pub const MAX: usize = 1_000;

/// A conflict as listed: the two copies and where they are.
#[derive(Debug, Clone)]
pub struct Listed {
    pub conflict: Conflict,
    /// The file's path, relative to the synced folder (`/docs/r.txt`).
    pub path: String,
    pub copy_path: String,
}

/// The conflicts in the synced folder, at most [`MAX`]. Found by name (a
/// search of the Local tree's names, as the Files page's search is: for
/// someone asking, not for anything that runs by itself).
pub fn list(o: &Ops<'_>) -> oneup_store::Result<Vec<Listed>> {
    Ok(review(o)?.0)
}

/// A renamed copy may be waiting for its first upload. It has no Synced
/// identity to discard or replace, so never serialize it as an answer.
pub struct Pending {
    pub path: String,
    pub copy_path: String,
    original: LocalRow,
    copy: LocalRow,
    folder: oneup_sync::Sid,
}

impl Pending {
    pub fn local_id(&self) -> String {
        format!("{:x}", self.copy.file_id)
    }

    pub fn to_json(&self) -> Value {
        let side = |r: &LocalRow| json!({"name": r.name, "size": r.size, "local": format!("{:x}", r.file_id)});
        json!({
            "pending": true, "path": self.path, "copy_path": self.copy_path,
            "original": side(&self.original), "copy": side(&self.copy),
            "original_ms": filetime_ms(self.original.mtime), "copy_ms": filetime_ms(self.copy.mtime),
        })
    }
}

fn pending(o: &Ops<'_>, copy: LocalRow) -> oneup_store::Result<Option<Pending>> {
    let Some(name) = recover::conflict_original(&copy.name) else { return Ok(None) };
    let Some(parent) = copy.parent_id else { return Ok(None) };
    let siblings = o.local_named(parent, &name)?;
    let [original] = siblings.as_slice() else { return Ok(None) };
    if [original, &copy].iter().any(|r| r.kind != LocalKind::File || r.name_lossy || r.skip != oneup_store::Skip::None)
    {
        return Ok(None);
    }
    let Some(folder) = o.synced_by_local(parent)? else { return Ok(None) };
    let Some(base) = o.synced_by_local(original.file_id)? else { return Ok(None) };
    if base.parent != Some(folder.sid) || !oneup_sync::same_name(&base.name, &original.name) {
        return Ok(None);
    }
    let Some(path) = o.local_path_of(original.file_id)? else { return Ok(None) };
    let Some(copy_path) = o.local_path_of(copy.file_id)? else { return Ok(None) };
    Ok(Some(Pending {
        path: slashed(&path),
        copy_path: slashed(&copy_path),
        original: original.clone(),
        copy,
        folder: folder.sid,
    }))
}

/// An indexed lookup for one failure or retry, including records saved
/// before the window distinguished a blocked conflict upload.
pub fn pending_at(o: &Ops<'_>, path: &str) -> oneup_store::Result<Option<Pending>> {
    if !path.contains(" (conflict ") {
        return Ok(None);
    }
    let Some(id) = crate::resolve::local_at(o, path)? else { return Ok(None) };
    if o.synced_by_local(id.0)?.is_some() {
        return Ok(None);
    }
    let Some(copy) = o.local_get(id.0)? else { return Ok(None) };
    pending(o, copy)
}

/// A refusal can leave the folder clean. Ask the planner to revisit it
/// even if no further filesystem change has occurred.
pub fn retry(store: &mut Store, path: &str, local: &str) -> Result<()> {
    let marked = store.write(|o| {
        let Some(p) = pending_at(o, path)? else { return Ok(false) };
        if p.local_id() != local {
            return Ok(false);
        }
        o.dirty_mark_synced(&[p.folder])?;
        Ok(true)
    })?;
    if !marked {
        bail!("The conflict changed. Refresh the list.")
    }
    Ok(())
}

pub fn review(o: &Ops<'_>) -> oneup_store::Result<(Vec<Listed>, Vec<Pending>)> {
    let mut waiting = Vec::new();
    let mut folders: Vec<oneup_sync::Sid> = Vec::new();
    for row in o.local_find(" (conflict ", MAX * 4)? {
        if let Some(b) = o.synced_by_local(row.file_id)? {
            if let Some(p) = b.parent
                && !folders.contains(&p)
            {
                folders.push(p);
            }
        } else if waiting.len() < MAX
            && let Some(p) = pending(o, row)?
        {
            waiting.push(p);
        }
    }
    let mut out = Vec::new();
    for f in folders {
        for c in recover::conflicts_in(o, f)? {
            let path = o.local_path_of(c.original.local.0)?.unwrap_or_default();
            let copy_path = o.local_path_of(c.copy.local.0)?.unwrap_or_default();
            out.push(Listed { conflict: c, path: slashed(&path), copy_path: slashed(&copy_path) });
            if out.len() >= MAX {
                return Ok((out, waiting));
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path).then(a.copy_path.cmp(&b.copy_path)));
    Ok((out, waiting))
}

fn slashed(p: &str) -> String {
    let p = p.replace('\\', "/");
    if p.starts_with('/') { p } else { format!("/{p}") }
}

/// The stamps an answer is bound to go out as strings: a FILETIME (about
/// 1.3e17) is past JavaScript's 2^53, so the window would hand back a
/// rounded time and every answer would look stale.
fn copy_json(c: &Copy) -> Value {
    json!({
        "sid": c.sid.to_string(),
        "name": c.name,
        "local": format!("{:x}", c.local.0),
        "size": c.size,
        "mtime": c.mtime.to_string(),
    })
}

/// A string, or a number from an answer queued before stamps were strings.
fn int_of<T: std::str::FromStr + TryFrom<i64> + TryFrom<u64>>(v: &Value) -> Option<T> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => {
            n.as_i64().and_then(|i| T::try_from(i).ok()).or_else(|| n.as_u64().and_then(|u| T::try_from(u).ok()))
        }
        _ => None,
    }
}

fn copy_of(v: &Value) -> Option<Copy> {
    Some(Copy {
        sid: int_of(v.get("sid")?)?,
        name: v.get("name")?.as_str()?.to_string(),
        local: LocalId(u128::from_str_radix(v.get("local")?.as_str()?, 16).ok()?),
        size: int_of(v.get("size")?)?,
        mtime: int_of(v.get("mtime")?)?,
    })
}

/// A conflict as JSON, for the window and `--json`: both copies, their
/// sizes and last-write times, and which is newer.
pub fn to_json(l: &Listed) -> Value {
    let c = &l.conflict;
    let newer = match c.original.mtime.cmp(&c.copy.mtime) {
        std::cmp::Ordering::Greater => "original",
        std::cmp::Ordering::Less => "copy",
        std::cmp::Ordering::Equal => "",
    };
    json!({
        "folder": c.folder,
        "path": l.path,
        "copy_path": l.copy_path,
        "original": copy_json(&c.original),
        "copy": copy_json(&c.copy),
        // FILETIME to Unix ms, for showing.
        "original_ms": filetime_ms(c.original.mtime),
        "copy_ms": filetime_ms(c.copy.mtime),
        "newer": newer,
    })
}

/// FILETIME (100 ns since 1601) to Unix ms.
pub fn filetime_ms(ft: i64) -> i64 {
    ft / 10_000 - 11_644_473_600_000
}

/// The conflict as `v` lists it ([`to_json`]).
pub fn from_json(v: &Value) -> Option<Conflict> {
    Some(Conflict {
        folder: v.get("folder")?.as_u64()?,
        original: copy_of(v.get("original")?)?,
        copy: copy_of(v.get("copy")?)?,
    })
}

fn keep_name(k: Keep) -> &'static str {
    match k {
        Keep::Original => "original",
        Keep::Copy => "copy",
    }
}

fn read_queue(o: &Ops<'_>) -> oneup_store::Result<Vec<(Conflict, Keep)>> {
    let Some(text) = o.meta_get(KEY)? else { return Ok(Vec::new()) };
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let keep = match a.get("keep")?.as_str()? {
                "original" => Keep::Original,
                "copy" => Keep::Copy,
                _ => return None,
            };
            Some((from_json(a.get("conflict")?)?, keep))
        })
        .collect())
}

fn write_queue(o: &Ops<'_>, q: &[(Conflict, Keep)]) -> oneup_store::Result<()> {
    if q.is_empty() {
        return o.meta_delete(KEY);
    }
    let v: Vec<Value> = q
        .iter()
        .map(|(c, k)| {
            json!({ "conflict": {
                "folder": c.folder, "original": copy_json(&c.original), "copy": copy_json(&c.copy),
            }, "keep": keep_name(*k) })
        })
        .collect();
    o.meta_set(KEY, &Value::Array(v).to_string())
}

/// Queues the answer `keep` for conflict `c`, which must still be exactly as
/// listed (both copies' sizes and times). The caller nudges the agent.
pub fn answer(store: &mut Store, c: &Conflict, keep: Keep) -> Result<()> {
    answer_batch(store, std::slice::from_ref(c), keep)
}

/// Queue exactly the reviewed set in one transaction. A shared original can
/// be kept for several conflicts, but replacing it requires choosing one copy.
pub fn answer_batch(store: &mut Store, listed: &[Conflict], keep: Keep) -> Result<()> {
    if listed.is_empty() || listed.len() > MAX {
        bail!("invalid conflict batch size");
    }

    store.write(|o| {
        let mut queue = read_queue(o)?;
        if queue.len() + listed.len() > MAX {
            return Ok(Err(anyhow::anyhow!("{MAX} answers wait already; let the agent catch up")));
        }
        let mut by_folder = std::collections::HashMap::new();
        for c in listed {
            if queue.iter().any(|(other, choice)| overlaps(c, keep, other, *choice)) {
                return Ok(Err(anyhow::anyhow!(
                    "Some conflicts overlap or already have answers. Resolve them individually or wait for sync."
                )));
            }
            let conflicts = match by_folder.entry(c.folder) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(recover::conflicts_in(o, c.folder)?),
            };
            if !conflicts.contains(c) {
                return Ok(Err(anyhow::anyhow!("A listed conflict changed. Review the list again.")));
            }
            queue.push((c.clone(), keep));
        }
        write_queue(o, &queue)?;
        Ok(Ok(()))
    })?
}

fn overlaps(a: &Conflict, keep_a: Keep, b: &Conflict, keep_b: Keep) -> bool {
    a.copy.sid == b.copy.sid
        || a.copy.sid == b.original.sid
        || a.original.sid == b.copy.sid
        || (a.original.sid == b.original.sid && (keep_a == Keep::Copy || keep_b == Keep::Copy))
}

/// The answers a round takes in ([`queued`]).
#[derive(Debug, Default, Clone)]
pub struct Queued {
    pub ops: Vec<Op>,
    /// For each answer still standing: the conflict, and its steps.
    answers: Vec<(Conflict, Keep, Vec<Op>)>,
    pub log: Vec<ActivityEntry>,
}

fn entry(outcome: ActivityOutcome, path: String, detail: String) -> ActivityEntry {
    ActivityEntry { seq: 0, at_ms: crate::sync::now_ms(), outcome, action: "conflict".into(), path, detail }
}

/// The queued answers' steps for this round. An answer whose conflict
/// changed since is dropped, and logged.
pub fn queued(store: &mut Store) -> Result<Queued> {
    Ok(store.write(|o| {
        let q = read_queue(o)?;
        let mut out = Queued::default();
        let mut keep = Vec::new();
        for (c, k) in q {
            let path = o.local_path_of(c.original.local.0)?.map(|p| slashed(&p)).unwrap_or_default();
            match recover::conflict_ops(o, &c, k)? {
                Some(ops) => {
                    out.ops.extend(ops.iter().cloned());
                    out.answers.push((c.clone(), k, ops));
                    keep.push((c, k));
                }
                None => out.log.push(entry(
                    ActivityOutcome::Failed,
                    path,
                    "not answered: one of the copies changed or went since".into(),
                )),
            }
        }
        write_queue(o, &keep)?;
        Ok(out)
    })?)
}

/// After the round: an answer whose steps all ran is done; one with a step
/// skipped or failed is dropped (its conflict changed meanwhile); one whose
/// steps didn't run (a safety stop, a pause) waits for the next round.
pub fn ran(store: &mut Store, q: &Queued, report: &oneup_exec::Report) -> Result<()> {
    if q.answers.is_empty() {
        return Ok(());
    }
    let ran = |op: &Op| report.done.contains(op);
    let stuck = |op: &Op| report.skipped.iter().any(|(o, _)| o == op) || report.failed.iter().any(|(o, _)| o == op);
    store.write(|o| {
        let mut left = read_queue(o)?;
        let mut log = Vec::new();
        for (c, k, ops) in &q.answers {
            let path = o.local_path_of(c.original.local.0)?.map(|p| slashed(&p)).unwrap_or_default();
            if ops.iter().all(ran) {
                let kept = match k {
                    Keep::Original => format!("kept {}; {} to the version store", c.original.name, c.copy.name),
                    Keep::Copy => {
                        format!("kept {} as {}; the other to the version store", c.copy.name, c.original.name)
                    }
                };
                log.push(entry(ActivityOutcome::Done, path, kept));
            } else if ops.iter().any(stuck) {
                log.push(entry(ActivityOutcome::Failed, path, "not answered: a copy changed meanwhile".into()));
            } else {
                continue;
            }
            left.retain(|(x, _)| x != c);
        }
        write_queue(o, &left)?;
        o.activity_add(&log)?;
        Ok(())
    })?;
    Ok(())
}

/// Parses `original`, `copy` or `both`.
pub fn parse_keep(s: &str) -> Result<Option<Keep>> {
    Ok(match s {
        "original" | "this" => Some(Keep::Original),
        "copy" | "that" => Some(Keep::Copy),
        "both" => None,
        _ => bail!("keep original, copy or both"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use oneup_store::{LocalKind, LocalRow, Skip};
    use oneup_sync::{Base, NodeKind, ROOT};

    fn conflict_store() -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|o| {
                for (sid, name) in [(ROOT, ""), (2, "a.txt"), (3, "a (conflict 1).txt"), (4, "a (conflict 2).txt")] {
                    let root = sid == ROOT;
                    let row = LocalRow {
                        file_id: u128::from(sid),
                        parent_id: (!root).then_some(u128::from(ROOT)),
                        name: name.into(),
                        name_lossy: false,
                        kind: if root { LocalKind::Root } else { LocalKind::File },
                        size: 12,
                        mtime: 45,
                        attributes: 0,
                        reparse_tag: 0,
                        skip: Skip::None,
                    };
                    if root {
                        o.local_begin(
                            &oneup_store::LocalRoot {
                                path: String::new(),
                                volume_serial: 1,
                                root_file_id: row.file_id,
                                rules: String::new(),
                                journal: None,
                                started_at_ms: 1,
                                finished_at_ms: None,
                                sync_root_provider: None,
                            },
                            &row,
                        )?;
                    } else {
                        o.local_put(&row)?;
                    }
                    o.synced_put(&Base {
                        sid,
                        parent: (!root).then_some(ROOT),
                        name: name.into(),
                        kind: if root { NodeKind::Folder } else { NodeKind::File },
                        size: 12,
                        hash: None,
                        local: Some(LocalId(u128::from(sid))),
                        local_mtime: 45,
                        remote: None,
                        remote_etag: String::new(),
                    })?;
                }
                Ok(())
            })
            .unwrap();

        store
    }

    #[test]
    fn an_unuploaded_copy_can_be_retried_but_never_discarded_as_a_synced_copy() {
        let mut store = conflict_store();
        let old = store.read(list).unwrap()[0].conflict.clone();
        store
            .write(|o| {
                o.synced_remove(3)?;
                o.meta_set(
                    crate::unsynced::KEY,
                    r#"{"items":[["/a (conflict 1).txt","special"],["/link.txt","special"]]}"#,
                )?;
                o.dirty_clear(o.dirty_last()?)?;
                Ok(())
            })
            .unwrap();
        let (ready, waiting) = store.read(review).unwrap();
        assert_eq!((ready.len(), waiting.len()), (1, 1));
        let p = &waiting[0];
        assert_eq!(p.path, "/a.txt");
        assert_eq!(p.copy_path, "/a (conflict 1).txt");
        let failures = crate::unsynced::for_review(&store).unwrap();
        assert_eq!(failures.items[0].why, crate::unsynced::Why::ConflictUpload);
        assert_eq!(failures.items[1].why, crate::unsynced::Why::Special);
        assert!(from_json(&p.to_json()).is_none());
        assert!(answer(&mut store, &old, Keep::Original).is_err());
        assert!(retry(&mut store, &p.copy_path, "4").is_err());
        assert_eq!(store.read(|o| o.dirty_count()).unwrap(), 0);
        retry(&mut store, &p.copy_path, "3").unwrap();
        assert!(store.read(|o| o.dirty_count()).unwrap() > 0);
        assert!(store.read(read_queue).unwrap().is_empty());
        store
            .write(|o| {
                let mut original = o.local_get(2)?.unwrap();
                original.name = "other.txt".into();
                o.local_update(&original)
            })
            .unwrap();
        let (ready, waiting) = store.read(review).unwrap();
        assert!(ready.is_empty() && waiting.is_empty());
        assert_eq!(crate::unsynced::for_review(&store).unwrap().items[0].why, crate::unsynced::Why::Special);
        assert!(retry(&mut store, &p.copy_path, "3").is_err());
    }

    #[test]
    fn a_stale_or_ambiguous_batch_does_not_queue_a_partial_answer() {
        let mut store = conflict_store();
        let listed = store.read(|o| recover::conflicts_in(o, ROOT)).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(answer_batch(&mut store, &listed, Keep::Copy).is_err());
        let mut stale = listed.clone();
        stale[1].copy.mtime += 1;
        assert!(answer_batch(&mut store, &stale, Keep::Original).is_err());
        assert!(store.read(read_queue).unwrap().is_empty());

        answer_batch(&mut store, &listed, Keep::Original).unwrap();
        let queued = store.read(read_queue).unwrap();
        assert_eq!(queued, listed.into_iter().map(|c| (c, Keep::Original)).collect::<Vec<_>>());
    }

    /// The window is JavaScript: every number in what it hands back has been
    /// through an f64. A real FILETIME must survive that.
    #[test]
    fn a_conflict_survives_the_windows_number_rounding() {
        let ft = 134_073_259_200_000_001_i64; // a 2025 FILETIME, odd so rounding shows
        let mk =
            |sid, name: &str| Copy { sid, name: name.into(), local: LocalId(u128::from(sid)), size: 12, mtime: ft };
        let c = Conflict { folder: ROOT, original: mk(2, "a.txt"), copy: mk(3, "a (conflict 1).txt") };
        let listed = Listed { conflict: c.clone(), path: "/a.txt".into(), copy_path: "/a (conflict 1).txt".into() };

        // What JSON.parse then JSON.stringify does: every number to f64,
        // written back without a fraction when it is whole.
        fn through_js(v: &Value) -> Value {
            match v {
                Value::Number(n) => json!(n.as_f64().unwrap() as i64),
                Value::Array(a) => Value::Array(a.iter().map(through_js).collect()),
                Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), through_js(v))).collect()),
                other => other.clone(),
            }
        }
        assert_eq!(from_json(&through_js(&to_json(&listed))), Some(c.clone()));

        // An answer queued with number stamps still reads.
        let old = json!({ "sid": 2, "name": "a.txt", "local": "2", "size": 12, "mtime": ft });
        assert_eq!(copy_of(&old), Some(c.original));
    }
}
