# Getting things back: rewind, versions, deleted files, conflicts

Open **Recovery** from the settings window's sidebar. Choose **Kept on this PC** for a removed or replaced copy, **Deleted from OneDrive** for a deleted cloud item, or **OneDrive versions** for an earlier version of a file.

When you queue a restore, **View activity** opens the log where the result appears. If the connection drops, OneUpDrive keeps the request and checks that it still applies before retrying.

## View an item's history
Right-click a file or folder and choose **View history** (under **OneUpDrive** in File Explorer). The Files page opens **History** for that item.

History shows retained activity, with **Show more** for older entries, local kept copies and recorded OneDrive recycle-bin entries. A folder includes entries for its contents. Files also show their OneDrive versions. Use **Restore** beside an available copy or version. A disabled recycle-bin restore means it cannot currently be restored there; use OneDrive's website instead.

For a folder in the main sync folder, **Rewind** opens Recovery with that folder selected. Choose a moment, then **Preview** to review the changes before starting. History is limited to what OneUpDrive recorded and still retains; a path reused by another file can show earlier activity at that path. Cloud copies may have expired since they were recorded.

## Rewind a folder
Puts a folder back the way it was at a moment you choose: files deleted since come back, edited files get their content of then, moved and renamed files go back where they were, and files created since are removed. It's the way back from ransomware, a script gone wrong, or a sync that did something you didn't want.

1. On **Rewind a folder**, enter the folder (`/Documents`, or `/` for everything) and choose a date and time. Select **Preview**.
2. Check the folder, time, and changes. Use **Show more** until **Continue** appears, then select it. Sync continues while the rewind waits for your approval.
3. Select **Approve**. If the list changed, review the new list before approving. Select **Refresh** to check progress. When the rewind ends, **View activity** shows what ran or was skipped.

Nothing is destroyed. What the rewind replaces stays in OneDrive's version history; what it removes goes to OneDrive's recycle bin and to kept copies on your PC (`.oneup\versions`). So a rewind can be rewound: pick a moment just before it.

An approved rewind waits while sync is paused or its connection is interrupted. It resumes with the same approval.

What it leaves alone:
* **Anything that changes after you approve.** A change before **Approve** gives a new list to approve (above). If you (or anyone) edit, move or delete a file after **Approve**, before the rewind gets to it, that file is left as it is; the rest goes ahead. The activity log says how many were left alone.
* **Changes not synced yet.** A file changed in OneDrive that your PC hasn't fetched yet is skipped, and listed as such. A file you changed on this PC since the last sync, without it reaching OneDrive (as when the [content guard](syncing.md#the-content-guard-ransomware) holds scrambled files back), is **set aside**: it goes to kept copies, and OneDrive's copy comes back.
* **What was there but only started syncing since** (a file a rule left out, say): a file last saved before the moment you picked isn't removed, and a folder holding such a file stays. They're listed as left alone.
* **What OneUpDrive never saw.** The rewind works from OneUpDrive's own history of what it synced. That history starts when a folder's first sync finishes and keeps 30 days (at most a million changes), so you can't rewind further back than that. Files that were never synced aren't touched.
* **What OneDrive can only put back elsewhere.** OneDrive brings a deleted item back where it was deleted, under the name it had. An item moved or renamed after the moment and then deleted (on this PC or on the web) can't come back to where it was then this way: it's listed with "Restore it from OneDrive's recycle bin on the web". One whose name something else has there now isn't brought back (OneDrive would rename that one); the activity log says so.
* **What OneDrive no longer has.** OneDrive keeps deleted items in its recycle bin for a limited time (30 days for personal accounts, less if the bin is full) and a limited number of versions. What's gone from there can't come back; the rest of the rewind still runs, and the activity log says what couldn't be done.

If the list changes before you select **Continue**, review the new preview.

A folder that's a [backup](folders.md) or an [encrypted vault](vaults.md) can't be rewound.

From a terminal:
```powershell
oneup rewind /Documents --to "2026-10-19 14:05"            # what would change; nothing changes
oneup rewind /Documents --to "2026-10-19 14:05" --start --expect 3f2a9c4d5e6f7081
                                                           # ask the agent to do the list with that code
oneup rewind --approve 3f2a9c4d5e6f7081                    # approve it, if the list is still that one
oneup rewind --cancel                                      # stop a rewind under way; what it did stays done
oneup rewind --set-history-days 60                         # keep more history (0 turns rewinding off)
```

### After a ransomware stop
When the content guard stops because edited files suddenly don't look like what they are, the stop's list (Activity page, **Safety stops**) has **Rewind**. It previews a rewind of the folder those files are in, to just before them: the scrambled files are set aside and OneDrive's good copies come back. From a terminal: `oneup rewind --before-stop CODE` (add `--start` to do it). Disconnect the PC from the network first if you think something on it is still scrambling files.

## Conflicts
When a file changed on both your PC and in OneDrive, OneDrive's version keeps the file's name. Your PC keeps its edit beside it as `name (conflict 1).ext`. If two PCs choose the same copy name for different edits, the next copy gets another number. Compare the files before choosing one, especially if the PCs have different clocks.

**Recovery → Conflicts** shows both files with their sizes and save times. Choose the folder or vault if you sync more than one. A copy marked **Waiting for upload** may exist only on this PC. Select **Show** to find it in Files or **Retry** to ask OneUpDrive to check the folder again. If the upload failed, **Activity → Sync failures → Review** also opens this pair. Keep both files in place until the copy syncs.

Once both files have synced, you can choose which to keep.

* **Keep original** keeps the file under its name. The conflict copy goes to kept copies on this PC and to OneDrive's recycle bin.
* **Keep copy** keeps the conflict copy, renamed to the file's name. The other goes the same way.
* **Keep both** changes nothing.

**Conflicts** and **Kept on this PC** show 25 entries per page. Use **Previous** and **Next** to move through them. The buttons at the top of Conflicts apply to synced pairs across every page. They skip copies waiting to upload. If several copies compete for the same original, choose which copy to keep individually. **Keep both for all** leaves both versions in place.

In a terminal, `oneup conflicts` lists the pairs. Use `oneup conflicts "/docs/report (conflict 1).docx" --retry` to retry a pending upload. Use `oneup conflicts /docs/report.docx --keep copy` to keep the conflict copy once both files sync. If either copy changes before OneUpDrive gets to it, the activity log records the skipped decision.

## Kept on this PC
Files sync removed from or replaced on your PC, kept in `.oneup\versions`. **Restore** puts one back where it was (never over anything: a taken name gets ` (restored 1)`). The same as `oneup versions` and `oneup restore`; see [Getting a file back](syncing.md#getting-a-file-back).

## OneDrive versions
Use **Browse** to choose a file in a synced folder. You can also enter its full path and select **Show**. **Open** saves a copy outside the synced folder. **Restore** makes the selected version current and keeps the version it replaces in history. See [Version history](versions-and-sharing.md#version-history).

If someone saves an edit in OneDrive just before a large restore or rewind upload finishes, OneUpDrive looks for that edit in the file's version history and keeps it as a conflict copy. Check **Activity** for the copy's name or the recovery status.

## Deleted from OneDrive
Items deleted from OneDrive, newest first, with **Restore**: the next sync brings the item back from OneDrive's recycle bin to the folder it was in, under its name, and your PC gets it. If something has that name there now, it isn't restored (OneDrive would rename that one): rename or move it first, then ask again.

Only items OneUpDrive saw deleted are listed: OneDrive doesn't let apps read its recycle bin for personal accounts, only bring back an item it knows. Everything else is in the recycle bin on OneDrive's website. An item whose folder was deleted too can be restored once its folder is back. An item moved on the web and deleted there before your PC synced the move would come back where it was deleted, not here: restore it from the recycle bin on OneDrive's website.

From a terminal: `oneup recycle-bin` lists them, `oneup recycle-bin --restore 2` brings back the second.
