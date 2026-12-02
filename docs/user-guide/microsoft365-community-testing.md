# Run the Microsoft 365 community checks

Use this Windows x64 test bundle to check read-only access to OneDrive for Business and SharePoint through Microsoft Graph. You can run the offline checks without a Microsoft 365 account. The live checks require a dedicated test tenant and test files. Organizational sync, Files On-Demand, Office editing, and live Remote Desktop Services (RDS) sessions are outside the scope of these checks.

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
3. Under **API permissions** > **Add a permission**, select **Microsoft Graph** > **Delegated permissions**. Add `User.Read`, `Files.Read`, `Files.Read.All`, `Sites.Read.All`, and `offline_access`. If the test tenant requires admin approval, ask its administrator to approve these delegated permissions for the test app. [Microsoft's API permission instructions](https://learn.microsoft.com/en-us/entra/identity-platform/quickstart-configure-app-access-web-apis)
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
- To run offline without script prompts, pass `-NoPrompt` and omit all three IDs.

## Build from source if the artifact is unavailable

Install Git, Rust, and the Windows build tools. Open PowerShell in the folder where you want to put the source checkout and run these commands. [OneUpDrive development requirements](https://github.com/rfdpro/oneupdrive/blob/main/CONTRIBUTING.md#development)

```powershell
git clone --branch test/microsoft365-community https://github.com/rfdpro/oneupdrive.git
Set-Location .\oneupdrive
cargo build --locked -p oneup --bin oneup
powershell -NoProfile -ExecutionPolicy Bypass -File .\packaging\powershell\microsoft365-community.ps1 -CliPath .\target\debug\oneup.exe
```

## Read and send the report

Open the JSON file in a text editor. The report has `schema_version` `1` and records the bundle's source commit in `build_commit`. A source build can leave `build_commit` empty. The report records your `account_kind`, the Windows build number, client or server edition, whether Windows is 64-bit, and a Remote Desktop session flag. Each row in `results` includes an `id`, `status`, `reason`, and `duration_ms`. Some rows also include `metrics`. The `summary` counts the results by status. Use the bundled `microsoft365-community-report.schema.json` to validate files before importing them. Use `run_id` to identify a report and `results[].id` to identify each check.

| Status | Meaning |
| --- | --- |
| `pass` | The check ran and met its expected result. |
| `fail` | The check failed with an error or an unexpected result. |
| `skipped` | The check did not run because you omitted an option or a test fixture was unavailable. |
| `blocked` | A prerequisite check, permission, or policy prevented the check from completing. |
| `unsupported` | The check requires a capability outside the test build or available environment. |

Send only the JSON report through a method the maintainer has approved. Keep your test IDs, account details, site URLs, file names, and console output private. The script saves the report locally and leaves sharing up to you.
