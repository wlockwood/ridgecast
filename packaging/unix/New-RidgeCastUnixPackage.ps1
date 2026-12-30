# Stages and archives a portable RidgeCast package for Linux or macOS.
#
# The payload matches the Windows portable ZIP: the desktop, MCP and CLI executables, the license
# files and the offline documentation tree. Portable packages need no installed-layout marker;
# the application finds `docs/` by walking up from its own executable.
#
# Run with PowerShell 7.2 or newer:
#   ./packaging/unix/New-RidgeCastUnixPackage.ps1 -Platform linux-x64 `
#       -ApplicationExecutable target/release/ridgecast `
#       -McpExecutable target/release/ridgecast-mcp -CliExecutable target/release/ridgecast-cli -OutputDirectory target/package
#requires -Version 7.2
[CmdletBinding()]
param(
    # Names the archive. The script does not inspect the binaries' architecture.
    [Parameter(Mandatory = $true)]
    [ValidateSet('linux-x64', 'macos-arm64')]
    [string]$Platform,

    [Parameter(Mandatory = $true)]
    [string]$ApplicationExecutable,

    [Parameter(Mandatory = $true)]
    [string]$McpExecutable,

    [Parameter(Mandatory = $true)]
    [string]$CliExecutable,

    # Receives RidgeCast-<version>-<platform>.tar.gz and its .sha256. Created if absent.
    [Parameter(Mandatory = $true)]
    [string]$OutputDirectory,

    # Defaults to the version in the repository's Cargo.toml.
    [string]$Version
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))

if (-not $Version) {
    $manifest = Get-Content -LiteralPath (Join-Path $repositoryRoot 'Cargo.toml') -Raw -Encoding utf8
    $match = [regex]::Match($manifest, '(?ms)^\[package\]\s*\r?\n.*?^version\s*=\s*"([^"]+)"')
    if (-not $match.Success) { throw 'Could not read the package version from Cargo.toml.' }
    $Version = $match.Groups[1].Value
}
if ($Version -cnotmatch '^\d+\.\d+\.\d+([-+][0-9A-Za-z.-]+)?$') {
    throw "Invalid package version: $Version"
}

foreach ($executable in @($ApplicationExecutable, $McpExecutable, $CliExecutable)) {
    if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) {
        throw "Required release executable does not exist: $executable"
    }
}
$application = (Resolve-Path -LiteralPath $ApplicationExecutable).Path
$mcp = (Resolve-Path -LiteralPath $McpExecutable).Path
$cli = (Resolve-Path -LiteralPath $CliExecutable).Path
if ($application -eq $mcp -or $cli -in @($application, $mcp)) {
    throw 'ApplicationExecutable, McpExecutable and CliExecutable must name different files.'
}

$output = [IO.Path]::GetFullPath($OutputDirectory)
$stageName = 'stage-' + [guid]::NewGuid().ToString('N')
$stagingParent = Join-Path $output $stageName
$staging = Join-Path $stagingParent 'RidgeCast'
if (Test-Path -LiteralPath $staging) {
    throw "Release staging directory already exists: $staging"
}
[void](New-Item -ItemType Directory -Path $staging -Force)

Copy-Item -LiteralPath $application -Destination (Join-Path $staging 'ridgecast')
Copy-Item -LiteralPath $mcp -Destination (Join-Path $staging 'ridgecast-mcp')
Copy-Item -LiteralPath $cli -Destination (Join-Path $staging 'ridgecast-cli')
foreach ($file in @('LICENSE', 'README.md', 'THIRD_PARTY_NOTICES.md', 'example-seattlenet.yaml')) {
    $source = Join-Path $repositoryRoot $file
    # Unlike the Windows stager, a missing license file is an error, not a silent omission.
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
        throw "Required release file does not exist: $source"
    }
    Copy-Item -LiteralPath $source -Destination $staging
}

# Offline readers get the same documentation tree the published site serves.
& (Join-Path $repositoryRoot 'packaging/windows/Copy-RidgeCastDocumentation.ps1') `
    -SourceRoot $repositoryRoot -DestinationRoot (Join-Path $staging 'docs')
# The README and the docs directory ship together, so point the README at docs/.
$readmePath = Join-Path $staging 'README.md'
$readme = Get-Content -LiteralPath $readmePath -Raw -Encoding utf8
$readme = $readme -replace '(\]\(<?)((?:CONTRIBUTING|SECURITY)\.md)(?=[#>)])', '$1docs/$2'
Set-Content -LiteralPath $readmePath -Value $readme -NoNewline -Encoding utf8

if (-not $IsWindows) {
    # Build outputs are normally executable already; make that certain before archiving.
    & chmod 755 (Join-Path $staging 'ridgecast') (Join-Path $staging 'ridgecast-mcp') (Join-Path $staging 'ridgecast-cli')
    if ($LASTEXITCODE -ne 0) { throw 'Could not mark the executables as executable.' }
}

$archiveName = "RidgeCast-$Version-$Platform.tar.gz"
$archive = Join-Path $output $archiveName
if (Test-Path -LiteralPath $archive) { Remove-Item -LiteralPath $archive -Force }

# GNU tar and bsdtar spell "record root ownership" differently; without it the archive carries
# the build runner's user id, which would apply when someone extracts it as root.
$tarVersion = (& tar --version) -join ' '
$ownership = if ($tarVersion -match 'bsdtar') { @('--uid', '0', '--gid', '0') }
             else { @('--owner=0', '--group=0', '--numeric-owner') }
# Relative paths from the output directory: GNU tar reads an absolute "C:\..." path as host:path.
Push-Location -LiteralPath $output
try {
    & tar @ownership -czf $archiveName -C $stageName 'RidgeCast'
    if ($LASTEXITCODE -ne 0) { throw 'tar failed to create the package archive.' }
}
finally { Pop-Location }

$hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
Set-Content -LiteralPath "$archive.sha256" -Value "$hash  $archiveName" -Encoding ascii

# Staging is only an intermediate; the archive is the artifact.
if ((Resolve-Path -LiteralPath $stagingParent).Path -ne (Join-Path $output $stageName)) {
    throw 'The temporary staging directory changed.'
}
Remove-Item -LiteralPath $stagingParent -Recurse -Force

Write-Host "Packaged $archive"
Write-Host "SHA-256  $hash"
