# Dot-sourced by microsoft365-community.ps1.
$manualGroups = [ordered]@{
    Accounts = [ordered]@{
        settings_work_onboarding = 'Add the account in Settings, choose the target, compare, and start sync'
        wrong_browser_identity = 'Choose a different test identity in the browser and check that the original pair stays bound to its original account'
        account_isolation = 'Run two separate pairs in one Windows profile, change a fixture in each, then sign out of one and check the other still syncs'
        guest_resource_tenant = 'Sign in as a guest using the resource tenant and guest object ID, then pair a library in that tenant'
        product_reauthentication = 'Sign out, sign in again as the same user, and reopen the original pair with the normal launcher'
        claims_recovery = 'Renew access after a tenant claims challenge and confirm sync resumes'
    }
    Policy = [ordered]@{
        sharepoint_permission_loss = 'Revoke access to one subtree and check local bytes, pending edits, and an allowed sibling'
        sharepoint_permission_regrant = 'Regrant access without editing the item, then repeat with an edit while access was denied'
        sharepoint_true_deletion = 'Delete a separate fixture in SharePoint and check that local data is retained under the current hold policy'
        sharepoint_move_during_transfer = 'Move an ancestor during a pending write and then during hydration'
        sharepoint_shortcut_sync = 'Test a shared-folder shortcut and verify its removal preserves the target'
        sharepoint_read_only_library = 'With read access, download a file and try to upload a new local fixture. Verify the local edit stays and the remote write is refused'
        sharepoint_required_metadata = 'Try a write in a library with a required column. Verify the write outcome and the retained local bytes'
        sharepoint_required_checkout = 'Try replacing a file under required checkout, then check in the file and retry. Verify cloud and local content'
        sharepoint_retention_policy = 'Try an edit or deletion on a test item protected by retention. Check the cloud copy and the local recovery path'
    }
    Recovery = [ordered]@{
        whole_drive_round_trip = 'Pair an entire disposable drive or library. Check local and cloud edits, then restart and verify that sync catches up'
        network_loss_with_pending_work = 'Disconnect the test machine during an upload and try an online-only open. Reconnect and verify pending work and file bytes'
        agent_interrupted_transfer = 'End the agent during a large test transfer, restart, and verify the file hashes and number of copies on both sides'
        product_concurrent_edits = 'Edit the same fixture independently on two clients, reconnect, and verify both edits remain recoverable'
        product_nested_unicode_rename = 'Move a nested folder and rename fixtures with accents, spaces, and a case-only change. Verify names and file bytes'
        product_paged_tree = 'Sync a fixture folder with at least 250 files, change one file, restart, and check item count and catch-up'
    }
    Explorer = [ordered]@{
        files_on_demand = 'Open an online-only file in Explorer, check its bytes, and repeat after provider restart'
        files_on_demand_pin_and_free = 'Keep a fixture on this device and verify offline access. Reconnect, free up space, and reopen the file to verify its bytes'
        existing_sync_root_refused = 'Choose a disposable folder already managed by another sync provider. Verify setup refuses it and preserves the existing root'
        office_auto_save_coauthoring = 'Open a fixture in Office and verify AutoSave and a second user editing the same cloud document'
        office_local_save_round_trip = 'Edit and save a local Office fixture and verify the synced file opens with the new content'
    }
    Rds = [ordered]@{
        rds_two_users = 'On signed Server 2025, verify two Windows users have independent profiles, pipes, Explorer roots, and hydration'
        rds_same_user_two_sessions = 'If allowed, start two RDS sessions for the same Windows user. Check that one agent owns the pair and the other session can take over after it exits'
        rds_reconnect_and_restart = 'Verify an RDS disconnect, logoff, provider restart, and host reboot while checking the other user'
        rds_20_sessions = 'Run the signed build with 20 concurrent RDS sessions'
        rds_50_sessions = 'Run the signed build with 50 concurrent RDS sessions'
    }
    Installer = [ordered]@{
        signed_clean_install = 'On a disposable machine, install the signed package and verify first sign-in, automatic startup, and Explorer registration'
        signed_install_upgrade = 'Upgrade a disposable signed test installation with an existing pair. Verify startup, retained settings, and Explorer registration'
        signed_personal_coexistence = 'With a dedicated Personal test account and a work pair, verify both can sync independently after installation or upgrade'
    }
}

function Test-Passed($Id) { $results[$Id].status -eq 'pass' }

function Get-ManualCases([string] $Group = 'All') {
    if ($Group -ne 'All') { return $manualGroups[$Group] }
    $all = [ordered]@{}
    foreach ($cases in $manualGroups.Values) {
        foreach ($entry in $cases.GetEnumerator()) { $all.Add($entry.Key, $entry.Value) }
    }
    $all
}

function Read-ManualReason {
    Write-Host 'Symptom [1] Sign-in or consent  [2] Permission or policy  [3] Content or names  [4] Agent or Explorer  [5] Retry or timeout  [6] Fixture unavailable  [Enter] Skip'
    switch (Read-Host 'Symptom') {
        '1' { 'sign_in' }
        '2' { 'permissions_or_policy' }
        '3' { 'content_or_name_mismatch' }
        '4' { 'agent_or_explorer' }
        '5' { 'retry_or_timeout' }
        '6' { 'fixture_unavailable' }
        default { 'tester_observed' }
    }
}

function Read-ManualMatrix([string] $Group = 'All') {
    Write-Host 'Record only cases you performed on the build identified in this report.'
    foreach ($entry in (Get-ManualCases $Group).GetEnumerator()) {
        Write-Host $entry.Value
        $outcome = switch (Read-Host 'Outcome [P]ass [F]ail [B]locked [Enter] skip') {
            'p' { 'pass' }
            'f' { 'fail' }
            'b' { 'blocked' }
            default { 'skipped' }
        }
        $reason = if ($outcome -eq 'skipped') { 'manual_check_not_recorded' } else { 'tester_observed' }
        $metrics = $null
        if ($outcome -in @('pass', 'fail') -and $entry.Key -match '^rds_(20|50)_sessions$') {
            $sessions = [int] $Matches[1]
            $metrics = @{ target_sessions = $sessions }
            foreach ($field in ([ordered]@{
                concurrent_sessions = 'Peak number of concurrent sessions observed'
                explorer_p95_ms = 'Explorer listing p95 in milliseconds'
                hydration_p95_ms = 'Hydration p95 in milliseconds'
                agent_private_mib = 'Peak combined agent private memory in MiB'
                host_cpu_percent = 'Peak host CPU percent'
                graph_throttle_count = 'Graph throttles observed'
                measurement_minutes = 'Minutes measured at load'
                explorer_samples = 'Number of Explorer listing samples'
                hydration_samples = 'Number of hydration samples'
            }).GetEnumerator()) {
                $value = [int] 0
                $typed = Read-Host "$($field.Value) (Enter to omit)"
                if ([int]::TryParse($typed, [ref]$value) -and $value -ge 0 -and ($field.Key -ne 'host_cpu_percent' -or $value -le 100)) {
                    $metrics[$field.Key] = $value
                }
            }
            if ($outcome -eq 'pass' -and !$metrics.ContainsKey('concurrent_sessions')) {
                $outcome = 'blocked'
                $reason = 'session_count_missing'
            } elseif ($outcome -eq 'pass' -and $metrics.concurrent_sessions -lt $sessions) {
                $outcome = 'fail'
                $reason = 'target_session_count_not_reached'
            }
        }
        if ($reason -eq 'tester_observed' -and $outcome -in @('fail', 'blocked')) { $reason = Read-ManualReason }
        Add-Result $entry.Key $outcome $reason 0 $metrics 'tester_observed'
    }
}

function Invoke-Target($Target, [string] $DriveId, [string] $Unavailable) {
    try { Invoke-Drive $Target $DriveId $Unavailable }
    catch { Add-Result "${Target}_read_runner" 'fail' 'runner_error' }
    if ($WriteChecks -and $LabFolderName -and $DriveId) {
        try { Invoke-WriteChecks $Target $DriveId }
        catch { Add-Result "${Target}_write_runner" 'fail' 'runner_error' }
    }
}

function Invoke-WriteChecks($Target, [string] $DriveId) {
    # Reuse the read profile, and select only the exact fixture named by the tester.
    $read = $common + @('--profile', $profiles[$Target])
    $folder = Invoke-Probe "${Target}_lab_folder_lookup" ($read + @('--pages', '5', 'folder', '--', $DriveId)) {
        param($text)
        $listing = List-Result $text
        $match = @($listing.value | Where-Object { $_.folder -eq $true -and $_.name -ceq $LabFolderName })
        if ($match.Count -ne 1 -or (@(Decode-Pages $text))[-1].more) {
            return @{ status = 'blocked'; reason = 'no_unique_lab_folder' }
        }
        @{ status = 'pass'; reason = 'completed'; value = $match[0].id }
    }
    if (!$folder) { return }
    $listFolder = $read + @('folder', '--folder-id', $folder, '--', $DriveId)
    if (!(Test-LabEmpty "${Target}_lab_folder" $listFolder)) { return }
    $writeProfiles[$Target] = 'community-' + $runId.Substring(0, 16) + '-w-' + $Target
    $profile = $common + @('--profile', $writeProfiles[$Target])
    $write = @('write-check', '--drive-id', $DriveId)
    $run = $profile + $write + @('--run', '--folder-id', $folder)
    try {
        Invoke-Probe "${Target}_write_sign_in" ($profile + @('--sign-in') + $write)
        if (Test-Passed "${Target}_write_sign_in") {
            Invoke-Probe "${Target}_write_contract" $run
            Invoke-Probe "${Target}_replacement_race" ($run + '--replacement-race')
            Invoke-Probe "${Target}_delta_contract" ($run + '--delta-contract')
            Invoke-SyncPilot $Target $run
        }
        if (Test-LabEmpty "${Target}_product_empty_guard" $listFolder) { Invoke-NormalSetup $Target $DriveId $folder }
    } finally {
        Invoke-Probe "${Target}_write_credentials_cleanup" ($profile + @('--forget', 'write-check'))
    }
}

function Test-LabEmpty($Id, [string[]] $ListFolder) {
    [bool] (Invoke-Probe $Id $ListFolder {
        param($text)
        $listing = List-Result $text
        if ($listing.value.Count -ne 0 -or (@(Decode-Pages $text))[-1].more) {
            return @{ status = 'blocked'; reason = 'lab_folder_not_empty' }
        }
        @{ status = 'pass'; reason = 'empty_lab_folder'; value = $true }
    })
}

function Invoke-SyncPilot($Target, [string[]] $Run) {
    $workspace = Invoke-Probe "${Target}_pilot_setup" ($Run + '--prepare-pilot') {
        param($text)
        $row = ConvertFrom-Json -InputObject $text
        $path = [IO.Path]::GetFullPath($row.workspace)
        if ([IO.Path]::GetDirectoryName($path) -ne [IO.Path]::GetTempPath().TrimEnd('\') -or
            [IO.Path]::GetFileName($path) -cnotmatch '^oneup-org-pilot-[a-f0-9]{16}$' -or
            !(Test-Path -LiteralPath (Join-Path $path 'org-pilot.dpapi') -PathType Leaf)) { throw 'unexpected workspace' }
        @{ status = 'pass'; reason = 'completed'; value = $path }
    }
    if (!$workspace) { return }
    $pilot = @('org-pilot', '--data-dir', $workspace)
    $files = Join-Path $workspace 'files'
    $localNote = Join-Path $files 'local-note.txt'
    $cloudNote = Join-Path $files 'cloud-note.txt'
    $expected = "synthetic cloud revision 1`r`n"
    try {
        $pair = Invoke-OneUp ($pilot + 'pair')
        $seed = if ($pair.exit -eq 0 -and !$pair.reason) { Invoke-OneUp ($pilot + @('edit', '1')) } else { $pair }
        if ($seed.reason -or $seed.exit -ne 0) {
            $reason = if ($seed.reason) { $seed.reason } else { Get-RefusalReason $seed.stderr }
            Add-Result "${Target}_two_way_sync" 'blocked' $reason
            return
        }
        # Known one-byte local content with a fixed QuickXorHash.
        $file = [IO.File]::Open($localNote, [IO.FileMode]::CreateNew)
        try { $file.WriteByte(81) } finally { $file.Dispose() }
        $sync = Invoke-OneUp ($pilot + 'sync')
        if ($sync.reason -or $sync.exit -ne 0) {
            $reason = if ($sync.reason) { $sync.reason } else { Get-RefusalReason $sync.stderr }
            Add-Result "${Target}_two_way_sync" 'fail' $reason
        } else {
            Invoke-Probe "${Target}_two_way_sync" ($pilot + 'files') {
                param($text)
                $remote = @((ConvertFrom-Json -InputObject $text).files | Where-Object { $_.name -ceq 'local-note.txt' })
                $hash = [byte[]]::new(20)
                $hash[0] = 81
                $hash[12] = 1
                $ok = $remote.Count -eq 1 -and $remote[0].size -eq 1 -and $remote[0].quickxor.Count -eq 20 -and
                    [Convert]::ToBase64String([byte[]] $remote[0].quickxor) -ceq [Convert]::ToBase64String($hash) -and
                    [IO.File]::Exists($cloudNote) -and [IO.File]::ReadAllText($cloudNote) -ceq $expected
                if (!$ok) { return @{ status = 'fail'; reason = 'two_way_content_mismatch' } }
                @{ status = 'pass'; reason = 'verified_both_directions' }
            }
        }
        if (Test-Passed "${Target}_two_way_sync") {
            Invoke-Probe "${Target}_move_out" ($pilot + 'move-out')
            if (Test-Passed "${Target}_move_out") {
                Invoke-Probe "${Target}_move_out_reconcile" ($pilot + 'sync')
            }
            if (Test-Passed "${Target}_move_out_reconcile") {
                Invoke-Probe "${Target}_move_out_hold" ($pilot + 'files') {
                    param($text)
                    if (![IO.File]::Exists($cloudNote) -or [IO.File]::ReadAllText($cloudNote) -cne $expected) {
                        return @{ status = 'fail'; reason = 'retained_content_mismatch' }
                    }
                    $listing = ConvertFrom-Json -InputObject $text
                    if ($listing.files -isnot [array]) { throw 'invalid pilot listing' }
                    if ($listing.files.name -ccontains 'cloud-note.txt') {
                        return @{ status = 'fail'; reason = 'unexpected_cloud_reupload' }
                    }
                    @{ status = 'pass'; reason = 'verified_local_retention' }
                }
            }
        }
    } finally {
        Invoke-Probe "${Target}_pilot_cleanup" ($pilot + 'cleanup')
        if (!(Test-Passed "${Target}_pilot_cleanup")) { Write-Host "Keep this workspace for cleanup: $workspace" }
    }
}

function Invoke-NormalSetup($Target, [string] $DriveId, [string] $FolderId) {
    $workspace = Join-Path ([IO.Path]::GetTempPath()) ("oneup-community-product-$runId-$Target")
    $null = New-Item -ItemType Directory -Path $workspace
    $local = Join-Path $workspace 'files'
    $null = New-Item -ItemType Directory -Path $local
    $data = @('--data-dir', (Join-Path $workspace 'account'))
    $login = $data + @('--client-id', $ClientId, 'login', '--tenant', $TenantId, '--user')
    try {
        Invoke-Probe "${Target}_product_sign_in" ($login + $UserId)
        if (Test-Passed "${Target}_product_sign_in") {
            Invoke-Probe "${Target}_product_pair" ($data + @('sync', $local, '--drive-id', $DriveId, '--folder-id', $FolderId, '--exclude', 'none', '--pair-only'))
            Invoke-Probe "${Target}_product_binding" ($login + [Guid]::NewGuid().ToString()) `
                -ExpectedRefusal 'Use a separate data folder for a different work account or application'
            if ((Test-Passed "${Target}_product_pair") -and (Test-Passed 'cli_sync_agent')) {
                try {
                    Invoke-Probe "${Target}_product_agent_start" ($data + 'start') {
                        param($text)
                        if ($text -notmatch '(?m)^oneupd started\b') { throw 'missing normal agent startup' }
                        @{ status = 'pass'; reason = 'control_pipe_ready' }
                    }
                } finally {
                    Invoke-Probe "${Target}_product_agent_stop" ($data + 'stop')
                }
            }
        }
    } finally {
        if (Test-Path -LiteralPath (Join-Path ($data[1]) 'work-account.dpapi') -PathType Leaf) {
            Invoke-Probe "${Target}_product_sign_out" ($data + 'logout')
            if (Test-Passed "${Target}_product_sign_out") {
                Invoke-Probe "${Target}_product_credentials_forgotten" ($data + @('organization', 'drives')) `
                    -ExpectedRefusal 'profile has no saved sign-in'
            } else { Write-Host "Keep this workspace for sign-out: $workspace" }
        }
    }
}
