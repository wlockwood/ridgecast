[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^v\d+\.\d+\.\d+$')][string]$Tag,
    [Parameter(Mandatory)][string]$Title,
    [switch]$CheckOnly
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($Title.Length -gt 120 -or $Title -match '[\p{C}]' -or $Title -notmatch '^\S+(?: +\S+){2,5}$') { throw 'Release title must contain 3–6 words on one line, at most 120 characters.' }
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
function Invoke-Checked([string]$Program, [string[]]$Arguments) {
    $result = & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed with exit code $LASTEXITCODE" }
    return $result
}
function Get-PublicMain {
    $publicMain = @(Invoke-Checked git @('ls-remote','--heads','origin','refs/heads/main'))
    if ($publicMain.Count -ne 1 -or $publicMain[0] -cnotmatch '^([0-9a-f]{40})\s+refs/heads/main$') {
        throw 'Could not resolve the public main branch.'
    }
    return $Matches[1]
}
Push-Location $root
try {
    $commands = @('git','cargo')
    if (-not $CheckOnly) { $commands += 'gh' }
    foreach ($name in $commands) {
        if (-not (Get-Command $name -ErrorAction SilentlyContinue)) { throw "Missing required command: $name" }
    }
    $branch = (Invoke-Checked git @('branch','--show-current') | Out-String).Trim()
    if ($branch -ne 'main') { throw 'Check out main before releasing.' }
    $changes = @(Invoke-Checked git @('status','--porcelain','--untracked-files=all','--ignore-submodules=none'))
    if ($changes.Count) { throw 'The checkout is not clean. Commit the intended changes before releasing.' }
    foreach ($arguments in @(@('remote','get-url','--all','origin'), @('remote','get-url','--all','--push','origin'))) {
        $urls = @(Invoke-Checked git $arguments)
        if ($urls.Count -ne 1 -or $urls[0] -notmatch '^(https://github\.com/|git@github\.com:|ssh://git@github\.com/)wlockwood/ridgecast(\.git)?/?$') { throw 'The origin fetch and push URLs must each point to wlockwood/ridgecast.' }
    }
    $sha = (Invoke-Checked git @('rev-parse','HEAD') | Out-String).Trim()
    if (@(Invoke-Checked git @('tag','--list',$Tag)).Count) { throw "Local tag $Tag already exists." }
    Write-Host "Release $Tag — $Title from main at $sha"
    $candidate = Join-Path $PSScriptRoot 'Test-RidgeCastReleaseCandidate.ps1'
    $ancestry = Join-Path $PSScriptRoot 'Test-RidgeCastPublicationAncestry.ps1'
    if ($CheckOnly) {
        $cachedMain = (Invoke-Checked git @('rev-parse', '--verify', 'refs/remotes/origin/main^{commit}') | Out-String).Trim()
        Write-Host "Checking against cached origin/main at $cachedMain. Publication checks the live branch."
        & $ancestry -PublicCommit $cachedMain -SourceCommit $sha
        & $candidate -Commit $sha -PublicCommit $cachedMain -Tag $Tag -RequireReleaseNotes
        Write-Host 'Release checks passed. Nothing was pushed or dispatched.'
        return
    }
    $publicSha = Get-PublicMain
    & $ancestry -PublicCommit $publicSha -SourceCommit $sha
    $remoteTag = @(Invoke-Checked git @('ls-remote','--tags','origin',"refs/tags/$Tag"))
    if ($remoteTag.Count) { throw "Remote tag $Tag already exists." }
    & $candidate -Commit $sha -PublicCommit $publicSha -Tag $Tag -RequireReleaseNotes
    Invoke-Checked gh @('auth','status') | Out-Host
    if ((Get-PublicMain) -cne $publicSha) { throw 'Public main changed during validation. Review the new baseline before retrying.' }
    if (@(Invoke-Checked git @('ls-remote','--tags','origin',"refs/tags/$Tag")).Count) { throw "Remote tag $Tag already exists." }
    $again = @(Invoke-Checked git @('status','--porcelain','--untracked-files=all','--ignore-submodules=none'))
    if ($again.Count -or (Invoke-Checked git @('rev-parse','HEAD') | Out-String).Trim() -ne $sha -or (Invoke-Checked git @('branch','--show-current') | Out-String).Trim() -ne 'main') { throw 'Checkout changed during preflight.' }
    Invoke-Checked git @('push','--atomic','--no-follow-tags','origin',"${sha}:refs/heads/main","${sha}:refs/tags/$Tag") | Out-Host
    try {
        Invoke-Checked gh @('workflow','run','release-v2.yml','--repo','wlockwood/ridgecast','--ref','main','-f',"tag=$Tag",'-f',"commit=$sha",'-f',"title=$Title") | Out-Host
    } catch {
        throw "The commit and tag were pushed, but dispatch failed. Do not push the tag again. Dispatch release-v2.yml for tag $Tag, commit $sha, and title $Title after resolving the error. Details: $_"
    }
    Write-Host 'Release workflow dispatched. Monitor it in GitHub Actions; publication is not yet complete.'
} finally { Pop-Location }
