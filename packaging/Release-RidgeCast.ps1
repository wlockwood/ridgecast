#requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^v\d+\.\d+\.\d+$')][string]$Tag,
    [Parameter(Mandatory)][string]$Title,
    [switch]$CheckOnly
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$sourceCommit = (& git --no-replace-objects -C $root rev-parse HEAD).Trim()
if ($LASTEXITCODE -ne 0 -or $sourceCommit -cnotmatch '^[0-9a-f]{40}$') { throw 'Could not resolve the committed source.' }
$candidate = Join-Path ([IO.Path]::GetTempPath()) ('ridgecast-public-release-' + [guid]::NewGuid().ToString('N'))
Write-Host "Preparing committed source $sourceCommit in $candidate. Uncommitted and ignored files are excluded."
& (Join-Path $PSScriptRoot 'windows/New-RidgeCastPublicSourceSnapshot.ps1') -Destination $candidate -SourceCommit $sourceCommit
Write-Host "Public snapshot retained at $candidate for review or recovery."
& git -C $candidate diff --stat 'HEAD^' HEAD
if ($LASTEXITCODE -ne 0) { throw 'Could not inspect the public snapshot diff.' }
& (Join-Path $candidate 'packaging/windows/Invoke-RidgeCastPipelineV2.ps1') -Tag $Tag -Title $Title -CheckOnly:$CheckOnly
