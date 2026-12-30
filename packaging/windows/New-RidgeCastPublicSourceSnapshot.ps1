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

function Assert-ReviewedPublicDeletions([string]$PublicCommit, [string]$Tree) {
    $paths = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($path in (Invoke-Git -C $destinationPath -c core.quotePath=false ls-tree -r --name-only $Tree)) {
        [void]$paths.Add($path)
    }
    # Only committed decisions count. Bind each to the exact public blob so a
    # later contribution at a reviewed path requires a fresh review.
    $decisions = [Collections.Generic.Dictionary[string,string]]::new([StringComparer]::Ordinal)
    $inventory = 'packaging/windows/public-path-dispositions.tsv'
    if ($paths.Contains($inventory)) {
        foreach ($line in (Invoke-Git -C $destinationPath show "${Tree}:$inventory")) {
            if ($line -cnotmatch '^(?<blob>[0-9a-f]{40})\t(?<path>[^\t]+)\t(?<target>[^\t]+)$' -or
                -not $decisions.TryAdd("$($Matches.blob)`t$($Matches.path)", $Matches.target)) {
                throw "Invalid or duplicate decision in $inventory."
            }
        }
    }
    foreach ($entry in (Invoke-Git -C $destinationPath -c core.quotePath=false ls-tree -r $PublicCommit)) {
        if ($entry -cnotmatch '^\d{6} (?:blob|commit) (?<blob>[0-9a-f]{40})\t(?<path>[^"\x00-\x1f]+)$') {
            throw 'Unsupported public tree entry. Review the public inventory manually.'
        }
        $path = $Matches.path
        if ($paths.Contains($path)) { continue }
        $target = $decisions["$($Matches.blob)`t$path"]
        if ($target -cne 'DELETE' -and (-not $target -or -not $paths.Contains($target))) {
            throw "Unreviewed public deletion: $path. Preserve it or review its public blob and destination in $inventory."
        }
    }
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
        '.superpowers',
        'docs/private',
        'docs/development',
        'docs/superpowers',
        'docs/review/mcp-limitations.md',
        'trailer'
    )
    $exclude = @($privatePaths | ForEach-Object { ":(exclude,literal)$_" })
    $exclude += ':(exclude,glob,icase)**/ridgecast-pugetmesh-prototype.json'
    $privatePathPattern = '^(?:' + (($privatePaths | ForEach-Object { [regex]::Escape($_) }) -join '|') + ')(?:/|$)'
    $expected = @(Invoke-Git -C $source -c core.quotePath=false ls-tree -r --full-tree $SourceCommit |
        Where-Object {
            $path = ($_ -split "`t", 2)[1]
            $path -cnotmatch $privatePathPattern -and $path -notmatch '(^|/)ridgecast-pugetmesh-prototype\.json$'
        })
    Invoke-Git -C $source archive --format=zip -o $archive $SourceCommit -- . @exclude

    Invoke-Git clone --no-local --no-checkout --no-tags --single-branch --branch main --template= -- $PublicRepository $destinationPath
    $publicCommit = (Invoke-Git -C $destinationPath rev-parse HEAD).Trim()
    Invoke-Git -C $destinationPath reset --quiet --mixed HEAD
    Expand-Archive -LiteralPath $archive -DestinationPath $destinationPath
    Invoke-Git -C $destinationPath add --force --all -- .
    $tree = (Invoke-Git -C $destinationPath write-tree).Trim()
    $actual = @(Invoke-Git -C $destinationPath -c core.quotePath=false ls-tree -r --full-tree $tree)
    if ($expected.Count -ne $actual.Count -or (Compare-Object $expected $actual -CaseSensitive)) {
        throw 'The staged snapshot differs from the selected committed source files.'
    }
    Assert-ReviewedPublicDeletions $publicCommit $tree
    $snapshot = (Invoke-Git -C $destinationPath commit-tree $tree -p $publicCommit -m 'Release RidgeCast source code').Trim()
    Invoke-Git -C $destinationPath update-ref refs/heads/main $snapshot $publicCommit
    $snapshotScripts = Join-Path $destinationPath 'packaging/windows'
    & (Join-Path $snapshotScripts 'Test-RidgeCastPublicationAncestry.ps1') -PublicCommit $publicCommit -SourceCommit $snapshot
    & (Join-Path $snapshotScripts 'Test-RidgeCastReleaseSecrets.ps1') -Commit $snapshot -PublicCommit $publicCommit
    Write-Host "Local source snapshot $snapshot is ready for review in $destinationPath."
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
