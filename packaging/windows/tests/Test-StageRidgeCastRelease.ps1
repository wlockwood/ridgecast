# Run with: pwsh -NoProfile -File packaging/windows/tests/Test-StageRidgeCastRelease.ps1
# Real staging, ZIPs and validator with fixture build, Git and process state.
#requires -Version 7.2
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$scratchRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$scratch = Join-Path $scratchRoot ('ridgecast-stage-test-' + [guid]::NewGuid().ToString('N'))
$source = Join-Path $scratch 'ridgecast'
$helperNames = @('Download-WorldPop2020.ps1', 'Upload-CloudflareR2.ps1', 'Publish-WorldPopRelease.ps1', 'validate_worldpop_tiff.py')
$unicodeText = 'Settings → Population ≥ 100 m 🗺️'
function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}
function Assert-Fails([scriptblock]$Action, [string]$Pattern) {
    try { & $Action }
    catch { Assert ($_.Exception.Message -like $Pattern) "Unexpected failure: $_"; return }
    throw "Expected failure matching: $Pattern"
}
function cargo {
    Assert ($args[0] -eq 'build') 'Unexpected build command.'
    $global:LASTEXITCODE = 0
}
function git { $global:LASTEXITCODE = 0; return '1234567' }
# The synthetic executables in this disposable repository are never launched.
# An unrelated running desktop or MCP service cannot lock any of them.
function Get-Process {
    [CmdletBinding()]
    param([string[]]$Name)
    Assert (($Name -join ',') -eq 'ridgecast,ridgecast-mcp,ridgecast-cli') 'Unexpected process query.'
}
function Assert-NoticesLinks([string]$NoticesPath) {
    $content = Get-Content -LiteralPath $NoticesPath -Raw -Encoding utf8
    $links = @([regex]::Matches($content, '\]\(([^):]+\.md)\)'))
    Assert ($links.Count -gt 0) "Notices lack a local provenance link: $NoticesPath"
    foreach ($link in $links) {
        $target = Join-Path (Split-Path -Parent $NoticesPath) $link.Groups[1].Value
        Assert (Test-Path -LiteralPath $target -PathType Leaf) "Distributed notices link is broken: $NoticesPath -> $($link.Groups[1].Value)"
    }
}
function Assert-Documentation([string]$DocsRoot) {
    Assert-NoticesLinks (Join-Path $DocsRoot 'THIRD_PARTY_NOTICES.md')
    foreach ($helper in $helperNames) {
        Assert (Test-Path -LiteralPath (Join-Path $DocsRoot "tools/$helper") -PathType Leaf) "Staged docs lack WorldPop helper: $helper"
    }
    Assert (-not (Test-Path -LiteralPath (Join-Path $DocsRoot 'tools/private.ps1'))) 'Staging copied unlisted repository tools.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $DocsRoot 'how-to/ignored-private.md'))) 'Staging copied an ignored file from a public documentation directory.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $DocsRoot 'development'))) 'Staging copied internal work plans.'
    foreach ($page in @((Join-Path $DocsRoot 'how-to/mirror.md'), (Join-Path $DocsRoot 'data.md'))) {
        $content = Get-Content -LiteralPath $page -Raw -Encoding utf8
        Assert ($content.Contains($unicodeText)) "Staged UTF-8 documentation was corrupted: $page"
        foreach ($link in [regex]::Matches($content, '\]\(([^)]+)\)')) {
            Assert (Test-Path -LiteralPath (Join-Path (Split-Path -Parent $page) $link.Groups[1].Value) -PathType Leaf) "Staged helper link is broken: $($link.Groups[1].Value)"
        }
    }
    $index = Get-Content -LiteralPath (Join-Path $DocsRoot 'index.md') -Raw -Encoding utf8
    Assert ($index.Contains($unicodeText)) 'Staged README index corrupted UTF-8 text.'
    Assert ($index.Contains('src="branding/logo-with-name.png"')) 'Staged README index did not rebase its inline image onto the docs root.'
    Assert (Test-Path -LiteralPath (Join-Path $DocsRoot 'branding/logo-with-name.png') -PathType Leaf) 'Staged docs lack the branding logo.'
    $tiles = Join-Path $scratch 'tiles'
    [void][IO.Directory]::CreateDirectory($tiles)
    & python (Join-Path $PSScriptRoot '../../../tools/tests/test_validate_worldpop_tiff.py') --write-fixture (Join-Path $tiles 'can_ppp_2020_UNadj_constrained.tif')
    Assert ($LASTEXITCODE -eq 0) 'Could not write fixture TIFF.'
    & (Join-Path $DocsRoot 'tools/Publish-WorldPopRelease.ps1') -Repository example/worldpop -InputDir $tiles -RawTiff -WhatIf
    Assert ($LASTEXITCODE -eq 0) 'Staged WorldPop publisher could not run its adjacent validator.'
}
try {
    foreach ($directory in @('packaging/windows', 'target/release', 'docs/how-to', 'docs/reference', 'docs/branding', 'docs/development/plans', 'tools', 'src', 'example-rm-imports', 'website', 'resources/sources')) {
        [void][IO.Directory]::CreateDirectory((Join-Path $source $directory))
    }
    foreach ($script in @('Stage-RidgeCastRelease.ps1', 'Invoke-RidgeCastPipeline.ps1', 'Copy-RidgeCastDocumentation.ps1')) {
        $original = Join-Path $PSScriptRoot "../$script"
        if (Test-Path -LiteralPath $original) { Copy-Item -LiteralPath $original -Destination (Join-Path $source 'packaging/windows') }
    }
    foreach ($helper in ($helperNames + 'import-lidar-state-catalog.py')) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot "../../../tools/$helper") -Destination (Join-Path $source 'tools')
    }
    [IO.File]::WriteAllText((Join-Path $source 'tools/private.ps1'), 'private tooling')
    [IO.File]::WriteAllText((Join-Path $source 'src/private.rs'), 'private source')
    [IO.File]::WriteAllText((Join-Path $source 'ridgecast-pugetmesh-prototype.json'), '{"synthetic":true}')
    [IO.File]::WriteAllText((Join-Path $source 'docs/README.md'), '# Docs')
    [IO.File]::WriteAllText((Join-Path $source 'docs/data.md'), "[Downloader](../tools/Download-WorldPop2020.ps1)`n$unicodeText", [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText((Join-Path $source 'docs/how-to/mirror.md'), "[Publisher](../../tools/Publish-WorldPopRelease.ps1)`n$unicodeText", [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText((Join-Path $source 'docs/how-to/ignored-private.md'), 'Synthetic ignored file')
    [IO.File]::WriteAllText((Join-Path $source 'docs/development/plans/internal.md'), 'Synthetic internal work plan')
    [IO.File]::WriteAllText((Join-Path $source '.gitignore'), '/docs/how-to/ignored-private.md')
    $gitExe = (Get-Command git -CommandType Application | Select-Object -First 1).Source
    & $gitExe -C $source init --quiet
    Assert ($LASTEXITCODE -eq 0) 'Could not initialize the staging fixture repository.'
    & $gitExe -C $source check-ignore --quiet -- docs/how-to/ignored-private.md
    Assert ($LASTEXITCODE -eq 0) 'The synthetic private documentation file is not Git-ignored.'
    foreach ($file in @('README.md', 'LICENSE', 'THIRD_PARTY_NOTICES.md', 'CONTRIBUTING.md', 'SECURITY.md',
            'resources/sources/lidar_sources.json', 'resources/sources/lidar_sources.schema.json',
            'resources/sources/us-lidar-dsm-sources-by-state.json',
            'example-rm-imports/seattlenet_Unit.csv', 'example-rm-imports/seattlenet_System.csv',
            'example-rm-imports/seattlenet_NetData.csv', 'example-rm-imports/seattlenet_Network.csv',
            'example-seattlenet.yaml')) {
        [IO.File]::WriteAllText((Join-Path $source $file), 'Fixture ' + $file)
    }
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot '../../../THIRD_PARTY_NOTICES.md') -Destination $source
    $noticePages = @(
        'docs/reference/water-mask-provenance.md'
        'docs/reference/scientific-models.md'
        'docs/how-to/share-an-interactive-map.md'
        'docs/concepts/propagation-models.md'
        'docs/how-to/register-local-raster-sources.md'
    )
    foreach ($doc in $noticePages) {
        $destination = Join-Path $source $doc
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $destination))
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot "../../../$doc") -Destination $destination
    }
    [IO.File]::WriteAllText((Join-Path $source 'docs/branding/logo-with-name.png'), 'fixture logo')
    $manifestPath = Join-Path $source 'website/content-manifest.json'
    $manifest = @{
        pages = @(
            @{ source = 'docs/README.md' }
            @{ source = 'docs/data.md' }
            @{ source = 'docs/how-to/mirror.md' }
            foreach ($doc in $noticePages) { @{ source = $doc } }
        )
        assets = @(@{ source = 'docs/branding/logo-with-name.png' })
    }
    $manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $manifestPath -Encoding utf8
    [IO.File]::WriteAllText((Join-Path $source 'README.md'), "# RidgeCast`n<img src=`"docs/branding/logo-with-name.png`" alt=`"RidgeCast`">`n$unicodeText", [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText((Join-Path $source 'Cargo.toml'), "[package]`nname = `"ridgecast`"`nversion = `"1.2.3`"`n")
    $executable = Join-Path $source 'target/release/ridgecast.exe'
    [IO.File]::WriteAllText($executable, 'fixture executable')
    $cliExecutable = Join-Path $source 'target/release/ridgecast-cli.exe'
    [IO.File]::WriteAllText($cliExecutable, 'fixture CLI executable')
    $mcpExecutable = Join-Path $source 'target/release/ridgecast-mcp.exe'
    [IO.File]::WriteAllText($mcpExecutable, 'fixture MCP executable')
    $stage = Join-Path $source 'packaging/windows/Stage-RidgeCastRelease.ps1'
    $output = Join-Path $scratch 'standalone/RidgeCast'
    Assert-Fails { & $stage -ApplicationExecutable $executable -CliExecutable $cliExecutable -McpExecutable (Join-Path $scratch 'missing-mcp.exe') -OutputDirectory (Join-Path $scratch 'missing/RidgeCast') } '*does not exist*'
    Assert (-not (Test-Path -LiteralPath (Join-Path $scratch 'missing/RidgeCast'))) 'Missing MCP binary left a partial staging tree.'
    & $stage -ApplicationExecutable $executable -CliExecutable $cliExecutable -McpExecutable $mcpExecutable -OutputDirectory $output -IncludeDocumentation
    Assert ((Get-Content -LiteralPath (Join-Path $output 'ridgecast-cli.exe') -Raw) -eq 'fixture CLI executable') 'Stager omitted or substituted CLI binary.'
    Assert ((Get-Content -LiteralPath (Join-Path $output 'ridgecast-mcp.exe') -Raw) -eq 'fixture MCP executable') 'Stager omitted or substituted MCP binary.'
    Assert ((Get-Content -LiteralPath (Join-Path $output 'example-seattlenet.yaml') -Raw) -eq 'Fixture example-seattlenet.yaml') 'Stager omitted the tutorial network beside ridgecast.exe.'
    Assert (-not (Get-ChildItem -LiteralPath $output -Recurse -File -Filter 'ridgecast-pugetmesh-prototype.json')) 'Stager copied a private recording.'
    Assert-Documentation (Join-Path $output 'docs')
    Assert-NoticesLinks (Join-Path $output 'THIRD_PARTY_NOTICES.md')
    Assert (@(Get-ChildItem -LiteralPath $output -Recurse -File | Where-Object { $_.Extension -ieq '.rs' }).Count -eq 0) 'Staging copied private Rust source.'

    $manifest.pages += @{ source = 'docs/hidden.RS' }
    $manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $manifestPath -Encoding utf8
    [IO.File]::WriteAllText((Join-Path $source 'docs/hidden.RS'), 'private source in docs')
    Assert-Fails { & $stage -ApplicationExecutable $executable -CliExecutable $cliExecutable -McpExecutable $mcpExecutable -OutputDirectory (Join-Path $scratch 'unsafe/RidgeCast') -IncludeDocumentation } '*.rs*'
    $manifest.pages = @($manifest.pages | Where-Object { $_.source -ne 'docs/hidden.RS' })
    $manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $manifestPath -Encoding utf8

    $windowsPowerShell = Get-Command powershell.exe -ErrorAction SilentlyContinue
    if ($windowsPowerShell) {
        $legacyOutput = Join-Path $scratch 'windows-powershell/RidgeCast'
        & $windowsPowerShell.Source -NoProfile -NonInteractive -File $stage -ApplicationExecutable $executable -CliExecutable $cliExecutable -McpExecutable $mcpExecutable -OutputDirectory $legacyOutput -IncludeDocumentation
        Assert ($LASTEXITCODE -eq 0) 'Windows PowerShell staging failed.'
        Assert-Documentation (Join-Path $legacyOutput 'docs')
    } else {
        Write-Host 'Windows PowerShell 5.1 staging skipped: powershell.exe is unavailable.'
    }

    $pipelineOutput = Join-Path $scratch 'pipeline'
    & (Join-Path $source 'packaging/windows/Invoke-RidgeCastPipeline.ps1') -NoIncrement -SkipVerification -OutputDirectory $pipelineOutput
    Assert-Documentation (Join-Path $pipelineOutput 'RidgeCast/docs')
    $archive = [IO.Compression.ZipFile]::OpenRead((Join-Path $pipelineOutput 'RidgeCast-v1.2.3-windows-x64.zip'))
    try {
        Assert ($null -ne $archive.GetEntry('RidgeCast/ridgecast-cli.exe')) 'Local pipeline ZIP lacks CLI executable.'
        Assert ($null -ne $archive.GetEntry('RidgeCast/ridgecast-mcp.exe')) 'Local pipeline ZIP lacks MCP executable.'
        Assert ($null -ne $archive.GetEntry('RidgeCast/example-seattlenet.yaml')) 'Local pipeline ZIP lacks the tutorial network.'
        foreach ($noticesName in @('RidgeCast/THIRD_PARTY_NOTICES.md', 'RidgeCast/docs/THIRD_PARTY_NOTICES.md')) {
            $entry = $archive.GetEntry($noticesName)
            Assert ($null -ne $entry) "Local pipeline ZIP lacks notices: $noticesName"
            $reader = [IO.StreamReader]::new($entry.Open(), [Text.Encoding]::UTF8)
            try { $content = $reader.ReadToEnd() } finally { $reader.Dispose() }
            $links = @([regex]::Matches($content, '\]\(([^):]+\.md)\)'))
            Assert ($links.Count -gt 0) "ZIP notices lack a local provenance link: $noticesName"
            foreach ($link in $links) {
                $target = [Uri]::new([Uri]"https://archive.invalid/$noticesName", $link.Groups[1].Value).AbsolutePath.TrimStart('/')
                Assert ($null -ne $archive.GetEntry($target)) "ZIP notices link is broken: $noticesName -> $($link.Groups[1].Value)"
            }
        }
        foreach ($helper in $helperNames) {
            Assert (@($archive.Entries | Where-Object { $_.FullName -eq "RidgeCast/docs/tools/$helper" }).Count -eq 1) "Local pipeline ZIP lacks helper: $helper"
        }
        Assert ($null -eq $archive.GetEntry('RidgeCast/docs/how-to/ignored-private.md')) 'Local pipeline ZIP contains an ignored documentation file.'
        Assert ($null -eq $archive.GetEntry('RidgeCast/docs/development/plans/internal.md')) 'Local pipeline ZIP contains an internal work plan.'
        Assert (@($archive.Entries | Where-Object { $_.FullName -match '\.rs$' }).Count -eq 0) 'Local pipeline ZIP contains Rust source.'
    } finally { $archive.Dispose() }
    Write-Host 'PASS: standalone staging and local pipeline provide linked provenance, WorldPop helpers and adjacent validator.'
} finally {
    $tempPrefix = $scratchRoot.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    Assert ($scratch.StartsWith($tempPrefix, [StringComparison]::OrdinalIgnoreCase)) 'Unsafe cleanup path.'
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
