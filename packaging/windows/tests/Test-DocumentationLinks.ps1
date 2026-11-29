# Stages real documentation using harmless executable fixtures.
#requires -Version 7.2
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$source = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../../..')).Path
$scratch = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ('ridgecast-docs-test-' + [guid]::NewGuid().ToString('N')))
try {
    $application = Join-Path $scratch.FullName 'desktop.exe'
    $mcp = Join-Path $scratch.FullName 'mcp.exe'
    Set-Content -LiteralPath $application -Value 'desktop fixture'
    Set-Content -LiteralPath $mcp -Value 'MCP fixture'

    $portable = Join-Path $scratch.FullName 'RidgeCast'
    $documentation = Join-Path $scratch.FullName 'documentation-only'
    & (Join-Path $PSScriptRoot '../Stage-RidgeCastRelease.ps1') -ApplicationExecutable $application `
        -McpExecutable $mcp -OutputDirectory $portable -IncludeDocumentation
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
    foreach ($root in @((Join-Path $portable 'docs'), $documentation)) {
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
