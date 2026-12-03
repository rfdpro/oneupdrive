use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use oneup_store::{ActivityEntry, AppFile, AppUse, Store};
use tokio::sync::{Mutex, mpsc};

const QUEUE: usize = 256;
const BATCH: usize = 32;
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(10);

pub(super) struct Record {
    pub activity: ActivityEntry,
    pub usage: Option<(u128, AppUse, AppFile)>,
}

/// One consumer per hydration service. Verification uses a separate store
/// on disk. A blocked writer keeps its batch and the bounded queue can fill
/// behind it. On shutdown, make a final no-wait attempt for queued records.
pub(super) fn start(
    rt: &tokio::runtime::Handle,
    store: Arc<Mutex<Store>>,
    served: Arc<AtomicU64>,
) -> mpsc::Sender<Record> {
    let (send, receive) = mpsc::channel(QUEUE);
    rt.spawn(drain(store, receive, served));
    send
}

async fn drain(store: Arc<Mutex<Store>>, mut receive: mpsc::Receiver<Record>, served: Arc<AtomicU64>) {
    let mut batch = Vec::with_capacity(BATCH);
    while receive.recv_many(&mut batch, BATCH).await > 0 {
        let count = batch.len() as u64;
        let mut pause = FIRST_RETRY;
        loop {
            let mut connection = Arc::clone(&store).lock_owned().await;
            let next = tokio::task::spawn_blocking(move || match write(&mut connection, &batch) {
                Err(error) if error.is_busy() => batch,
                result => {
                    if let Err(error) = result {
                        tracing::debug!(%error, "hydration activity wasn't recorded");
                    }
                    batch.clear();
                    batch
                }
            })
            .await;
            batch = match next {
                Ok(batch) => batch,
                Err(error) => {
                    tracing::warn!(%error, "hydration activity worker did not finish");
                    Vec::with_capacity(BATCH)
                }
            };
            if batch.is_empty() {
                break;
            }
            if receive.is_closed() {
                batch.clear();
                break;
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(LAST_RETRY);
        }
        served.fetch_add(count, Relaxed);
    }
}

fn write(store: &mut Store, batch: &[Record]) -> oneup_store::Result<()> {
    let write_batch = |ops: &oneup_store::Ops<'_>| {
        let activity: Vec<_> = batch.iter().map(|record| record.activity.clone()).collect();
        ops.activity_add(&activity)?;
        for record in batch {
            if let Some((file_id, stats, file)) = &record.usage {
                ops.local_used_set(*file_id, file.at_ms)?;
                ops.app_use_add(std::slice::from_ref(stats))?;
                ops.app_files_add(std::slice::from_ref(file))?;
            }
        }
        Ok(())
    };
    store.try_write_now(write_batch).map_err(|(_, error)| error)?
}
