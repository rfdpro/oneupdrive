//! A service-side final-fragment race against a disposable synthetic file.

use std::time::Duration;

use oneup_exec::Replaced;

use super::*;

pub(super) async fn run(graph: &Graph, cloud: &GraphCloud, top: &RemoteRow) -> Result<()> {
    let parent = RemoteId(top.id.clone());
    let initial = upload(cloud, &parent, "race.bin", None, &content(1001, 1)).await.map_err(other)?;
    let pre = RemotePre {
        id: RemoteId(initial.id),
        etag: initial.etag.filter(|tag| !tag.is_empty()).context("The fixture has no eTag")?,
    };
    let bytes = content(FRAGMENT + 23, 2);
    let planned = cloud.version_mark(&pre, bytes.len() as i64).await.map_err(other)?.context("No baseline version")?;
    let url = graph.upload_session(&parent.0, "race.bin", Some((&pre.id.0, &pre.etag)), None).await?;

    let result = async {
        let total = bytes.len() as u64;
        let first =
            graph.upload_fragment(&url, 0, total, &bytes[..FRAGMENT]).await.context("Staging the replacement")?;
        ensure!(first.item.is_none(), "The upload committed before its final fragment");
        let competing = content(1499, 3);
        let edited = upload(cloud, &parent, "race.bin", Some(&pre), &competing).await.map_err(other)?;
        let edit_pre = RemotePre {
            id: RemoteId(edited.id),
            etag: edited.etag.filter(|tag| !tag.is_empty()).context("The competing edit has no eTag")?,
        };

        // Deliberately bypass the engine's last eTag read on this fixture.
        // This represents another edit in the gap after that read.
        let finished = match graph.upload_fragment(&url, FRAGMENT as u64, total, &bytes[FRAGMENT..]).await {
            Ok(fragment) => fragment.item.context("The final fragment returned no file")?,
            Err(error) if matches!(error.status(), Some(404 | 409 | 412)) => {
                let mut current = Vec::new();
                cloud.download(&edit_pre, &mut current).await.map_err(other)?;
                ensure!(current == competing, "The refused replacement changed the competing edit");
                let status = error.status().unwrap_or_default();
                step(&format!("HTTP {status} on the stale final fragment; the competing edit survived byte for byte"));
                return Ok(());
            }
            Err(error) => return Err(error).context("Committing the stale final fragment"),
        };
        ensure!(finished.id == pre.id.0, "The replacement changed the item ID");
        let written = cloud.uploaded_version(&pre.id, finished.e_tag.as_deref()).await.map_err(other)?;
        let written = written.context("The committed replacement version is unavailable")?;
        let mut covered = cloud.replaced_other(&pre.id, &planned, &written).await.map_err(other)?;
        for seconds in [1, 2, 5] {
            if covered != Replaced::Unknown {
                break;
            }
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            covered = cloud.replaced_other(&pre.id, &planned, &written).await.map_err(other)?;
        }
        let Replaced::Other(version) = covered else {
            bail!("The final fragment committed and the adapter could not locate the competing edit");
        };
        let mut recovered = Vec::new();
        cloud.download_version(&pre.id, &version.id, &mut recovered).await.map_err(other)?;
        ensure!(recovered == competing, "The recovered bytes differ from the competing edit");
        step("the stale final fragment committed and the adapter recovered the exact competing edit");
        Ok(())
    }
    .await;
    if result.is_err() {
        graph.cancel_upload(&url).await;
    }
    result
}
