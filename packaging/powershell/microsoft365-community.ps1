#requires -Version 5.1
[CmdletBinding()]
param(
    [string] $CliPath,
    [string] $ReportPath,
    [string] $ClientId,
    [string] $TenantId,
    [string] $UserId,
    [string] $SiteUrl,
    [string] $SiteQuery,
    [string] $LibraryName,
    [string] $FileName,
    [string] $BusinessDriveId,
    [string] $LibraryDriveId,
    [string] $PolicyDeniedFileName,
    [string] $LabFolderName,
    [switch] $WriteChecks,
    [switch] $ManualMatrix,
    [ValidateSet('All', 'Accounts', 'Policy', 'Recovery', 'Explorer', 'Rds', 'Installer')]
    [string] $ManualGroup = 'All',
    [ValidateSet('Unspecified', 'Business', 'SharePoint', 'Both')]
    [string] $ManualTarget = 'Unspecified',
    [ValidateSet('Unspecified', 'Bundle', 'SignedInstaller', 'Source')]
    [string] $ManualBuild = 'Unspecified',
    [ValidatePattern('^[0-9a-fA-F]{40}$')]
    [string] $ManualBuildCommit,
    [ValidateSet('Unspecified', 'Persistent', 'Container', 'Nonpersistent')]
    [string] $ManualProfile = 'Unspecified',
    [ValidateSet('Unspecified', 'Work', 'School', 'Guest')]
    [string] $AccountKind = 'Unspecified',
    [ValidateRange(1, 300)]
    [int] $CheckTimeoutSeconds = 120,
    [ValidateRange(1, 30)]
    [int] $InventoryPageLimit = 8,
    [switch] $NoPrompt
)

$ErrorActionPreference = 'Stop'
if (!$CliPath) { $CliPath = Join-Path $PSScriptRoot 'oneup.exe' }
if ($PSBoundParameters.ContainsKey('ManualGroup')) { $ManualMatrix = $true }
$AccountKind = @{ unspecified = 'Unspecified'; work = 'Work'; school = 'School'; guest = 'Guest' }[$AccountKind]
$runId = [Guid]::NewGuid().ToString('N')
$results = [ordered]@{}
$profiles = [ordered]@{}
$writeProfiles = [ordered]@{}
$checks = @('cli_available', 'cli_org_check', 'cli_data_dir_guard', 'cli_profile_guard',
    'cli_work_setup', 'cli_sync_pilot', 'cli_sync_agent',
    'drive_discovery', 'site_search', 'library_discovery', 'sites_credentials_cleanup', 'sites_credentials_forgotten')
$driveChecks = @('folder', 'folder_scope', 'delta', 'inventory', 'resume', 'verify_file', 'policy_download_denial', 'office',
    'profile_binding', 'credentials_cleanup', 'credentials_forgotten')
foreach ($target in @('business', 'sharepoint')) {
    $checks += @($driveChecks | ForEach-Object { "${target}_$_" })
}
$productChecks = @('lab_folder_lookup', 'lab_folder', 'write_sign_in', 'write_contract', 'replacement_race', 'delta_contract',
    'pilot_setup', 'two_way_sync', 'move_out', 'move_out_reconcile', 'move_out_hold', 'pilot_cleanup', 'write_credentials_cleanup',
    'product_empty_guard', 'product_sign_in', 'product_pair', 'product_binding', 'product_agent_start', 'product_agent_stop',
    'product_sign_out', 'product_credentials_forgotten')
. (Join-Path $PSScriptRoot 'microsoft365-community-product.ps1')

function Add-Result($Id, $Status, $Reason, [long] $Duration = 0, $Metrics = $null, $Evidence = 'automated') {
    $row = [ordered]@{ id = $Id; status = $Status; reason = $Reason; duration_ms = $Duration; evidence = $Evidence }
    if ($null -ne $Metrics) { $row.metrics = $Metrics }
    $results[$Id] = $row
    Write-Host "$Id $Status ($Reason)"
}

function Format-WindowsArgument([string] $Value) {
    # Quote each argument for the Windows argv parser. ProcessStartInfo.ArgumentList requires newer .NET.
    '"' + (($Value -replace '(\\*)"', '$1$1\"') -replace '(\\+)$', '$1$1') + '"'
}

function Get-RefusalReason([string] $Text) {
    switch -Regex ($Text) {
        'requires additional sign-in claims' { return 'claims_challenge' }
        'Graph drive inventory contains a shortcut' { return 'shortcut' }
        'removal from the organizational change feed could not be verified' { return 'unverified_removal' }
        'change position expired' { return 'bookmark_expired' }
        'belongs to a different binding|profile does not match the tenant, user, app or scope' { return 'profile_binding' }
        'no saved sign-in|sign-in was not completed|Sign in again' { return 'sign_in' }
        'profile has not been initialized|qualification profile lock' { return 'sign_in' }
        'choose an empty lab folder or drive' { return 'lab_folder_not_empty' }
        'could not be verified empty after cleanup|cleaning up' { return 'cleanup_unverified' }
        'outside the selected folder|outside fixture|fixture.s parent|different file hash' { return 'scope_or_delta_mismatch' }
        'lab change feed exceeded the page limit' { return 'page_limit' }
        'upload committed before its final fragment|changed the competing edit|replacement changed the item ID|recovered bytes differ' { return 'replacement_safety_mismatch' }
        'access to the organizational (drive|file) was denied' { return 'http_403' }
        'returned HTTP (401|403|404|408|410|429|500|502|503|504)\b' { return "http_$($Matches[1])" }
        'choose a Word, Excel or PowerPoint file' { return 'office_type' }
        'file changed' { return 'file_changed' }
        'did not match the saved file version' { return 'content_mismatch' }
        '64 MiB' { return 'file_size_limit' }
        'no work or school OneDrive was listed' { return 'no_business_drive' }
        'continuation is outside the requested collection|invalid organizational download address' { return 'unsupported_address' }
        'unexpected response|invalid Graph drive inventory metadata' { return 'invalid_response' }
        default { return 'command_refused' }
    }
}

function Invoke-OneUp([string[]] $Command, [string] $Exe = $CliPath) {
    $start = New-Object System.Diagnostics.ProcessStartInfo
    $start.FileName = $Exe
    $start.Arguments = ($Command | ForEach-Object { Format-WindowsArgument $_ }) -join ' '
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = [Text.Encoding]::UTF8
    $start.StandardErrorEncoding = [Text.Encoding]::UTF8
    foreach ($variable in @('ONEUP_CLIENT_ID', 'RUST_LOG', 'RUST_BACKTRACE')) { $start.EnvironmentVariables.Remove($variable) }
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $start
    try {
        [void] $process.Start()
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit($CheckTimeoutSeconds * 1000)) {
            if (!$process.HasExited) { $process.Kill() }
            return @{ reason = 'timeout' }
        }
        if (!$stdout.Wait(500) -or !$stderr.Wait(500)) { return @{ reason = 'output_timeout' } }
        @{ exit = $process.ExitCode; stdout = $stdout.Result; stderr = $stderr.Result }
    } catch {
        @{ reason = 'process_error' }
    } finally {
        $process.Dispose()
    }
}

function Invoke-Probe($Id, [string[]] $Command, [scriptblock] $Validate, [string] $ExpectedRefusal, [string] $Exe = $CliPath) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $response = Invoke-OneUp $Command $Exe
    if ($response.reason) {
        Add-Result $Id 'fail' $response.reason $clock.ElapsedMilliseconds
        return
    }
    if ($response.exit -ne 0) {
        $reason = Get-RefusalReason $response.stderr
        if ($ExpectedRefusal -and $response.stderr -match $ExpectedRefusal) {
            Add-Result $Id 'pass' 'refused_as_expected' $clock.ElapsedMilliseconds
        } else {
            $status = if ($reason -in @('office_type', 'file_size_limit')) {
                'unsupported'
            } elseif ($Id -eq 'drive_discovery' -and $AccountKind -eq 'Guest' -and $reason -eq 'no_business_drive') {
                'blocked'
            } else { 'fail' }
            Add-Result $Id $status $reason $clock.ElapsedMilliseconds
        }
        return
    }
    if ($ExpectedRefusal) {
        Add-Result $Id 'fail' 'unexpected_success' $clock.ElapsedMilliseconds
        return
    }
    try {
        if (!$Validate) {
            Add-Result $Id 'pass' 'completed' $clock.ElapsedMilliseconds
            return
        }
        $result = & $Validate $response.stdout
        Add-Result $Id $result.status $result.reason $clock.ElapsedMilliseconds $result.metrics
        return $result.value
    } catch {
        Add-Result $Id 'fail' 'invalid_response' $clock.ElapsedMilliseconds
    }
}

function Decode-Pages([string] $Text) {
    $lines = @($Text -split '\r?\n' | Where-Object { $_.Trim() })
    if (!$lines.Count) { throw 'missing response' }
    foreach ($line in $lines) { ConvertFrom-Json -InputObject $line }
}

function List-Result([string] $Text) {
    $items = @()
    foreach ($page in (Decode-Pages $Text)) {
        if ($page.more -isnot [bool] -or $page.items -isnot [array]) { throw 'invalid list' }
        foreach ($item in $page.items) {
            if ($item -isnot [PSCustomObject] -or $item.id -isnot [string] -or !$item.id) { throw 'invalid list item' }
        }
        $items += $page.items
    }
    @{ status = 'pass'; reason = 'completed'; value = $items; metrics = @{ item_count = $items.Count } }
}

function Delta-Result([string] $Text, [string] $Checkpoint, [switch] $Resume) {
    $pages = @(Decode-Pages $Text)
    foreach ($page in $pages) {
        if ($page.more -isnot [bool] -or ($page.$Checkpoint -isnot [bool]) -or ($Resume -and $page.resumed -ne $true)) {
            throw 'invalid delta page'
        }
        if (($Checkpoint -eq 'checkpoint_saved' -or !$page.more) -and !$page.$Checkpoint) { throw 'missing checkpoint' }
    }
    @{ status = 'pass'; reason = 'completed'; value = $pages[-1]; metrics = @{ page_count = $pages.Count; more = $pages[-1].more } }
}

function New-Profile($Id) {
    $profile = 'community-' + $runId.Substring(0, 16) + '-' + $Id
    $profiles[$Id] = $profile
    $profile
}

function Invoke-Drive($Target, [string] $DriveId, [string] $Unavailable) {
    if (!$DriveId) {
        foreach ($check in $driveChecks) { Add-Result "${Target}_$check" 'blocked' $Unavailable }
        return
    }

    $profile = New-Profile $Target
    $argsForDrive = $common + @('--profile', $profile)
    $items = @(Invoke-Probe "${Target}_folder" ($argsForDrive + @('--sign-in', 'folder', $DriveId)) { param($text) List-Result $text })
    $folder = $items | Where-Object { $_.folder -eq $true } | Select-Object -First 1
    $filePool = $items
    $nested = @()
    $scope = @()
    $driveOption = @('--', $DriveId)
    if ($folder) {
        $nested = @(Invoke-Probe "${Target}_folder_scope" ($argsForDrive + @('folder', '--folder-id', $folder.id) + $driveOption) { param($text) List-Result $text })
        $wanted = @($nested | Where-Object { !$_.folder -and (!$FileName -or $_.name -eq $FileName) -and $_.name -ne $PolicyDeniedFileName })
        if ($wanted.Count) {
            $filePool = $nested
            $scope = @('--folder-id', $folder.id)
        }
    } else {
        Add-Result "${Target}_folder_scope" 'skipped' 'no_folder_fixture'
    }
    $files = @($filePool | Where-Object { !$_.folder -and $_.name -ne $PolicyDeniedFileName })
    $office = $files | Where-Object { $_.name -match '\.(docx?|docm|xlsx?|xlsm|pptx?|pptm)$' } | Select-Object -First 1
    $sample = if ($FileName) {
        $files | Where-Object { $_.name -eq $FileName } | Select-Object -First 1
    } elseif ($office) { $office } else { $files | Select-Object -First 1 }

    $null = Invoke-Probe "${Target}_delta" ($argsForDrive + @('delta') + $driveOption) { param($text) Delta-Result $text 'has_bookmark' }
    $inventory = Invoke-Probe "${Target}_inventory" ($argsForDrive + @('inventory') + $driveOption) { param($text) Delta-Result $text 'checkpoint_saved' }
    $completed = $false
    if (!$inventory) {
        Add-Result "${Target}_resume" 'blocked' 'inventory_unavailable'
    } else {
        # Each invocation starts a new process and reads the previous process's bookmark.
        $clock = [Diagnostics.Stopwatch]::StartNew()
        for ($page = 0; $page -lt $InventoryPageLimit; $page++) {
            $continued = Invoke-Probe "${Target}_resume" ($argsForDrive + @('inventory') + $driveOption) { param($text) Delta-Result $text 'checkpoint_saved' -Resume }
            if (!$continued -or !$continued.more) { break }
        }
        $completed = $continued -and !$continued.more
        if ($continued) {
            $status = if ($completed) { 'pass' } else { 'blocked' }
            $reason = if ($completed) { 'completed' } else { 'page_limit' }
            Add-Result "${Target}_resume" $status $reason $clock.ElapsedMilliseconds @{ page_count = $page + [int]$completed; more = !$completed }
        }
    }
    if (!$sample) {
        Add-Result "${Target}_verify_file" 'skipped' 'no_file_fixture'
    } elseif (!$completed) {
        Add-Result "${Target}_verify_file" 'blocked' 'inventory_unavailable'
    } else {
        $null = Invoke-Probe "${Target}_verify_file" ($argsForDrive + @('verify-file') + $scope + @('--', $DriveId, $sample.id)) {
            param($text)
            $row = ConvertFrom-Json -InputObject $text
            if ($row.verified -ne $true -or ($row.bytes -isnot [int] -and $row.bytes -isnot [long]) -or $row.bytes -lt 0 -or $row.bytes -gt 67108864) {
                throw 'invalid verification'
            }
            @{ status = 'pass'; reason = 'completed'; metrics = @{ verified_bytes = [long] $row.bytes } }
        }
    }
    if (!$PolicyDeniedFileName) {
        Add-Result "${Target}_policy_download_denial" 'skipped' 'no_policy_fixture'
    } elseif (!$completed) {
        Add-Result "${Target}_policy_download_denial" 'blocked' 'inventory_unavailable'
    } else {
        $denied = @($items + $nested | Where-Object { !$_.folder -and $_.name -eq $PolicyDeniedFileName })
        if ($denied.Count -ne 1) {
            Add-Result "${Target}_policy_download_denial" 'skipped' 'no_unique_policy_fixture'
        } else {
            $null = Invoke-Probe "${Target}_policy_download_denial" ($argsForDrive + @('verify-file', '--', $DriveId, $denied[0].id)) `
                -ExpectedRefusal 'access to the organizational file was denied|Microsoft returned HTTP 403|requires additional sign-in claims'
        }
    }
    if (!$office) {
        Add-Result "${Target}_office" 'skipped' 'no_office_fixture'
    } else {
        $null = Invoke-Probe "${Target}_office" ($argsForDrive + @('office', '--', $DriveId, $office.id)) {
            param($text)
            $row = ConvertFrom-Json -InputObject $text
            if ($row.handler -notin @('ms-word', 'ms-excel', 'ms-powerpoint') -or $row.has_webdav_address -isnot [bool] -or $row.has_browser_address -isnot [bool]) {
                throw 'invalid Office metadata'
            }
            @{ status = 'pass'; reason = 'metadata_only'; metrics = @{ browser = $row.has_browser_address; webdav = $row.has_webdav_address } }
        }
    }
    if ($results["${Target}_folder"].status -eq 'pass' -or $inventory) {
        $wrongUser = [Guid]::NewGuid().ToString()
        $null = Invoke-Probe "${Target}_profile_binding" (@('--client-id', $ClientId, 'org-check', '--tenant', $TenantId, '--user', $wrongUser,
            '--profile', $profile, 'inventory') + $driveOption) -ExpectedRefusal 'profile does not match the tenant, user, app or scope'
    } else {
        Add-Result "${Target}_profile_binding" 'blocked' 'profile_unavailable'
    }
}

function Save-Report($Stream) {
    $summary = [ordered]@{ pass = 0; fail = 0; skipped = 0; blocked = 0; unsupported = 0 }
    foreach ($result in $results.Values) { $summary[$result.status]++ }

    $commit = $null
    $buildFile = Join-Path $PSScriptRoot 'BUILD-COMMIT.txt'
    try {
        $candidate = [IO.File]::ReadAllText($buildFile).Trim()
        if ($candidate -cmatch '^[0-9a-f]{40}$') { $commit = $candidate }
    } catch { }
    $windowsKind = 'unknown'
    try {
        switch ((Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\ProductOptions' -Name ProductType).ProductType) {
            'WinNT' { $windowsKind = 'client' }
            'ServerNT' { $windowsKind = 'server' }
            'LanmanNT' { $windowsKind = 'server' }
        }
    } catch { }
    $windowsBuild = [Environment]::OSVersion.Version.Build
    try {
        $reported = Get-ItemPropertyValue -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion' -Name CurrentBuildNumber
        $build = 0
        if ([int]::TryParse([string]$reported, [ref]$build) -and $build -gt 0) { $windowsBuild = $build }
    } catch { }
    $environment = [ordered]@{
        windows_build = $windowsBuild
        windows_kind = $windowsKind
        is_64_bit = [Environment]::Is64BitOperatingSystem
        remote_desktop = [bool] ($env:SESSIONNAME -match '^RDP-')
    }
    $report = [ordered]@{
        schema_version = 3; run_id = $runId; build_commit = $commit; account_kind = $AccountKind
        environment = $environment; summary = $summary; results = @($results.Values)
    }
    if ($ManualMatrix -and !$NoPrompt) {
        $manualCommit = if ($ManualBuildCommit) { $ManualBuildCommit.ToLowerInvariant() } elseif ($ManualBuild -eq 'Bundle') { $commit } else { $null }
        $report.manual = [ordered]@{
            group = $ManualGroup.ToLowerInvariant()
            target = $ManualTarget.ToLowerInvariant()
            build_kind = if ($ManualBuild -eq 'SignedInstaller') { 'signed_installer' } else { $ManualBuild.ToLowerInvariant() }
            tested_commit = $manualCommit
            profile = $ManualProfile.ToLowerInvariant()
        }
    }
    $json = ConvertTo-Json -InputObject $report -Depth 6
    $bytes = [Text.Encoding]::UTF8.GetBytes($json + "`n")
    $Stream.Write($bytes, 0, $bytes.Length)
    $Stream.Flush()
}

if (!$ReportPath) { $ReportPath = Join-Path (Get-Location).Path "oneupdrive-m365-$runId.json" }
$ReportPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ReportPath)
$stream = [IO.File]::Open($ReportPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read)
$common = @()
$fallback = 'not_attempted'
$fallbackStatus = 'blocked'
try {
    if (!(Test-Path -LiteralPath $CliPath -PathType Leaf)) {
        Add-Result 'cli_available' 'fail' 'binary_missing'
    } else {
        $CliPath = (Resolve-Path -LiteralPath $CliPath).Path
        Add-Result 'cli_available' 'pass' 'completed'
        $null = Invoke-Probe 'cli_org_check' @('org-check', '--help') {
            param($text)
            if ($text -notmatch '\bverify-file\b' -or $text -notmatch '\binventory\b') { throw 'missing commands' }
            @{ status = 'pass'; reason = 'completed' }
        }
        $testTenant = '11112222-3333-4444-aaaa-abcdef123456'
        $testDir = Join-Path ([IO.Path]::GetTempPath()) "oneup-community-$runId"
        $null = Invoke-Probe 'cli_data_dir_guard' @('org-check', '--tenant', $testTenant, 'inventory', 'fixture-drive', '--data-dir', $testDir) -ExpectedRefusal 'org-check does not use a data folder'
        if (Test-Path -LiteralPath $testDir) { Add-Result 'cli_data_dir_guard' 'fail' 'unexpected_directory' }
        $null = Invoke-Probe 'cli_profile_guard' @('org-check', '--tenant', $testTenant, 'verify-file', 'fixture-drive', 'fixture-item') -ExpectedRefusal 'verify-file requires --profile and --user'
        Invoke-Probe 'cli_work_setup' @('organization', '--help') {
            param($text)
            if ($text -notmatch '\bdrives\b' -or $text -notmatch '\blibraries\b' -or $text -notmatch '\bfolders\b') { throw 'missing work setup' }
            @{ status = 'pass'; reason = 'completed' }
        }
        Invoke-Probe 'cli_sync_pilot' @('org-pilot', '--help') {
            param($text)
            if ($text -notmatch '\bmove-out\b' -or $text -notmatch '\bcleanup\b') { throw 'missing pilot commands' }
            @{ status = 'pass'; reason = 'completed' }
        }
        $agentPath = Join-Path (Split-Path -Parent $CliPath) 'oneupd.exe'
        if (Test-Path -LiteralPath $agentPath -PathType Leaf) {
            Invoke-Probe 'cli_sync_agent' @('--help') {
                param($text)
                if ($text -notmatch '--data-dir') { throw 'missing sync agent' }
                @{ status = 'pass'; reason = 'completed' }
            } -Exe $agentPath
        } else {
            Add-Result 'cli_sync_agent' 'skipped' 'agent_binary_missing'
        }
    }
    if ($results['cli_org_check'].status -eq 'pass') {
        if (!$NoPrompt -and !$ManualMatrix -and !$ClientId -and !$TenantId -and !$UserId -and (Read-Host 'Run live checks with a dedicated test account? [y/N]') -eq 'y') {
            $ClientId = Read-Host 'Lab application client ID'
            $TenantId = Read-Host 'Directory tenant ID'
            $UserId = Read-Host 'Test user object ID'
            switch (Read-Host 'Account type [Work/School/Guest] (Enter to leave unspecified)') {
                'Work' { $AccountKind = 'Work' }
                'School' { $AccountKind = 'School' }
                'Guest' { $AccountKind = 'Guest' }
            }
            $SiteUrl = Read-Host 'Test SharePoint site URL (Enter to skip)'
            if ($SiteUrl) { $LibraryName = Read-Host 'Test library name (Enter if the site has only one library)' }
            $FileName = Read-Host 'Test filename (Enter to select one automatically)'
            if (!$WriteChecks -and (Read-Host 'Run write and sync checks in dedicated empty test folders? [y/N]') -eq 'y') {
                $WriteChecks = $true
            }
            if ($WriteChecks -and !$LabFolderName) { $LabFolderName = Read-Host 'Exact name of the empty lab folder at the root of each target' }
        }
        if (!$ClientId -and !$TenantId -and !$UserId) {
            $fallback = 'no_lab_credentials'
            $fallbackStatus = 'skipped'
        } elseif (@($ClientId, $TenantId, $UserId | Where-Object { $_ -notmatch '^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$' }).Count) {
            $fallback = 'invalid_lab_identifiers'
        } else {
            $common = @('--client-id', $ClientId, 'org-check', '--tenant', $TenantId, '--user', $UserId)
            Write-Host 'Use only the dedicated test identity in each browser window.'
            $drive = @(Invoke-Probe 'drive_discovery' ($common + @('drive')) { param($text) List-Result $text })
            $business = @($drive | Where-Object { $_.type -eq 'business' })
            if (!$BusinessDriveId -and $business.Count -eq 1) { $BusinessDriveId = $business[0].id }
            Invoke-Target 'business' $BusinessDriveId 'no_unique_business_drive'

            $siteProfile = $null
            if ($SiteQuery -or $SiteUrl) { $siteProfile = New-Profile 'sites' }
            $siteCommon = $common + @('--profile', $siteProfile)
            if ($SiteQuery) {
                $null = Invoke-Probe 'site_search' ($siteCommon + @('--sign-in', 'sites', '--', $SiteQuery)) { param($text) List-Result $text }
            } else {
                Add-Result 'site_search' 'skipped' 'no_site_query'
            }
            if (!$SiteUrl) {
                Add-Result 'library_discovery' 'skipped' 'no_test_site'
            } else {
                $url = $null
                if (![Uri]::TryCreate($SiteUrl, [UriKind]::Absolute, [ref]$url) -or $url.Scheme -ne 'https' -or
                    !$url.Host.EndsWith('.sharepoint.com') -or $url.UserInfo -or $url.Query -or $url.Fragment -or !$url.IsDefaultPort) {
                    Add-Result 'library_discovery' 'fail' 'invalid_test_site'
                } else {
                    $siteArgs = $siteCommon
                    if ($results['site_search'].status -ne 'pass') { $siteArgs += '--sign-in' }
                    $libraries = @(Invoke-Probe 'library_discovery' ($siteArgs + @('libraries', '--site-url', $SiteUrl)) { param($text) List-Result $text })
                    $matching = @($libraries | Where-Object { $_.type -eq 'documentLibrary' -and (!$LibraryName -or $_.name -eq $LibraryName) })
                    if (!$LibraryDriveId -and $matching.Count -eq 1) { $LibraryDriveId = $matching[0].id }
                }
            }
            Invoke-Target 'sharepoint' $LibraryDriveId 'no_unique_test_library'
        }
    }
    if ($ManualMatrix -and !$NoPrompt) { Read-ManualMatrix $ManualGroup }
} catch {
    Add-Result 'runner' 'fail' 'runner_error'
} finally {
    try {
        foreach ($target in @('business', 'sharepoint', 'sites')) {
            if ($profiles[$target]) {
                $command = if ($target -eq 'sites') { @('sites', 'fixture') } else { @('inventory', 'fixture-drive') }
                $null = Invoke-Probe "${target}_credentials_cleanup" ($common + @('--profile', $profiles[$target], '--forget') + $command)
                if ($results["${target}_credentials_cleanup"].status -eq 'pass') {
                    $null = Invoke-Probe "${target}_credentials_forgotten" ($common + @('--profile', $profiles[$target]) + $command) `
                        -ExpectedRefusal 'profile has no saved sign-in'
                } else {
                    Add-Result "${target}_credentials_forgotten" 'blocked' 'cleanup_unavailable'
                }
            }
        }
        foreach ($check in $checks) {
            if (!$results.Contains($check)) { Add-Result $check $fallbackStatus $fallback }
        }
        foreach ($target in @('business', 'sharepoint')) {
            foreach ($check in $productChecks) {
                if (!$results.Contains("${target}_$check")) {
                    $status = if ($WriteChecks) { 'blocked' } else { 'skipped' }
                    $reason = if (!$WriteChecks) { 'write_checks_not_selected' } elseif (!$LabFolderName) { 'no_lab_folder' } else { 'prerequisite_failed' }
                    Add-Result "${target}_$check" $status $reason
                }
            }
        }
        $selectedCases = Get-ManualCases $ManualGroup
        foreach ($case in (Get-ManualCases).Keys) {
            if (!$results.Contains($case)) {
                $reason = if ($ManualMatrix -and !$NoPrompt -and !$selectedCases.Contains($case)) { 'manual_group_not_selected' } else { 'manual_check_not_recorded' }
                Add-Result $case 'skipped' $reason 0 $null 'tester_observed'
            }
        }
        Save-Report $stream
    } finally {
        $stream.Dispose()
    }
}
Write-Host "Report saved to $ReportPath"
