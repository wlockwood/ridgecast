[CmdletBinding()]
param([Parameter(Mandatory = $true)][string]$InstallationDirectory)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$directory = (Resolve-Path -LiteralPath $InstallationDirectory).Path
$paths = @((Join-Path $directory 'ridgecast.exe'), (Join-Path $directory 'ridgecast-mcp.exe'))
$deadline = [DateTime]::UtcNow.AddMinutes(30)
do {
    $running = @(Get-CimInstance Win32_Process -Filter "Name='ridgecast.exe' OR Name='ridgecast-mcp.exe'" | Where-Object { $_.ExecutablePath -and $paths -contains $_.ExecutablePath })
    if ($running.Count -eq 0) { exit 0 }
    if ([DateTime]::UtcNow -gt $deadline) { throw 'Desktop/MCP did not shut down within30 minutes.' }
    Start-Sleep -Seconds 1
} while ($true)
