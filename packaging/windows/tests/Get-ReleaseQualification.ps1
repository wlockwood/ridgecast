#requires -Version 7.2
# Evaluate one run record against separately verified artifact hashes.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][System.Collections.IDictionary]$Artifacts,
    [Parameter(Mandatory)][System.Collections.IDictionary]$Record
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$packages = @('windows-x64-setup', 'windows-x64-zip', 'linux-x64', 'macos-arm64')
$required = @(
    'install', 'update', 'uninstall', 'offlineDecision', 'scene3d',
    'untagged', 'v040', 'v050', 'v10', 'bundleV1', 'coverageV1', 'rejectInvalid'
)
function Test-Label($Value) {
    $Value -is [string] -and -not [string]::IsNullOrWhiteSpace($Value) -and
        $Value.Trim() -notin 'missing', 'unknown', 'pending', 'n/a'
}
function Test-Measurement($Value) {
    ($Value -is [int] -or $Value -is [long] -or $Value -is [double] -or $Value -is [decimal]) -and
        [double]::IsFinite($Value) -and $Value -gt 0
}
if (($Record.schema -isnot [int] -and $Record.schema -isnot [long]) -or $Record.schema -ne 1 -or
    $Record.rows -isnot [array]) { throw 'Expected qualification schema 1 and an array of rows.' }
foreach ($key in $Artifacts.Keys) {
    if ($key -cnotin $packages) { throw 'Unknown package in the reviewed artifact manifest.' }
}
$missing = [Collections.Generic.List[string]]::new()
$failed = [Collections.Generic.List[string]]::new()
$seen = @{}
$digests = @{}
$integrated = $highDpi = $independent = $false
foreach ($row in $Record.rows) {
    if ($row -isnot [System.Collections.IDictionary] -or $row['package'] -isnot [string] -or
        $row.package -cnotin $packages) { throw 'Expected a supported package in each evidence row.' }
    $package = $row.package
    $seen[$package] = $true
    $digest = $Artifacts[$package]
    if ($digest -isnot [string] -or $digest -notmatch '\A[0-9a-f]{64}\z' -or
        $row['sha256'] -isnot [string] -or $row.sha256 -notmatch '\A[0-9a-f]{64}\z' -or $row.sha256 -ne $digest) {
        $missing.Add("$package matching artifact SHA-256")
    } elseif ($digests.ContainsKey($digest) -and $digests[$digest] -cne $package) {
        $missing.Add("$package distinct artifact SHA-256")
    } else {
        $digests[$digest] = $package
    }
    foreach ($key in 'os', 'device', 'driver', 'operator', 'evidence') {
        if (-not (Test-Label $row[$key])) { $missing.Add("$package $key") }
    }
    if ($row['rollbackVersion'] -isnot [string] -or $row.rollbackVersion -cnotmatch '\Av?\d+\.\d+\.\d+\z') {
        $missing.Add("$package rollback version")
    }
    if ($row['outcome'] -isnot [string] -or $row.outcome -cnotin 'pass', 'fail') {
        $missing.Add("$package outcome")
    } elseif ($row.outcome -ceq 'fail') { $failed.Add("$package overall") }
    $system = $package.Split('-')[0]
    # Require a numeric version or build first. Architecture alone is ambiguous.
    if ($row['os'] -is [string] -and
        $row.os -notmatch "\A$system +(?:build +)?[1-9][0-9]*(?:\.[0-9]+)*(?:[-+ ][^\r\n]+)?\z") {
        $missing.Add("$package OS version")
    }
    if ($row['fixture'] -isnot [string] -or $row.fixture -cne 'scene-145-526-4292-v1') {
        $missing.Add("$package fixture version")
    }
    if ($row['offline'] -isnot [bool] -or -not $row.offline) { $missing.Add("$package offline run") }
    if ($row['graphics'] -isnot [string] -or $row.graphics -cnotin 'integrated', 'discrete') {
        $missing.Add("$package graphics class")
    } elseif ($row.graphics -ceq 'integrated') { $integrated = $true }
    foreach ($key in 'dpi', 'peakMiB', 'p95FrameMs', 'cancelMs') {
        if (-not (Test-Measurement $row[$key])) { $missing.Add("$package $key") }
    }
    if ((Test-Measurement $row['dpi']) -and $row.dpi -ge 144) { $highDpi = $true }
    $checks = $row['checks']
    foreach ($key in $required) {
        if ($checks -isnot [System.Collections.IDictionary] -or $checks[$key] -isnot [string] -or
            $checks[$key] -cnotin 'pass', 'fail') {
            $missing.Add("$package $key")
        } elseif ($checks[$key] -ceq 'fail') { $failed.Add("$package $key") }
    }
    # Bind the second operator's own hash to the independently reviewed digest.
    if ($row['repeat'] -is [System.Collections.IDictionary]) {
        $repeat = $row.repeat
        if ($repeat['outcome'] -eq 'fail') { $failed.Add("$package independent repeat") }
        if ($repeat['sha256'] -isnot [string] -or $repeat.sha256 -notmatch '\A[0-9a-f]{64}\z' -or
            $repeat.sha256 -ne $digest) {
            if ($null -ne $repeat['sha256'] -or $repeat['outcome'] -eq 'pass') {
                $missing.Add("$package matching repeat SHA-256")
            }
        } elseif ((Test-Label $repeat['operator']) -and (Test-Label $row['operator']) -and
            $repeat.operator.Trim() -ne $row.operator.Trim() -and (Test-Label $repeat['evidence']) -and
            $repeat['outcome'] -is [string] -and $repeat.outcome -ceq 'pass' -and
            $repeat['offline'] -is [bool] -and $repeat.offline) { $independent = $true }
    }
}
foreach ($package in $packages) {
    if (-not $seen.ContainsKey($package)) { $missing.Add($package) }
}
if ($Record.rows.Count) {
    if (-not $integrated) { $missing.Add('integrated graphics') }
    if (-not $highDpi) { $missing.Add('high DPI') }
    if (-not $independent) { $missing.Add('independent offline repeat') }
}
[pscustomobject]@{
    qualified = ($missing.Count -eq 0 -and $failed.Count -eq 0)
    outcome = if ($failed.Count) { 'failed' } elseif ($missing.Count) { 'missing' } else { 'passed' }
    missing = $missing.ToArray()
    failed = $failed.ToArray()
}
