$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ('ridgecast-entry-' + [guid]::NewGuid().ToString('N'))
$scripts = Join-Path $root 'packaging/windows'
New-Item -ItemType Directory -Path $scripts -Force | Out-Null
$global:fixtureCandidate = $null
try {
    Copy-Item (Join-Path $PSScriptRoot '../../Release-RidgeCast.ps1') (Join-Path $root 'packaging/Release-RidgeCast.ps1')
    @(
        'param($Destination, $SourceCommit)',
        '$global:steps.Add("snapshot $SourceCommit")',
        '$global:fixtureCandidate = $Destination',
        "New-Item -ItemType Directory -Force (Join-Path `$Destination 'packaging/windows') | Out-Null",
        "Copy-Item `$global:fakeRelease (Join-Path `$Destination 'packaging/windows/Invoke-RidgeCastPipelineV2.ps1')"
    ) | Set-Content (Join-Path $scripts 'New-RidgeCastPublicSourceSnapshot.ps1')
    $global:fakeRelease = Join-Path $root 'fake-release.ps1'
    @('param($Tag, $Title, [switch]$CheckOnly)', '$global:steps.Add("release $Tag $Title $CheckOnly")') | Set-Content $global:fakeRelease
    function git { $global:LASTEXITCODE = 0; if ($args -contains 'rev-parse') { return ('a' * 40) }; if ($args -contains 'diff') { return }; throw 'Unexpected git call' }
    $global:steps = [Collections.Generic.List[string]]::new()
    & (Join-Path $root 'packaging/Release-RidgeCast.ps1') -Tag v1.2.3 -Title 'Terrain and Network Planning' -CheckOnly
    if ($global:steps.Count -ne 2 -or $global:steps[0] -notlike 'snapshot *' -or $global:steps[1] -notlike 'release v1.2.3 * True') { throw 'Entry point did not prepare the snapshot before its check-only release.' }
    Write-Host 'Release entry point fixture passed.'
} finally {
    if ($global:fixtureCandidate -and (Test-Path -LiteralPath $global:fixtureCandidate)) { Remove-Item -LiteralPath $global:fixtureCandidate -Recurse -Force }
    Remove-Item -LiteralPath $root -Recurse -Force
}
