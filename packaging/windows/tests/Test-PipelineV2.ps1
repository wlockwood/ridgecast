$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$fixture = Join-Path ([IO.Path]::GetTempPath()) ('ridgecast-pipeline-v2-' + [guid]::NewGuid().ToString('N'))
$scriptDir = Join-Path $fixture 'packaging/windows'
[IO.Directory]::CreateDirectory($scriptDir) | Out-Null
Copy-Item (Join-Path $PSScriptRoot '../Invoke-RidgeCastPipelineV2.ps1') (Join-Path $scriptDir 'Invoke-RidgeCastPipelineV2.ps1')
$global:fixtureDirty = $false
$global:fixtureDispatchFailure = $false
$global:fixtureUnrelatedHistory = $false
$global:fixtureUnsafeAncestry = $false
$global:fixtureValidationFailure = $false
$global:fixturePublicChanged = $false
$global:fixtureCommands = [Collections.Generic.List[string]]::new()
$global:fixtureSha = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
$global:fixturePublicSha = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'
@'
param($PublicCommit, $SourceCommit)
$global:fixtureCommands.Add("ancestry $PublicCommit $SourceCommit")
if ($global:fixtureUnrelatedHistory) { throw 'The release cannot fast-forward public main.' }
if ($global:fixtureUnsafeAncestry) { throw 'Unsafe first publication ancestry.' }
'@ | Set-Content -LiteralPath (Join-Path $scriptDir 'Test-RidgeCastPublicationAncestry.ps1')
@'
param($Commit, $PublicCommit, $Tag)
$global:fixtureCommands.Add("validate $Commit $PublicCommit $Tag")
if ($Tag -ne 'v1.2.3') { throw 'Package version must match tag.' }
if ($global:fixtureValidationFailure) { throw 'Candidate validation failed.' }
'@ | Set-Content -LiteralPath (Join-Path $scriptDir 'Test-RidgeCastReleaseCandidate.ps1')
function git {
    $global:LASTEXITCODE = 0
    $global:fixtureCommands.Add('git ' + ($args -join ' '))
    if ($args[0] -eq 'branch') { return 'main' }
    if ($args[0] -eq 'status') { if ($global:fixtureDirty) { return ' M user-file' }; return }
    if ($args[0] -eq 'remote') { return 'https://github.com/wlockwood/ridgecast.git' }
    if ($args[0] -eq 'rev-parse') {
        if ($args[-1] -eq 'refs/remotes/origin/main^{commit}') { return $global:fixturePublicSha }
        return $global:fixtureSha
    }
    if ($args[0] -eq 'ls-remote' -and $args[1] -eq '--heads') {
        $public = $global:fixturePublicSha
        if ($global:fixturePublicChanged -and ($global:fixtureCommands -match '^validate ')) { $public = 'cccccccccccccccccccccccccccccccccccccccc' }
        return "$public`trefs/heads/main"
    }
    if ($args[0] -eq 'tag' -or $args[0] -eq 'ls-remote' -or $args[0] -eq 'push') { return }
    throw "Unexpected git arguments: $args"
}
function cargo { $global:LASTEXITCODE = 0; return '{"packages":[{"name":"ridgecast","version":"1.2.3"},{"name":"ridgecast-mcp","version":"1.2.3"},{"name":"ridgecast-cli","version":"1.2.3"},{"name":"ridgecast-engine","version":"1.2.3"}]}' }
function gh {
    $global:fixtureCommands.Add('gh ' + ($args -join ' '))
    if ($global:fixtureDispatchFailure -and $args[0] -eq 'workflow') { $global:LASTEXITCODE = 1 } else { $global:LASTEXITCODE = 0 }
}
function Assert([bool]$ok, [string]$message) { if (-not $ok) { throw $message } }
function Expect-Failure([scriptblock]$run, [string]$text) {
    try { & $run } catch { Assert ($_.Exception.Message -like "*$text*") "Unexpected failure: $_"; return }
    throw "Expected failure: $text"
}
$pipeline = Join-Path $scriptDir 'Invoke-RidgeCastPipelineV2.ps1'
& $pipeline -Tag v1.2.3 -Title 'Terrain and Network Planning' -CheckOnly
Assert (-not ($global:fixtureCommands -match '^git push|^gh ')) 'CheckOnly contacted GitHub.'
Assert ($global:fixtureCommands.Contains("ancestry $global:fixturePublicSha $global:fixtureSha")) 'CheckOnly skipped cached main ancestry.'
Assert ($global:fixtureCommands.Contains("validate $global:fixtureSha $global:fixturePublicSha v1.2.3")) 'CheckOnly skipped validation of the cached publication range.'
# A clean source preflight alone cannot qualify any distribution packages.
$evaluator = Join-Path $PSScriptRoot 'Get-ReleaseQualification.ps1'
$digests = @{
    'windows-x64-setup' = '1' * 64
    'windows-x64-zip' = '2' * 64
    'linux-x64' = '3' * 64
    'macos-arm64' = '4' * 64
}
$record = @{ schema = 1; rows = @() }
$missingPlatformEvidence = $true
$status = & $evaluator -Artifacts $digests -Record $record
$qualified = $status.qualified
if ($missingPlatformEvidence -and $qualified) { throw "Incomplete qualification" }
Assert ($status.missing.Count -eq 4) 'Omitted platforms were not reported as missing.'
$systems = @{ windows = 'Windows 11 build 26100'; linux = 'Linux 6.8.0-52 Ubuntu 24.04'; macos = 'macOS 15.2' }
foreach ($package in $digests.Keys) {
    $record.rows += @{
        package = $package; sha256 = $digests[$package]; os = $systems[$package.Split('-')[0]]
        graphics = 'integrated'; device = 'fixture GPU'; driver = 'fixture driver'; dpi = 144
        fixture = 'scene-145-526-4292-v1'; offline = $true
        peakMiB = 500; p95FrameMs = 18.5; cancelMs = 7
        operator = 'synthetic-A'; evidence = 'fixture-log'; rollbackVersion = '0.4.0'; outcome = 'pass'
        checks = @{
            install = 'pass'; update = 'pass'; uninstall = 'pass'; offlineDecision = 'pass'
            untagged = 'pass'; v040 = 'pass'; v050 = 'pass'; v10 = 'pass'
            bundleV1 = 'pass'; coverageV1 = 'pass'; rejectInvalid = 'pass'; scene3d = 'pass'
        }
    }
}
$record.rows[0].repeat = @{
    operator = 'synthetic-B'; evidence = 'repeat'; offline = $true; outcome = 'pass'
    sha256 = $record.rows[0].sha256
}
$fixtureJson = $record | ConvertTo-Json -Depth 5
function Get-FixtureResult([scriptblock]$Change) {
    $copy = $fixtureJson | ConvertFrom-Json -AsHashtable
    & $Change $copy
    & $evaluator -Artifacts $digests -Record $copy
}
Assert (Get-FixtureResult {}).qualified 'Complete synthetic control did not pass.'
$badSystem = Get-FixtureResult { param($r) foreach ($row in $r.rows) { $row.os = $row.package.Split('-')[0] + ' unknown' } }
$badRepeat = Get-FixtureResult { param($r) $r.rows[0].repeat.sha256 = $r.rows[1].sha256 }
Assert (-not $badSystem.qualified -and -not $badRepeat.qualified) "Accepted unknown OS versions ($($badSystem.qualified)) or mismatched repeat digest ($($badRepeat.qualified))."
foreach ($omit in @(
    { param($r) $r.rows = $r.rows[0..2] }
    { param($r) $r.rows[1].checks.Remove('v050') }
    { param($r) $r.rows[0].checks.bundleV1 = 'missing' }
    { param($r) $r.rows[0].sha256 = $r.rows[1].sha256 }
    { param($r) $r.rows[0].driver = ' ' }
    { param($r) $r.rows[0].device = 'missing' }
    { param($r) $r.rows[0].outcome = 'missing' }
    { param($r) $r.rows[0].rollbackVersion = 'unknown' }
    { param($r) $r.rows[0].offline = 'true' }
    { param($r) $r.rows[0].repeat.operator = ' Synthetic-A ' }
    { param($r) $r.rows[0].repeat.offline = $false }
    { param($r) $r.rows[0].repeat.Remove('sha256') }
    { param($r) $r.rows[1].repeat = $r.rows[0].repeat }
    { param($r) $r.rows[0].os = $r.rows[0].package.Split('-')[0] + ' x64' }
    { param($r) $r.rows[0].os = $r.rows[0].package.Split('-')[0] + ' 0.0' }
    { param($r) $r.rows[0].cancelMs = 0 }
    { param($r) $r.rows[0].p95FrameMs = [double]::NaN }
    { param($r) $r.rows[0].peakMiB = 'unknown' }
    { param($r) $r.rows[0].fixture = 'different' }
    { param($r) foreach ($row in $r.rows) { $row.dpi = 96 } }
    { param($r) foreach ($row in $r.rows) { $row.graphics = 'discrete' } }
)) {
    $result = Get-FixtureResult $omit
    Assert (-not $result.qualified -and $result.outcome -eq 'missing' -and $result.missing.Count -gt 0) "Accepted incomplete evidence from $omit"
}
$failedRun = Get-FixtureResult { param($r) $r.rows[0].checks.update = 'fail' }
Assert (-not $failedRun.qualified -and $failedRun.outcome -eq 'failed') 'Failed update was ignored.'
$failedRun = Get-FixtureResult { param($r) $r.rows[0].outcome = 'fail' }
Assert (-not $failedRun.qualified -and $failedRun.outcome -eq 'failed') 'Failed run was ignored.'
Expect-Failure { Get-FixtureResult { param($r) $r.schema = 2 } } 'qualification schema'
$duplicate = $digests.Clone()
$duplicate[$record.rows[0].package] = $record.rows[0].sha256 = $record.rows[1].sha256
$reused = & $evaluator -Artifacts $duplicate -Record $record
Assert (-not $reused.qualified) 'One digest qualified two distinct packages.'
Write-Host 'Synthetic qualification matrix checks passed. Native evidence remains separate.'
Expect-Failure { & $pipeline -Tag v1.2.4 -Title 'Terrain and Network Planning' -CheckOnly } 'version must match'
Expect-Failure { & $pipeline -Tag v1.2.3 -Title '' -CheckOnly } 'empty string'
foreach ($title in @('X', 'One Two Three Four Five Six Seven', ('x' * 121), ' ', "line`nbreak")) {
    & $pipeline -Tag v1.2.3 -Title $title -CheckOnly
}
$global:fixtureDirty = $true
Expect-Failure { & $pipeline -Tag v1.2.3 -Title 'Terrain and Network Planning' } 'checkout is not clean'
$global:fixtureDirty = $false
$global:fixtureUnrelatedHistory = $true
$global:fixtureCommands.Clear()
Expect-Failure { & $pipeline -Tag v1.2.3 -Title 'Terrain and Network Planning' } 'cannot fast-forward'
Assert (-not ($global:fixtureCommands -match '^git push|^gh workflow')) 'Divergent source history reached publishing.'
$global:fixtureUnrelatedHistory = $false
$global:fixtureUnsafeAncestry = $true
$global:fixtureCommands.Clear()
Expect-Failure { & $pipeline -Tag v1.2.3 -Title 'Terrain and Network Planning' } 'Unsafe first publication ancestry'
Assert (-not ($global:fixtureCommands -match '^git push|^gh workflow')) 'Unsafe first publication reached publishing.'
$global:fixtureUnsafeAncestry = $false
$global:fixtureValidationFailure = $true
$global:fixtureCommands.Clear()
Expect-Failure { & $pipeline -Tag v1.2.3 -Title 'Terrain and Network Planning' } 'Candidate validation failed'
Assert (-not ($global:fixtureCommands -match '^git push|^gh workflow')) 'Failed candidate validation reached publishing.'
$global:fixtureValidationFailure = $false
$global:fixturePublicChanged = $true
$global:fixtureCommands.Clear()
Expect-Failure { & $pipeline -Tag v1.2.3 -Title 'Terrain and Network Planning' } 'Public main changed'
Assert (-not ($global:fixtureCommands -match '^git push|^gh workflow')) 'A changed public baseline reached publishing.'
$global:fixturePublicChanged = $false
$global:fixtureCommands.Clear()
& $pipeline -Tag v1.2.3 -Title 'Terrain and Network Planning'
$ancestry = $global:fixtureCommands.IndexOf("ancestry $global:fixturePublicSha $global:fixtureSha")
$validation = $global:fixtureCommands.IndexOf("validate $global:fixtureSha $global:fixturePublicSha v1.2.3")
$push = @($global:fixtureCommands -match '^git push')[0]
Assert ($ancestry -ge 0 -and $validation -gt $ancestry -and $global:fixtureCommands.IndexOf($push) -gt $validation) 'Push preceded validation of the live baseline and exact candidate.'
Assert ([bool]($global:fixtureCommands -match 'git push --atomic --no-follow-tags origin .*:refs/heads/main .*:refs/tags/v1.2.3')) 'Expected atomic branch and tag push.'
Assert ([bool]($global:fixtureCommands -match 'gh workflow run release-v2.yml.*tag=v1.2.3.*commit=aaaaaaaa')) 'Expected dispatch with exact commit.'
Assert ([bool]($global:fixtureCommands -match 'title=Terrain and Network Planning')) 'Expected title in dispatch.'
$global:fixtureDispatchFailure = $true
Expect-Failure { & $pipeline -Tag v1.2.3 -Title 'Terrain and Network Planning' } 'tag were pushed, but dispatch failed'
Write-Host 'Pipeline v2 fixture checks passed.'
