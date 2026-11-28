<#
.SYNOPSIS
Benchmark the production CPU/GPU LiDAR pipeline on a selected cache volume.
.DESCRIPTION
Uses deterministic compressed local fixtures, native validation, production
compilation, complete surface/support artifacts and production readers.
Writes only bounded temporary files; leaves production cache entries unchanged.
Results are JSON under .feature-work/lidar-gpu-bench. Quick targets 30 seconds;
Extended targets 120 seconds. Missing paired samples remain unavailable.
.EXAMPLE
pwsh -File tools/lidar-surface-bench/run.ps1 -CacheDirectory D:/geodata/cache -Adapter NVIDIA -Workers 16 -Extended
.EXAMPLE
pwsh -File tools/lidar-surface-bench/run.ps1 -CacheDirectory D:/geodata/cache -CpuOnly -Workers 4
.EXAMPLE
pwsh -File tools/lidar-surface-bench/run.ps1 -ChecksOnly -Adapter 'AMD Radeon'
#>
[CmdletBinding()]
param(
    [string]$CacheDirectory,
    [ValidateRange(1,64)][int]$Workers=[Math]::Min(64,[Environment]::ProcessorCount),
    [string]$Adapter='',
    [switch]$CpuOnly,
    [switch]$Extended,
    [switch]$ChecksOnly
)
$ErrorActionPreference='Stop'
$ridgeRoot=[IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$ridgeOut=Join-Path $ridgeRoot '.feature-work/lidar-gpu-bench'
New-Item -ItemType Directory -Path $ridgeOut -Force | Out-Null
$ridgePreviousAdapter=$env:RIDGECAST_LIDAR_ADAPTER
Push-Location $ridgeRoot
try {
    if ($ChecksOnly) {
        & cargo test --release --lib performance::lidar -- --nocapture --test-threads=1
        if ($LASTEXITCODE -ne 0) {throw 'Production LiDAR correctness checks failed.'}
        if (-not $CpuOnly) {
            $env:RIDGECAST_LIDAR_ADAPTER=$Adapter
            & cargo test --release --lib real_lidar_gpu_fixture_reopens_complete_artifacts -- --ignored --nocapture --test-threads=1
            if ($LASTEXITCODE -ne 0) {throw 'Actual GPU full-artifact qualification failed or was unavailable.'}
        }
        return
    }
    if (-not $CacheDirectory) {throw 'Pass -CacheDirectory with the active cache filesystem path. The benchmark creates and removes its own scratch directory there.'}
    $ridgeArgs=@('run','--release','--example','lidar_surface_bench','--','--cache-directory',$CacheDirectory,'--workers',[string]$Workers)
    if ($CpuOnly) {$ridgeArgs+='--cpu-only'} else {
        $ridgeArgs+='--gpu'
        if ($Adapter) {$ridgeArgs+=@('--adapter',$Adapter)}
    }
    if ($Extended) {$ridgeArgs+='--extended'}
    $ridgeLabel=if ($CpuOnly) {'CPU'} elseif ($Adapter) {$Adapter -replace '[^a-zA-Z0-9-]','_'} else {'auto'}
    $ridgeResults=Join-Path $ridgeOut ('production-'+$ridgeLabel+'-workers'+$Workers+'.json')
    & cargo @ridgeArgs | Tee-Object -FilePath $ridgeResults
    if ($LASTEXITCODE -ne 0) {throw 'Production LiDAR benchmark failed; no successful GPU comparison is claimed.'}
    Write-Host ('Saved '+$ridgeResults)
} finally {
    $env:RIDGECAST_LIDAR_ADAPTER=$ridgePreviousAdapter
    Pop-Location
}
