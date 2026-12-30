# Shared by standalone staging, the local pipeline, and public publishing.
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$SourceRoot,

    [Parameter(Mandatory = $true)]
    [string]$DestinationRoot
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Get-DocumentationFile([string]$RelativePath) {
    $sourcePath = $SourceRoot
    foreach ($part in $RelativePath.Split('/')) {
        if ($part -in @('', '.', '..') -or $part -match '[\\:]|[ .]$' -or
            $part.IndexOfAny([IO.Path]::GetInvalidFileNameChars()) -ge 0) {
            throw "Invalid release documentation path: $RelativePath"
        }
        $sourcePath = Join-Path $sourcePath $part
        $entry = Get-Item -LiteralPath $sourcePath -Force
        if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Release documentation must not contain symbolic links or junctions: $($entry.FullName)"
        }
    }
    if ($entry.PSIsContainer) { throw "Expected a release documentation file: $($entry.FullName)" }
    if ($entry.Extension -ieq '.rs') { throw "Rust source (.rs) found; packaging stopped: $($entry.FullName)" }
    return $entry
}

# Use the website's reviewed pages and assets to select offline documentation.
# Local additions, including ignored files in public directories, are excluded.
$manifestFile = Get-DocumentationFile 'website/content-manifest.json'
$manifest = Get-Content -LiteralPath $manifestFile.FullName -Raw -Encoding utf8 | ConvertFrom-Json
$documentationFiles = @(
    foreach ($entry in (@($manifest.pages) + @($manifest.assets))) {
        if ($entry.source -cmatch '^docs/') { $entry.source }
    }
) | Sort-Object -Unique
if ('docs/README.md' -cnotin $documentationFiles) {
    throw 'The documentation manifest must include docs/README.md.'
}

# Include only these additional repository references. Keep the original
# subdirectories for the WorldPop validator, LiDAR importer and sample CSVs.
# The tutorial network is also staged beside ridgecast.exe by the stager.
$bundledFiles = @(
    'LICENSE', 'CONTRIBUTING.md', 'SECURITY.md', 'THIRD_PARTY_NOTICES.md',
    'resources/sources/lidar_sources.json', 'resources/sources/lidar_sources.schema.json',
    'resources/sources/us-lidar-dsm-sources-by-state.json',
    'tools/import-lidar-state-catalog.py',
    'tools/Download-WorldPop2020.ps1', 'tools/Upload-CloudflareR2.ps1',
    'tools/Publish-WorldPopRelease.ps1', 'tools/validate_worldpop_tiff.py',
    'example-rm-imports/seattlenet_Unit.csv', 'example-rm-imports/seattlenet_System.csv',
    'example-rm-imports/seattlenet_NetData.csv', 'example-rm-imports/seattlenet_Network.csv',
    'example-seattlenet.yaml'
)
# Some guides link to repository evidence via sourceLinks on the website.
# Keep only their reviewed data files and matrices available offline.
if ('docs/how-to/publish-a-worldpop-mirror.md' -cin $documentationFiles) {
    $documentationFiles += 'docs/reference/worldpop-inventory-v1.json', 'docs/reference/worldpop-comparison-v1.json'
}
$fixtures = 'crates/ridgecast-engine/src/simulation/fixtures'
if ('docs/reference/packet-simulation.md' -cin $documentationFiles) {
    $bundledFiles += @(
        "$fixtures/profiles/meshcore.md", "$fixtures/profiles/meshcore.json",
        "$fixtures/profiles/meshtastic.md", "$fixtures/profiles/meshtastic.json",
        "$fixtures/direct/meshcore.md", "$fixtures/direct/meshtastic.md",
        "$fixtures/validation/protocol.md", "$fixtures/validation/group.csv"
    )
}
$filesToCopy = @($documentationFiles) + $bundledFiles
$sources = @{}
foreach ($relativeFile in ($filesToCopy + @('README.md', 'THIRD_PARTY_NOTICES.md'))) {
    $sources[$relativeFile] = (Get-DocumentationFile $relativeFile).FullName
}

$stagedDocs = New-Item -ItemType Directory -Path $DestinationRoot
foreach ($relativeFile in $filesToCopy) {
    $destination = Join-Path $DestinationRoot ($relativeFile -creplace '^docs/', '')
    New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
    Copy-Item -LiteralPath $sources[$relativeFile] -Destination $destination
}

# Repository references live inside docs/ in both archives.
$bundledPattern = ($bundledFiles | ForEach-Object { [regex]::Escape($_) }) -join '|'
Get-ChildItem -LiteralPath $DestinationRoot -Filter '*.md' -Recurse -File | ForEach-Object {
    $content = Get-Content -LiteralPath $_.FullName -Raw -Encoding utf8
    $relativeDir = $_.DirectoryName.Substring($stagedDocs.FullName.Length).TrimStart('\', '/')
    $stagedPrefix = if ($relativeDir) { '../' * ($relativeDir -split '[/\\]').Count } else { '' }
    $sourcePrefix = [regex]::Escape("../$stagedPrefix")
    $rewritten = $content -creplace "(\]\(<?)$sourcePrefix($bundledPattern)(?=[#>)])", ('$1' + $stagedPrefix + '$2')
    if ($relativeDir.Replace('\', '/') -ceq "$fixtures/direct") {
        # The source-only unit tests stay out of binary distributions.
        $rewritten = $rewritten.Replace('[direct_tests.rs](../../protocol/direct_tests.rs)', '`direct_tests.rs`')
    }
    if ($rewritten -cne $content) {
        Set-Content -LiteralPath $_.FullName -Value $rewritten -NoNewline -Encoding utf8
    }
}
$readme = Get-Content -LiteralPath $sources['README.md'] -Raw -Encoding utf8
# On Pages the documentation directory is the root. Inline <img> tags carry the
# same prefix and are rewritten alongside the markdown links.
$readme = $readme -replace '\]\(docs/', ']('
$readme = $readme -replace '(src=")docs/', '$1'
Set-Content -LiteralPath (Join-Path $DestinationRoot 'index.md') -Value $readme -NoNewline -Encoding utf8
$contributing = Get-Content -LiteralPath (Join-Path $DestinationRoot 'CONTRIBUTING.md') -Raw -Encoding utf8
$contributing = $contributing -replace '(\]\()README\.md(?=[#)])', '$1index.md' -replace '\]\(docs/', ']('
Set-Content -LiteralPath (Join-Path $DestinationRoot 'CONTRIBUTING.md') -Value $contributing -NoNewline -Encoding utf8
$notices = Get-Content -LiteralPath $sources['THIRD_PARTY_NOTICES.md'] -Raw -Encoding utf8
# These notices sit inside docs/ in both offline packages and Pages.
$notices = $notices -replace '\]\(docs/', ']('
Set-Content -LiteralPath (Join-Path $DestinationRoot 'THIRD_PARTY_NOTICES.md') -Value $notices -NoNewline -Encoding utf8
$securityPath = Join-Path $DestinationRoot 'SECURITY.md'
$security = (Get-Content -LiteralPath $securityPath -Raw -Encoding utf8) -replace '\]\(docs/', ']('
Set-Content -LiteralPath $securityPath -Value $security -NoNewline -Encoding utf8
@"
title: RidgeCast
description: Terrain-aware radio and mesh-network planning
markdown: kramdown
"@ | Set-Content -LiteralPath (Join-Path $DestinationRoot '_config.yml') -NoNewline -Encoding utf8
