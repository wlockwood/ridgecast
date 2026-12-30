$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ('ridgecast-entry-' + [guid]::NewGuid().ToString('N'))
$scripts = Join-Path $root 'packaging/windows'
New-Item -ItemType Directory -Path $scripts -Force | Out-Null
$global:fixtureCandidate = $null
try {
    # Read one immutable input revision before installing any command doubles.
    $source = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
    $commit = git --no-replace-objects -C $source rev-parse HEAD
    if ($LASTEXITCODE -or $commit -cnotmatch '^[0-9a-f]{40}$') { throw 'Missing fixture commit.' }
    $manifest = git --no-replace-objects -C $source show "${commit}:Cargo.toml"
    if ($LASTEXITCODE -or ($manifest -join "`n") -cnotmatch '(?ms)^\[package\]\s*.*?^version\s*=\s*"(\d+\.\d+\.\d+)"') {
        throw 'Missing committed package version.'
    }
    $version = $Matches[1]
    $notes = @(git --no-replace-objects -C $source show "${commit}:docs/releases/$version.md")
    if ($LASTEXITCODE -or -not $notes.Count) { throw 'Missing committed release notes.' }
    $heading = "# RidgeCast $version — "
    if (-not $notes[0].StartsWith($heading, [StringComparison]::Ordinal) -or
        [string]::IsNullOrWhiteSpace($notes[0].Substring($heading.Length))) {
        throw "Expected a committed release heading for $version with a title."
    }
    $title = $notes[0].Substring($heading.Length)
    $entry = Join-Path $root 'packaging/Release-RidgeCast.ps1'
    git --no-replace-objects -C $source show "${commit}:packaging/Release-RidgeCast.ps1" | Set-Content -LiteralPath $entry
    if ($LASTEXITCODE) { throw 'Missing committed release entry point.' }
    @(
        'param($Destination, $SourceCommit)',
        '$global:steps.Add("snapshot $SourceCommit")',
        '$global:fixtureCandidate = $Destination',
        "New-Item -ItemType Directory -Force (Join-Path `$Destination 'packaging/windows') | Out-Null",
        "Copy-Item `$global:fakeRelease (Join-Path `$Destination 'packaging/windows/Invoke-RidgeCastPipelineV2.ps1')"
    ) | Set-Content (Join-Path $scripts 'New-RidgeCastPublicSourceSnapshot.ps1')
    $global:fakeRelease = Join-Path $root 'fake-release.ps1'
    @('param($Tag, $Title, [switch]$CheckOnly)', '$global:steps.Add("release $Tag $Title $CheckOnly")') | Set-Content $global:fakeRelease
    function git {
        $global:LASTEXITCODE = 0
        if ($args -contains 'rev-parse' -and $args[-1] -ceq 'HEAD') { return $commit }
        if (($args -join ' ') -ceq "-C $global:fixtureCandidate diff --stat HEAD^ HEAD") {
            $global:steps.Add('inspect')
            return
        }
        throw 'Unexpected git call'
    }
    $global:steps = [Collections.Generic.List[string]]::new()
    & $entry -Tag "v$version" -Title $title -CheckOnly
    if ($global:steps.Count -ne 3 -or $global:steps[0] -cne "snapshot $commit" -or
        $global:steps[1] -cne 'inspect' -or $global:steps[2] -cne "release v$version $title True") {
        throw 'Entry point did not inspect the exact snapshot and forward the check-only metadata.'
    }
    Write-Host "Release entry point fixture passed for v$version — $title. Snapshot and pipeline are simulated."
} finally {
    if ($global:fixtureCandidate -and (Test-Path -LiteralPath $global:fixtureCandidate)) {
        $target = (Resolve-Path -LiteralPath $global:fixtureCandidate).Path
        if ((Split-Path -Parent $target) -ne (Split-Path -Parent $root) -or
            (Split-Path -Leaf $target) -cnotmatch '^ridgecast-public-release-[a-f0-9]{32}$') {
            throw 'Unexpected temporary candidate path.'
        }
        Remove-Item -LiteralPath $target -Recurse -Force
    }
    Remove-Item -LiteralPath $root -Recurse -Force
}
