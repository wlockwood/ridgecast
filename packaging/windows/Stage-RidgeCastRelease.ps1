[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ApplicationExecutable,

    [Parameter(Mandatory = $true)]
    [string]$McpExecutable,

    [Parameter(Mandatory = $true)]
    [string]$CliExecutable,

    [Parameter(Mandatory = $true)]
    [string]$OutputDirectory,

    [switch]$IncludeDocumentation
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

foreach ($requiredExecutable in @($ApplicationExecutable, $McpExecutable, $CliExecutable)) {
    if (-not (Test-Path -LiteralPath $requiredExecutable -PathType Leaf)) {
        throw "Required release executable does not exist: $requiredExecutable"
    }
}
$application = (Resolve-Path -LiteralPath $ApplicationExecutable).Path
$mcp = (Resolve-Path -LiteralPath $McpExecutable).Path
$cli = (Resolve-Path -LiteralPath $CliExecutable).Path
if ($application -eq $mcp -or $cli -in @($application, $mcp)) {
    throw 'ApplicationExecutable, McpExecutable and CliExecutable must name different files.'
}
$outputPath = [System.IO.Path]::GetFullPath($OutputDirectory)

if ([System.IO.Path]::GetFileName($outputPath) -ne 'RidgeCast') {
    throw "OutputDirectory must end in an explicit RidgeCast staging directory: $outputPath"
}
if (Test-Path -LiteralPath $outputPath) {
    throw "Release staging directory already exists: $outputPath"
}

New-Item -ItemType Directory -Path $outputPath | Out-Null
Copy-Item -LiteralPath $application -Destination (Join-Path $outputPath 'ridgecast.exe')
Copy-Item -LiteralPath $cli -Destination (Join-Path $outputPath 'ridgecast-cli.exe')
Copy-Item -LiteralPath $mcp -Destination (Join-Path $outputPath 'ridgecast-mcp.exe')
foreach ($file in @('LICENSE', 'README.md', 'THIRD_PARTY_NOTICES.md')) {
    $source = Join-Path $PSScriptRoot "..\..\$file"
    if (Test-Path -LiteralPath $source -PathType Leaf) {
        Copy-Item -LiteralPath $source -Destination $outputPath
    }
}
# First-time users open the tutorial network from beside ridgecast.exe.
$sampleNetwork = Join-Path $PSScriptRoot '..\..\example-seattlenet.yaml'
if (-not (Test-Path -LiteralPath $sampleNetwork -PathType Leaf)) {
    throw "Tutorial sample network does not exist: $sampleNetwork"
}
Copy-Item -LiteralPath $sampleNetwork -Destination $outputPath

# Offline readers get the same documentation tree the published site serves.
if ($IncludeDocumentation) {
    & (Join-Path $PSScriptRoot 'Copy-RidgeCastDocumentation.ps1') `
        -SourceRoot (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path `
        -DestinationRoot (Join-Path $outputPath 'docs')
    # The installer takes this README and the docs directory from the same payload.
    $readmePath = Join-Path $outputPath 'README.md'
    $readme = Get-Content -LiteralPath $readmePath -Raw -Encoding utf8
    $readme = $readme -replace '(\]\(<?)((?:CONTRIBUTING|SECURITY)\.md)(?=[#>)])', '$1docs/$2'
    Set-Content -LiteralPath $readmePath -Value $readme -NoNewline -Encoding utf8
}

Write-Host "Staged RidgeCast at $outputPath"
