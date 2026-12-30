# Stages real documentation using harmless executable fixtures.
#requires -Version 7.2
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$source = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../../..')).Path
$scratch = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ('ridgecast-docs-test-' + [guid]::NewGuid().ToString('N')))
try {
    $application = Join-Path $scratch.FullName 'desktop.exe'
    $cli = Join-Path $scratch.FullName 'cli.exe'
    Set-Content -LiteralPath $cli -Value 'CLI fixture'
    $mcp = Join-Path $scratch.FullName 'mcp.exe'
    Set-Content -LiteralPath $application -Value 'desktop fixture'
    Set-Content -LiteralPath $mcp -Value 'MCP fixture'

    $portable = Join-Path $scratch.FullName 'RidgeCast'
    $documentation = Join-Path $scratch.FullName 'documentation-only'
    & (Join-Path $PSScriptRoot '../Stage-RidgeCastRelease.ps1') -ApplicationExecutable $application `
        -McpExecutable $mcp -CliExecutable $cli -OutputDirectory $portable -IncludeDocumentation
    & (Join-Path $PSScriptRoot '../Copy-RidgeCastDocumentation.ps1') -SourceRoot $source -DestinationRoot $documentation

    $brokenLayouts = @()
    foreach ($root in @($portable, $documentation)) {
        & (Join-Path $source 'tools/check-doc-links.ps1') -StagedRoot $root
        if (-not $?) { $brokenLayouts += $root }
    }
    if ($brokenLayouts.Count -gt 0) { throw "Broken links in staged documentation: $($brokenLayouts -join ', ')" }

    $licenseHash = (Get-FileHash -LiteralPath (Join-Path $source 'LICENSE')).Hash
    foreach ($root in @($portable, (Join-Path $portable 'docs'), $documentation)) {
        $license = Join-Path $root 'LICENSE'
        if ((Get-FileHash -LiteralPath $license).Hash -ne $licenseHash) {
            throw "Bundled license differs from source: $license"
        }
    }
    $sampleNetworkHash = (Get-FileHash -LiteralPath (Join-Path $source 'example-seattlenet.yaml')).Hash
    foreach ($root in @($portable, (Join-Path $portable 'docs'), $documentation)) {
        $sampleNetwork = Join-Path $root 'example-seattlenet.yaml'
        if ((Get-FileHash -LiteralPath $sampleNetwork).Hash -ne $sampleNetworkHash) {
            throw "Bundled tutorial network differs from source: $sampleNetwork"
        }
    }
    foreach ($root in @((Join-Path $portable 'docs'), $documentation)) {
        $fixtures = 'crates/ridgecast-engine/src/simulation/fixtures'
        foreach ($path in @(
            'docs/reference/worldpop-inventory-v1.json', 'docs/reference/worldpop-comparison-v1.json',
            "$fixtures/profiles/meshcore.md", "$fixtures/profiles/meshcore.json",
            "$fixtures/profiles/meshtastic.md", "$fixtures/profiles/meshtastic.json",
            "$fixtures/validation/protocol.md", "$fixtures/validation/group.csv"
        )) {
            $staged = Join-Path $root ($path -creplace '^docs/', '')
            if ((Get-FileHash -LiteralPath $staged).Hash -ne (Get-FileHash -LiteralPath (Join-Path $source $path)).Hash) {
                throw "Bundled evidence differs from source: $path"
            }
        }
        foreach ($profile in 'meshcore', 'meshtastic') {
            $path = "$fixtures/direct/$profile.md"
            $matrix = Get-Content -LiteralPath (Join-Path $source $path) -Raw
            $expected = $matrix.Replace('[direct_tests.rs](../../protocol/direct_tests.rs)', '`direct_tests.rs`')
            if ((Get-Content -LiteralPath (Join-Path $root $path) -Raw) -cne $expected) {
                throw "Unexpected change in the bundled profile: $path"
            }
        }
        foreach ($guide in @('reference/command-line.md','reference/radio-checks.md','how-to/inspect-a-viewshed.md','how-to/compare-field-logs.md','how-to/coordinate-repeaters.md')) {
            if (-not (Test-Path -LiteralPath (Join-Path $root $guide) -PathType Leaf)) { throw "Missing package guide $guide" }
        }
        foreach ($privatePath in @('superpowers', 'development', 'private', 'coverage-cache-implementation-plan.md', 'review/mcp-limitations.md')) {
            if (Test-Path -LiteralPath (Join-Path $root $privatePath)) {
                throw "Internal documentation was bundled: $privatePath"
            }
        }
        if (-not (Test-Path -LiteralPath (Join-Path $root 'review/REVIEW_PROTOCOL.md') -PathType Leaf)) {
            throw "Bundled project documentation lacks the public review protocol: $root"
        }
        $helpIndex = Get-Content -LiteralPath (Join-Path $root 'README.md') -Raw
        if ($helpIndex -notmatch '\]\(LICENSE\)') { throw "Help index lacks a local license link: $root" }
        foreach ($name in @('Unit', 'System', 'NetData', 'Network')) {
            $sample = "example-rm-imports/seattlenet_$name.csv"
            if ((Get-FileHash -LiteralPath (Join-Path $root $sample)).Hash -ne
                (Get-FileHash -LiteralPath (Join-Path $source $sample)).Hash) {
                throw "Bundled Radio Mobile sample differs from source: $sample"
            }
        }
    }
    Write-Host 'PASS: portable and documentation-only staging contain approved files, valid local links and the original license.'
} finally {
    $resolved = (Resolve-Path -LiteralPath $scratch.FullName).Path
    if ($resolved -eq $scratch.FullName -and $scratch.Name -like 'ridgecast-docs-test-*') {
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
