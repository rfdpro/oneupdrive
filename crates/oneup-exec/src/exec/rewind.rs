//! Running a rewind's steps ([`Op::Rewind`], `oneup_sync::rewind`).
//!
//! Each step changes OneDrive under its own precondition (the planned eTag,
//! or for a folder to remove, that OneDrive reports it empty), or sets this
//! PC's copy aside into the version store by handle. None writes the Synced
//! tree's agreed state: the next round sees OneDrive changed and brings
//! this PC along, through the gate, as for any change made in OneDrive.

use std::fs::File;
use std::io::Seek as _;
use std::sync::Arc;

use oneup_effects::Done;
use oneup_gate::Approved;
use oneup_store::{Kind, RemoteRow};
use oneup_sync::rewind::{Mark, Spot, Step};
use oneup_sync::{Hash, LocalPre, NodeKind, Op, ROOT, RemoteId, Sid};

use super::{Db, Executor, Fail, Notes, Pending, Res, Rescue, Skip, UploadTarget, need, odd, pending_of, pre_of};
use crate::blocking::OffTask;
use crate::cloud::{Cloud, CloudError, Hashing};

/// Versions of the right size tried before giving up: each is downloaded
/// to be checked by its hash (OneDrive's version list carries no hash).
/// Every version OneDrive lists is a candidate, newest first; this only
/// bounds a history far longer than OneDrive keeps.
const VERSION_TRIES: usize = 1_000;

impl<C: Cloud> Executor<C> {
    /// Runs one approved rewind step.
    pub(super) async fn rewind(
        &self,
        store: &Db<'_>,
        a: &Arc<Approved>,
        sid: Sid,
        step: &Step,
        notes: &mut Notes,
    ) -> Res {
        match step {
            Step::Restore { id, to, name, kind, content, gone } => {
                // Back already (a folder restored with its contents, or the
                // user meanwhile): only if it's where it belongs.
                let row = match self.cloud.item(id).await {
                    Ok(Some(row)) => {
                        need(
                            row.parent_id.as_deref() == Some(to.0.as_str()) && oneup_sync::same_name(&row.name, name),
                        )?;
                        row
                    }
                    Ok(None) => {
                        // OneDrive brings an item back where it was deleted
                        // from, under the name it had, whatever is asked, and
                        // renames what holds that name (measured): only when
                        // that's where this step puts it, and nothing has the
                        // name there now (`data-safety.md` invariant 2).
                        // As planned; a deletion seen since that says
                        // otherwise is in the next plan.
                        let land = store.read(|o| o.deleted_from(id))?;
                        if land.as_ref().is_none_or(|(p, n)| p != to || !oneup_sync::same_name(n, name)) {
                            return Err(Fail::Skip(Skip::Changed));
                        }
                        // Into a live folder only: restoring an item whose
                        // folder was deleted with it brings that folder back
                        // too, under its old name (measured), which its own
                        // step may have found taken. Not back yet: it waits.
                        match self.cloud.item(to).await? {
                            Some(f) if matches!(f.kind, Kind::Folder | Kind::Root) => {}
                            _ => return Err(Fail::Skip(Skip::Changed)),
                        }
                        match self.cloud.name_taken(to, name).await? {
                            Some(false) => {}
                            Some(true) => return Err(Fail::Skip(Skip::NameTaken)),
                            None => return Err(Fail::Failed("this cloud can't say whether its name is free".into())),
                        }
                        match self.cloud.restore(id, to, name).await {
                            Err(CloudError::Changed) => {
                                return Err(Fail::Failed(
                                    "it's no longer in OneDrive's recycle bin, or the folder it goes back into is gone"
                                        .into(),
                                ));
                            }
                            r => r?,
                        }
                    }
                    Err(e) => return Err(e.into()),
                };
                self.crash_point()?;
                // What came back is checked, not assumed: it's recorded as
                // it is (this PC gets it, whatever happens next).
                store.write(|o| Ok::<_, Fail>(o.upsert_item(&row, false)?)).await?;
                if row.id != id.0 {
                    return Err(Fail::Failed(
                        "OneDrive brought it back as another item; it comes to this PC as a new one".into(),
                    ));
                }
                if row.parent_id.as_deref() != Some(to.0.as_str()) || !oneup_sync::same_name(&row.name, name) {
                    // Back, but elsewhere (another folder or name): the
                    // rewind's next round moves it, from where it is.
                    tracing::warn!("OneDrive restored an item somewhere other than asked");
                    return Ok(());
                }
                if let (NodeKind::File, Some((size, hash))) = (kind, content)
                    && !(row.qxh == Some(*hash) && row.size == *size)
                {
                    // Only over what the approval saw it come back as (what
                    // went into the recycle bin): an item someone else
                    // restored and changed is left as it is.
                    need(gone.is_some_and(|(s, h)| row.qxh == Some(h) && row.size == s))?;
                    let (_, rescue) = self.put_back(store, &row, *size, hash).await?;
                    self.finish_rescue(store, rescue, notes).await?;
                }
                Ok(())
            }
            Step::Reset { remote, place, content, .. } => {
                let mut pre = remote.clone();
                let mut rescue = None;
                if let Some((size, hash)) = content {
                    let row = store.read(|o| o.get_item(&remote.id.0))?.ok_or(Fail::Skip(Skip::Changed))?;
                    need(row.etag.as_deref() == Some(remote.etag.as_str()))?;
                    let (row, pending) = self.put_back(store, &row, *size, hash).await?;
                    rescue = pending;
                    pre = pre_of(&row);
                    self.crash_point()?;
                }
                if let Some((to, name)) = place {
                    let row = self.cloud.move_item(&pre, to, name).await?;
                    self.crash_point()?;
                    store.write(|o| Ok::<_, Fail>(o.upsert_item(&row, false)?)).await?;
                }
                self.finish_rescue(store, rescue, notes).await
            }
            Step::Remove { remote, from, up } => {
                // Only from where the approval saw it: its folder and name,
                // and every folder above it up to the drive's root, read
                // again now (a move above it keeps its eTag). Moved since,
                // it's left alone.
                let now = self.cloud.item(&remote.id).await?.ok_or(Fail::Skip(Skip::Changed))?;
                need(now.parent_id.as_deref() == Some(from.parent.0.as_str()) && now.name == from.name)?;
                need(up.first().is_some_and(|(id, _)| *id == from.parent))?;
                for (i, (id, name)) in up.iter().enumerate() {
                    let x = self.cloud.item(id).await?.ok_or(Fail::Skip(Skip::Changed))?;
                    match up.get(i + 1) {
                        Some((above, _)) => need(
                            x.kind == Kind::Folder
                                && x.parent_id.as_deref() == Some(above.0.as_str())
                                && oneup_sync::same_name(&x.name, name),
                        )?,
                        None => need(x.kind == Kind::Root)?,
                    }
                }
                let pre = if now.kind == Kind::Folder {
                    // Its eTag moved as the rewind emptied it: what counts is
                    // that OneDrive has nothing in it now.
                    if !self.cloud.children(&remote.id).await?.is_empty() {
                        return Err(Fail::Skip(Skip::NotEmpty));
                    }
                    pre_of(&now)
                } else {
                    // A file under the eTag the approval saw.
                    remote.clone()
                };
                self.cloud.delete(&pre).await?;
                self.crash_point()?;
                // Deletion evidence for its record: the next round recycles
                // this PC's copy into the version store.
                store.write(|o| Ok::<_, Fail>(o.delete_subtree(&remote.id.0).map(|_| ())?)).await
            }
            Step::SetAside { local, .. } => {
                // Written ahead: a crash after the move into the version
                // store, before the record goes, finishes the job when the
                // record is settled (`Executor::recover`). Durable: a power
                // cut mustn't roll it back once the move may have happened.
                store
                    .write_ahead(|o| {
                        let Some(b) = o.synced_get(sid)? else { return Err(Fail::Skip(Skip::Changed)) };
                        need(b.local == Some(local.id))?;
                        let p = Pending::Aside { sid, local: local.id };
                        Ok(o.meta_set_ahead(&pending_of(local.id), &p.encode())?)
                    })
                    .await?;
                self.crash_point()?;
                match self.off_task(a, |fs, a| fs.recycle(a, None)).await? {
                    Ok(Done::Recycled { .. }) => {}
                    Ok(_) => return Err(odd()),
                    Err(e) => return Err(e.into()),
                }
                self.crash_point()?;
                let id = local.id;
                store.write(|o| Ok::<_, Fail>(forget_aside(o, sid, id)?)).await
            }
            Step::Discard { local, .. } => {
                // As a deletion made here: noted ahead (the change journal
                // sees only a move out of the folder), settled like a
                // recycling's if the move doesn't happen. Durable, as above.
                store
                    .write_ahead(|o| {
                        let Some(b) = o.synced_get(sid)? else { return Err(Fail::Skip(Skip::Changed)) };
                        need(b.local == Some(local.id))?;
                        o.note_local_deleted(local.id.0)?;
                        Ok(o.meta_set_ahead(&pending_of(local.id), &Pending::Evidence(local.id).encode())?)
                    })
                    .await?;
                self.crash_point()?;
                match self.off_task(a, |fs, a| fs.recycle(a, None)).await? {
                    Ok(Done::Recycled { .. }) => {}
                    Ok(_) => return Err(odd()),
                    Err(e) => return Err(e.into()),
                }
                self.crash_point()?;
                let id = local.id;
                store
                    .write(|o| {
                        o.local_remove_subtree(id.0)?;
                        Ok::<_, Fail>(o.meta_delete(&pending_of(id))?)
                    })
                    .await
            }
            Step::RestoreKept { .. } => {
                // Never over anything; the next round sends it to OneDrive.
                self.off_task(a, |fs, a| fs.restore_approved(a)).await??;
                Ok(())
            }
            Step::RevertTo { remote, version } => {
                let row = store.read(|o| o.get_item(&remote.id.0))?.ok_or(Fail::Skip(Skip::Changed))?;
                need(row.etag.as_deref() == Some(remote.etag.as_str()))?;
                let mut staged = self.fs.stage()?;
                let Some(file) = staged.file() else { return Err(odd()) };
                let mut hashing = Hashing::new(&mut *file);
                let len = self.cloud.download_version(&remote.id, version, &mut hashing).await?;
                let hash = hashing.hash.finalize();
                let size = i64::try_from(len).map_err(|e| Fail::Failed(e.to_string()))?;
                let (_, rescue) = self.upload_version(store, &row, file, size, &hash).await?;
                self.finish_rescue(store, rescue, notes).await
            }
            Step::Forget => {
                store
                    .write(|o| {
                        let Some(b) = o.synced_get(sid)? else { return Err(Fail::Skip(Skip::Changed)) };
                        // Only while this PC's copy is still gone.
                        if let Some(l) = b.local {
                            need(o.local_get(l.0)?.is_none())?;
                        }
                        o.synced_remove(sid)?;
                        Ok(())
                    })
                    .await
            }
        }
    }

    /// Puts file `row` back to the version of its history with `size` and
    /// `hash`, as a new version conditional on its eTag now: the version
    /// it replaces stays in the history. Each candidate is downloaded into
    /// the staging folder and checked by its hash before it's sent.
    async fn put_back(
        &self,
        store: &Db<'_>,
        row: &RemoteRow,
        size: i64,
        hash: &Hash,
    ) -> Res<(RemoteRow, Option<Rescue>)> {
        let pre = pre_of(row);
        let versions = self.cloud.versions(&pre.id).await?;
        // The first is the current version, which isn't the one sought.
        let candidates = versions.iter().skip(1).filter(|v| v.size.is_none_or(|s| s == size)).take(VERSION_TRIES);
        for v in candidates {
            let mut staged = self.fs.stage()?;
            let Some(file) = staged.file() else { return Err(odd()) };
            let mut hashing = Hashing::new(&mut *file);
            let len = match self.cloud.download_version(&pre.id, &v.id, &mut hashing).await {
                Ok(len) => len,
                Err(CloudError::Changed) => return Err(Fail::Skip(Skip::Changed)),
                Err(e) => return Err(e.into()),
            };
            if hashing.hash.finalize() != *hash || i64::try_from(len).ok() != Some(size) {
                continue;
            }
            return self.upload_version(store, row, file, size, hash).await;
        }
        Err(Fail::Failed("that version is no longer in the file's version history in OneDrive".into()))
    }

    /// Sends a staged version under the approved eTag with the same
    /// concurrent-edit recovery as an ordinary replacement.
    async fn upload_version(
        &self,
        store: &Db<'_>,
        row: &RemoteRow,
        file: &mut File,
        size: i64,
        hash: &Hash,
    ) -> Res<(RemoteRow, Option<Rescue>)> {
        let pre = pre_of(row);
        let to = RemoteId(row.parent_id.clone().ok_or(Fail::Skip(Skip::Changed))?);
        let parent = store.read(|o| Ok(o.synced_by_remote(&to.0)?.map_or(ROOT, |b| b.sid)))?;
        file.rewind().map_err(|e| Fail::Failed(e.to_string()))?;
        let mut reader = OffTask::new(file.try_clone().map_err(|e| Fail::Failed(e.to_string()))?, &self.jobs);
        let target = UploadTarget { parent, to: &to, name: &row.name, replace: Some(&pre), size, modified_ms: None };
        let (sent_row, sent, rescue) = self.upload_with_rescue(store, target, &mut reader).await?;
        let sent = sent.unwrap_or_else(|| reader.hash.finalize());
        self.crash_point()?;
        store.write(|o| Ok::<_, Fail>(o.upsert_item(&sent_row, false)?)).await?;
        if sent_row.qxh != Some(*hash)
            || sent != *hash
            || i64::try_from(reader.hash.len()).ok() != Some(size)
            || sent_row.size != size
        {
            return Err(Fail::Skip(Skip::ContentMismatch));
        }
        Ok((sent_row, rescue))
    }
}

/// The record of a step that set this PC's copy aside: its Local row and
/// its Synced record go, so OneDrive's copy comes back as a new file.
pub(super) fn forget_aside(o: &oneup_store::Ops<'_>, sid: Sid, local: oneup_sync::LocalId) -> oneup_store::Result<()> {
    o.local_remove_subtree(local.0)?;
    if o.synced_get(sid)?.is_some_and(|b| b.local == Some(local)) {
        o.synced_remove(sid)?;
    }
    o.meta_delete(&pending_of(local))
}

/// The state rewind step `op`, which just ran, left its item in, as the
/// store has it now (`oneup_sync::rewind::Job::ran`).
pub fn rewind_mark(o: &oneup_store::Ops<'_>, op: &Op) -> oneup_store::Result<Mark> {
    let id = match op.rewind_step() {
        Some(Step::Restore { id, .. }) => id,
        Some(Step::Reset { remote, .. }) => &remote.id,
        Some(Step::Remove { .. }) => return Ok(Mark::Absent),
        _ => return Ok(Mark::Record),
    };
    Ok(match o.get_item(&id.0)? {
        Some(row) => Mark::Cloud(Spot {
            parent: RemoteId(row.parent_id.unwrap_or_default()),
            name: row.name,
            size: row.size,
            hash: row.qxh,
        }),
        None => Mark::Absent,
    })
}

/// The folders above an item a rewind step left in state `now` (its folder
/// up to the drive's root, as the store has them now), for
/// [`oneup_sync::rewind::Job::ran`]. `None`: not in OneDrive, or a folder
/// above isn't known.
pub fn rewind_above(o: &oneup_store::Ops<'_>, now: &Mark) -> oneup_store::Result<Option<Vec<(RemoteId, String)>>> {
    match now {
        Mark::Cloud(s) => oneup_sync::rewind::remote_up(o, Some(&s.parent)),
        _ => Ok(None),
    }
}

/// What this PC is to do to follow rewind step `op`, which just ran, bound
/// to the state it left the item in, as the store has it now.
pub fn rewind_follows(o: &oneup_store::Ops<'_>, op: &Op) -> oneup_store::Result<Vec<oneup_gate::Follow>> {
    use oneup_gate::Follow;
    let Op::Rewind { sid, step } = op else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    match &**step {
        Step::Reset { remote, place, content, .. } => {
            let Some(row) = o.get_item(&remote.id.0)? else { return Ok(out) };
            if content.is_some() {
                let pre = oneup_sync::RemotePre { id: remote.id.clone(), etag: row.etag.clone().unwrap_or_default() };
                out.push(Follow::Download { sid: *sid, remote: pre });
            }
            if place.is_some()
                && let Some(parent) = row.parent_id.as_deref()
                && let Some(p) = o.synced_by_remote(parent)?
            {
                out.push(Follow::Move { sid: *sid, parent: p.sid, name: row.name.clone() });
            }
        }
        Step::Remove { .. } => {
            if let Some(b) = o.synced_get(*sid)?
                && let Some(l) = b.local
                && let Some(row) = o.local_get(l.0)?
            {
                let stamp = (row.kind == oneup_store::LocalKind::File).then_some((row.size, row.mtime));
                // Where it is now, as a stop's list shows it: the follow-up
                // takes the copy only from there.
                let at = o.local_path_of(l.0)?.unwrap_or_default();
                out.push(Follow::Recycle { sid: *sid, local: LocalPre { id: l, stamp }, at });
            }
        }
        _ => {}
    }
    Ok(out)
}

/// Whether `op` is a rewind step that sets a local copy aside (it writes a
/// record ahead).
pub(super) fn aside_of(op: &Op) -> Option<&LocalPre> {
    match op.rewind_step() {
        Some(Step::SetAside { local, .. } | Step::Discard { local, .. }) => Some(local),
        _ => None,
    }
}
