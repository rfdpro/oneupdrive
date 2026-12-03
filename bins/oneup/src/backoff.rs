//! Failed operations wait before they're tried again (the agent's; `oneup
//! sync` tries everything at once): a minute after the first failure, then
//! twice as long after each further one, at most an hour
//! (`oneup_store::retry`, kept in the database across restarts).
//!
//! A waiting item's folder stays marked, so it isn't forgotten, but a round
//! leaves its operation out until its time (`crate::sync`), and other items
//! in the folder go as usual. The wait is for the operation as planned
//! ([`version`]): once the item changes on either side (a new local stamp, a
//! new cloud eTag), the new plan goes at once. Sharing and database waits
//! stay with the same local file even when the plan changes. Success ends
//! the wait.

use oneup_exec::{Report, Skip};
use oneup_store::retry::{BUSY_FILE, BusyTarget, DATABASE_WAIT};
use oneup_store::{Ops, Retry, RetryItem};
use oneup_sync::Op;

/// The item `op` acts on, whose failures make it wait. `None`: bookkeeping
/// (pairing, records), which waits for nothing.
pub fn item(op: &Op) -> Option<RetryItem<'_>> {
    Some(match op {
        Op::Upload { local, .. }
        | Op::Hash(local)
        | Op::Dehydrate { local, .. }
        | Op::Discard { local, .. }
        | Op::MkdirRemote { local, .. }
        | Op::MoveLocal { local, .. }
        | Op::RenameLocal { local, .. }
        | Op::ConflictCopy { local, .. }
        | Op::RecycleLocal { local, .. }
        | Op::RemoveCopy { remote: None, local: Some(local), .. } => RetryItem::Local(local.id),
        Op::RemoveCopy { remote: Some(remote), .. } => RetryItem::Remote(&remote.id),
        Op::RemoveCopy { remote: None, local: None, .. } => return None,
        Op::Download { remote, .. }
        | Op::MkdirLocal { remote, .. }
        | Op::MoveRemote { remote, .. }
        | Op::RenameRemote { remote, .. }
        | Op::DeleteRemote { remote, .. }
        | Op::PruneRemote { remote, .. } => RetryItem::Remote(&remote.id),
        Op::Rewind { step, .. } => match &**step {
            oneup_sync::rewind::Step::SetAside { local, .. } | oneup_sync::rewind::Step::Discard { local, .. } => {
                RetryItem::Local(local.id)
            }
            oneup_sync::rewind::Step::Restore { id, .. } => RetryItem::Remote(id),
            oneup_sync::rewind::Step::Reset { remote, .. }
            | oneup_sync::rewind::Step::Remove { remote, .. }
            | oneup_sync::rewind::Step::RevertTo { remote, .. } => RetryItem::Remote(&remote.id),
            oneup_sync::rewind::Step::RestoreKept { item, .. } => RetryItem::Local(item.id),
            oneup_sync::rewind::Step::Forget => return None,
        },
        Op::Pair { .. } | Op::Record(_) | Op::Forget(_) | Op::Hold { .. } => return None,
    })
}

/// `op` as planned, its preconditions (the local stamp, the cloud eTag)
/// included: any other plan for the item is another version, which
/// doesn't wait.
pub fn version(op: &Op) -> String {
    let mut h = oneup_hash::QuickXorHash::new();
    h.update(format!("{op:?}").as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn busy_target(op: &Op) -> Option<BusyTarget<'_>> {
    if let Some(local) = op.subjects().1 {
        Some(BusyTarget::File(local))
    } else if let Op::Download { to, name, replace: None, .. } = op {
        Some(BusyTarget::Place(*to, name))
    } else {
        None
    }
}

/// Until when `op` waits at `now_ms` (Unix ms), if it does.
pub fn until(o: &Ops<'_>, op: &Op, now_ms: i64) -> oneup_store::Result<Option<i64>> {
    let Some(item) = item(op) else { return Ok(None) };
    let target = busy_target(op);
    let primary = o
        .retry_get(item)?
        .filter(|r| target.is_some_and(|target| r.holds_target(target, now_ms)) || r.holds(&version(op), now_ms));
    let same_file = match target {
        Some(BusyTarget::File(file)) if RetryItem::Local(file) != item => {
            o.retry_get(RetryItem::Local(file))?.filter(|r| r.holds_target(BusyTarget::File(file), now_ms))
        }
        _ => None,
    };
    Ok(primary.into_iter().chain(same_file).map(|r| r.until_ms).max())
}

/// Makes the busy wait due now without forgetting the blocker. A round
/// that yields can leave the operation for the next round.
pub fn retry_now(o: &Ops<'_>, op: &Op, now_ms: i64) -> oneup_store::Result<()> {
    if let Some(key) = item(op) {
        o.retry_busy_due(key, now_ms)?;
        if let Some(BusyTarget::File(file)) = busy_target(op)
            && RetryItem::Local(file) != key
        {
            o.retry_busy_due(RetryItem::Local(file), now_ms)?;
        }
    }
    Ok(())
}

/// What a round's failures came to.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    /// The failures that now wait.
    pub waiting: usize,
    /// Busy files that now wait.
    pub busy: usize,
    /// When the first of them may go (Unix ms).
    pub first_ms: Option<i64>,
}

/// Records what a round did at `now_ms`: its failures wait, what was done
/// is through with its failures, and records of items not tried for a long
/// while are dropped.
pub fn record(o: &Ops<'_>, report: &Report, now_ms: i64) -> oneup_store::Result<Recorded> {
    let mut out = Recorded::default();
    // Most rounds have nothing on record and nothing failed: no writes.
    let busy = report.skipped.iter().filter_map(|(op, skip)| match skip {
        Skip::Busy => Some((op, BUSY_FILE)),
        Skip::Database => Some((op, DATABASE_WAIT)),
        _ => None,
    });
    if report.failed.is_empty() && busy.clone().next().is_none() && !o.retry_any()? {
        return Ok(out);
    }
    for op in &report.done {
        if let Some(item) = item(op) {
            // Hashing a new stamp can succeed while its database is still
            // open. Preserve the existing wait for the transfer's check.
            if matches!(op, Op::Hash(_)) && o.retry_get(item)?.is_some_and(|r| r.is_busy() && r.version != version(op))
            {
                o.retry_busy_due(item, now_ms)?;
            } else {
                o.retry_clear(item)?;
            }
            if let Some(local) = op.subjects().1.map(RetryItem::Local)
                && local != item
                && o.retry_get(local)?.is_some_and(|r| r.is_busy())
            {
                o.retry_clear(local)?;
            }
        }
    }
    for (op, error) in &report.failed {
        if let Some(item) = item(op) {
            let r = o.retry_failed(item, &version(op), &error.message, error.connection, now_ms)?;
            out.waiting += 1;
            out.first_ms = Some(out.first_ms.map_or(r.until_ms, |f| f.min(r.until_ms)));
        }
    }
    for (op, reason) in busy {
        if let Some(item) = item(op) {
            let local = op.subjects().1;
            let key = local.map_or(item, RetryItem::Local);
            let at = report.busy_at.get(op).copied().unwrap_or(now_ms);
            let r = o.retry_busy(key, &version(op), reason, busy_target(op), at)?;
            if local.is_some()
                && let Some((oneup_sync::Dir::Local(folder), name)) = op.target()
            {
                o.retry_busy_destination(key, folder, name)?;
            }
            out.busy += 1;
            out.first_ms = Some(out.first_ms.map_or(r.until_ms, |f| f.min(r.until_ms)));
        }
    }
    o.retry_expire(now_ms)?;
    Ok(out)
}

/// How `oneup explain` tells an item's wait, at `now_ms`.
pub fn describe(r: &Retry, now_ms: i64) -> String {
    let times = if r.failures == 1 { "once".to_string() } else { format!("{} times in a row", r.failures) };
    let when = match (r.until_ms - now_ms + 59_999) / 60_000 {
        m if m <= 0 => "at the next round".to_string(),
        m if m < 60 => format!("in {m} min"),
        m => format!("in {} h {} min", m / 60, m % 60),
    };
    if r.is_busy() {
        let elapsed = r.since_ms.map_or(0, |since| now_ms.saturating_sub(since) / 60_000);
        let age = match elapsed {
            1..60 => format!(" for {elapsed} min"),
            60.. => format!(" for {} h {} min", elapsed / 60, elapsed % 60),
            _ => String::new(),
        };
        format!("{}{age}; tried again {when}", r.error)
    } else {
        format!("failed {times}; tried again {when} ({})", r.error)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use oneup_store::Store;
    use oneup_sync::{Link, LocalId, LocalPre, RemoteId, RemotePre};

    fn upload(stamp: (i64, i64), etag: &str) -> Op {
        Op::Upload {
            local: LocalPre { id: LocalId(4), stamp: Some(stamp) },
            to: RemoteId("d".into()),
            parent: 1,
            name: "a.txt".into(),
            replace: Some(RemotePre { id: RemoteId("r".into()), etag: etag.into() }),
            link: Link::Existing(2),
        }
    }

    fn failed(op: &Op) -> Report {
        Report { failed: vec![(op.clone(), "HTTP 500".into())], ..Report::default() }
    }

    #[test]
    fn a_failure_waits_and_a_change_on_either_side_ends_the_wait() {
        let mut s = Store::open_in_memory().unwrap();
        let op = upload((7, 9), "e1");
        let r = s.write(|o| record(o, &failed(&op), 0)).unwrap();
        assert_eq!(r, Recorded { waiting: 1, first_ms: Some(60_000), busy: 0 });
        let wait = |s: &Store, op: &Op, at| s.read(|o| until(o, op, at)).unwrap();
        assert_eq!(wait(&s, &op, 1_000), Some(60_000), "the same upload waits");
        assert_eq!(wait(&s, &op, 60_000), None, "until its time");
        assert_eq!(wait(&s, &upload((8, 9), "e1"), 1_000), None, "the file changed here");
        assert_eq!(wait(&s, &upload((7, 9), "e2"), 1_000), None, "it changed in OneDrive");
        // Failing again doubles the wait; success ends it.
        let r = s.write(|o| record(o, &failed(&op), 60_000)).unwrap();
        assert_eq!(r.first_ms, Some(180_000));
        let done = Report { done: vec![upload((8, 9), "e1")], ..Report::default() };
        s.write(|o| record(o, &done, 70_000)).unwrap();
        assert_eq!(wait(&s, &op, 70_000), None);
        assert!(!s.read(|o| o.retry_any()).unwrap());
    }

    #[test]
    fn busy_files_and_databases_keep_their_wait_across_edits() {
        let op = upload((7, 9), "e1");
        let other = upload((7, 10), "e1");
        for (skip, reason) in [(Skip::Busy, BUSY_FILE), (Skip::Database, DATABASE_WAIT)] {
            let mut store = Store::open_in_memory().unwrap();
            let report = Report { skipped: vec![(op.clone(), skip)], ..Report::default() };
            let mut now = 0;
            let alternate = Report { skipped: vec![(other.clone(), skip)], ..Report::default() };
            for (i, (min, max)) in
                [(1, 1), (2, 2), (4, 4), (15, 20), (30, 35), (55, 60), (55, 60)].into_iter().enumerate()
            {
                let r = store.write(|o| record(o, if i % 2 == 0 { &report } else { &alternate }, now)).unwrap();
                assert_eq!((r.waiting, r.busy), (0, 1));
                let due = r.first_ms.unwrap();
                assert!((min * 60_000..=max * 60_000).contains(&(due - now)));
                let saved = store.read(|o| o.retry_get(item(&op).unwrap())).unwrap().unwrap();
                assert_eq!(saved.error, reason);
                assert_eq!(saved.since_ms, Some(0));
                assert_eq!(store.read(|o| until(o, &op, now)).unwrap(), Some(due));
                assert_eq!(store.read(|o| until(o, &other, now)).unwrap(), Some(due));
                store.write(|o| retry_now(o, &op, now)).unwrap();
                assert_eq!(store.read(|o| until(o, &op, now)).unwrap(), None, "a targeted retry goes now");
                now = due;
                assert_eq!(store.read(|o| until(o, &op, now)).unwrap(), None);
            }
        }
    }

    #[test]
    fn hashing_the_changed_file_keeps_its_database_wait_history() {
        let mut store = Store::open_in_memory().unwrap();
        let upload = upload((7, 9), "e1");
        let waiting = Report { skipped: vec![(upload.clone(), Skip::Database)], ..Report::default() };
        store.write(|o| record(o, &waiting, 0)).unwrap();
        let hashed = Op::Hash(LocalPre { id: LocalId(4), stamp: Some((7, 10)) });
        store.write(|o| record(o, &Report { done: vec![hashed], ..Report::default() }, 1_000)).unwrap();
        assert_eq!(store.read(|o| until(o, &upload, 1_000)).unwrap(), None);
        let next = store.write(|o| record(o, &waiting, 1_000)).unwrap();
        assert_eq!(next.first_ms, Some(121_000));
    }

    #[test]
    fn a_busy_download_and_a_later_local_move_share_the_local_wait() {
        let mut store = Store::open_in_memory().unwrap();
        let local = LocalPre { id: LocalId(4), stamp: Some((7, 9)) };
        let download = Op::Download {
            remote: RemotePre { id: RemoteId("cloud".into()), etag: "e1".into() },
            to: LocalId(1),
            parent: 1,
            name: "file.db".into(),
            replace: Some(local.clone()),
            link: Link::Existing(2),
        };
        let later_move = Op::RenameLocal { local, dir: LocalId(1), name: "conflict.db".into() };
        let report = Report {
            skipped: vec![(download.clone(), Skip::Database)],
            busy_at: std::collections::HashMap::from([(download.clone(), 10_000)]),
            ..Report::default()
        };
        // Other work prolonged the round. The refusal still happened at 10s.
        store.write(|o| record(o, &report, 120_000)).unwrap();
        for op in [&download, &later_move] {
            assert_eq!(store.read(|o| until(o, op, 11_000)).unwrap(), Some(70_000));
        }
        let report = Report { skipped: vec![(later_move, Skip::Database)], ..Report::default() };
        let retry = store.write(|o| record(o, &report, 120_000)).unwrap();
        assert_eq!(retry.first_ms, Some(240_000));
    }

    #[test]
    fn releasing_a_database_moves_destination_advances_its_retry() {
        let mut store = Store::open_in_memory().unwrap();
        let mv = Op::MoveLocal {
            sid: 1,
            local: LocalPre { id: LocalId(4), stamp: Some((7, 9)) },
            to: LocalId(2),
            parent: 3,
            name: "app.sqlite".into(),
        };
        let report = Report { skipped: vec![(mv.clone(), Skip::Database)], ..Report::default() };
        for at in [0, 60_000, 180_000, 420_000] {
            store.write(|o| record(o, &report, at)).unwrap();
        }
        store.write(|o| o.retry_busy_hint(BusyTarget::Place(LocalId(2), "APP.sqlite"), 900_000)).unwrap();
        assert_eq!(store.read(|o| until(o, &mv, 900_000)).unwrap(), None);
    }

    #[test]
    fn bookkeeping_never_waits_and_other_items_are_unaffected() {
        let mut s = Store::open_in_memory().unwrap();
        let r = s.write(|o| record(o, &failed(&Op::Forget(3)), 0)).unwrap();
        assert_eq!(r, Recorded::default());
        s.write(|o| record(o, &failed(&upload((7, 9), "e1")), 0)).unwrap();
        let download = Op::Download {
            remote: RemotePre { id: RemoteId("x".into()), etag: "e".into() },
            to: LocalId(1),
            parent: 1,
            name: "b.txt".into(),
            replace: None,
            link: Link::New,
        };
        assert_eq!(s.read(|o| until(o, &download, 1)).unwrap(), None);
    }

    #[test]
    fn the_wait_is_told_plainly() {
        let r = |failures, until_ms| Retry {
            version: String::new(),
            failures,
            until_ms,
            error: "HTTP 500".into(),
            connection: false,
            since_ms: None,
            busy_target: None,
        };
        assert_eq!(describe(&r(1, 60_000), 0), "failed once; tried again in 1 min (HTTP 500)");
        assert_eq!(describe(&r(3, 4_000_000), 0), "failed 3 times in a row; tried again in 1 h 7 min (HTTP 500)");
        assert_eq!(describe(&r(2, 0), 5), "failed 2 times in a row; tried again at the next round (HTTP 500)");
    }

    #[test]
    fn reconnect_releases_only_items_interrupted_by_the_connection() {
        let mut store = Store::open_in_memory().unwrap();
        let upload = upload((7, 9), "e1");
        let download = Op::Download {
            remote: RemotePre { id: RemoteId("download".into()), etag: "e2".into() },
            to: LocalId(12),
            parent: 1,
            name: "file".into(),
            replace: None,
            link: Link::New,
        };
        let report = Report {
            failed: vec![
                (upload.clone(), oneup_exec::Failure { message: "network error".into(), connection: true }),
                (download.clone(), "HTTP 500".into()),
            ],
            ..Report::default()
        };
        store.write(|o| record(o, &report, 0)).unwrap();
        assert_eq!(
            store.read(|o| Ok((until(o, &upload, 1)?, until(o, &download, 1)?))).unwrap(),
            (Some(60_000), Some(60_000))
        );
        assert_eq!(store.write(|o| o.retry_connection_clear()).unwrap(), 1);
        assert_eq!(store.read(|o| Ok((until(o, &upload, 1)?, until(o, &download, 1)?))).unwrap(), (None, Some(60_000)),);
    }
}
