[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$ApplicationExecutable,
    [Parameter(Mandatory = $true)][string]$McpExecutable,
    [Parameter(Mandatory = $true)][string]$CliExecutable,
    [Parameter(Mandatory = $true)][string]$SignerExecutable
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$application = (Resolve-Path -LiteralPath $ApplicationExecutable).Path
$mcp = (Resolve-Path -LiteralPath $McpExecutable).Path
$signer = (Resolve-Path -LiteralPath $SignerExecutable).Path
$scratch = Join-Path ([IO.Path]::GetTempPath()) ('RidgeCast signature test ' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $scratch | Out-Null
try {
    $identity = & $application --version
    if ($identity -notmatch '^RidgeCast (?<version>\d+\.\d+\.\d+) ') { throw 'Unexpected test application version.' }
    $version = $Matches.version
    # Public RFC8032 fixture, never a production signing identity.
    $seed = '9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60'
    $public = 'd75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a'
    $der = '302e020100300506032b657004220420' + $seed
    $key = Join-Path $scratch 'public RFC test fixture.pk8'
    $bytes = for ($index = 0; $index -lt $der.Length; $index += 2) { [Convert]::ToByte($der.Substring($index,2),16) }
    [IO.File]::WriteAllBytes($key, [byte[]]$bytes)
    $payload = Join-Path $scratch 'RidgeCast'
    New-Item -ItemType Directory -Path (Join-Path $payload 'docs') -Force | Out-Null
    foreach ($name in @('ridgecast.exe','ridgecast-mcp.exe', 'ridgecast-cli.exe','LICENSE','README.md','docs/README.md')) { Set-Content -LiteralPath (Join-Path $payload $name) -Value 'signing fixture inventory' }
    $asset = Join-Path $scratch "RidgeCast-v$version-windows-x64.zip"
    Compress-Archive -LiteralPath $payload -DestinationPath $asset
    $notes = Join-Path $scratch 'notes with spaces.md'
    $noteText = "Notes with literal quotes: `"radio`".`nSecond line. Unicode: " + [char]0x00e9 + [char]0x96ea
    [IO.File]::WriteAllText($notes, $noteText, [Text.UTF8Encoding]::new($false))
    $output = Join-Path $scratch 'RidgeCast-update-manifest.json'
    $builder = Join-Path $PSScriptRoot '../New-SignedReleaseManifest.ps1'
    $arguments = @{AssetPath=$asset;Version=$version;SigningKeyPath=$key;PublicKeyHex=$public;SignerExecutable=$signer;OutputPath=$output;ApplicationExecutable=$application;McpExecutable=$mcp;CliExecutable=$CliExecutable;NotesFile=$notes}
    & $builder @arguments
    $envelope = Get-Content -LiteralPath $output -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($envelope.manifest.version -ne $version -or $envelope.manifest.asset_bytes -ne (Get-Item -LiteralPath $asset).Length -or $envelope.manifest.asset_sha256 -ne (Get-FileHash -LiteralPath $asset -Algorithm SHA256).Hash.ToLowerInvariant()) { throw 'Signed asset identity/digest differs.' }
    if ($envelope.manifest.notes -ne $noteText -or $envelope.signature_hex.Length -ne 128) { throw 'Notes/signature were not preserved.' }
    $arguments.OutputPath = Join-Path $scratch 'wrong-key.json'
    $arguments.PublicKeyHex = '00' * 32
    $rejected = $false
    try { & $builder @arguments } catch { $rejected = $true }
    if (-not $rejected -or (Test-Path -LiteralPath $arguments.OutputPath)) { throw 'Mismatched pinned key was not rejected before publication.' }
    $arguments.PublicKeyHex = $public
    $arguments.Version = '999.0.0'
    $rejected = $false
    try { & $builder @arguments } catch { $rejected = $true }
    if (-not $rejected -or (Test-Path -LiteralPath $arguments.OutputPath)) { throw 'Mismatched built version was signed.' }
    Write-Host 'PASS: actual signer, RFC test key, real ZIP digest, UTF-8 notes, spaced paths, wrong-key and version rejection.'
} finally {
    $absolute = [IO.Path]::GetFullPath($scratch)
    $temporaryRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd([IO.Path]::DirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
    if (-not $absolute.StartsWith($temporaryRoot,[StringComparison]::OrdinalIgnoreCase)) { throw 'Unexpected signing fixture cleanup path.' }
    if (Test-Path -LiteralPath $absolute) { Remove-Item -LiteralPath $absolute -Recurse -Force }
}
