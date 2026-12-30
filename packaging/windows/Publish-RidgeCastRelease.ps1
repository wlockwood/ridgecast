<#
.SYNOPSIS
    Build a Windows package, push committed source, and create a GitHub release.
.DESCRIPTION
    Defaults to wlockwood/ridgecast. Packages are retained in target/package/<tag>.
    Publishes the current clean source branch and targets the exact built commit.
    Existing tags are never overwritten. No files are staged or committed.
    -SkipPublish prepares local files without contacting GitHub or requiring Git.
.EXAMPLE
    ./packaging/windows/Publish-RidgeCastRelease.ps1 -Tag v0.2.0
.EXAMPLE
    ./packaging/windows/Publish-RidgeCastRelease.ps1 -Tag v0.2.0 -SkipPublish
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^v\d+\.\d+\.\d+([-.][0-9A-Za-z.-]+)?$')]
    [string]$Tag,

    [ValidatePattern('^[^/\s]+/[^/\s]+$')]
    [string]$Repository = 'wlockwood/ridgecast',

    # Packages persist here, including after a publishing failure.
    [string]$OutputDirectory,

    [string]$Title,

    [string]$NotesFile,

    [switch]$Prerelease,

    [string]$CertificateThumbprint,

    [string]$TimestampServer = 'http://timestamp.digicert.com',

    [switch]$SkipPublish,

    [switch]$IncludeInstaller,
    [string]$InstallerCompilerPath,
    [string]$ReleaseSigningKeyPath,
    [ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ReleasePublicKeyHex
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ([bool]$ReleaseSigningKeyPath -ne [bool]$ReleasePublicKeyHex) { throw 'ReleaseSigningKeyPath and ReleasePublicKeyHex must be supplied together.' }
if ($ReleasePublicKeyHex) { $env:RIDGECAST_RELEASE_PUBLIC_KEY_HEX = $ReleasePublicKeyHex }

function Invoke-ExternalCommand {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FilePath,

        [Parameter(Mandatory = $true)]
        [string[]]$ArgumentList
    )

    & $FilePath @ArgumentList
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed ($LASTEXITCODE): $FilePath $($ArgumentList -join ' ')"
    }
}

function Assert-NoRustSource {
    param([Parameter(Mandatory = $true)][string]$Root)

    if (-not (Test-Path -LiteralPath $Root)) { return }
    $entries = @((Get-Item -LiteralPath $Root -Force)) + @(Get-ChildItem -LiteralPath $Root -Recurse -Force)
    foreach ($entry in $entries) {
        # Do not follow a junction into the source tree or copy through links.
        if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Release trees must not contain symbolic links or junctions: $($entry.FullName)"
        }
        if (-not $entry.PSIsContainer -and $entry.Extension -ieq '.rs') {
            throw "Rust source (.rs) found; publishing stopped: $($entry.FullName)"
        }
    }
}

function Assert-ArchiveMatchesStaging([string]$ArchivePath, [string]$StagingPath) {
    $name = Split-Path -Leaf $StagingPath
    $expected = Get-ChildItem -LiteralPath $StagingPath -Recurse -File -Force | ForEach-Object {
        "$name/$([IO.Path]::GetRelativePath($StagingPath, $_.FullName).Replace('\', '/'))"
    }
    $contents = [IO.Compression.ZipFile]::OpenRead($ArchivePath)
    try {
        $actual = @($contents.Entries | Where-Object Name | ForEach-Object FullName)
        if (Compare-Object -ReferenceObject @($expected) -DifferenceObject $actual -CaseSensitive) {
            throw "Archive inventory differs from the reviewed staging tree: $ArchivePath"
        }
    }
    finally { $contents.Dispose() }
}

function Assert-SourceCheckout {
    param([Parameter(Mandatory = $true)][string]$Checkout)

    $topLevel = Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'rev-parse', '--show-toplevel')
    if ([IO.Path]::GetFullPath($topLevel) -ne $Checkout) {
        throw "Source checkout root does not match $Checkout."
    }
    $changes = @(Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'status', '--porcelain', '--untracked-files=all', '--ignore-submodules=none'))
    if ($changes.Count -gt 0) {
        throw 'Source checkout has uncommitted changes. Commit the intended source and documentation before publishing.'
    }
    foreach ($direction in @('--fetch', '--push')) {
        $arguments = @('-C', $Checkout, 'remote', 'get-url', '--all')
        if ($direction -eq '--push') { $arguments += '--push' }
        $remotes = @(Invoke-ExternalCommand -FilePath git -ArgumentList ($arguments + 'origin'))
        $repositoryPattern = [regex]::Escape($Repository)
        foreach ($remote in $remotes) {
            if ($remote -notmatch "^(https://github\.com/|git@github\.com:|ssh://git@github\.com/)$repositoryPattern(\.git)?/?$") {
                throw "Source checkout origin must point to github.com/$Repository ($direction)."
            }
        }
    }
    $branch = Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'branch', '--show-current')
    if ([string]::IsNullOrWhiteSpace($branch)) { throw 'Source checkout has a detached HEAD; check out its publishing branch.' }
    if ($Repository -eq 'wlockwood/ridgecast' -and $branch.Trim() -cne 'main') { throw 'Check out main before publishing to wlockwood/ridgecast.' }
    $commit = Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'rev-parse', 'HEAD')
    return [pscustomobject]@{ Branch = $branch.Trim(); Commit = $commit.Trim() }
}

function Get-PublicMain([string]$Checkout) {
    $publicMain = @(Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'ls-remote', '--heads', 'origin', 'refs/heads/main'))
    if ($publicMain.Count -ne 1 -or $publicMain[0] -cnotmatch '^([0-9a-f]{40})\s+refs/heads/main$') {
        throw 'Could not resolve the public main branch.'
    }
    return $Matches[1]
}

function Assert-LiveReleaseTag([string]$Checkout, [string]$ExpectedTagObject) {
    $tagRef = "refs/tags/$Tag"
    $remoteTag = @(Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'ls-remote', '--refs', '--tags', 'origin', $tagRef))
    if ($remoteTag.Count -ne 1 -or $remoteTag[0] -cne "$ExpectedTagObject`t$tagRef") {
        throw 'The live release tag changed. Inspect the target and any draft before continuing.'
    }
}

function Assert-NewReleaseTag {
    param([Parameter(Mandatory = $true)][string]$Checkout, [Parameter(Mandatory = $true)][string]$Commit)

    $remoteTag = @(Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'ls-remote', '--tags', 'origin', "refs/tags/$Tag"))
    if ($remoteTag.Count -gt 0) { throw "Remote tag $Tag already exists. Choose a new release tag." }
    $localTag = @(Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'tag', '--list', $Tag))
    if ($localTag.Count -gt 0) {
        $tagCommit = Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'rev-parse', "$Tag^{}")
        if ($tagCommit.Trim() -ne $Commit) { throw "Local tag $Tag must point to the source HEAD being released." }
        return (Invoke-ExternalCommand -FilePath git -ArgumentList @('-C', $Checkout, 'rev-parse', "refs/tags/$Tag")).Trim()
    }
    return $Commit
}

$sourceRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$buildTargetDirectory = Join-Path $sourceRoot 'target'
if ($env:CARGO_TARGET_DIR) {
    $buildTargetDirectory = if ([IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
        [IO.Path]::GetFullPath($env:CARGO_TARGET_DIR)
    } else { [IO.Path]::GetFullPath((Join-Path $sourceRoot $env:CARGO_TARGET_DIR)) }
}
if (-not $OutputDirectory) {
    $OutputDirectory = Join-Path $sourceRoot "target/package/$Tag"
}
$releaseRoot = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
if (Test-Path -LiteralPath $releaseRoot) {
    throw "Local package directory already exists. Choose another -OutputDirectory: $releaseRoot"
}
$releaseName = "RidgeCast-$Tag-windows-x64"
$stagingDirectory = Join-Path $releaseRoot 'RidgeCast'
$archive = Join-Path $releaseRoot "$releaseName.zip"
$checksum = "$archive.sha256"
$documentationArchive = Join-Path $releaseRoot "RidgeCast-$Tag-documentation.zip"
$documentationDirectory = Join-Path $releaseRoot 'docs'
$installerAssets = @()
$signedManifest = $null

$commands = @('cargo')
if (-not $SkipPublish) { $commands += @('git', 'gh') }
if ($CertificateThumbprint) { $commands += 'signtool.exe' }
foreach ($command in $commands) {
    if (-not (Get-Command $command -ErrorAction SilentlyContinue)) {
        throw "Required command not found: $command"
    }
}
if ($NotesFile -and -not (Test-Path -LiteralPath $NotesFile -PathType Leaf)) {
    throw "Release notes file does not exist: $NotesFile"
}
if ($NotesFile) { $NotesFile = (Resolve-Path -LiteralPath $NotesFile).Path }
if ($ReleaseSigningKeyPath) {
    $ReleaseSigningKeyPath = (Resolve-Path -LiteralPath $ReleaseSigningKeyPath).Path
    if ($ReleaseSigningKeyPath.StartsWith($sourceRoot + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Keep private signing material outside the source repository.'
    }
}
$sourceState = $null
if (-not $SkipPublish) {
    $sourceState = Assert-SourceCheckout -Checkout $sourceRoot
    $tagObject = Assert-NewReleaseTag -Checkout $sourceRoot -Commit $sourceState.Commit
    $publicCommit = Get-PublicMain -Checkout $sourceRoot
    & (Join-Path $PSScriptRoot 'Test-RidgeCastPublicationAncestry.ps1') -PublicCommit $publicCommit -SourceCommit $sourceState.Commit
}

$temporaryRoot = $null
$buildSource = $sourceRoot
$previousTarget = $env:CARGO_TARGET_DIR
try {
    if (-not $SkipPublish) {
        $temporaryRoot = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ("ridgecast-publish-" + [guid]::NewGuid().ToString('N')))).FullName
        $buildSource = Join-Path $temporaryRoot 'source'
        $validation = @{ Commit = $sourceState.Commit; PublicCommit = $publicCommit; Tag = $Tag; CheckoutDirectory = $buildSource; RequireReleaseNotes = (-not $NotesFile) }
        if ($NotesFile) {
            $capturedNotes = Join-Path $temporaryRoot 'notes.md'
            [IO.File]::WriteAllBytes($capturedNotes, [IO.File]::ReadAllBytes($NotesFile))
            $NotesFile = $capturedNotes
            $validation.AdditionalFile = $capturedNotes
        }
        & (Join-Path $PSScriptRoot 'Test-RidgeCastReleaseCandidate.ps1') @validation
        if ($NotesFile) {
            $notes = Get-Content -LiteralPath $NotesFile -Raw
        } else {
            $NotesFile = Join-Path $buildSource "docs/releases/$($Tag.Substring(1)).md"
            $docsUrl = "https://github.com/$Repository/blob/$($sourceState.Commit)/docs/"
            $notes = (Get-Content -LiteralPath $NotesFile -Raw) -replace '(?m)\A# [^\r\n]+\r?\n\r?\n', ''
            $notes = $notes -replace '\]\(\.\./', "]($docsUrl"
        }
        if ([string]::IsNullOrWhiteSpace($notes)) { throw 'Release notes are empty.' }
        $releaseDescription = "$($notes.Trim())`n`nCommit: $($sourceState.Commit)`n"
        $buildTargetDirectory = Join-Path $buildSource 'target'
        $env:CARGO_TARGET_DIR = $buildTargetDirectory
    }
    $packageScripts = Join-Path $buildSource 'packaging/windows'
    $applicationExecutable = Join-Path $buildTargetDirectory 'release/ridgecast.exe'
    $mcpExecutable = Join-Path $buildTargetDirectory 'release/ridgecast-mcp.exe'
    $cliExecutable = Join-Path $buildTargetDirectory 'release/ridgecast-cli.exe'
    Assert-NoRustSource -Root (Join-Path $buildSource 'docs')
    Push-Location -LiteralPath $buildSource
    try {
        Invoke-ExternalCommand -FilePath cargo -ArgumentList @('build', '--release', '--locked', '--package', 'ridgecast', '--package', 'ridgecast-mcp', '--package', 'ridgecast-cli')
        if ($CertificateThumbprint) {
            foreach ($signedExecutable in @($applicationExecutable, $mcpExecutable, $cliExecutable)) {
                Invoke-ExternalCommand -FilePath signtool.exe -ArgumentList @('sign', '/sha1', $CertificateThumbprint, '/fd', 'SHA256', '/tr', $TimestampServer, '/td', 'SHA256', $signedExecutable)
                Invoke-ExternalCommand -FilePath signtool.exe -ArgumentList @('verify', '/pa', '/v', $signedExecutable)
            }
        }
        & (Join-Path $packageScripts 'Stage-RidgeCastRelease.ps1') `
            -ApplicationExecutable $applicationExecutable `
            -McpExecutable $mcpExecutable -CliExecutable $cliExecutable `
            -OutputDirectory $stagingDirectory `
            -IncludeDocumentation

        & (Join-Path $packageScripts 'Copy-RidgeCastDocumentation.ps1') `
            -SourceRoot $buildSource -DestinationRoot $documentationDirectory
        Assert-NoRustSource -Root $stagingDirectory
        Assert-NoRustSource -Root $documentationDirectory
        Compress-Archive -LiteralPath $stagingDirectory -DestinationPath $archive -CompressionLevel Optimal
        Compress-Archive -LiteralPath $documentationDirectory -DestinationPath $documentationArchive -CompressionLevel Optimal
        Assert-ArchiveMatchesStaging $archive $stagingDirectory
        Assert-ArchiveMatchesStaging $documentationArchive $documentationDirectory
        $hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $releaseName.zip" | Set-Content -LiteralPath $checksum -NoNewline -Encoding ascii
        if ($ReleaseSigningKeyPath) {
            $signedManifest = Join-Path $releaseRoot 'RidgeCast-update-manifest.json'
            & (Join-Path $packageScripts 'New-SignedReleaseManifest.ps1') -AssetPath $archive -Version $Tag -SigningKeyPath $ReleaseSigningKeyPath -PublicKeyHex $ReleasePublicKeyHex -SignerExecutable (Join-Path $buildTargetDirectory 'release/ridgecast-release-manifest.exe') -OutputPath $signedManifest -NotesFile $NotesFile -ApplicationExecutable $applicationExecutable -McpExecutable $mcpExecutable -CliExecutable $cliExecutable
        }
        if ($IncludeInstaller) {
            $installed = & (Join-Path $packageScripts 'Build-RidgeCastInstaller.ps1') -StagingDirectory $stagingDirectory -OutputDirectory $releaseRoot -Version $Tag -CompilerPath $InstallerCompilerPath -CertificateThumbprint $CertificateThumbprint -TimestampServer $TimestampServer
            $installerAssets = @($installed.InstallerPath, $installed.ChecksumPath)
        }
        if (-not $SkipPublish) {
            $buildChanges = @(Invoke-ExternalCommand -FilePath git -ArgumentList @('status', '--porcelain', '--untracked-files=all', '--ignore-submodules=none'))
            if ($buildChanges.Count) { throw 'The isolated release checkout changed during packaging.' }
        }
    }
    finally { Pop-Location }
}
finally {
    $env:CARGO_TARGET_DIR = $previousTarget
    if ($temporaryRoot -and (Test-Path -LiteralPath $temporaryRoot)) {
        $resolved = (Resolve-Path -LiteralPath $temporaryRoot).Path
        $tempBase = (Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).Path.TrimEnd('\', '/')
        if ((Split-Path -Parent $resolved) -ne $tempBase) { throw 'Release temporary directory escaped its parent.' }
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}

Write-Host "Created release assets in $releaseRoot"
if ($SkipPublish) {
    Write-Host 'Skipped GitHub publishing; local packages retained.'
    return
}

# Recheck after the build so edits made during packaging cannot be published
# as if they were part of the built commit.
$verifiedState = Assert-SourceCheckout -Checkout $sourceRoot
if ($verifiedState.Commit -ne $sourceState.Commit -or $verifiedState.Branch -ne $sourceState.Branch) {
    throw 'Source HEAD or branch changed during packaging; publishing stopped.'
}
$verifiedTagObject = Assert-NewReleaseTag -Checkout $sourceRoot -Commit $sourceState.Commit
if ($verifiedTagObject -ne $tagObject) { throw 'Local release tag changed during packaging; publishing stopped.' }
$releaseNotesPath = Join-Path $releaseRoot 'release-notes.md'
if ([string]::IsNullOrWhiteSpace($releaseDescription)) { throw 'Could not prepare release notes for the captured commit.' }
[IO.File]::WriteAllText($releaseNotesPath, $releaseDescription, [Text.UTF8Encoding]::new($false))
Invoke-ExternalCommand -FilePath gh -ArgumentList @('auth', 'status')
if ((Get-PublicMain -Checkout $sourceRoot) -cne $publicCommit) { throw 'Public main changed during validation. Review the new baseline before retrying.' }
# A normal push preserves existing public history and rejects divergence.
# Preserve a pre-existing local release tag's annotation/signature, if present.
$pushArguments = @('-C', $sourceRoot, 'push', '--atomic', '--no-follow-tags', 'origin',
    "$($sourceState.Commit):refs/heads/$($sourceState.Branch)", "$($tagObject):refs/tags/$Tag")
Invoke-ExternalCommand -FilePath git -ArgumentList $pushArguments
Assert-LiveReleaseTag -Checkout $sourceRoot -ExpectedTagObject $tagObject

$releaseArguments = @('release', 'create', $Tag,
    (Join-Path $stagingDirectory 'ridgecast.exe'),
    (Join-Path $stagingDirectory 'ridgecast-mcp.exe'),
    (Join-Path $stagingDirectory 'ridgecast-cli.exe'),
    $archive,
    $checksum,
    $documentationArchive,
    '--repo', $Repository, '--verify-tag', '--draft',
    '--title', $(if ($Title) { $Title } else { "RidgeCast $Tag" }))
$releaseArguments += $installerAssets
if ($signedManifest) { $releaseArguments += $signedManifest }
if ($Prerelease) {
    $releaseArguments += '--prerelease'
}
$releaseArguments += @('--notes-file', $releaseNotesPath)
Invoke-ExternalCommand -FilePath gh -ArgumentList $releaseArguments
Assert-LiveReleaseTag -Checkout $sourceRoot -ExpectedTagObject $tagObject
Invoke-ExternalCommand -FilePath gh -ArgumentList @('release', 'edit', $Tag, '--repo', $Repository, '--verify-tag', '--draft=false')
Write-Host "Published $Tag to $Repository"
