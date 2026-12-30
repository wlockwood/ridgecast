<#
.SYNOPSIS
    Local release pipeline: verify, build, and package RidgeCast for Windows.

.DESCRIPTION
    Runs the same quality gates as CI, builds the release executable with the
    locked dependency set, stages the application together with the full
    documentation tree, and produces a ZIP plus a SHA-256 checksum.

    By default, increments the minor revision (third portion, 0.0.x) in
    Cargo.toml each time it runs. Pass -IncrementMinor to increment the minor
    version (second portion, 0.x.0) and reset revision to 0. Use -Version to
    set an explicit version or -NoIncrement to keep the existing version.

    This produces the artifact only. Publishing it to GitHub, along with the
    Pages documentation site and code signing, is Publish-RidgeCastRelease.ps1.

.EXAMPLE
    ./packaging/windows/Invoke-RidgeCastPipeline.ps1

.EXAMPLE
    ./packaging/windows/Invoke-RidgeCastPipeline.ps1 -IncrementMinor -Force

.EXAMPLE
    ./packaging/windows/Invoke-RidgeCastPipeline.ps1 -Version v0.2.0 -Force
#>
[CmdletBinding()]
param(
    # Explicit version override. A leading "v" is added for packaging if absent.
    [ValidatePattern('^v?\d+\.\d+\.\d+([-.][0-9A-Za-z.-]+)?$')]
    [string]$Version,

    # Increment the minor version (second portion, 0.x.0) and reset revision to 0.
    [Alias('Minor', 'BumpMinor', 'IncrementMinorVersion')]
    [switch]$IncrementMinor,

    # Keep the current version from Cargo.toml without incrementing.
    [Alias('NoBump')]
    [switch]$NoIncrement,

    # Defaults to target\package, which is already ignored by git.
    [string]$OutputDirectory,

    # Also run the tests marked #[ignore]: everything that downloads from a
    # third-party mirror, plus the few that need data staged on disk first. CI
    # leaves these out because mirrors are not reliably reachable.
    [switch]$IncludeNetworkTests,

    # Build and package without running the quality gates. For rehearsing the
    # packaging steps only; never for an artifact you intend to distribute.
    [switch]$SkipVerification,

    # Replace an existing output directory instead of stopping.
    [switch]$Force,

    # Requires Inno Setup 6. Portable ZIP output is retained.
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

        # An explicit array, not ValueFromRemainingArguments: the parameter
        # binder swallows a bare "--", which cargo needs to forward arguments
        # to clippy and to the test harness.
        [Parameter(Mandatory = $true)]
        [string[]]$ArgumentList
    )

    & $FilePath @ArgumentList
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed ($LASTEXITCODE): $FilePath $($ArgumentList -join ' ')"
    }
}

function Write-Stage {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Message
    )

    Write-Host ''
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Get-PackageVersion {
    param(
        [Parameter(Mandatory = $true)]
        [string]$ManifestPath
    )

    $manifest = Get-Content -LiteralPath $ManifestPath -Raw
    # The first version key inside [package], before any other table starts.
    $match = [regex]::Match($manifest, '(?ms)^\[package\][^\[]*?^version\s*=\s*"(?<version>[^"]+)"')
    if (-not $match.Success) {
        throw "Could not read the package version from $ManifestPath."
    }
    return $match.Groups['version'].Value
}

function Set-PackageVersion {
    param(
        [Parameter(Mandatory = $true)]
        [string]$ManifestPath,
        [Parameter(Mandatory = $true)]
        [string]$NewVersion
    )

    $manifest = Get-Content -LiteralPath $ManifestPath -Raw
    $pattern = '(?ms)(^\[package\][^\[]*?^version\s*=\s*")[^"]+(")'
    if (-not [regex]::IsMatch($manifest, $pattern)) {
        throw "Could not find package version in $ManifestPath to update."
    }
    $updated = [regex]::Replace($manifest, $pattern, {
        param($match)
        $match.Groups[1].Value + $NewVersion + $match.Groups[2].Value
    })
    Set-Content -LiteralPath $ManifestPath -Value $updated -NoNewline -Encoding utf8
}

function Update-LockfileVersion {
    param(
        [Parameter(Mandatory = $true)]
        [string]$LockfilePath,
        [Parameter(Mandatory = $true)]
        [string]$PackageName,
        [Parameter(Mandatory = $true)]
        [string]$NewVersion
    )

    if (-not (Test-Path -LiteralPath $LockfilePath -PathType Leaf)) {
        return
    }
    $lockContent = Get-Content -LiteralPath $LockfilePath -Raw
    $pattern = "(?ms)(name = `"$PackageName`"\r?\nversion = `")[^`"]+(`")"
    if ([regex]::IsMatch($lockContent, $pattern)) {
        $updated = [regex]::Replace($lockContent, $pattern, {
            param($match)
            $match.Groups[1].Value + $NewVersion + $match.Groups[2].Value
        })
        Set-Content -LiteralPath $LockfilePath -Value $updated -NoNewline -Encoding utf8
    }
}

function Step-PackageVersion {
    param(
        [Parameter(Mandatory = $true)]
        [string]$CurrentVersion,
        [switch]$IncrementMinor
    )

    $pattern = '^v?(?<major>\d+)\.(?<minor>\d+)\.(?<patch>\d+)(?<suffix>.*)$'
    $match = [regex]::Match($CurrentVersion, $pattern)
    if (-not $match.Success) {
        throw "Version '$CurrentVersion' does not follow semantic versioning (major.minor.patch)."
    }

    $major = [int]$match.Groups['major'].Value
    $minor = [int]$match.Groups['minor'].Value
    $patch = [int]$match.Groups['patch'].Value

    if ($IncrementMinor) {
        $minor++
        $patch = 0
    }
    else {
        $patch++
    }

    return "$major.$minor.$patch"
}

$sourceRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
$buildTargetDirectory = Join-Path $sourceRoot 'target'
if ($env:CARGO_TARGET_DIR) {
    $buildTargetDirectory = if ([IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
        [IO.Path]::GetFullPath($env:CARGO_TARGET_DIR)
    } else { [IO.Path]::GetFullPath((Join-Path $sourceRoot $env:CARGO_TARGET_DIR)) }
}
$executable = Join-Path $buildTargetDirectory 'release\ridgecast.exe'
$mcpExecutable = Join-Path $buildTargetDirectory 'release\ridgecast-mcp.exe'
$cliExecutable = Join-Path $buildTargetDirectory 'release\ridgecast-cli.exe'

if ($Version -and $IncrementMinor) {
    throw 'Cannot specify both -Version and -IncrementMinor.'
}
if ($Version -and $NoIncrement) {
    throw 'Cannot specify both -Version and -NoIncrement.'
}
if ($IncrementMinor -and $NoIncrement) {
    throw 'Cannot specify both -IncrementMinor and -NoIncrement.'
}

foreach ($command in @('cargo', 'git')) {
    if (-not (Get-Command $command -ErrorAction SilentlyContinue)) {
        throw "Required command not found: $command"
    }
}

# A running instance holds an open handle on the executable, and cargo cannot
# replace it. Fail here rather than after the quality gates have already spent
# several minutes.
$running = @(Get-Process -Name 'ridgecast', 'ridgecast-mcp', 'ridgecast-cli' -ErrorAction SilentlyContinue)
if ($running.Count -gt 0) {
    throw "RidgeCast is running (PID $($running.Id -join ', ')). Close it before packaging."
}

if (-not $OutputDirectory) {
    $OutputDirectory = Join-Path $sourceRoot 'target\package'
}
$outputPath = [System.IO.Path]::GetFullPath($OutputDirectory)

if (Test-Path -LiteralPath $outputPath) {
    if (-not $Force) {
        throw "Output directory already exists (use -Force to replace it): $outputPath"
    }
    Write-Stage "Replacing existing output directory $outputPath"
    Remove-Item -LiteralPath $outputPath -Recurse -Force
}

$rootManifest = Join-Path $sourceRoot 'Cargo.toml'
$currentVersion = Get-PackageVersion -ManifestPath $rootManifest

if ($Version) {
    $targetRawVersion = $Version.TrimStart('v')
}
elseif ($NoIncrement) {
    $targetRawVersion = $currentVersion
}
else {
    $targetRawVersion = Step-PackageVersion -CurrentVersion $currentVersion -IncrementMinor:$IncrementMinor
}

if ($targetRawVersion -ne $currentVersion) {
    Write-Stage "Updating package version from $currentVersion to $targetRawVersion"
    Set-PackageVersion -ManifestPath $rootManifest -NewVersion $targetRawVersion
    Update-LockfileVersion -LockfilePath (Join-Path $sourceRoot 'Cargo.lock') -PackageName 'ridgecast' -NewVersion $targetRawVersion

    foreach ($package in @('ridgecast-engine', 'ridgecast-mcp', 'ridgecast-cli')) {
        $manifest = Join-Path $sourceRoot "crates/$package/Cargo.toml"
        Set-PackageVersion -ManifestPath $manifest -NewVersion $targetRawVersion
        Update-LockfileVersion -LockfilePath (Join-Path $sourceRoot 'Cargo.lock') -PackageName $package -NewVersion $targetRawVersion
    }
}

$Version = "v$targetRawVersion"
$releaseName = "RidgeCast-$Version-windows-x64"
$stagingDirectory = Join-Path $outputPath 'RidgeCast'
$archive = Join-Path $outputPath "$releaseName.zip"
$checksum = "$archive.sha256"

Push-Location $sourceRoot
try {
    if ($SkipVerification) {
        Write-Warning 'Quality gates skipped. Do not distribute this artifact.'
    }
    else {
        Write-Stage 'Checking local documentation links'
        & (Join-Path $sourceRoot 'tools\check-doc-links.ps1')

        Write-Stage 'Checking formatting'
        Invoke-ExternalCommand -FilePath 'cargo' -ArgumentList @('fmt', '--all', '--', '--check')

        Write-Stage 'Running clippy'
        Invoke-ExternalCommand -FilePath 'cargo' -ArgumentList @(
            'clippy', '--all-targets', '--all-features', '--locked', '--', '-D', 'warnings')

        Write-Stage 'Running tests'
        # Network and staged-data tests carry #[ignore], so the default run
        # already excludes them; opting in adds them back wholesale.
        $testArguments = @('test', '--locked')
        if ($IncludeNetworkTests) {
            $testArguments += @('--', '--include-ignored')
        }
        Invoke-ExternalCommand -FilePath 'cargo' -ArgumentList $testArguments
    }

    Write-Stage "Building $releaseName"
    Invoke-ExternalCommand -FilePath 'cargo' -ArgumentList @('build', '--release', '--locked', '--package', 'ridgecast', '--package', 'ridgecast-mcp', '--package', 'ridgecast-cli')
    foreach ($requiredExecutable in @($executable, $mcpExecutable, $cliExecutable)) {
        if (-not (Test-Path -LiteralPath $requiredExecutable -PathType Leaf)) {
            throw "Release build did not produce $requiredExecutable."
        }
    }

    Write-Stage 'Staging application and documentation'
    & (Join-Path $PSScriptRoot 'Stage-RidgeCastRelease.ps1') `
        -ApplicationExecutable $executable `
        -McpExecutable $mcpExecutable -CliExecutable $cliExecutable `
        -OutputDirectory $stagingDirectory `
        -IncludeDocumentation

    Write-Stage 'Creating archive and checksum'
    Compress-Archive -LiteralPath $stagingDirectory -DestinationPath $archive -CompressionLevel Optimal
    $hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $releaseName.zip" | Set-Content -LiteralPath $checksum -Encoding ascii
    if ($ReleaseSigningKeyPath) {
        & (Join-Path $PSScriptRoot 'New-SignedReleaseManifest.ps1') -AssetPath $archive -Version $Version -SigningKeyPath $ReleaseSigningKeyPath -PublicKeyHex $ReleasePublicKeyHex -SignerExecutable (Join-Path $buildTargetDirectory 'release/ridgecast-release-manifest.exe') -OutputPath (Join-Path $outputPath 'RidgeCast-update-manifest.json') -ApplicationExecutable $executable -McpExecutable $mcpExecutable -CliExecutable $cliExecutable
    }
    if ($IncludeInstaller) {
        & (Join-Path $PSScriptRoot 'Build-RidgeCastInstaller.ps1') -StagingDirectory $stagingDirectory -OutputDirectory $outputPath -Version $Version -CompilerPath $InstallerCompilerPath | Out-Host
    }
}
finally {
    Pop-Location
}

$commit = git -C $sourceRoot rev-parse --short=7 HEAD
$size = [math]::Round((Get-Item -LiteralPath $archive).Length / 1MB, 1)
$documentCount = (Get-ChildItem -LiteralPath (Join-Path $stagingDirectory 'docs') -Recurse -File -Filter '*.md').Count

Write-Host ''
Write-Host "RidgeCast $Version ($commit) packaged" -ForegroundColor Green
Write-Host "  Staged   : $stagingDirectory ($documentCount documentation pages)"
Write-Host "  Archive  : $archive ($size MB)"
Write-Host "  Checksum : $checksum"
Write-Host "  SHA-256  : $hash"
