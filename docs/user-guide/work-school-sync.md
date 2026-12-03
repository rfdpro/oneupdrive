# Sync a work or school drive or SharePoint library

Use a dedicated work or school test account and a disposable drive folder or document library. Use a separate OneUpDrive data folder and a separate local sync folder for each selection.

## Sign in and find the drive

Ask your administrator for the Microsoft Entra tenant ID, your user object ID in that tenant, and the OneUpDrive application ID. The app registration uses delegated Microsoft Graph permissions. It requests `Files.ReadWrite.All`, `Sites.Read.All`, `User.Read`, and `offline_access`. Register `http://localhost` under **Mobile and desktop applications**. [Microsoft desktop app configuration](https://learn.microsoft.com/en-us/entra/identity-platform/scenario-desktop-app-configuration)

1. In PowerShell, set `$tenant`, `$user`, and `$client` to those IDs. Set `$data` and `$local` to new folders for this account and pair.
2. Sign in through the browser. Choose the work or school account you want to sync.

   ```powershell
   $data = Join-Path $env:LOCALAPPDATA 'OneUpDrive-WorkLab'
   $local = Join-Path $env:USERPROFILE 'OneUpDrive-WorkLab'
   New-Item -ItemType Directory -Path $local
   oneup --data-dir $data --client-id $client login --tenant $tenant --user $user
   ```

3. List your business drives or list the document libraries at the SharePoint site URL.

   ```powershell
   oneup --data-dir $data organization drives
   oneup --data-dir $data organization libraries $siteUrl
   ```

4. Set `$drive` to the `id` from your chosen drive or library. If you want to sync a subfolder, list the folders. Pass `--folder-id` with the ID of a parent folder to go deeper.

   ```powershell
   oneup --data-dir $data organization folders $drive
   ```

## Pair the folders and start sync

Pass the drive ID and, for a subfolder, its folder ID. Omitting `--folder-id` selects the whole drive or library. Add `--dry-run` to preview the comparison. The first comparison records the selection in the data folder.

```powershell
oneup --data-dir $data sync $local --drive-id $drive --folder-id $folder --exclude none --pair-only --on-demand
oneup --data-dir $data start
oneup --data-dir $data status
```

Use `oneup autostart on --data-dir $data` to start the agent when you sign in to Windows. To renew the Microsoft sign-in, run `oneup login --data-dir $data` and then `oneup start --data-dir $data`.

You can also use **Set up** in the settings window for a separate account. Select **Work or school account** and enter the tenant ID and user object ID. Use the `organization` commands to find the drive and folder IDs for **Choose folders**. Settings uses the application ID configured for the build or in `ONEUP_CLIENT_ID`.

To keep content from online-only files on your PC before signing out, stop the agent and run `oneup on-demand off --data-dir $data`. Then run `oneup logout --data-dir $data`. Sign-out keeps the selected pair and local data. Cloud changes that remove an item from the selected view are held for review.
