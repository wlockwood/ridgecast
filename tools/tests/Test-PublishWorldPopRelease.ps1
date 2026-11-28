# Run with: pwsh -NoProfile -File tools/tests/Test-PublishWorldPopRelease.ps1
# GitHub is replaced at the command boundary so this never publishes anything.
# Supply -SevenZipPath to also exercise real split archive creation/extraction.
#requires -Version 7.2
[CmdletBinding()]
param([string]$SevenZipPath)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$publisher = Join-Path $PSScriptRoot '../Publish-WorldPopRelease.ps1'
$fixtureWriter = Join-Path $PSScriptRoot 'test_validate_worldpop_tiff.py'
$scratchRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$scratch = Join-Path $scratchRoot ('worldpop-release-test-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($scratch)
$global:worldPopReleaseTest_commands = [Collections.Generic.List[object]]::new()
$global:worldPopReleaseTest_releaseExists = $false
$global:worldPopReleaseTest_isDraft = $false
$global:worldPopReleaseTest_remoteAssets = @()
$global:worldPopReleaseTest_uploadFails = $false
$global:worldPopReleaseTest_lookupFails = $false
$global:worldPopReleaseTest_uploadedFiles = [Collections.Generic.List[string]]::new()

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}

function gh {
    $global:worldPopReleaseTest_commands.Add(@($args))
    $global:LASTEXITCODE = 0
    if ($args[0] -eq 'repo') {
        Assert ($args[1] -eq 'view' -and $args[2] -eq 'github.com/example/worldpop-mirror') 'gh repo view requires a positional repository argument.'
    }
    if ($args[0] -eq 'api') {
        if ($args[1] -like '*/releases/tags/*') {
            if ($global:worldPopReleaseTest_lookupFails) {
                $global:LASTEXITCODE = 1
                return 'gh: service unavailable (HTTP 503)'
            }
            if (-not $global:worldPopReleaseTest_releaseExists -or $global:worldPopReleaseTest_isDraft) {
                $global:LASTEXITCODE = 1
                return 'gh: Not Found (HTTP 404)'
            }
            return '{"id":123,"draft":false,"immutable":false}'
        }
        return ConvertTo-Json -InputObject @(,$global:worldPopReleaseTest_remoteAssets) -Depth 5 -Compress
    }
    if ($args[0] -eq 'release' -and $args[1] -eq 'view') {
        if ($global:worldPopReleaseTest_lookupFails) {
            $global:LASTEXITCODE = 1
            return 'gh: service unavailable (HTTP 503)'
        }
        if (-not $global:worldPopReleaseTest_releaseExists) {
            $global:LASTEXITCODE = 1
            return 'release not found'
        }
        return ConvertTo-Json @{ databaseId = 123; isDraft = $global:worldPopReleaseTest_isDraft; isImmutable = $false }
    }
    if ($args[0] -eq 'release' -and $args[1] -eq 'upload') {
        Assert (-not ([string]$args[3]).Contains('#')) 'gh interprets # in upload paths as a label.'
        Assert (Test-Path -LiteralPath ([string]$args[3]) -PathType Leaf) 'Upload referenced a missing file.'
        $assetPath = (Get-Item -LiteralPath ([string]$args[3])).FullName
        $copy = Join-Path $scratch ([IO.Path]::GetFileName($assetPath))
        if ($assetPath -ne $copy) { Copy-Item -LiteralPath $assetPath -Destination $copy }
        $global:worldPopReleaseTest_uploadedFiles.Add($copy)
        if ($global:worldPopReleaseTest_uploadFails) {
            $global:LASTEXITCODE = 1
            return 'upload failed'
        }
    }
}

function Reset-GitHub {
    $global:worldPopReleaseTest_commands.Clear()
    $global:worldPopReleaseTest_uploadedFiles.Clear()
    $global:worldPopReleaseTest_releaseExists = $false
    $global:worldPopReleaseTest_isDraft = $false
    $global:worldPopReleaseTest_remoteAssets = @()
    $global:worldPopReleaseTest_uploadFails = $false
    $global:worldPopReleaseTest_lookupFails = $false
}

function Assert-Fails([scriptblock]$Action, [string]$Pattern) {
    try { & $Action }
    catch {
        Assert ($_.Exception.Message -like $Pattern) "Unexpected failure: $($_.Exception.Message)"
        return
    }
    throw "Expected failure matching: $Pattern"
}

try {
    Assert (Test-Path -LiteralPath $publisher) 'The WorldPop release publisher has not been implemented.'
    $tiles = Join-Path $scratch 'tiles # with spaces'
    [void][IO.Directory]::CreateDirectory($tiles)
    $tile = Join-Path $tiles 'aus_ppp_2020_UNadj_constrained.tif'
    & python $fixtureWriter --write-fixture $tile
    Assert ($LASTEXITCODE -eq 0) 'Could not write test GeoTIFF.'
    $tileSize = (Get-Item -LiteralPath $tile).Length
    [IO.File]::WriteAllText((Join-Path $tiles 'usa_ppp_2020.tif'), 'legacy')
    $parameters = @{ Repository = 'example/worldpop-mirror'; InputDir = $tiles; RawTiff = $true }
    Assert-Fails { & $publisher @parameters -VolumeSizeMB 2048 } '*2047*'
    Assert-Fails { & $publisher @parameters -Tag 'bad..tag' } '*Invalid Git release tag*'

    $invalidTile = Join-Path $tiles 'can_ppp_2020_UNadj_constrained.tif'
    [IO.File]::WriteAllText($invalidTile, '<html>upstream download error</html>')
    Assert-Fails { & $publisher @parameters -Countries CAN -WhatIf } '*TIFF*'
    Assert ($global:worldPopReleaseTest_commands.Count -eq 0) 'Invalid TIFF validation contacted GitHub.'
    Remove-Item -LiteralPath $invalidTile

    & $publisher @parameters -WhatIf
    Assert ($global:worldPopReleaseTest_commands.Count -eq 0) '-WhatIf contacted GitHub.'

    & $publisher @parameters
    $creates = @($global:worldPopReleaseTest_commands | Where-Object { $_[0] -eq 'release' -and $_[1] -eq 'create' })
    Assert ($creates.Count -eq 1 -and $creates[0] -contains '--draft') 'New release was not staged as a draft.'
    Assert ($global:worldPopReleaseTest_uploadedFiles.Count -eq 1) 'Legacy TIFF was selected, or constrained TIFF was missed.'
    Assert ([IO.Path]::GetFileName($global:worldPopReleaseTest_uploadedFiles[0]) -ceq 'aus_ppp_2020_UNadj_constrained.tif') 'Incorrect release asset name.'
    $edits = @($global:worldPopReleaseTest_commands | Where-Object { $_[0] -eq 'release' -and $_[1] -eq 'edit' })
    Assert ($edits.Count -eq 1 -and $edits[0] -contains '--draft=false') 'Successful draft was not published.'

    Reset-GitHub
    $global:worldPopReleaseTest_uploadFails = $true
    Assert-Fails { & $publisher @parameters } '*upload*failed*'
    Assert (@($global:worldPopReleaseTest_commands | Where-Object { $_[1] -eq 'edit' }).Count -eq 0) 'Failed upload published a release.'

    Reset-GitHub
    $global:worldPopReleaseTest_lookupFails = $true
    Assert-Fails { & $publisher @parameters } '*503*'
    Assert (@($global:worldPopReleaseTest_commands | Where-Object { $_[0] -eq 'release' -and $_[1] -in @('create', 'upload', 'edit') }).Count -eq 0) 'Lookup error triggered a release mutation.'

    Reset-GitHub
    $global:worldPopReleaseTest_releaseExists = $true
    $global:worldPopReleaseTest_isDraft = $true
    & $publisher @parameters -SkipExisting
    Assert (@($global:worldPopReleaseTest_commands | Where-Object { $_[1] -eq 'create' }).Count -eq 0) 'Existing draft was created again instead of resumed.'
    Assert (@($global:worldPopReleaseTest_commands | Where-Object { $_[1] -eq 'edit' }).Count -eq 1) 'Resumed draft was not published after upload.'

    Reset-GitHub
    $global:worldPopReleaseTest_releaseExists = $true
    $global:worldPopReleaseTest_remoteAssets = @(@{ name = 'aus_ppp_2020_UNadj_constrained.tif'; size = $tileSize; state = 'uploaded'; digest = ('sha256:' + (Get-FileHash -LiteralPath $tile).Hash.ToLowerInvariant()) })
    Assert-Fails { & $publisher @parameters } '*already exists*'
    & $publisher @parameters -SkipExisting
    Assert ($global:worldPopReleaseTest_uploadedFiles.Count -eq 0) 'Skipped asset was uploaded again.'
    $global:worldPopReleaseTest_remoteAssets[0].digest = 'sha256:' + ('0' * 64)
    Assert-Fails { & $publisher @parameters -SkipExisting } '*checksum*'
    $global:worldPopReleaseTest_remoteAssets[0].digest = $null
    Assert-Fails { & $publisher @parameters -SkipExisting } '*checksum*'
    $global:worldPopReleaseTest_remoteAssets[0].size = $tileSize + 1
    Assert-Fails { & $publisher @parameters -SkipExisting } '*size*'

    Reset-GitHub
    $global:worldPopReleaseTest_releaseExists = $true
    $global:worldPopReleaseTest_remoteAssets = @(@{ name = 'can_ppp_2020_UNadj_constrained.7z.001'; size = 1 })
    Assert-Fails { & $publisher @parameters } '*mix*'

    Reset-GitHub
    $global:worldPopReleaseTest_releaseExists = $true
    $global:worldPopReleaseTest_remoteAssets = @(1..1000 | ForEach-Object { @{ name = "unrelated-$_.txt"; size = 1 } })
    Assert-Fails { & $publisher @parameters } '*1000*'
    Assert ($global:worldPopReleaseTest_uploadedFiles.Count -eq 0) 'Release quota failure was detected after uploading.'

    Reset-GitHub
    Assert-Fails { & $publisher @parameters -Countries USA } '*usa_ppp_2020_UNadj_constrained.tif*'
    Assert ($global:worldPopReleaseTest_commands.Count -eq 0) 'Missing country was detected after contacting GitHub.'

    Reset-GitHub
    & $publisher @parameters -Draft
    Assert (@($global:worldPopReleaseTest_commands | Where-Object { $_[1] -eq 'edit' }).Count -eq 0) '-Draft published the release.'

    if ($SevenZipPath) {
        Reset-GitHub
        $archiveParameters = @{ Repository = 'example/worldpop-mirror'; InputDir = $tiles; Countries = @('AUS'); SevenZipPath = $SevenZipPath; VolumeSizeMB = 1; CompressionLevel = 0 }
        & python $fixtureWriter --write-fixture $tile --large
        Assert ($LASTEXITCODE -eq 0) 'Could not write large test GeoTIFF.'
        & $publisher @archiveParameters
        Assert ($global:worldPopReleaseTest_uploadedFiles.Count -eq 3) 'Incorrect volume count.'
        Assert ([IO.Path]::GetFileName($global:worldPopReleaseTest_uploadedFiles[0]) -ceq 'aus_ppp_2020_UNadj_constrained.7z.001') 'Incorrect first volume filename.'
        $extract = Join-Path $scratch 'extracted'
        & $SevenZipPath x $global:worldPopReleaseTest_uploadedFiles[0] "-o$extract" -y | Out-Null
        Assert ($LASTEXITCODE -eq 0) 'Archive extraction failed.'
        $extractedTile = Join-Path $extract 'aus_ppp_2020_UNadj_constrained.tif'
        Assert ((Get-FileHash -LiteralPath $tile).Hash -eq (Get-FileHash -LiteralPath $extractedTile).Hash) 'Archive changed the tile or stored it beneath a directory.'
    }
    else { Write-Host 'Real 7z integration skipped: supply -SevenZipPath to enable it.' }
    Write-Host 'WorldPop release tests passed.'
}
finally {
    if ($scratch.StartsWith($scratchRoot, [StringComparison]::OrdinalIgnoreCase) -and
        [IO.Path]::GetFileName($scratch).StartsWith('worldpop-release-test-')) {
        Remove-Item -LiteralPath $scratch -Recurse -Force
    }
}
