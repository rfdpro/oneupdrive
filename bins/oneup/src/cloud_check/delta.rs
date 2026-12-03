//! Measure organizational delta using only the fixture's own item IDs.

use std::time::Duration;

use oneup_graph::DriveItem;

use super::*;

pub(super) async fn run(graph: &Graph, cloud: &GraphCloud, top: &RemoteRow, drive: &str) -> Result<()> {
    let cursor = graph.drive_root_delta_cursor(drive).await?;
    let parent = RemoteId(top.id.clone());
    let selected = cloud.mkdir(&parent, "selected").await.map_err(other)?;
    let folder = graph.probe_folder_delta(drive, &selected.id, None).await;
    let folder_cursor = match folder {
        Ok(page) if page.delta_link.is_some() && page.next_link.is_none() && page.value.is_empty() => page.delta_link,
        Ok(_) => {
            println!("Folder delta returned an unexpected page.");
            None
        }
        Err(error) if error.status().is_some() => {
            let status = error.status().unwrap_or_default();
            println!("Folder delta returned HTTP {status}.");
            None
        }
        Err(oneup_graph::Error::Invalid(message)) => {
            println!("Folder delta was refused. {message}.");
            None
        }
        Err(error) => return Err(error).context("Checking the fixture folder's change feed"),
    };

    let sibling = upload(cloud, &parent, "outside.txt", None, b"outside the selected folder").await.map_err(other)?;
    let folder = RemoteId(selected.id.clone());
    let written = upload(cloud, &folder, "delta.txt", None, b"synthetic delta fixture").await.map_err(other)?;
    let (cursor, added, saw_sibling) =
        observe(graph, drive, None, cursor, &written.id, Some(&sibling.id), |item| item.file.is_some()).await?;
    ensure!(saw_sibling, "The drive-root feed did not deliver the outside fixture along with the selected file");
    ensure!(added.parent_id() == Some(&selected.id), "The feed did not identify the fixture's parent");
    ensure!(added.quick_xor_hash() == written.qxh, "The feed reported a different file hash");
    step("drive-root delta included both created files and the selected file's parent and hash");

    let folder_cursor = if let Some(cursor) = folder_cursor {
        let (next, added, saw_sibling) =
            observe(graph, drive, Some(&selected.id), cursor, &written.id, Some(&sibling.id), |it| it.file.is_some())
                .await?;
        ensure!(!saw_sibling, "Folder delta also delivered a file outside the selected folder");
        ensure!(
            added.parent_id() == Some(&selected.id) || added.parent_id().is_none(),
            "Folder delta returned an unexpected parent"
        );
        step("folder delta included the child and omitted the outside file");
        Some(next)
    } else {
        None
    };

    let etag = added.e_tag.filter(|tag| !tag.is_empty()).context("No eTag on the created file")?;
    let pre = RemotePre { id: RemoteId(written.id), etag };
    cloud.move_item(&pre, &parent, "delta.txt").await.map_err(other)?;
    let (cursor, moved, _) = observe(graph, drive, None, cursor, &pre.id.0, None, |item| {
        !item.is_deleted() && item.parent_id() == Some(&top.id)
    })
    .await?;
    step("drive-root delta kept the moved file live and reported its new parent");

    if let Some(cursor) = folder_cursor {
        let (_, moved_out, _) = observe(graph, drive, Some(&selected.id), cursor, &pre.id.0, None, |_| true)
            .await
            .context("Checking the selected folder's move-out signal")?;
        if moved_out.is_deleted() {
            step("folder delta marked the move outside the selected folder as a deletion");
        } else {
            step("folder delta reported the moved item without a deletion marker");
        }
    }

    let etag = moved.e_tag.filter(|tag| !tag.is_empty()).context("No eTag on the moved file")?;
    cloud.delete(&RemotePre { id: pre.id.clone(), etag }).await.map_err(other)?;
    let (_, deleted, _) = observe(graph, drive, None, cursor, &pre.id.0, None, DriveItem::is_deleted).await?;
    let parent_field = if deleted.parent_id() == Some(&top.id) { "its last parent" } else { "no matching parent" };
    step(&format!("drive-root delta included an explicit deletion with {parent_field}"));
    Ok(())
}

async fn observe(
    graph: &Graph,
    drive: &str,
    folder: Option<&str>,
    mut cursor: String,
    item_id: &str,
    outside_id: Option<&str>,
    finish: impl Fn(&DriveItem) -> bool,
) -> Result<(String, DriveItem, bool)> {
    let mut saw_outside = false;
    for delay in [0, 1, 2, 4, 8] {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        let mut found = None;
        let mut done = false;
        for _ in 0..16 {
            let page = match folder {
                Some(folder) => graph.probe_folder_delta(drive, folder, Some(&cursor)).await?,
                None => graph.drive_root_delta_page(drive, Some(&cursor)).await?,
            };
            for item in page.value {
                saw_outside |= Some(item.id.as_str()) == outside_id;
                if item.id == item_id {
                    found = Some(item);
                }
            }
            match (page.next_link, page.delta_link) {
                (Some(next), None) => cursor = next,
                (None, Some(saved)) => {
                    cursor = saved;
                    done = true;
                    break;
                }
                _ => bail!("The change feed returned an invalid continuation"),
            }
        }
        ensure!(done, "The lab change feed exceeded the page limit");
        if let Some(item) = found.filter(&finish) {
            return Ok((cursor, item, saw_outside));
        }
    }
    bail!("The expected fixture change did not arrive")
}
