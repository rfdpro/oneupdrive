//! Hydration: serving `FETCH_DATA` for OneUpDrive's placeholders
//! (`docs/architecture/files-on-demand.md` § Hydration, `data-safety.md`
//! invariant 13). For each request, on a tokio task (never on Windows'
//! callback thread):
//!
//! 1. the identity must parse, match the placeholder's size, and name the
//!    Remote tree's current version of the item; otherwise the request is
//!    refused and the agent woken, so a round updates the placeholder;
//! 2. the content is downloaded into staging in the data folder (outside
//!    the sync folder: nothing is written there but by transfers);
//! 3. its size and QuickXorHash must equal the identity's;
//! 4. it is transferred from staging, with progress, and the request
//!    completed; the staging file is removed.
//!
//! Anything else fails the request: the reader gets an error, and the
//! placeholder stays dehydrated.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oneup_cfapi::identity::Identity;
use oneup_cfapi::provider::{self, Cancel, Fetch, Provider};
use oneup_store::{ActivityEntry, ActivityOutcome, AppFile, AppUse, RemoteRow, Store, UseKind};
use oneup_sync::{RemoteId, RemotePre};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::cloud::{Cloud, CloudError, Hashing};

mod bookkeeping;

/// Transfer chunks: a multiple of 4 KiB, as Cloud Files requires.
const CHUNK: usize = 1 << 20;

/// The same refusal of the same file goes in the activity log at most this
/// often: each pass asks again for a file set to stay on this device.
const FAILURE_REPEAT_MS: i64 = 3_600_000;
/// How many refusals an hour are logged: more say nothing until one's hour is up.
const FAILURES_KEPT: usize = 1_024;
/// How many refusals [`Hydrator::refused`] keeps, the latest.
const REFUSED_KEPT: usize = 64;

/// What a refused request reports to the caller (for tests and logs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    BadIdentity,
    NotCurrent,
    StoreBusy,
    StoreUnavailable,
    Download,
    Mismatch,
}

pub struct Hydrator<C> {
    /// Serves programs opening a file: the user's own action.
    cloud: C,
    /// Serves OneUpDrive's own requests (files set to always stay on this
    /// device), on the data budget; `None`: as `cloud`.
    ours: Option<C>,
    /// A connection of its own to the state database (the agent's is busy
    /// with rounds); reads the Remote tree.
    store: Arc<AsyncMutex<Store>>,
    writer: Arc<AsyncMutex<Store>>,
    bookkeeping: mpsc::Sender<bookkeeping::Record>,
    /// In the data folder, never in the sync folder.
    staging: PathBuf,
    /// The sync folder as Windows names it in callbacks (`\Users\…`,
    /// without the drive), to log paths relative to it.
    root: String,
    rt: tokio::runtime::Handle,
    /// Called when a program's open found a placeholder out of date: wakes
    /// the agent so a round updates it.
    on_stale: Box<dyn Fn() + Send + Sync>,
    /// Which refusals were logged lately.
    failures_logged: Mutex<RecentFailures>,
    running: Mutex<HashMap<i64, tokio::task::AbortHandle>>,
    seq: AtomicU64,
    /// Refusals so far (for tests).
    pub refused: Mutex<Vec<Refusal>>,
    /// Requests answered and logged so far (for tests: Windows lets the
    /// requester go on before the log is written).
    pub served: Arc<AtomicU64>,
    /// Verified requests that reached transfer, used for the vault idle timer.
    pub accessed: AtomicU64,
}

impl<C: Cloud + 'static> Hydrator<C> {
    pub fn new(
        cloud: C,
        store: Store,
        staging: PathBuf,
        sync_root: &std::path::Path,
        rt: tokio::runtime::Handle,
        on_stale: Box<dyn Fn() + Send + Sync>,
    ) -> std::io::Result<Arc<Self>> {
        Self::with_ours(cloud, None, store, staging, sync_root, rt, on_stale)
    }

    /// [`Hydrator::new`], serving OneUpDrive's own requests through `ours`
    /// (the agent's: on the data budget), and only programs opening files
    /// through `cloud`. Which one is decided from who asked, before
    /// anything is downloaded.
    #[allow(clippy::too_many_arguments)]
    pub fn with_ours(
        cloud: C,
        ours: Option<C>,
        store: Store,
        staging: PathBuf,
        sync_root: &std::path::Path,
        rt: tokio::runtime::Handle,
        on_stale: Box<dyn Fn() + Send + Sync>,
    ) -> std::io::Result<Arc<Self>> {
        std::fs::create_dir_all(&staging)?;
        // Leftovers of an interrupted run are ours (only our extension).
        for e in std::fs::read_dir(&staging)?.flatten() {
            if e.path().extension().is_some_and(|x| x == "hydrating") {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let writer = store.reopen(1024).map_err(std::io::Error::other)?;
        let store = Arc::new(AsyncMutex::new(store));
        let writer = writer.map_or_else(|| Arc::clone(&store), |writer| Arc::new(AsyncMutex::new(writer)));
        let served = Arc::new(AtomicU64::new(0));
        let bookkeeping = bookkeeping::start(&rt, Arc::clone(&writer), Arc::clone(&served));
        Ok(Arc::new(Self {
            cloud,
            ours,
            store,
            writer,
            bookkeeping,
            staging,
            root: volume_relative(sync_root),
            rt,
            on_stale,
            failures_logged: Mutex::new(RecentFailures::default()),
            running: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(0),
            refused: Mutex::new(Vec::new()),
            served,
            accessed: AtomicU64::new(0),
        }))
    }

    async fn serve(self: &Arc<Self>, fetch: Fetch) {
        let key = fetch_key(&fetch);
        let path = fetch.path.clone();
        // The content arrives by writes the program tracker would otherwise
        // count as a program's (`oneup_cfapi::ours`).
        oneup_cfapi::ours::note(u128::from(fetch.file_id as u64));
        // OneUpDrive itself (a file set to always keep on this device): no
        // program used it, and the pass that asked logs what it got.
        let ours = asked_by_us(fetch.process.as_ref(), std::process::id());
        let outcome = self.hydrate(&fetch).await;
        let record = match outcome {
            Ok(n) => {
                let who = fetch.process.as_ref().map(|p| image_name(&p.image)).unwrap_or_default();
                let file_id = fetch.file_id;
                fetch.complete();
                (!ours).then(|| self.note_use(file_id, who, n, &path))
            }
            Err(why) => {
                tracing::debug!(?why, "a hydration was refused");
                // Not for our own request: the pass asks again each time, so
                // it would wake the agent each time, with nothing to update
                // if the agent's own record doesn't call for it.
                if why == Refusal::NotCurrent && !ours {
                    (self.on_stale)();
                }
                {
                    let mut refused = self.refused.lock().unwrap_or_else(|p| p.into_inner());
                    if refused.len() == REFUSED_KEPT {
                        refused.remove(0);
                    }
                    refused.push(why);
                }
                let status = match why {
                    Refusal::StoreBusy => provider::IN_USE,
                    Refusal::StoreUnavailable | Refusal::Download => provider::UNSUCCESSFUL,
                    _ => provider::NOT_IN_SYNC,
                };
                fetch.fail(status);
                self.log_failure(&path, format!("{why:?}"))
            }
        };
        self.running.lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
        match record {
            Some(record) => {
                if self.bookkeeping.try_send(record).is_err() {
                    tracing::debug!("hydration activity queue is full or closed");
                    self.served.fetch_add(1, Relaxed);
                }
            }
            None => {
                self.served.fetch_add(1, Relaxed);
            }
        }
    }

    async fn hydrate(&self, fetch: &Fetch) -> Result<u64, Refusal> {
        let id = Identity::decode(&fetch.identity).ok_or(Refusal::BadIdentity)?;
        if id.size != fetch.file_size {
            return Err(Refusal::NotCurrent);
        }
        let current = self.current_item(&id.item).await?;
        // Size and hash say which content this is. The eTag doesn't: a move or
        // rename gives the item a new one and leaves the placeholder's as it
        // was. What's downloaded must still have this size and hash.
        if current.size != id.size || current.qxh != Some(id.hash) {
            return Err(Refusal::NotCurrent);
        }
        let etag = current.etag.ok_or(Refusal::NotCurrent)?;

        let staged = Staged::new(self.staging.join(format!(
            "{}-{}.hydrating",
            std::process::id(),
            self.seq.fetch_add(1, Relaxed)
        )));
        self.download_and_transfer(fetch, &id, etag, &staged).await
    }

    async fn download_and_transfer(
        &self,
        fetch: &Fetch,
        id: &Identity,
        etag: String,
        staged: &Staged,
    ) -> Result<u64, Refusal> {
        let path = &staged.0;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| Refusal::Download)?;
        let pre = RemotePre { id: RemoteId(id.item.clone()), etag };
        let cloud = self.cloud_for(asked_by_us(fetch.process.as_ref(), std::process::id()));
        let key = cloud.content_key();
        // Decrypted (a vault): overwritten before it's removed.
        staged.1.store(key.is_some(), Relaxed);
        let (len, hash, mac) = {
            let mut w = Hashing::keyed(&mut file, key.as_ref());
            // Changed: OneDrive is ahead of the Remote tree, so a round has news.
            let received = cloud.download(&pre, &mut w).await.map_err(|e| match e {
                CloudError::Changed => Refusal::NotCurrent,
                _ => Refusal::Download,
            })?;
            // The identity's hash is the cloud's (see `cloud`).
            (w.hash.len(), received.unwrap_or_else(|| w.hash.finalize()), w.hash.mac())
        };
        if i64::try_from(len).ok() != Some(id.size) || hash != id.hash {
            return Err(Refusal::Mismatch);
        }
        file.flush().map_err(|_| Refusal::Download)?;
        file.seek(SeekFrom::Start(0)).map_err(|_| Refusal::Download)?;
        let mut buf = vec![0u8; CHUNK];
        let mut offset = 0i64;
        // Windows can release a reader during TRANSFER_DATA. Count this
        // before handing it any bytes or waiting to persist a vault hash.
        self.accessed.fetch_add(1, Relaxed);
        while offset < id.size {
            let n = file.read(&mut buf).map_err(|_| Refusal::Download)?;
            if n == 0 {
                return Err(Refusal::Mismatch);
            }
            fetch.transfer(offset, &buf[..n]).map_err(|_| Refusal::Download)?;
            offset += n as i64;
            fetch.progress(id.size, offset);
        }
        if let Some(mac) = mac {
            self.note_content(fetch.file_id, id.size, mac).await;
        }
        Ok(len)
    }

    /// Records the keyed hash of what a hydration wrote (a cloud with a
    /// [`crate::Cloud::content_key`]), for the placeholder's stamp, so its
    /// decrypted copy can be freed again. Hydrating doesn't change the
    /// stamp; a row that no longer has this size gets nothing. Best effort:
    /// without it the copy is only kept longer.
    async fn note_content(&self, file_id: i64, size: i64, mac: [u8; oneup_hash::HASH_LEN]) {
        // NTFS's 64-bit file reference, as the Local tree stores it (128-bit).
        let id = u128::from(file_id as u64);
        let _ = self
            .on_connection(&self.writer, move |store| {
                if let Err(e) = store.write(|o| match o.local_get(id)? {
                    Some(row) if row.size == size => o.content_mac_put(id, row.size, row.mtime, &mac),
                    _ => Ok(()),
                }) {
                    tracing::debug!(error = %e, "a hydrated file's keyed hash wasn't recorded");
                }
            })
            .await;
    }

    /// Remembers that a program used this file (at `path`) now, for the
    /// space policies, and counts it for that program (`app_use`, and the
    /// file in `app_file`).
    fn note_use(&self, file_id: i64, app: String, bytes: u64, path: &str) -> bookkeeping::Record {
        let now = now_ms();
        // NTFS's 64-bit file reference, as the Local tree stores it (128-bit).
        let id = u128::from(file_id as u64);
        let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
        let activity = self.activity(ActivityOutcome::Done, path, format!("{bytes} bytes, opened by {app}"), now);
        let file = AppFile { at_ms: now, app: app.clone(), kind: UseKind::Opened, path: activity.path.clone(), bytes };
        let use_ = AppUse { hour: now / 3_600_000, app, kind: UseKind::Opened, files: 1, bytes };
        bookkeeping::Record { activity, usage: Some((id, use_, file)) }
    }

    /// A request's path as the log keeps it: relative to the synced
    /// folder, `/`-separated.
    fn relative(&self, path: &str) -> String {
        let rel = path.strip_prefix(self.root.as_str()).unwrap_or(path);
        format!("/{}", rel.trim_start_matches(['\\', '/']).replace('\\', "/"))
    }

    /// Logs a refusal, unless the same one was logged within the last
    /// [`FAILURE_REPEAT_MS`].
    fn log_failure(&self, path: &str, detail: String) -> Option<bookkeeping::Record> {
        let now = now_ms();
        let due = self.failures_logged.lock().unwrap_or_else(|p| p.into_inner()).due(path, &detail, now);
        due.then(|| bookkeeping::Record {
            activity: self.activity(ActivityOutcome::Failed, path, detail, now),
            usage: None,
        })
    }

    fn activity(&self, outcome: ActivityOutcome, path: &str, detail: String, at_ms: i64) -> ActivityEntry {
        ActivityEntry { seq: 0, at_ms, outcome, action: "open".into(), path: self.relative(path), detail }
    }
}

impl<C> Hydrator<C> {
    async fn current_item(&self, item: &str) -> Result<RemoteRow, Refusal> {
        for delay in [0, 100, 250] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let item = item.to_owned();
            match self.with_store(move |store| store.try_read_now(|o| o.get_item(&item))).await {
                Ok(Ok(row)) => return row.ok_or(Refusal::NotCurrent),
                Ok(Err(error)) if error.is_busy() => {}
                _ => return Err(Refusal::StoreUnavailable),
            }
        }
        Err(Refusal::StoreBusy)
    }

    // Even waiting for the shared connection must leave the runtime free.
    // Only its current owner uses a blocking thread.
    async fn with_store<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store) -> T + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        self.on_connection(&self.store, work).await
    }

    async fn on_connection<T: Send + 'static>(
        &self,
        connection: &Arc<AsyncMutex<Store>>,
        work: impl FnOnce(&mut Store) -> T + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        let mut store = Arc::clone(connection).lock_owned().await;
        self.rt
            .spawn_blocking(move || work(&mut store))
            .await
            .inspect_err(|error| tracing::warn!(%error, "hydration database worker did not finish"))
    }

    /// The cloud a request is served through: OneUpDrive's own (a file set
    /// to always stay here) on the data budget, a program's opening not.
    fn cloud_for(&self, ours: bool) -> &C {
        match (&self.ours, ours) {
            (Some(c), true) => c,
            _ => &self.cloud,
        }
    }
}

/// When each recent refusal was logged, by path and reason.
#[derive(Default)]
struct RecentFailures(HashMap<(String, String), i64>);

impl RecentFailures {
    /// Whether this refusal goes in the log now. Full of refusals still in
    /// their hour, a new one doesn't: emptying the list instead would log
    /// every failing file again each pass.
    fn due(&mut self, path: &str, detail: &str, now: i64) -> bool {
        let key = (path.to_string(), detail.to_string());
        if self.0.get(&key).is_some_and(|last| now.saturating_sub(*last) < FAILURE_REPEAT_MS) {
            return false;
        }
        if self.0.len() >= FAILURES_KEPT && !self.0.contains_key(&key) {
            self.0.retain(|_, last| now.saturating_sub(*last) < FAILURE_REPEAT_MS);
            if self.0.len() >= FAILURES_KEPT {
                return false;
            }
        }
        self.0.insert(key, now);
        true
    }
}

/// Whether a request comes from this process (`me`): OneUpDrive itself
/// downloading a file set to always stay on this device, not a program
/// opening it. Unknown requesters count as programs.
fn asked_by_us(process: Option<&provider::Process>, me: u32) -> bool {
    process.is_some_and(|p| p.pid == me)
}

/// The wrapper Cloud Files calls (an `Arc` so tasks can keep it).
pub struct Serve<C>(pub Arc<Hydrator<C>>);

impl<C: Cloud + 'static> Provider for Serve<C> {
    fn fetch_data(&self, fetch: Fetch) {
        let me = Arc::clone(&self.0);
        let key = fetch_key(&fetch);
        let task = self.0.rt.spawn(async move { me.serve(fetch).await });
        self.0.running.lock().unwrap_or_else(|p| p.into_inner()).insert(key, task.abort_handle());
    }

    fn cancel_fetch(&self, cancel: Cancel) {
        // The aborted task drops its `Fetch`, which fails the request.
        if let Some(t) = self.0.running.lock().unwrap_or_else(|p| p.into_inner()).remove(&cancel.transfer_key) {
            t.abort();
        }
    }
}

/// A download's staging file, removed when dropped: also when a cancelled
/// fetch aborts its task mid-download, so repeated cancels of big files
/// don't fill the disk until the next start.
/// A hydration's staging file, removed when dropped (overwritten with
/// zeros first when it holds decrypted content).
struct Staged(PathBuf, std::sync::atomic::AtomicBool);

impl Staged {
    fn new(path: PathBuf) -> Self {
        Self(path, std::sync::atomic::AtomicBool::new(false))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.1.load(Relaxed) {
            let _ = overwrite_own(&self.0);
        }
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Overwrites one of our own staging files with zeros, flushed.
fn overwrite_own(p: &std::path::Path) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new().write(true).open(p)?;
    let mut left = f.metadata()?.len();
    let zeros = vec![0u8; 1 << 20];
    while left > 0 {
        let n = usize::try_from(left.min(zeros.len() as u64)).unwrap_or(zeros.len());
        f.write_all(&zeros[..n])?;
        left -= n as u64;
    }
    f.sync_data()
}

fn fetch_key(f: &Fetch) -> i64 {
    f.transfer_key()
}

/// `\\?\C:\Users\x` → `\Users\x` (how Cloud Files names paths).
fn volume_relative(p: &std::path::Path) -> String {
    let s = p.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let s = match s.get(1..2) {
        Some(":") => &s[2..],
        _ => s,
    };
    s.trim_end_matches('\\').to_string()
}

fn image_name(image: &str) -> String {
    image.rsplit(['\\', '/']).next().unwrap_or(image).to_string()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Who asked decides the cloud, before anything is downloaded: this
    /// More refusals than are remembered don't start the log over each pass.
    #[test]
    fn a_refusal_is_logged_once_an_hour_however_many_files_fail() {
        let mut f = RecentFailures::default();
        let path = |n: usize| format!("/f{n}");
        let logged =
            |f: &mut RecentFailures, n: usize, now| (0..n).filter(|i| f.due(&path(*i), "NotCurrent", now)).count();
        assert_eq!(logged(&mut f, FAILURES_KEPT + 5, 0), FAILURES_KEPT);
        assert_eq!(logged(&mut f, FAILURES_KEPT + 5, 1_000), 0, "the next pass adds nothing");
        assert!(!f.due(&path(0), "Download", 1_000), "the list is full");
        assert_eq!(logged(&mut f, FAILURES_KEPT + 5, FAILURE_REPEAT_MS), FAILURES_KEPT, "their hour is up");
        assert!(f.0.len() <= FAILURES_KEPT);
    }

    fn test_hydrator(rt: tokio::runtime::Handle) -> Hydrator<&'static str> {
        let store = Arc::new(AsyncMutex::new(Store::open_in_memory().unwrap()));
        Hydrator {
            cloud: "opened",
            ours: Some("budgeted"),
            store: Arc::clone(&store),
            writer: store,
            bookkeeping: mpsc::channel(1).0,
            staging: PathBuf::new(),
            root: String::new(),
            rt,
            on_stale: Box::new(|| {}),
            failures_logged: Mutex::new(RecentFailures::default()),
            running: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(0),
            refused: Mutex::new(Vec::new()),
            served: Arc::new(AtomicU64::new(0)),
            accessed: AtomicU64::new(0),
        }
    }

    #[tokio::test]
    async fn a_blocked_hydration_database_leaves_the_runtime_responsive() {
        let h = test_hydrator(tokio::runtime::Handle::current());
        let (entered, in_store) = tokio::sync::oneshot::channel();
        let (resume, blocked) = std::sync::mpsc::channel();
        let work = tokio::spawn(async move {
            h.with_store(move |_| {
                entered.send(()).unwrap();
                blocked.recv_timeout(std::time::Duration::from_secs(5)).is_ok()
            })
            .await
            .unwrap()
        });
        in_store.await.unwrap();
        let _ = resume.send(());
        assert!(work.await.unwrap(), "the async runtime stalled until the database work returned");
    }

    #[tokio::test]
    async fn a_locked_remote_table_is_busy_and_a_missing_item_is_stale() {
        // Shared-cache connections let a writer hold a table lock across a
        // read. The named database lives only for this test.
        let path = std::path::Path::new("file:oneup-hydration-busy?mode=memory&cache=shared");
        let h = Hydrator {
            store: Arc::new(AsyncMutex::new(Store::open(path, 1024).unwrap())),
            ..test_hydrator(tokio::runtime::Handle::current())
        };
        let mut writer = Store::open(path, 1024).unwrap();
        let (locked, holding) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let write = tokio::task::spawn_blocking(move || {
            writer
                .write(|o| {
                    o.clear_remote()?;
                    locked.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(())
                })
                .unwrap();
        });
        holding.await.unwrap();
        let result = h.current_item("item").await;
        release.send(()).unwrap();
        write.await.unwrap();
        assert_eq!(result, Err(Refusal::StoreBusy));
        assert_eq!(h.current_item("item").await, Err(Refusal::NotCurrent));
    }

    /// Our own request (a file set to stay here) uses the budgeted cloud.
    #[test]
    fn our_own_requests_go_on_the_budget_and_programs_opening_files_dont() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let h = test_hydrator(rt.handle().clone());
        let me = std::process::id();
        let proc = |pid| provider::Process { pid, image: "x.exe".into() };
        assert_eq!(*h.cloud_for(asked_by_us(Some(&proc(me)), me)), "budgeted");
        assert_eq!(*h.cloud_for(asked_by_us(Some(&proc(me + 1)), me)), "opened");
        assert_eq!(*h.cloud_for(asked_by_us(None, me)), "opened");
        let one = Hydrator { ours: None, ..h };
        assert_eq!(*one.cloud_for(true), "opened");
    }

    /// A cancel aborts the hydration task mid-download: its staging file,
    /// still open and part-written, goes with it.
    #[test]
    fn an_aborted_download_leaves_no_staging_file() {
        let dir = std::env::temp_dir().join(format!("oneup-exec-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1-0.hydrating");
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (started, written) = std::sync::mpsc::channel();
        let staged = Staged::new(path.clone());
        let task = rt.spawn(async move {
            let mut file = std::fs::File::create_new(&staged.0).unwrap();
            file.write_all(b"part of a download").unwrap();
            started.send(()).unwrap();
            std::future::pending::<()>().await;
            drop((file, staged));
        });
        rt.block_on(async {
            while written.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
        });
        assert!(path.exists());
        task.abort();
        let _ = rt.block_on(task);
        assert!(!path.exists(), "removed with the aborted task");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
