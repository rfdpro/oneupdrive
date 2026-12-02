# Offline tests for the Windows PowerShell 5.1 community runner.
# Pass -CliPath to also smoke-test the local build's CLI guards.
[CmdletBinding()]
param([string]$CliPath)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$runner = Join-Path $PSScriptRoot 'microsoft365-community.ps1'
$powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$clientId = 'd230ef36-b2bd-4f93-a318-820aa516a9fa'
$tenantId = '5067591c-4cd9-4c4b-9536-433ca47e1d7a'
$userId = '15b9803c-da99-499b-8014-281c4dc1e3ce'
$siteHost = 'fixture-redaction.sharepoint.com'
$siteQuery = 'Fixture site & library'
$fileName = 'Fixture selected & report.docx'
$privacyMarkers = @(
    $clientId, $tenantId, $userId, $siteHost, $siteQuery, $fileName,
    'fixture-private-stderr', 'fixture-private-token', 'fixture-malformed-line',
    'fixture-business-drive-id', 'fixture-library-id', 'fixture-site-id',
    'fixture-business-file-id', 'fixture-library-file-id', 'fixture-decoy-file-id', 'fixture-folder-id', 'Fixture folder',
    'Fixture Business Name', 'Fixture Library Name', 'Fixture Site Name', 'Fixture decoy.txt'
)
$statuses = 'pass', 'fail', 'skipped', 'blocked', 'unsupported'
$guardIds = 'cli_available', 'cli_org_check', 'cli_data_dir_guard'

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}

function Assert-Status($Results, [string]$Id, [string]$Status) {
    Assert ($Results.ContainsKey($Id)) "Missing result '$Id'."
    $row = $Results[$Id]
    Assert ($row.status -ceq $Status) "Expected '$Id' to be $Status, got $($row.status) ($($row.reason))."
}

function Assert-PassingTarget($Results, [string]$Prefix) {
    foreach ($check in 'folder', 'folder_scope', 'delta', 'inventory', 'resume', 'verify_file', 'office',
        'policy_download_denial', 'profile_binding', 'credentials_cleanup', 'credentials_forgotten') {
        Assert-Status $Results "${Prefix}_$check" 'pass'
    }
}

function Invoke-Runner([string]$Case, [string]$Exe, [string[]]$Arguments = @()) {
    $reportPath = Join-Path $fixtureDir "$Case.json"
    $env:ONEUP_COMMUNITY_TEST_CASE = $Case
    Write-Host "Testing $Case"
    # Run a separate host because the runner owns its exit code and IO streams.
    & $powershell -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $runner `
        -CliPath $Exe -ReportPath $reportPath -NoPrompt @Arguments | Out-Host
    Assert (Test-Path -LiteralPath $reportPath -PathType Leaf) "No report for '$Case' (exit $LASTEXITCODE)."

    $raw = Get-Content -LiteralPath $reportPath -Raw
    foreach ($marker in $privacyMarkers) {
        Assert ($raw.IndexOf($marker, [StringComparison]::OrdinalIgnoreCase) -lt 0) `
            "The '$Case' report contains fixture data that should be private."
    }

    $report = ConvertFrom-Json -InputObject $raw
    foreach ($field in 'schema_version', 'build_commit', 'account_kind', 'environment', 'results', 'summary') {
        Assert ($null -ne $report.PSObject.Properties[$field]) "The '$Case' report is missing '$field'."
    }
    Assert ($report.schema_version -eq 1) "The '$Case' report has the wrong schema version."
    Assert ($report.results -is [array]) "The '$Case' results must be an array."

    $rows = @{}
    $counts = @{}
    foreach ($status in $statuses) { $counts[$status] = 0 }
    foreach ($row in $report.results) {
        Assert ($row.id -cmatch '^[a-z][a-z0-9_]*$') "The '$Case' report has an invalid result ID."
        Assert (-not $rows.ContainsKey($row.id)) "Duplicate result '$($row.id)' in '$Case'."
        Assert ($row.status -cin $statuses) "Invalid status for '$($row.id)' in '$Case'."
        Assert ($row.reason -cmatch '^[a-z][a-z0-9_-]*$') "Invalid reason for '$($row.id)' in '$Case'."
        Assert (($row.duration_ms -is [ValueType]) -and $row.duration_ms -ge 0) `
            "Invalid duration for '$($row.id)' in '$Case'."
        $rows[$row.id] = $row
        $counts[$row.status]++
    }
    foreach ($status in $statuses) {
        $total = $report.summary.PSObject.Properties[$status]
        Assert ($null -ne $total -and $total.Value -eq $counts[$status]) `
            "The '$Case' summary has the wrong count for '$status'."
    }
    Assert (($report.results[0..2].id -join ',') -ceq ($guardIds -join ',')) "The '$Case' guards must run first."
    foreach ($id in $guardIds) { Assert-Status $rows $id 'pass' }
    return $rows
}

$tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$fixtureDir = Join-Path $tempRoot ('oneup-community-tests-' + [Guid]::NewGuid().ToString('N'))
$tracePath = Join-Path $fixtureDir 'calls.txt'
$fakeCli = Join-Path $fixtureDir 'fake oneup.exe'
$previousCase = $env:ONEUP_COMMUNITY_TEST_CASE
$previousTrace = $env:ONEUP_COMMUNITY_TEST_TRACE

New-Item -ItemType Directory -Path $fixtureDir | Out-Null
try {
    # JSON lines match oneup's org-check output. Unknown fields carry canaries
    # to catch accidental copying of stdout into the shareable report.
    Add-Type -Language CSharp -OutputAssembly $fakeCli -OutputType ConsoleApplication -TypeDefinition @'
using System;
using System.IO;
using System.Threading;

internal static class FakeOneUp
{
    private const string Business = "fixture-business-drive-id";
    private const string Library = "fixture-library-id";
    private const string BusinessFile = "fixture-business-file-id";
    private const string LibraryFile = "fixture-library-file-id";
    private const string PrivateError = "fixture-private-stderr";
    private const string ClientId = "d230ef36-b2bd-4f93-a318-820aa516a9fa";
    private const string TenantId = "5067591c-4cd9-4c4b-9536-433ca47e1d7a";
    private const string UserId = "15b9803c-da99-499b-8014-281c4dc1e3ce";

    private static string ValueAfter(string[] args, string option)
    {
        int index = Array.IndexOf(args, option);
        return index >= 0 && index + 1 < args.Length ? args[index + 1] : "";
    }

    private static string FirstPositional(string[] args, string command)
    {
        return ValueAfter(args, Array.IndexOf(args, "--") >= 0 ? "--" : command);
    }

    private static int Reject(string message)
    {
        Console.Error.WriteLine(message + "\n" + PrivateError);
        return 1;
    }

    public static int Main(string[] args)
    {
        string scenario = Environment.GetEnvironmentVariable("ONEUP_COMMUNITY_TEST_CASE");
        string trace = Environment.GetEnvironmentVariable("ONEUP_COMMUNITY_TEST_TRACE");
        string[] previousCalls = File.Exists(trace) ? File.ReadAllLines(trace) : new string[0];
        File.AppendAllText(trace, String.Join("\t", args) + Environment.NewLine);
        int orgCheck = Array.IndexOf(args, "org-check");
        if (Array.IndexOf(args, "--help") >= 0)
        {
            Console.WriteLine("Usage: oneup org-check --tenant <TENANT> <COMMAND>");
            Console.WriteLine("Commands: drive sites libraries folder delta inventory verify-file office");
            return 0;
        }
        if (Array.IndexOf(args, "--version") >= 0)
        {
            Console.WriteLine("oneup 0.0.0");
            return 0;
        }
        if (orgCheck < 0)
            return Reject("unexpected command");
        if (Array.IndexOf(args, "--data-dir") >= 0)
            return Reject("org-check does not use a data folder");

        string command = Array.Find(args, arg => Array.IndexOf(new[] {
            "drive", "sites", "libraries", "folder", "delta", "inventory", "verify-file", "office"
        }, arg) >= 0);
        string drive = FirstPositional(args, command);
        string item = ValueAfter(args, drive);
        bool knownDrive = drive == Business || drive == Library;
        string selected = drive == Business ? BusinessFile : LibraryFile;
        string profile = ValueAfter(args, "--profile");
        if (command == "verify-file" && profile.Length == 0)
            return Reject("verify-file requires --profile and --user");
        if (profile.Length > 40)
            return Reject("use 1 to 40 letters, digits, or hyphens for the lab profile name");
        if (ValueAfter(args, "--user") != UserId || ValueAfter(args, "--tenant") != TenantId ||
            ValueAfter(args, "--client-id") != ClientId)
            return Reject("The qualification profile does not match the tenant, user, app or scope");
        if (Array.IndexOf(args, "--forget") >= 0 && profile.Length != 0)
        {
            Console.WriteLine("Profile credentials cleared.");
            return 0;
        }
        if (profile.Length != 0 && Array.Exists(previousCalls, call => {
            string[] priorArgs = call.Split('\t');
            return ValueAfter(priorArgs, "--profile") == profile && Array.IndexOf(priorArgs, "--forget") >= 0;
        }))
            return Reject("This qualification profile has no saved sign-in");
        switch (command)
        {
            case "drive":
                Console.WriteLine(@"{""items"":[{""id"":""fixture-business-drive-id"",""name"":""Fixture Business Name"",""type"":""business""}],""more"":false,""token"":""fixture-private-token""}");
                if (scenario == "drive-failure")
                    return Reject("Microsoft returned HTTP 500");
                if (scenario == "drive-timeout")
                    Thread.Sleep(TimeSpan.FromSeconds(15));
                if (scenario == "drive-malformed")
                    Console.WriteLine("fixture-malformed-line");
                return 0;
            case "sites":
                if (drive != "Fixture site & library")
                    return Reject("site query was altered");
                Console.WriteLine(@"{""items"":[{""id"":""fixture-site-id"",""name"":""Fixture Site Name""}],""more"":false}");
                return 0;
            case "libraries":
                if (ValueAfter(args, "--site-url") != "https://fixture-redaction.sharepoint.com/sites/CommunityLab")
                    return Reject("unexpected site URL");
                Console.WriteLine(@"{""items"":[{""id"":""fixture-library-id"",""name"":""Fixture Library Name"",""type"":""documentLibrary""}],""more"":false}");
                return 0;
            case "folder":
                if (!knownDrive)
                    return Reject("unexpected drive ID");
                string folder = ValueAfter(args, "--folder-id");
                if (folder == "fixture-folder-id")
                    Console.WriteLine(@"{""items"":[{""id"":""" + selected + @""",""name"":""Fixture selected & report.docx"",""folder"":false}],""more"":false}");
                else if (folder.Length == 0)
                    Console.WriteLine(@"{""items"":[{""id"":""fixture-decoy-file-id"",""name"":""Fixture decoy.txt"",""folder"":false},{""id"":""fixture-folder-id"",""name"":""Fixture folder"",""folder"":true}],""more"":false}");
                else
                    return Reject("unexpected folder ID");
                return 0;
            case "delta":
                if (!knownDrive)
                    return Reject("unexpected drive ID");
                Console.WriteLine(@"{""entries"":2,""stored"":2,""deferred"":0,""more"":false,""has_bookmark"":true}");
                return 0;
            case "inventory":
                if (!knownDrive || profile.Length == 0)
                    return Reject("expected a drive and profile");
                bool resumed = Array.Exists(previousCalls, call => {
                    string[] priorArgs = call.Split('\t');
                    return ValueAfter(priorArgs, "--user") == UserId && Array.IndexOf(priorArgs, "inventory") >= 0 &&
                        FirstPositional(priorArgs, "inventory") == drive && ValueAfter(priorArgs, "--profile") == profile;
                });
                Console.WriteLine((resumed ? @"{""entries"":0,""stored"":0,""resumed"":true" : @"{""entries"":2,""stored"":2,""resumed"":false") +
                    @",""deferred"":0,""more"":false,""checkpoint_saved"":true}");
                return 0;
            case "verify-file":
                if (knownDrive && item == "fixture-decoy-file-id")
                    return Reject("access to the organizational file was denied");
                if (!knownDrive || item != selected || ValueAfter(args, "--profile").Length == 0 ||
                    ValueAfter(args, "--folder-id") != "fixture-folder-id")
                    return Reject("unexpected file, drive, or profile");
                Console.WriteLine(@"{""verified"":true,""bytes"":1024}");
                return 0;
            case "office":
                if (!knownDrive || item != selected)
                    return Reject("unexpected file or drive");
                if (scenario == "office-unsupported" && drive == Business)
                    return Reject("choose a Word, Excel or PowerPoint file");
                Console.WriteLine(@"{""handler"":""ms-word"",""has_webdav_address"":true,""has_browser_address"":true}");
                return 0;
            default:
                return Reject("unexpected org-check command");
        }
    }
}
'@

    $env:ONEUP_COMMUNITY_TEST_TRACE = $tracePath
    $offline = Invoke-Runner 'offline' $fakeCli
    Assert-Status $offline 'drive_discovery' 'skipped'
    Assert-Status $offline 'library_discovery' 'skipped'
    Assert-Status $offline 'cli_profile_guard' 'pass'
    $guardCount = 0
    foreach ($call in Get-Content -LiteralPath $tracePath) {
        $tokens = $call -split "`t"
        if ($tokens -contains '--data-dir') {
            $guardCount++
            Assert ($tokens -contains 'org-check' -and $tokens -cnotcontains '--sign-in') 'Unsafe guard command.'
            $dataDir = $tokens[[array]::IndexOf($tokens, '--data-dir') + 1]
            Assert (-not (Test-Path -LiteralPath $dataDir)) 'The offline guard data folder exists.'
        } elseif ($tokens -contains 'org-check' -and $tokens -contains 'verify-file') {
            Assert ($tokens -notcontains '--profile' -and $tokens -notcontains '--sign-in') 'Unsafe profile guard command.'
        } else {
            Assert ($tokens -contains '--help' -or $tokens -contains '--version') 'Offline run attempted a live command.'
        }
    }
    Assert ($guardCount -eq 1) 'Expected one offline data-folder guard call.'

    $liveArgs = @(
        '-ClientId', $clientId, '-TenantId', $tenantId, '-UserId', $userId,
        '-SiteUrl', "https://$siteHost/sites/CommunityLab", '-SiteQuery', $siteQuery, '-FileName', $fileName,
        '-PolicyDeniedFileName', 'Fixture decoy.txt'
    )
    Clear-Content -LiteralPath $tracePath
    $full = Invoke-Runner 'full' $fakeCli ($liveArgs + @('-CheckTimeoutSeconds', '10'))
    foreach ($id in 'drive_discovery', 'site_search', 'library_discovery') {
        Assert-Status $full $id 'pass'
    }
    Assert-PassingTarget $full 'business'
    Assert-PassingTarget $full 'sharepoint'

    $driveReasons = @{}
    foreach ($case in 'drive-failure', 'drive-timeout', 'drive-malformed') {
        Clear-Content -LiteralPath $tracePath
        $timeout = if ($case -eq 'drive-timeout') { '1' } else { '10' }
        $rows = Invoke-Runner $case $fakeCli ($liveArgs + @('-CheckTimeoutSeconds', $timeout))
        Assert-Status $rows 'drive_discovery' 'fail'
        $driveReasons[$case] = $rows['drive_discovery'].reason
        if ($case -eq 'drive-timeout') {
            Assert ($rows['drive_discovery'].duration_ms -lt 10000) 'The timed-out drive call was not stopped promptly.'
        }
        $calls = Get-Content -LiteralPath $tracePath
        Assert (-not ($calls -match '\tfixture-business-drive-id(\t|$)')) `
            "The '$case' run used the drive ID from an unsuccessful response."
        Assert-Status $rows 'business_folder' 'blocked'
        Assert-Status $rows 'site_search' 'pass'
        Assert-Status $rows 'library_discovery' 'pass'
        Assert-PassingTarget $rows 'sharepoint'
    }
    Assert (@($driveReasons.Values | Sort-Object -Unique).Count -eq $driveReasons.Count) `
        'Expected different reasons for a CLI error, a timeout, and malformed JSON.'

    Clear-Content -LiteralPath $tracePath
    $unsupported = Invoke-Runner 'office-unsupported' $fakeCli ($liveArgs + @('-CheckTimeoutSeconds', '10'))
    Assert-Status $unsupported 'business_office' 'unsupported'
    Assert-Status $unsupported 'business_verify_file' 'pass'
    Assert-PassingTarget $unsupported 'sharepoint'

    if ($CliPath) {
        $nativeCli = (Resolve-Path -LiteralPath $CliPath).ProviderPath
        $native = Invoke-Runner 'native-offline' $nativeCli
        Assert-Status $native 'cli_profile_guard' 'pass'
        Assert-Status $native 'drive_discovery' 'skipped'
        Assert-Status $native 'library_discovery' 'skipped'
    }
} finally {
    $env:ONEUP_COMMUNITY_TEST_CASE = $previousCase
    $env:ONEUP_COMMUNITY_TEST_TRACE = $previousTrace
    $resolvedFixture = (Resolve-Path -LiteralPath $fixtureDir).ProviderPath
    if ($resolvedFixture -eq $fixtureDir -and [IO.Path]::GetDirectoryName($resolvedFixture) -eq $tempRoot) {
        Remove-Item -LiteralPath $resolvedFixture -Recurse -Force
    }
}

Write-Host 'All Microsoft 365 community runner tests passed.'
exit 0
