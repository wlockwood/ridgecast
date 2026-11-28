# Run with: pwsh -NoProfile -File tools/tests/Test-DownloadWorldPop2020.ps1
# Finished fixtures prevent all network access.
#requires -Version 7.2
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$downloader = Join-Path $PSScriptRoot '../Download-WorldPop2020.ps1'
$scratchRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$scratch = Join-Path $scratchRoot ('worldpop-download-test-' + [guid]::NewGuid().ToString('N'))
$shellDirectory = Join-Path $scratch 'shell directory'
$processDirectory = Join-Path $scratch 'process directory'
$originalProcessDirectory = [Environment]::CurrentDirectory
try {
    foreach ($directory in @($shellDirectory, $processDirectory)) {
        $tiles = Join-Path $directory 'worldpop_tiles'
        [void][IO.Directory]::CreateDirectory($tiles)
        [IO.File]::WriteAllText((Join-Path $tiles 'can_ppp_2020_UNadj_constrained.tif'), 'finished fixture')
    }
    Push-Location $shellDirectory
    try {
        [Environment]::CurrentDirectory = $processDirectory
        $messages = & $downloader -Countries CAN 6>&1 | Out-String
        $expectedOutput = Join-Path $shellDirectory 'worldpop_tiles'
        if (-not $messages.Contains("Files saved to: $expectedOutput")) {
            throw "Relative OutputDir did not use the PowerShell location. Output: $messages"
        }
    } finally { Pop-Location }
    Write-Host 'PASS: relative download output uses the PowerShell location.'
} finally {
    [Environment]::CurrentDirectory = $originalProcessDirectory
    $tempPrefix = $scratchRoot.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    if (-not $scratch.StartsWith($tempPrefix, [StringComparison]::OrdinalIgnoreCase)) { throw 'Unsafe cleanup path.' }
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
