[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$scratch = Join-Path ([IO.Path]::GetTempPath()) ('RidgeCast installer test ' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $scratch | Out-Null
try {
    $payload = Join-Path $scratch 'RidgeCast'
    New-Item -ItemType Directory -Path (Join-Path $payload 'docs') -Force | Out-Null
    foreach ($name in @('ridgecast.exe', 'ridgecast-mcp.exe', 'ridgecast-cli.exe', 'LICENSE', 'README.md', 'docs/README.md')) {
        Set-Content -LiteralPath (Join-Path $payload $name) -Value 'fixture'
    }
    $compiler = Join-Path $scratch 'fake compiler.ps1'
    @'
param([Parameter(ValueFromRemainingArguments=$true)][string[]]$CompilerArguments)
$output = ($CompilerArguments | Where-Object { $_.StartsWith('/O') }).Substring(2)
$name = ($CompilerArguments | Where-Object { $_.StartsWith('/F') }).Substring(2)
Set-Content -LiteralPath (Join-Path $output "$name.exe") -Value ($CompilerArguments -join "`n")
$global:LASTEXITCODE = 0
'@ | Set-Content -LiteralPath $compiler
    $builder = Join-Path $PSScriptRoot '../Build-RidgeCastInstaller.ps1'
    $out = Join-Path $scratch 'release with spaces'
    $result = & $builder -StagingDirectory $payload -OutputDirectory $out -Version 'v0.2.1' -CompilerPath $compiler
    if (-not (Test-Path -LiteralPath $result.InstallerPath -PathType Leaf)) { throw 'Installer was not produced.' }
    if (-not (Test-Path -LiteralPath "$($result.InstallerPath).sha256")) { throw 'Installer digest was not produced.' }
    $arguments = Get-Content -LiteralPath $result.InstallerPath -Raw
    if (-not $arguments.Contains("/DPayloadRoot=$payload") -or -not $arguments.Contains('/DAppVersion=0.2.1')) { throw 'Paths/version were not passed intact.' }
    Remove-Item -LiteralPath (Join-Path $payload 'ridgecast-mcp.exe')
    $rejected = $false
    try { & $builder -StagingDirectory $payload -OutputDirectory (Join-Path $scratch 'incomplete') -Version '0.2.1' -CompilerPath $compiler | Out-Null } catch { $rejected = $true }
    if (-not $rejected -or (Test-Path -LiteralPath (Join-Path $scratch 'incomplete'))) { throw 'Incomplete payload reached compiler/output creation.' }
    Write-Host 'Installer builder regression checks passed (compiler fixture).'
} finally {
    $absolute = [IO.Path]::GetFullPath($scratch)
    $temporaryRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
    if (-not $absolute.StartsWith($temporaryRoot, [StringComparison]::OrdinalIgnoreCase)) { throw 'Unexpected cleanup path.' }
    Remove-Item -LiteralPath $absolute -Recurse -Force
}
