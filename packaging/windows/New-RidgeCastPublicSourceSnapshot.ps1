#requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Destination,
    [ValidatePattern('^[0-9a-f]{40}$')][string]$SourceCommit,
    [string]$PublicRepository = 'https://github.com/wlockwood/ridgecast.git'
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$source = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$destinationPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
if (Test-Path -LiteralPath $destinationPath) {
    throw 'Choose a new destination for the separate public source checkout.'
}

function Invoke-Git {
    $output = & git --no-replace-objects @args
    if ($LASTEXITCODE -ne 0) { throw 'Git could not prepare the local public source snapshot.' }
    $output
}

if (-not $SourceCommit) {
    $SourceCommit = (Invoke-Git -C $source rev-parse HEAD).Trim()
}
Invoke-Git -C $source cat-file -e "${SourceCommit}:packaging/windows/Test-RidgeCastReleaseSecrets.ps1"
$scratch = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) (
    'ridgecast-public-snapshot-' + [guid]::NewGuid()))).FullName
try {
    $archive = Join-Path $scratch 'source.zip'
    $privatePaths = @(
        '.review',
        'docs/development',
        'docs/superpowers',
        'docs/review/mcp-limitations.md'
    )
    $exclude = @($privatePaths | ForEach-Object { ":(exclude,literal)$_" })
    $privatePathPattern = '^(?:' + (($privatePaths | ForEach-Object { [regex]::Escape($_) }) -join '|') + ')(?:/|$)'
    $expected = @(Invoke-Git -C $source -c core.quotePath=false ls-tree -r --full-tree $SourceCommit |
        Where-Object { ($_ -split "`t", 2)[1] -cnotmatch $privatePathPattern })
    Invoke-Git -C $source archive --format=zip -o $archive $SourceCommit -- . @exclude

    Invoke-Git clone --no-local --no-checkout --no-tags --single-branch --branch main --template= -- $PublicRepository $destinationPath
    $publicCommit = (Invoke-Git -C $destinationPath rev-parse HEAD).Trim()
    $publicSource = @(Invoke-Git -C $destinationPath ls-tree --name-only $publicCommit -- Cargo.toml src)
    if ($publicSource -contains 'Cargo.toml' -and $publicSource -contains 'src') {
        throw 'Public main already contains source. Use the normal release process.'
    }
    Invoke-Git -C $destinationPath reset --quiet --mixed HEAD
    Expand-Archive -LiteralPath $archive -DestinationPath $destinationPath
    Invoke-Git -C $destinationPath add --force --all -- .
    $tree = (Invoke-Git -C $destinationPath write-tree).Trim()
    $actual = @(Invoke-Git -C $destinationPath -c core.quotePath=false ls-tree -r --full-tree $tree)
    if ($expected.Count -ne $actual.Count -or (Compare-Object $expected $actual -CaseSensitive)) {
        throw 'The staged snapshot differs from the selected committed source files.'
    }
    $snapshot = (Invoke-Git -C $destinationPath commit-tree $tree -p $publicCommit -m 'Release RidgeCast source code').Trim()
    Invoke-Git -C $destinationPath update-ref refs/heads/main $snapshot $publicCommit
    $snapshotScripts = Join-Path $destinationPath 'packaging/windows'
    & (Join-Path $snapshotScripts 'Test-RidgeCastPublicationAncestry.ps1') -PublicCommit $publicCommit -SourceCommit $snapshot
    & (Join-Path $snapshotScripts 'Test-RidgeCastReleaseSecrets.ps1') -Commit $snapshot -PublicCommit $publicCommit
    Write-Host "Local source snapshot $snapshot is ready for review in $destinationPath."
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
