[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$StagingDirectory,
    [Parameter(Mandatory = $true)][string]$OutputDirectory,
    [Parameter(Mandatory = $true)][ValidatePattern('^v?\d+\.\d+\.\d+([-.][0-9A-Za-z.-]+)?$')][string]$Version,
    [string]$CompilerPath,
    [string]$CertificateThumbprint,
    [string]$TimestampServer = 'http://timestamp.digicert.com'
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$payload = (Resolve-Path -LiteralPath $StagingDirectory).Path
foreach ($name in @('ridgecast.exe', 'ridgecast-mcp.exe', 'ridgecast-cli.exe', 'LICENSE', 'README.md', 'docs/README.md')) {
    if (-not (Test-Path -LiteralPath (Join-Path $payload $name) -PathType Leaf)) { throw "Installer payload is missing $name." }
}
foreach ($entry in Get-ChildItem -LiteralPath $payload -Recurse -Force) {
    if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Installer payload contains a link: $($entry.FullName)" }
}
if (-not $CompilerPath) {
    $command = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($command) { $CompilerPath = $command.Source }
    else {
        foreach ($candidate in @("${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe", "$env:ProgramFiles\Inno Setup 6\ISCC.exe")) {
            if (Test-Path -LiteralPath $candidate -PathType Leaf) { $CompilerPath = $candidate; break }
        }
    }
}
if (-not $CompilerPath -or -not (Test-Path -LiteralPath $CompilerPath -PathType Leaf)) { throw 'Inno Setup 6 ISCC.exe is required. Supply -CompilerPath or install the compiler.' }
if ($CertificateThumbprint -and -not (Get-Command signtool.exe -ErrorAction SilentlyContinue)) { throw 'signtool.exe is required for requested signing.' }
$output = [IO.Path]::GetFullPath($OutputDirectory)
$normalizedVersion = $Version.TrimStart('v')
$name = "RidgeCast-v$normalizedVersion-windows-x64-setup"
$installer = Join-Path $output "$name.exe"
if (Test-Path -LiteralPath $installer) { throw "Installer already exists: $installer" }
New-Item -ItemType Directory -Path $output -Force | Out-Null
$arguments = @('/Qp', "/DPayloadRoot=$payload", "/DAppVersion=$normalizedVersion", "/DNumericVersion=$(($normalizedVersion -split '[-+]')[0])", "/O$output", "/F$name", (Join-Path $PSScriptRoot 'RidgeCast.iss'))
& $CompilerPath @arguments | Out-Host
if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $installer -PathType Leaf)) { throw "Installer compilation failed ($LASTEXITCODE)." }
if ($CertificateThumbprint) {
    & signtool.exe sign /sha1 $CertificateThumbprint /fd SHA256 /tr $TimestampServer /td SHA256 $installer
    if ($LASTEXITCODE -ne 0) { throw 'Installer signing failed.' }
    & signtool.exe verify /pa /v $installer
    if ($LASTEXITCODE -ne 0) { throw 'Installer signature verification failed.' }
}
$digest = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash.ToLowerInvariant()
"$digest  $name.exe" | Set-Content -LiteralPath "$installer.sha256" -Encoding ascii
[pscustomobject]@{ InstallerPath = $installer; ChecksumPath = "$installer.sha256" }
