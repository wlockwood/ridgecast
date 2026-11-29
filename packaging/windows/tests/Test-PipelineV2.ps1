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
function cargo { $global:LASTEXITCODE = 0; return '{"packages":[{"name":"ridgecast","version":"1.2.3"},{"name":"ridgecast-mcp","version":"1.2.3"}]}' }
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
