#requires -Version 7.2
# Engineering checks only. Never consume native evidence or invoke an installer.
[CmdletBinding()]
param([ValidateRange(1, 256)][int]$Jobs = 6)
$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '../../..')
try {
    foreach ($test in 'Test-PipelineV2.ps1', 'Test-ReleaseEntryPoint.ps1') {
        # Isolate the Git, Cargo and GitHub doubles used by the packaging fixtures.
        & pwsh -NoProfile -File (Join-Path $PSScriptRoot $test)
        if ($LASTEXITCODE) { throw "$test failed." }
    }
    $tests = @(
        'release_qualification_project_round_trip', 'release_qualification_bad_files_stay_intact',
        'release_qualification_scene_cpu', 'release_040_and_050_network_shapes_preserve_authored_values_across_formats',
        'coverage_archive_desktop_round_trip', 'archive_schema_versions_and_extensions',
        'bundle_relocation_preserves_layers_and_excludes_preferences',
        'bundle_relocation_restores_content_addressed_dem_and_survey_sources',
        'import_rejects_traversal_and_unsupported_versions_without_publishing'
    )
    $passed = @{}
    & cargo test --workspace --locked --offline --lib -j $Jobs -- @tests --nocapture |
        ForEach-Object {
            if ($_ -cmatch '^test .*::(\w+) \.\.\. ok$') { $passed[$Matches[1]] = $true }
            Write-Host $_
        }
    if ($LASTEXITCODE) { throw 'Offline qualification fixture failed.' }
    foreach ($test in $tests) {
        if (-not $passed.ContainsKey($test)) { throw "No passing result for $test." }
    }
    Write-Host 'Synthetic checks passed. Native package qualification and independent observations remain separate.'
} finally {
    Pop-Location
}
