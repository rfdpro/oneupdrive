# Run the Microsoft 365 community checks

Use this Windows x64 test bundle to check OneDrive for Business and SharePoint. Start with the offline checks. Use a dedicated tenant for live reads and a separate, empty lab folder for write and sync checks. Use the manual checklist to report permission changes, Files On-Demand, Office editing, and Remote Desktop Services (RDS) observations.

## Download and run the test bundle

1. Sign in to GitHub to download artifacts. Open the repository's **Actions** tab and select **Microsoft 365 community test build**. Open a successful run for the `test/microsoft365-community` branch. [GitHub Actions for OneUpDrive](https://github.com/rfdpro/oneupdrive/actions)
2. Find **Artifacts** on the run summary. Select `oneupdrive-microsoft365-community-windows-x64` to download the ZIP file. [GitHub's artifact download instructions](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/download-workflow-artifacts)
3. In File Explorer, right-click the ZIP file and choose **Extract All**. Open the extracted folder that contains `microsoft365-community.ps1`.
4. Click the File Explorer address bar, type `powershell`, and press **Enter**. PowerShell opens in that folder. Run this command.

   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File .\microsoft365-community.ps1
   ```

5. When the script asks whether to run live checks with a dedicated test account, press **Enter** to run offline. Once you have the bundle, the offline checks work without an internet connection. After you prepare a dedicated test tenant, enter `y` to run the live checks.

The script prints the path to the report. The default file name is `oneupdrive-m365-<run_id>.json` in the current folder. [See what to send](#read-and-send-the-report).

## Prepare a dedicated tenant for live checks

Use a Microsoft 365 tenant reserved for testing. Use an account in that tenant that can open its OneDrive for Business drive. For the SharePoint checks, give the test account access to a test site and its document library. Place a small, disposable Word, Excel, or PowerPoint file in each target you want to test. To exercise folder-scoped reads, add a test folder at the root and place the file directly inside it.

1. Open the Microsoft Entra admin center and switch to your test tenant. Under **Entra ID** > **App registrations**, choose **New registration**. Choose **Accounts in this organizational directory only** for a test app in that tenant. [Microsoft's app registration instructions](https://learn.microsoft.com/en-us/entra/identity-platform/quickstart-register-app)
2. In the app registration, open **Authentication** and add the **Mobile and desktop applications** platform. Set the redirect URI to `http://localhost`. Use the native public client registration without a client secret. [Microsoft's desktop app configuration instructions](https://learn.microsoft.com/en-us/entra/identity-platform/scenario-desktop-app-configuration)
3. Under **API permissions** > **Add a permission**, select **Microsoft Graph** > **Delegated permissions**. Add `User.Read`, `Files.Read`, `Files.Read.All`, `Sites.Read.All`, and `offline_access`. For write checks, also add `Files.ReadWrite.All` and `Sites.ReadWrite.All`. If the tenant requires admin approval, ask its administrator to grant these permissions. [Microsoft's API permission instructions](https://learn.microsoft.com/en-us/entra/identity-platform/quickstart-configure-app-access-web-apis)
4. On the app registration's **Overview** page, copy the **Application (client) ID** and the **Directory (tenant) ID**. Under **Entra ID** > **Users**, open the test user's entry and copy its **Object ID**. For a guest, use the object ID in the test tenant that hosts the resources.

## Run the live checks

1. Run the same PowerShell command from the extracted folder and confirm that you have a dedicated test tenant.
2. Enter the application (client) ID, the directory (tenant) ID, and the test user's object ID when prompted.
3. If you want to test SharePoint reads, enter the test site's URL, such as `https://example.sharepoint.com/sites/community-test`. If the site has multiple document libraries, enter the name of the test library. If the site has only one library, press **Enter** at the library prompt.
4. Enter a test file name or press **Enter** to choose a file automatically. The script prefers a Word, Excel, or PowerPoint file for each target's download check. Use a file no larger than 64 MiB.
5. Sign in as the dedicated test user each time Microsoft sign-in opens in the browser. Respond to any consent or authentication prompts. Return to PowerShell to see the results.

The offline checks cover the test executable and verify that it refuses certain invalid uses. The live checks cover the operations below. The script checks the two targets independently. You can run the OneDrive for Business checks without a SharePoint site.

| Check | What the script tests |
| --- | --- |
| Discovery | Microsoft Graph can identify the signed-in test user and find their OneDrive for Business drive. With SharePoint inputs, the script can look up a test site and discover its document libraries. |
| Folder | Graph can list the root of the drive or library and the contents of a test folder if one is available. |
| Delta | Graph can read the target's change feed. |
| Durable resume | A later process can reopen a saved inventory and continue from its checkpoint. |
| Verified file | The file read matches the recorded version, size, and hash. The script discards the downloaded bytes after verification. |
| Download denial | With a policy fixture, the read ends with access denied or a claims challenge. |
| Office | Graph supplies metadata for a Word, Excel, or PowerPoint file. The report records whether the check found a browser address and a WebDAV address. |
| Test profile | The profile rejects a different user ID. After the script clears its test credentials, a later process refuses to reuse them. The test inventory remains on the local machine. |

## Run the write and sync checks

1. Create an empty folder at the root of each disposable drive or library you want to test. Use the same folder name, such as `OneUpDrive Community Lab`, for both targets. Give the test account edit access. Keep this folder separate from the read fixtures.
2. Run the same command. After the live inputs, answer `y` to the write and sync prompt and enter the exact lab folder name. In a scripted run, pass `-WriteChecks -LabFolderName 'OneUpDrive Community Lab'`.
3. Sign in as the dedicated account when the browser opens. The write checks create synthetic content under the verified empty lab folder and attempt to recycle it when finished. The script pauses no other agents and uses only temporary local workspaces for these checks.
4. Review any cleanup failure before reusing the lab folder. If the script prints a workspace for cleanup, retain it for diagnosis. Use the lab owner's browser to confirm the remaining files are synthetic fixtures. Clear those fixtures before the next run. The test data folders and reports stay on your PC.

The write contract covers create, replace, rename, conflict, and conditional deletion. Separate checks exercise a competing edit during replacement and compare whole-drive and scoped change feeds. The disposable pilot verifies both transfer directions and checks that moving a cloud file out of scope keeps its local bytes without uploading it again. The normal CLI setup check signs in, pairs the selected folder, and refuses switching users. It starts and stops the bundled agent, signs out, and checks that the credential is gone. A failure in one target leaves the other target eligible to run.

## Record manual results

Use disposable test data and run the reporter on the Windows machine you tested. Pick the groups that match your access and equipment. If you coordinate the round, include a Work tester, a School tester, and a guest in a different resource tenant. Cover Windows 10 and Windows 11 across desktop testers. On Server 2025, start with two Windows users before testing 20 and 50 sessions. Use separate reports when outcomes differ across targets or builds.

The ZIP contains setup commands in `SETUP.md`. Run them from the extracted folder with `.\oneup.exe` in place of `oneup`. Use a build with the Settings executable for the Settings case. Use a separately signed build for installer and signed RDS cases. Record the commit of the package you tested.

| Group | What to try |
| --- | --- |
| `Accounts` | Set up Work or School in Settings. Try a different dedicated account in the browser and verify the original pair stays bound. Run two separate pairs in one Windows profile, then sign out of one and check the other still syncs. For guest access, use the resource tenant and its guest object ID to pair a shared library. Run the SharePoint checks if the guest has no Business drive. Renew the original sign-in and verify sync resumes. Include a claims challenge if your lab has one. |
| `Policy` | Use a fixture owner and a different syncing account. Seed a hydrated file, an online-only file, a pending local edit, and a sibling folder with access. Revoke and regrant permission at the file, folder, and selected root. Check local bytes, refused hydration, and a sibling upload and download. Repeat regrant with an edit made during the denial. Move an ancestor during a write or hydration. Delete a different fixture and check that the local copy stays under the current hold policy. Try shortcut removal, a read-only library, a required column, required checkout, and retention where available. For each refused write, check that the local edit stays available. |
| `Recovery` | Pair an entire disposable drive or library. Edit in both directions, restart, and check that the same pair catches up. Disconnect the test machine during an upload and try an online-only open. Reconnect and verify pending work. Restart the agent during a large transfer. Check the number of copies and compare downloaded and original files with `Get-FileHash`. Make different offline edits on two test clients and verify both remain recoverable. Try a nested move, accents and spaces in names, a case-only rename, and a fixture folder with at least 250 files. |
| `Explorer` | Open an online-only file and verify its bytes. Repeat after restarting the agent. Choose **Always keep on this device** and verify offline access. Reconnect, choose **Free up space**, then reopen the file and compare its bytes. Try selecting a disposable root managed by another cloud provider and verify setup refuses it. Test a local Office save, then test cloud AutoSave and co-authoring with two licensed test identities. |
| `Rds` | Use two unelevated Windows users with separate data folders and local roots. Check folder and pipe access, Explorer roots, and hydrated bytes. Test disconnect, logoff, provider restart, and reboot while checking the other user's pair. If the host permits two sessions for one user, check duplicate agent refusal and takeover when the first agent exits. Repeat with staggered and simultaneous startup at 20 and 50 sessions. Record concurrent sessions, measurement time, Explorer and hydration p95 with sample counts, combined agent private memory, host CPU, and Graph throttles when measured. |
| `Installer` | Check a clean signed install and an upgrade of a disposable signed install with an existing pair. Verify sign-in, Windows startup, Explorer registration, and retained settings and pairing. Check that a dedicated Personal test pair still syncs alongside a work pair. |

After performing a group, run the reporter. Enter an outcome for each case you performed and skip the rest. If a case fails or is blocked, choose the closest symptom. Include the actual session count for any RDS load case you mark as passed.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\microsoft365-community.ps1 -ManualGroup Recovery -ManualTarget Business -ManualBuild Bundle -AccountKind Work
```

## Supply inputs on the command line

Use `-NoPrompt` to supply the script inputs in PowerShell. Replace the example values with values from your dedicated test tenant. Live checks still require Microsoft sign-in in your browser.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\microsoft365-community.ps1 `
  -NoPrompt -ClientId '<client ID>' -TenantId '<tenant ID>' -UserId '<user object ID>' `
  -SiteUrl 'https://example.sharepoint.com/sites/community-test' -SiteQuery 'Community test' `
  -LibraryName 'Documents' `
  -FileName 'Community test.docx' -AccountKind Work -ReportPath '.\community-report.json'
```

- Use `Work`, `School`, or `Guest` for `-AccountKind`. If you omit it, the report records `Unspecified`.
- Use `-SiteUrl` to identify the site whose library you want to test. Use `-LibraryName` to choose a library if the site has more than one. Use `-SiteQuery` to run the optional Graph site search.
- Use `-BusinessDriveId` or `-LibraryDriveId` if you already know a dedicated test drive ID. This lets the script run drive checks even if discovery fails.
- Use `-FileName` for an exact file name including the extension, without a folder path. Put the file in the root or directly in the first test folder the script lists. Use the same name in both targets if you want both to verify that file name.
- Use `-PolicyDeniedFileName` for a separate test file that the tenant allows the account to list but blocks from downloading. Place it in the root or the first test folder. The account needs access to the file's metadata for this check.
- Use `-CheckTimeoutSeconds` to change the wait for an individual command, including a browser sign-in. The default is 120 seconds. Use `-InventoryPageLimit` to change the number of resume pages checked for each drive. The default is eight.
- Use `-ReportPath` to choose a new file path. Omit it to use the default file name.
- If your suite includes the write checks, pass `-WriteChecks` and the exact `-LabFolderName`. Give each check more time with `-CheckTimeoutSeconds` if the sandbox connection is slow.
- Use `-ManualGroup` to record one group or `-ManualMatrix` to record all groups. Include the three lab IDs in the same invocation to combine live automated checks and manual results.
- Use `-ManualTarget Business`, `SharePoint`, or `Both` to record the target of the manual checks.
- Use `-ManualBuild Bundle` when you test the ZIP's executables. For a signed installer or source build, use `-ManualBuild SignedInstaller` or `Source` with the full source commit in `-ManualBuildCommit` if you have it.
- For RDS, use `-ManualProfile Persistent`, `Container`, or `Nonpersistent` when you know how the profiles are stored.
- To run offline without script prompts, pass `-NoPrompt` and omit all three IDs.

## Build from source if the artifact is unavailable

Install Git, Rust, and the Windows build tools. Open PowerShell in the folder where you want to put the source checkout and run these commands. [OneUpDrive development requirements](https://github.com/rfdpro/oneupdrive/blob/main/CONTRIBUTING.md#development)

```powershell
git clone --branch test/microsoft365-community https://github.com/rfdpro/oneupdrive.git
Set-Location .\oneupdrive
cargo build --locked -p oneup --bin oneup --bin oneupd
powershell -NoProfile -ExecutionPolicy Bypass -File .\packaging\powershell\microsoft365-community.ps1 -CliPath .\target\debug\oneup.exe
```

## Read and send the report

The report has `schema_version` `3` and records the reporter bundle's source commit in `build_commit`. For manual tests, `manual.tested_commit` identifies the build under test when known. Each result has an `id`, `status`, `reason`, `duration_ms`, and `evidence`. The evidence field distinguishes `automated` checks from `tester_observed` results. Some rows include numeric or Boolean `metrics`. The `summary` counts results by status. Validate each report against the schema included with its bundle before importing it. Use `run_id` to identify a report and `results[].id` to identify a check.

| Status | Meaning |
| --- | --- |
| `pass` | The check ran and met its expected result. |
| `fail` | The check failed with an error or an unexpected result. |
| `skipped` | The check did not run because you omitted an option or a test fixture was unavailable. |
| `blocked` | A prerequisite check, permission, or policy prevented the check from completing. |
| `unsupported` | The check requires a capability outside the test build or available environment. |

Send only the JSON report through a method the maintainer has approved. Keep your test IDs, account details, site URLs, file names, and console output private. The script saves the report locally and leaves sharing up to you.
