[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$AssetPath,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$SigningKeyPath,
    [Parameter(Mandatory = $true)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$PublicKeyHex,
    [Parameter(Mandatory = $true)][string]$SignerExecutable,
    [Parameter(Mandatory = $true)][string]$OutputPath,
    [Parameter(Mandatory = $true)][string]$ApplicationExecutable,
    [Parameter(Mandatory = $true)][string]$McpExecutable,
    [Parameter(Mandatory = $true)][string]$CliExecutable,
    [string]$NotesFile
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$sourceRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$key = (Resolve-Path -LiteralPath $SigningKeyPath).Path
if ($key.StartsWith($sourceRoot + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) { throw 'Keep private signing material outside the source repository.' }
$asset = Get-Item -LiteralPath $AssetPath
$version = $Version.TrimStart('v')
$programs = @(
    @{ File = $ApplicationExecutable; Prefix = 'RidgeCast ' }
    @{ File = $McpExecutable; Prefix = 'RidgeCast MCP ' }
    @{ File = $CliExecutable; Prefix = 'RidgeCast CLI ' }
)
foreach ($program in $programs) {
    $identity = & $program.File --version
    $expected = $program.Prefix + $version + ' ('
    if ($LASTEXITCODE -ne 0 -or -not ([string]$identity).StartsWith($expected, [StringComparison]::Ordinal)) {
        throw 'Signed version must match all three built application identities.'
    }
}
$expectedName = "RidgeCast-v$version-windows-x64.zip"
if ($asset.Name -ne $expectedName) { throw "Update asset must be named $expectedName." }
$notes = if ($NotesFile) { [IO.File]::ReadAllText((Resolve-Path -LiteralPath $NotesFile).Path, [Text.UTF8Encoding]::new($false, $true)) } else { "RidgeCast $version. Read release notes in the repository before installation." }
$manifest = [ordered]@{
    schema_version = 1; version = $version; platform = 'windows-x64'; asset_name = $asset.Name
    asset_url = "https://github.com/wlockwood/ridgecast/releases/download/v$version/$expectedName"
    asset_sha256 = (Get-FileHash -LiteralPath $asset.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    asset_bytes = $asset.Length; notes = $notes
}
$temporary = [IO.Path]::GetTempFileName()
try {
    [IO.File]::WriteAllText($temporary, ($manifest | ConvertTo-Json -Depth 4), [Text.UTF8Encoding]::new($false))
    & $SignerExecutable $temporary $key $PublicKeyHex $OutputPath | Out-Host
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $OutputPath -PathType Leaf)) { throw 'Release manifest signing/verification failed.' }
} finally { Remove-Item -LiteralPath $temporary -Force }
