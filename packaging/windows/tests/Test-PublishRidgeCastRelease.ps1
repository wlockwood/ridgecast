# Real local Git repositories and archives; builds and GitHub calls are stubbed.
#requires -Version 7.2
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$gitExe = (Get-Command git.exe).Source
$scratch = Join-Path ([IO.Path]::GetTempPath()) ('ridgecast source release ' + [guid]::NewGuid().ToString('N'))
$source = Join-Path $scratch 'ridgecast'
$bare = Join-Path $scratch 'remote.git'
$global:releaseTest_commands = [Collections.Generic.List[object]]::new()
$global:releaseTest_failPush = $false
$global:releaseTest_dirtyBuild = $false
$global:releaseTest_buildAction = $null
$global:releaseTest_failValidation = $false
$global:releaseTest_changeTagOnDraft = $false
$global:releaseTest_version = '1.2.1'
function Assert([bool]$Condition, [string]$Message) { if (-not $Condition) { throw $Message } }
function Assert-Fails([scriptblock]$Action, [string]$Pattern) {
    try { & $Action }
    catch { Assert ($_.Exception.Message -like $Pattern) "Unexpected failure: $($_.Exception.Message)"; return }
    throw "Expected failure matching $Pattern"
}
function cargo {
    $global:releaseTest_commands.Add(@('cargo') + @($args))
    $global:LASTEXITCODE = 0
    if ($args[0] -ne 'build') {
        Assert ((Get-Location).Path -ne $source) 'Candidate gates ran in the original worktree.'
        Assert (-not (Test-Path -LiteralPath 'docs/terrain_config.json')) 'An ignored file entered the candidate checkout.'
        if ($args[0] -eq 'metadata') {
            return (@{packages = @(@{name = 'ridgecast'; version = $global:releaseTest_version}, @{name = 'ridgecast-mcp'; version = $global:releaseTest_version}, @{name = 'ridgecast-engine'; version = $global:releaseTest_version}, @{name = 'ridgecast-cli'; version = $global:releaseTest_version})} | ConvertTo-Json -Depth 4)
        }
        if ($args[0] -eq 'test' -and $global:releaseTest_failValidation) { $global:LASTEXITCODE = 1 }
        return
    }
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path (Get-Location).Path 'target' }
    [void][IO.Directory]::CreateDirectory((Join-Path $target 'release'))
    [IO.File]::WriteAllText((Join-Path $target 'release/ridgecast.exe'), 'fixture desktop')
    [IO.File]::WriteAllText((Join-Path $target 'release/ridgecast-mcp.exe'), 'fixture MCP')
    [IO.File]::WriteAllText((Join-Path $target 'release/ridgecast-cli.exe'), 'fixture CLI')
    if ($global:releaseTest_dirtyBuild) { Add-Content (Join-Path $source 'src/main.rs') '// concurrent edit' }
    if ($global:releaseTest_buildAction) { & $global:releaseTest_buildAction }
}
function pwsh {
    $global:releaseTest_commands.Add(@('pwsh') + @($args))
    Assert (Test-Path -LiteralPath $args[-1] -PathType Leaf) 'Candidate documentation check is unavailable.'
    $global:LASTEXITCODE = 0
}
function gh {
    $global:releaseTest_commands.Add(@('gh') + @($args))
    $global:LASTEXITCODE = 0
    if ($args[0] -eq 'release' -and $args[1] -eq 'create') {
        foreach ($asset in @($args | Where-Object { $_ -match '\.(exe|zip|sha256)$' })) {
            Assert (Test-Path -LiteralPath $asset -PathType Leaf) "Missing asset: $asset"
            Assert ($asset.StartsWith((Join-Path $source 'target/package/'), [StringComparison]::OrdinalIgnoreCase)) 'Asset not retained locally.'
        }
        if ($global:releaseTest_changeTagOnDraft) {
            & $gitExe --git-dir=$bare update-ref "refs/tags/$($args[2])" $baseline
            $global:LASTEXITCODE = $LASTEXITCODE
        }
    }
}
function git {
    $global:releaseTest_commands.Add(@('git') + @($args))
    $arguments = @($args)
    if ($args -contains 'push' -or $args -contains 'ls-remote') {
        if ($args -contains 'push' -and $global:releaseTest_failPush) { $global:LASTEXITCODE = 1; return }
        $originIndex = [array]::IndexOf($arguments, 'origin')
        Assert ($originIndex -ge 0) 'Expected origin remote.'
        $arguments[$originIndex] = $bare
    }
    & $gitExe @arguments
    $global:LASTEXITCODE = $LASTEXITCODE
}
function Reset-Commands {
    $global:releaseTest_commands.Clear()
    $global:releaseTest_failPush = $false
    $global:releaseTest_dirtyBuild = $false
    $global:releaseTest_buildAction = $null
    $global:releaseTest_failValidation = $false
    $global:releaseTest_changeTagOnDraft = $false
}
function Assert-NoPublication {
    Assert (@($global:releaseTest_commands | Where-Object { $_ -contains 'push' -or $_ -contains 'create' }).Count -eq 0) 'Unexpected publication.'
}
function Commit-Fixture([string]$Message) {
    & $gitExe -C $source add .
    & $gitExe -C $source commit -m $Message
    Assert ($LASTEXITCODE -eq 0) 'Fixture commit failed.'
}
try {
    $scripts = Join-Path $source 'packaging/windows'
    [void][IO.Directory]::CreateDirectory($scripts)
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot '../Publish-RidgeCastRelease.ps1'), (Join-Path $PSScriptRoot '../Stage-RidgeCastRelease.ps1'), (Join-Path $PSScriptRoot '../Copy-RidgeCastDocumentation.ps1'), (Join-Path $PSScriptRoot '../Test-RidgeCastReleaseCandidate.ps1'), (Join-Path $PSScriptRoot '../Test-RidgeCastPublicationAncestry.ps1') -Destination $scripts
    @'
param($Commit, $PublicCommit, $Tag, $AdditionalFile)
$global:releaseTest_commands.Add(@('scan', $Commit, $PublicCommit))
if ($AdditionalFile) {
    Assert ((Get-Content -LiteralPath $AdditionalFile -Raw) -eq 'Custom highlights') 'Scan missed the captured custom notes.'
    Assert ($AdditionalFile -ne $customNotes) 'Notes were scanned from the editable input path.'
    $global:releaseTest_commands.Add(@('scan-notes', $Tag))
}
'@ | Set-Content -LiteralPath (Join-Path $scripts 'Test-RidgeCastReleaseSecrets.ps1')
    $publisher = Join-Path $scripts 'Publish-RidgeCastRelease.ps1'
    [void][IO.Directory]::CreateDirectory((Join-Path $source 'docs/reference'))
    [void][IO.Directory]::CreateDirectory((Join-Path $source 'docs/releases'))
    [IO.File]::WriteAllText((Join-Path $source 'docs/README.md'), '# Docs')
    [IO.File]::WriteAllText((Join-Path $source 'docs/reference/control.md'), 'Control reference')
    foreach ($version in @('1.2.1', '1.2.4', '1.2.5', '1.2.7', '1.2.8', '1.2.9', '1.2.11')) {
        [IO.File]::WriteAllText((Join-Path $source "docs/releases/$version.md"), "# Release $version`n`nReviewed [reference](../reference/control.md).")
    }
    [void][IO.Directory]::CreateDirectory((Join-Path $source 'website'))
    [IO.File]::WriteAllText((Join-Path $source 'website/content-manifest.json'), '{"pages":[{"source":"docs/README.md"},{"source":"docs/reference/control.md"}],"assets":[]}')
    [void][IO.Directory]::CreateDirectory((Join-Path $scripts 'tests'))
    [IO.File]::WriteAllText((Join-Path $scripts 'tests/Test-DocumentationLinks.ps1'), '')
    [void][IO.Directory]::CreateDirectory((Join-Path $source 'tools'))
    [IO.File]::WriteAllText((Join-Path $source 'tools/check-doc-links.ps1'), '')
    foreach ($helper in @('Download-WorldPop2020.ps1', 'Upload-CloudflareR2.ps1', 'Publish-WorldPopRelease.ps1', 'validate_worldpop_tiff.py', 'import-lidar-state-catalog.py')) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot "../../../tools/$helper") -Destination (Join-Path $source 'tools')
    }
    foreach ($name in @('README.md', 'LICENSE', 'THIRD_PARTY_NOTICES.md', 'CONTRIBUTING.md', 'SECURITY.md',
            'resources/sources/lidar_sources.json', 'resources/sources/lidar_sources.schema.json',
            'resources/sources/us-lidar-dsm-sources-by-state.json', 'example-seattlenet.yaml')) {
        $destination = Join-Path $source $name
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $destination))
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot "../../../$name") -Destination $destination
    }
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot '../../../example-rm-imports') -Destination $source -Recurse
    [void][IO.Directory]::CreateDirectory((Join-Path $source 'src'))
    [IO.File]::WriteAllText((Join-Path $source 'src/main.rs'), 'fn main() {}')
    [IO.File]::WriteAllText((Join-Path $source 'Cargo.toml'), '[package]')
    [IO.File]::WriteAllText((Join-Path $source '.gitignore'), "/target/`n/docs/terrain_config.json`n")
    & $publisher -Tag v1.2.0 -SkipPublish
    Assert-NoPublication
    Assert (@($global:releaseTest_commands | Where-Object { $_[0] -in @('git', 'gh') }).Count -eq 0) 'Rehearsal contacted Git or GitHub.'
    Assert (-not (Test-Path (Join-Path $scratch 'ridgecast-public'))) 'Legacy sibling checkout created.'
    $archivePath = Join-Path $source 'target/package/v1.2.0/RidgeCast-v1.2.0-windows-x64.zip'
    $archive = [IO.Compression.ZipFile]::OpenRead($archivePath)
    try {
        foreach ($name in @('ridgecast.exe', 'ridgecast-mcp.exe', 'ridgecast-cli.exe', 'LICENSE', 'THIRD_PARTY_NOTICES.md', 'example-seattlenet.yaml', 'docs/README.md', 'docs/example-seattlenet.yaml', 'docs/tools/validate_worldpop_tiff.py')) {
            Assert (@($archive.Entries | Where-Object FullName -eq "RidgeCast/$name").Count -eq 1) "Missing packaged file: $name"
        }
    } finally { $archive.Dispose() }
    Assert (((Get-Content "$archivePath.sha256" -Raw) -split '\s+')[0] -eq (Get-FileHash $archivePath).Hash.ToLowerInvariant()) 'Incorrect checksum.'
    & $gitExe init --bare --initial-branch=main $bare
    & $gitExe -C $source init --initial-branch=main
    & $gitExe -C $source config user.name Test
    & $gitExe -C $source config user.email test@example.invalid
    & $gitExe -C $source remote add origin https://github.com/wlockwood/ridgecast.git
    Commit-Fixture 'Baseline source'
    $baseline = (& $gitExe -C $source rev-parse HEAD).Trim()
    & $gitExe -C $source push $bare HEAD:refs/heads/main
    & $gitExe -C $source tag v1.2.0
    [IO.File]::WriteAllText((Join-Path $source 'docs/feature.md'), 'A new feature')
    Commit-Fixture 'feat(map): Source release'
    foreach ($entry in @(@('fix.md', '[fix] Repair'), @('doc.md', 'docs: Clarify'), @('other.md', 'Untyped maintenance'))) {
        [IO.File]::WriteAllText((Join-Path $source "docs/$($entry[0])"), $entry[1])
        Commit-Fixture $entry[1]
    }
    $expectedHead = (& $gitExe -C $source rev-parse HEAD).Trim()
    [IO.File]::WriteAllText((Join-Path $source 'docs/terrain_config.json'), 'Ignored operator configuration')
    Reset-Commands
    $global:releaseTest_failValidation = $true
    Assert-Fails { & $publisher -Tag v1.2.1 } '*failed during release validation*'
    Assert-NoPublication
    Reset-Commands
    & $publisher -Tag v1.2.1 -Prerelease -Title 'Preview release'
    $scans = @($global:releaseTest_commands | Where-Object { $_[0] -eq 'scan' })
    Assert ($scans.Count -eq 1 -and $scans[0][1] -eq $expectedHead -and $scans[0][2] -eq $baseline) 'Scan missed the exact candidate and public baseline.'
    $creates = @($global:releaseTest_commands | Where-Object { $_[0] -eq 'gh' -and $_ -contains 'create' })
    Assert ($creates.Count -eq 1 -and $creates[0] -contains '--prerelease' -and $creates[0] -contains 'Preview release') 'Release options lost.'
    Assert ($creates[0] -contains '--draft') 'The release was published before checking its live tag and upload.'
    Assert ((& $gitExe --git-dir=$bare rev-parse main) -eq $expectedHead) 'Source commit not pushed.'
    Assert ((& $gitExe --git-dir=$bare show main:src/main.rs) -eq 'fn main() {}') 'Remote lacks source.'
    Assert ((& $gitExe -C $source rev-parse HEAD) -eq $expectedHead) 'Publisher committed files.'
    $push = @($global:releaseTest_commands | Where-Object { $_ -contains 'push' })[0]
    Assert ($push -contains "${expectedHead}:refs/heads/main" -and $push -contains '--no-follow-tags' -and $push -notcontains '--force' -and $push -notcontains '--tags') 'Unexpected push scope.'
    Assert ((& $gitExe --git-dir=$bare rev-parse 'v1.2.1^{}') -eq $expectedHead) 'Remote tag does not match the built commit.'
    Assert ($creates[0] -contains '--verify-tag') 'Release did not require the pushed tag.'
    $notes = Get-Content -LiteralPath $creates[0][$creates[0].IndexOf('--notes-file') + 1] -Raw
    Assert ($notes -match "Commit: $expectedHead" -and $notes -match 'Reviewed \[reference\]' -and $notes -notmatch 'Untyped maintenance|Source release') 'Release notes did not come from the reviewed document.'
    $customNotes = Join-Path $scratch 'notes.md'
    [IO.File]::WriteAllText($customNotes, 'Custom highlights')
    & $gitExe -C $source tag -a v1.2.2 -m 'Retain this annotation'
    $annotatedTag = & $gitExe -C $source rev-parse refs/tags/v1.2.2
    Reset-Commands
    $global:releaseTest_version = '1.2.2'
    & $publisher -Tag v1.2.2 -NotesFile $customNotes
    Assert (@($global:releaseTest_commands | Where-Object { $_[0] -eq 'scan-notes' -and $_[1] -eq 'v1.2.2' }).Count -eq 1) 'Custom notes were not scanned.'
    Assert ((& $gitExe --git-dir=$bare rev-parse refs/tags/v1.2.2) -eq $annotatedTag) 'Local tag annotation was lost.'
    Assert ((Get-Content (Join-Path $source 'target/package/v1.2.2/release-notes.md') -Raw).StartsWith('Custom highlights')) 'Custom notes lost.'
    Reset-Commands
    $global:releaseTest_version = '1.2.10'
    Assert-Fails { & $publisher -Tag v1.2.10 } '*versioned release notes*'
    Assert-NoPublication
    Reset-Commands
    & $gitExe -C $source switch -c arbitrary-new-branch
    Assert-Fails { & $publisher -Tag v1.2.3 } '*main*'
    Assert-NoPublication
    & $gitExe -C $source switch main
    [IO.File]::WriteAllText((Join-Path $source 'untracked.rs'), '// uncommitted')
    Assert-Fails { & $publisher -Tag v1.2.3 } '*uncommitted*'
    Assert-NoPublication
    Remove-Item -LiteralPath (Join-Path $source 'untracked.rs')
    Add-Content (Join-Path $source 'src/main.rs') '// staged change'
    & $gitExe -C $source add src/main.rs
    Assert-Fails { & $publisher -Tag v1.2.3 } '*uncommitted*'
    Assert-NoPublication
    & $gitExe -C $source restore --staged --worktree src/main.rs
    Reset-Commands
    & $gitExe -C $source config --add remote.origin.pushurl https://github.com/example/wrong.git
    Assert-Fails { & $publisher -Tag v1.2.3 } '*origin*'
    Assert-NoPublication
    & $gitExe -C $source config --unset-all remote.origin.pushurl
    & $gitExe --git-dir=$bare tag v1.2.3 main
    Assert-Fails { & $publisher -Tag v1.2.3 } '*tag*already exists*'
    Assert-NoPublication
    & $gitExe --git-dir=$bare tag -d v1.2.3
    & $gitExe -C $source tag v1.2.3 v1.2.0
    Assert-Fails { & $publisher -Tag v1.2.3 } '*tag*HEAD*'
    Assert-NoPublication
    & $gitExe -C $source tag -d v1.2.3
    Reset-Commands
    $global:releaseTest_version = '1.2.4'
    $global:releaseTest_dirtyBuild = $true
    Assert-Fails { & $publisher -Tag v1.2.4 } '*uncommitted*'
    Assert-NoPublication
    & $gitExe -C $source restore src/main.rs
    Reset-Commands
    $global:releaseTest_version = '1.2.8'
    $global:releaseTest_buildAction = { & $gitExe -C $source commit --allow-empty -m 'Concurrent source commit' | Out-Null }
    Assert-Fails { & $publisher -Tag v1.2.8 } '*HEAD or branch changed*'
    Assert-NoPublication
    & $gitExe -C $source update-ref refs/heads/main $expectedHead
    Reset-Commands
    $global:releaseTest_version = '1.2.9'
    & $gitExe -C $source tag -a v1.2.9 -m 'Initial annotation'
    $global:releaseTest_buildAction = { & $gitExe -C $source tag -f -a v1.2.9 -m 'Concurrent annotation' | Out-Null }
    Assert-Fails { & $publisher -Tag v1.2.9 } '*tag changed*'
    Assert-NoPublication
    & $gitExe -C $source tag -d v1.2.9
    Reset-Commands
    $global:releaseTest_version = '1.2.5'
    $global:releaseTest_failPush = $true
    Assert-Fails { & $publisher -Tag v1.2.5 } '*Command failed*push*'
    Assert (@($global:releaseTest_commands | Where-Object { $_[0] -eq 'gh' -and $_ -contains 'create' }).Count -eq 0) 'Failed push created release.'
    Assert (Test-Path (Join-Path $source 'target/package/v1.2.5/RidgeCast/ridgecast.exe')) 'Failed push deleted package.'
    Reset-Commands
    $docsCommit = 'Legacy public docs' | & $gitExe -C $source commit-tree 'HEAD:docs'
    & $gitExe --git-dir=$bare fetch $source $docsCommit
    & $gitExe --git-dir=$bare update-ref refs/heads/main $docsCommit
    Assert-Fails { & $publisher -Tag v1.2.6 } '*fast-forward*'
    Assert-NoPublication
    $treeBefore = & $gitExe -C $source rev-parse 'HEAD^{tree}'
    & $gitExe -C $source merge --allow-unrelated-histories -s ours --no-edit $docsCommit
    Assert ($LASTEXITCODE -eq 0) 'History join failed.'
    Assert ((& $gitExe -C $source rev-parse 'HEAD^{tree}') -eq $treeBefore) 'History join changed source tree.'
    Reset-Commands
    Assert-Fails { & $publisher -Tag v1.2.7 } '*first source release*sole parent*'
    Assert-NoPublication
    $snapshot = 'Reviewed source snapshot' | & $gitExe -C $source commit-tree $treeBefore -p $docsCommit
    & $gitExe -C $source update-ref refs/heads/main $snapshot
    Reset-Commands
    $global:releaseTest_version = '1.2.7'
    & $publisher -Tag v1.2.7
    & $gitExe --git-dir=$bare merge-base --is-ancestor $docsCommit main
    Assert ($LASTEXITCODE -eq 0) 'Public history lost.'
    Reset-Commands
    $global:releaseTest_version = '1.2.11'
    $global:releaseTest_changeTagOnDraft = $true
    Assert-Fails { & $publisher -Tag v1.2.11 } '*live release tag changed*'
    Assert (@($global:releaseTest_commands | Where-Object { $_[0] -eq 'gh' -and $_ -contains 'edit' }).Count -eq 0) 'A draft under a moved tag was published.'
    Reset-Commands
    Assert-Fails { & $publisher -Tag v1.2.0 -SkipPublish } '*already exists*'
    Assert-NoPublication
    Write-Host 'PASS: source history, release identity, rehearsal, origin/dirty/tag guards, retained assets, failed pushes.'
}
finally {
    $tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    Assert ($scratch.StartsWith($tempRoot, [StringComparison]::OrdinalIgnoreCase)) 'Unsafe cleanup path.'
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
