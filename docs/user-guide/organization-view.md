# Browse a Microsoft 365 test inventory in Explorer

The experimental Explorer view lets you open files from a dedicated OneDrive for Business drive or SharePoint test library. It uses a completed `org-check` inventory and fetches file content on open. Use a disposable test account and library.

1. In a development checkout, build the CLI and agent with `cargo build --locked -p oneup --bin oneup --bin oneupd`.
2. In PowerShell, set `ONEUP_CLIENT_ID` to the application ID for your test tenant. Set `$tenant`, `$user`, and `$drive` to the test tenant ID, the user's object ID, and the drive ID.
3. Sign in and save an inventory.

   ```powershell
   .\target\debug\oneup.exe org-check --tenant $tenant --user $user --profile explorer-lab --sign-in --pages 10 inventory $drive
   ```

   If the last page reports `more: true`, repeat the command without `--sign-in` until the last page reports `more: false`.

4. Start the view. Add `--folder-id $folder` to serve just that folder and its descendants.

   ```powershell
   .\target\debug\oneupd.exe org-view --tenant $tenant --user $user --profile explorer-lab --drive-id $drive
   ```

5. Open the printed path in File Explorer. Browse to a test folder and open a small file. Press **Ctrl+C** in PowerShell to stop the provider.

Use a separate profile name and PowerShell window for each drive or library you want to browse at the same time. After signing back into Windows, start the provider again with the same profile and arguments to reopen its view.

Opening a file requires free space for both the temporary verification copy and the hydrated file. Each profile verifies one download at a time.

The view serves a snapshot and keeps the inventory locked while it runs. Start with a new profile name to test a different snapshot, drive, or folder. Windows keeps hydrated local copies, and local edits stay local. If the cloud version or the file's folder changes, the provider refuses to serve that placeholder. If a local name is already taken, the provider leaves that entry alone and stops populating the directory. The same can happen after an interrupted listing leaves some entries behind.

## Open the cloud document in Office

For a test Word, Excel, or PowerPoint document, set `$item` to its item ID. Run this command and sign in with the dedicated account when prompted. Office uses its own sign-in to open the document for editing. Check that Office is signed in to the same account.

```powershell
.\target\debug\oneup.exe org-check --tenant $tenant --user $user office $drive $item --open-in desktop
```

Use `--open-in browser` to open the verified web address instead. A direct file address must be available from Graph for the selected option. If you want to reuse a saved credential, use a separate named profile or stop its Explorer view first.

## Try two-way sync in a lab

Use a dedicated test account with delegated write access and an empty test library or folder. The pilot creates a temporary Windows workspace and a synthetic folder in the chosen drive. Use the pilot's `files` subfolder for test files. The commands below assume a saved organizational profile from `org-check --sign-in write-check` and development builds of `oneup.exe` and `oneupd.exe`.

```powershell
$pilot = .\target\debug\oneup.exe org-check --tenant $tenant --user $user --profile $profile write-check --drive-id $drive --run --prepare-pilot | ConvertFrom-Json
.\target\debug\oneup.exe org-pilot --data-dir $pilot.workspace preview
.\target\debug\oneup.exe org-pilot --data-dir $pilot.workspace pair --on-demand
.\target\debug\oneupd.exe --data-dir $pilot.workspace --org-pilot
```

The normal background agent handles synchronization in the pilot folder. It holds local copies when a change says that an item disappeared from the selected folder. To finish, stop the pilot agent with **Ctrl+C**, then use `org-pilot --data-dir $pilot.workspace offline` to turn off Files On-Demand and `org-pilot --data-dir $pilot.workspace cleanup` to recycle the synthetic cloud folder. Keep or remove your temporary local test workspace after reviewing its files.
