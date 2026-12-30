[CmdletBinding()]
param([Parameter(Mandatory = $true)][string]$InstallationDirectory)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$directory = (Resolve-Path -LiteralPath $InstallationDirectory).Path
$paths = @((Join-Path $directory 'ridgecast.exe'), (Join-Path $directory 'ridgecast-mcp.exe'), (Join-Path $directory 'ridgecast-cli.exe'))
$deadline = [DateTime]::UtcNow.AddMinutes(30)
do {
    $running = @(Get-CimInstance Win32_Process -Filter "Name='ridgecast.exe' OR Name='ridgecast-mcp.exe' OR Name='ridgecast-cli.exe'" | Where-Object { $_.ExecutablePath -and $paths -contains $_.ExecutablePath })
    if ($running.Count -eq 0) { exit 0 }
    if ([DateTime]::UtcNow -gt $deadline) { throw 'Desktop, MCP or CLI did not shut down within 30 minutes.' }
    Start-Sleep -Seconds 1
} while ($true)
