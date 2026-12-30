#requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[a-f0-9]{40}$')][string]$Commit,
    [ValidatePattern('^[a-f0-9]{40}$')][string]$PublicCommit,
    [ValidatePattern('^v\d+\.\d+\.\d+([-.][0-9A-Za-z.-]+)?$')][string]$Tag,
    [string]$CheckoutDirectory,
    [string]$AdditionalFile,
    [switch]$RequireReleaseNotes
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Invoke-ReleaseCheck([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed during release validation (exit $LASTEXITCODE)." }
}

$sourceRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$currentRoot = (Invoke-ReleaseCheck git @('--no-replace-objects', '-C', $sourceRoot, 'rev-parse', '--show-toplevel') | Out-String).Trim()
if ([IO.Path]::GetFullPath($currentRoot) -ne $sourceRoot) { throw 'Release validation requires the candidate source repository.' }
$sourceHead = (Invoke-ReleaseCheck git @('--no-replace-objects', '-C', $sourceRoot, 'rev-parse', 'HEAD') | Out-String).Trim()
if ($sourceHead -cne $Commit) { throw 'Release validation requires the requested commit at HEAD.' }
$sourceChanges = @(Invoke-ReleaseCheck git @('-C', $sourceRoot, 'status', '--porcelain', '--untracked-files=all', '--ignore-submodules=none'))
if ($sourceChanges.Count) { throw 'Release validation requires a clean source checkout.' }

$scan = @{ Commit = $Commit }
if ($PublicCommit) { $scan.PublicCommit = $PublicCommit }
if ($Tag) { $scan.Tag = $Tag }
if ($AdditionalFile) { $scan.AdditionalFile = $AdditionalFile }
& (Join-Path $PSScriptRoot 'Test-RidgeCastReleaseSecrets.ps1') @scan

$scratch = $null
$previousTarget = $env:CARGO_TARGET_DIR
try {
    if (-not $CheckoutDirectory) {
        $scratch = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ("ridgecast-release-" + [guid]::NewGuid().ToString('N')))).FullName
        $CheckoutDirectory = Join-Path $scratch 'source'
    }
    $checkout = [IO.Path]::GetFullPath($CheckoutDirectory)
    if (Test-Path -LiteralPath $checkout) { throw 'Release validation requires a new checkout directory.' }
    # Materialize committed files only. Keep Git metadata for the binary build stamp.
    Invoke-ReleaseCheck git @('--no-replace-objects', 'clone', '--no-local', '--no-tags', '--single-branch', '--no-checkout', '--template=', '--', $sourceRoot, $checkout) | Out-Host
    Invoke-ReleaseCheck git @('--no-replace-objects', '-C', $checkout, 'checkout', '--detach', $Commit) | Out-Host
    $isolatedHead = (Invoke-ReleaseCheck git @('-C', $checkout, 'rev-parse', 'HEAD') | Out-String).Trim()
    if ($isolatedHead -cne $Commit) { throw 'The isolated release checkout does not match the requested commit.' }

    Push-Location -LiteralPath $checkout
    try {
        $env:CARGO_TARGET_DIR = Join-Path $checkout 'target'
        if ($RequireReleaseNotes) {
            if (-not $Tag) { throw 'The release tag is required to locate versioned notes.' }
            $notes = "docs/releases/$($Tag.Substring(1)).md"
            if (-not (Test-Path -LiteralPath $notes -PathType Leaf) -or [string]::IsNullOrWhiteSpace((Get-Content -LiteralPath $notes -Raw))) {
                throw 'Commit versioned release notes before publishing, or supply reviewed notes to the manual publisher.'
            }
        }
        if ($Tag) {
            $metadata = (Invoke-ReleaseCheck cargo @('metadata', '--locked', '--no-deps', '--format-version', '1') | Out-String) | ConvertFrom-Json
            foreach ($name in @('ridgecast', 'ridgecast-engine', 'ridgecast-mcp', 'ridgecast-cli')) {
                $packages = @($metadata.packages | Where-Object { $_.name -eq $name })
                if ($packages.Count -ne 1 -or "v$($packages[0].version)" -cne $Tag) { throw "$name package version must match $Tag." }
            }
        }
        Invoke-ReleaseCheck pwsh @('-NoProfile', '-File', './tools/check-doc-links.ps1') | Out-Host
        Invoke-ReleaseCheck pwsh @('-NoProfile', '-File', './packaging/windows/tests/Test-DocumentationLinks.ps1') | Out-Host
        Invoke-ReleaseCheck cargo @('fmt', '--all', '--', '--check') | Out-Host
        Invoke-ReleaseCheck cargo @('clippy', '--workspace', '--all-targets', '--all-features', '--locked', '--', '-D', 'warnings') | Out-Host
        Invoke-ReleaseCheck cargo @('test', '--workspace', '--locked') | Out-Host
        $isolatedChanges = @(Invoke-ReleaseCheck git @('status', '--porcelain', '--untracked-files=all', '--ignore-submodules=none'))
        if ($isolatedChanges.Count) { throw 'The isolated release checkout changed during validation.' }
    }
    finally { Pop-Location }
}
finally {
    $env:CARGO_TARGET_DIR = $previousTarget
    if ($scratch -and (Test-Path -LiteralPath $scratch)) {
        $resolved = (Resolve-Path -LiteralPath $scratch).Path
        $tempBase = (Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).Path.TrimEnd('\', '/')
        if ((Split-Path -Parent $resolved) -ne $tempBase) { throw 'Release temporary directory escaped its parent.' }
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
