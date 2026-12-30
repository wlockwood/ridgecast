#requires -Version 7.2
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$scripts = Split-Path -Parent $PSScriptRoot
$scratch = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) (
    'ridgecast-publication-test-' + [guid]::NewGuid()))).FullName
$oldGitAuthor = $env:GIT_AUTHOR_NAME, $env:GIT_AUTHOR_EMAIL
$oldGitCommitter = $env:GIT_COMMITTER_NAME, $env:GIT_COMMITTER_EMAIL

function Git-Checked {
    $output = & git @args
    if ($LASTEXITCODE -ne 0) { throw 'Git fixture command failed.' }
    $output
}

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}

function Expect-Failure([scriptblock]$Operation, [string]$Expected) {
    try { & $Operation } catch {
        if ($_.Exception.Message -like "*$Expected*") { return }
        throw
    }
    throw "Expected failure: $Expected"
}

function Assert-SafeSnapshot([string[]]$Paths, [string]$Workflow) {
    $lostUnixJob = 'packaging/unix/New-RidgeCastUnixPackage.ps1' -cnotin $Paths -or
        'packaging/unix/tests/Test-NewRidgeCastUnixPackage.ps1' -cnotin $Paths -or
        $Workflow -cnotmatch '(?m)^  package-linux:\s*$' -or $Workflow -cnotmatch '(?m)^  package-macos:\s*$'
    $containsPrivateFixture = @($Paths -match '(^|/)ridgecast-pugetmesh-prototype\.json$').Count -gt 0
    if ($lostUnixJob -or $containsPrivateFixture) { throw "Unsafe snapshot" }
}

try {
    $env:GIT_AUTHOR_NAME = $env:GIT_COMMITTER_NAME = 'RidgeCast fixture'
    $env:GIT_AUTHOR_EMAIL = $env:GIT_COMMITTER_EMAIL = 'fixture@example.invalid'
    $public = Join-Path $scratch 'public'
    Git-Checked init -q -b main $public
    Set-Content -LiteralPath (Join-Path $public 'old-doc.md') 'Preserved in public history'
    $oldPlans = (New-Item -Type Directory (Join-Path $public 'docs/superpowers') -Force).FullName
    Set-Content -LiteralPath (Join-Path $oldPlans 'old-plan.md') 'Old public plan'
    $unix = 'packaging/unix/New-RidgeCastUnixPackage.ps1'
    $prototype = 'ridgecast-pugetmesh-prototype.json'
    $root = (Resolve-Path (Join-Path $scripts '../..')).Path
    [void](New-Item -Type Directory (Join-Path $public 'packaging/unix/tests') -Force)
    foreach ($path in $unix, 'packaging/unix/tests/Test-NewRidgeCastUnixPackage.ps1') {
        Copy-Item -LiteralPath (Join-Path $root $path) -Destination (Join-Path $public $path)
    }
    Git-Checked -C $public add .
    Git-Checked -C $public commit -qm 'Public docs'
    $base = Git-Checked -C $public rev-parse HEAD
    Git-Checked -C $public tag v0.4.0

    $private = Join-Path $scratch 'private'
    Git-Checked init -q -b main $private
    $privateScripts = (New-Item -Type Directory (Join-Path $private 'packaging/windows') -Force).FullName
    foreach ($name in @('New-RidgeCastPublicSourceSnapshot.ps1', 'Test-RidgeCastPublicationAncestry.ps1',
        'Test-RidgeCastReleaseSecrets.ps1', 'gitleaks.toml')) {
        Copy-Item -LiteralPath (Join-Path $scripts $name) -Destination $privateScripts
    }
    $sourceDir = (New-Item -Type Directory (Join-Path $private 'src')).FullName
    $notesDir = (New-Item -Type Directory (Join-Path $private 'docs/development') -Force).FullName
    $privateDocs = (New-Item -Type Directory (Join-Path $private 'docs/private') -Force).FullName
    $roadmap = (New-Item -Type Directory (Join-Path $private 'docs/superpowers/specs') -Force).FullName
    $production = 'trailer/working-notes.md'
    [void](New-Item -Type Directory (Join-Path $private 'trailer'))
    Set-Content -LiteralPath (Join-Path $private $production) 'Local production fixture'
    Set-Content -LiteralPath (Join-Path $roadmap 'roadmap.md') 'Internal roadmap'
    Set-Content -LiteralPath (Join-Path $private $prototype) '{"synthetic":true}'
    Copy-Item -LiteralPath (Join-Path $public 'packaging/unix') -Destination (Join-Path $private 'packaging/unix') -Recurse
    $workflows = (New-Item -Type Directory (Join-Path $private '.github/workflows') -Force).FullName
    Copy-Item -LiteralPath (Join-Path $root '.github/workflows/ci.yml') -Destination $workflows
    $workflow = Get-Content -LiteralPath (Join-Path $workflows 'ci.yml') -Raw
    $publicPaths = @(Git-Checked -C $public ls-tree -r --name-only HEAD)
    Expect-Failure { Assert-SafeSnapshot ($publicPaths -cne $unix) $workflow } 'Unsafe snapshot'
    Expect-Failure { Assert-SafeSnapshot ($publicPaths + $prototype) $workflow } 'Unsafe snapshot'
    $review = Join-Path $privateScripts 'public-path-dispositions.tsv'
    $decisions = @(
        "$(Git-Checked -C $public rev-parse 'HEAD:old-doc.md')`told-doc.md`tREADME.md"
        "$(Git-Checked -C $public rev-parse 'HEAD:docs/superpowers/old-plan.md')`tdocs/superpowers/old-plan.md`tDELETE"
    )
    Copy-Item -LiteralPath (Join-Path $public 'old-doc.md') -Destination (Join-Path $private 'README.md')
    Set-Content -LiteralPath $review $decisions
    Set-Content -LiteralPath (Join-Path $private 'Cargo.toml') '[package]'
    Set-Content -LiteralPath (Join-Path $sourceDir 'main.rs') 'fn main() {}'
    Set-Content -LiteralPath (Join-Path $notesDir 'internal.md') 'Internal development record'
    Set-Content -LiteralPath (Join-Path $privateDocs 'internal.md') 'Private documentation fixture'
    Git-Checked -C $private add .
    Git-Checked -C $private rm -q --cached $unix
    Git-Checked -C $private commit -qm 'Omit a contribution from the public tree'
    $snapshotScript = Join-Path $privateScripts 'New-RidgeCastPublicSourceSnapshot.ps1'
    $lost = Join-Path $scratch 'lost'
    Expect-Failure { & $snapshotScript -Destination $lost -PublicRepository $public } "Unreviewed public deletion: $unix"
    Assert ((Git-Checked -C $lost rev-parse HEAD) -ceq $base) 'The unsafe snapshot was committed.'
    Add-Content -LiteralPath $review "$('0' * 40)`t$unix`tDELETE"
    Git-Checked -C $private add $review
    Git-Checked -C $private commit -qm 'Review an obsolete blob'
    Expect-Failure {
        & $snapshotScript -Destination (Join-Path $scratch 'stale') -PublicRepository $public
    } "Unreviewed public deletion: $unix"
    Set-Content -LiteralPath $review $decisions
    Add-Content -LiteralPath $review "$(Git-Checked -C $public rev-parse "HEAD:$unix")`t$unix`tmissing.ps1"
    Git-Checked -C $private add $review
    Git-Checked -C $private commit -qm 'Claim a move with no replacement'
    Expect-Failure {
        & $snapshotScript -Destination (Join-Path $scratch 'missing') -PublicRepository $public
    } "Unreviewed public deletion: $unix"
    Set-Content -LiteralPath $review $decisions
    Git-Checked -C $private add $unix $review
    Git-Checked -C $private commit -qm 'Private source'
    $privateTip = Git-Checked -C $private rev-parse HEAD
    Set-Content -LiteralPath (Join-Path $private 'untracked.txt') 'Working directory content'

    $infoAttributes = Join-Path $private '.git/info/attributes'
    Set-Content -LiteralPath $infoAttributes 'src/main.rs export-ignore'
    $filtered = Join-Path $scratch 'filtered'
    Expect-Failure {
        & (Join-Path $privateScripts 'New-RidgeCastPublicSourceSnapshot.ps1') -Destination $filtered -PublicRepository $public
    } 'differs from the selected committed source files'
    Assert ((Git-Checked -C $filtered rev-parse HEAD) -ceq $base) 'A filtered source commit was created.'
    Remove-Item -LiteralPath $infoAttributes

    $candidate = Join-Path $scratch 'candidate'
    & (Join-Path $privateScripts 'New-RidgeCastPublicSourceSnapshot.ps1') -Destination $candidate -PublicRepository $public
    $first = Git-Checked -C $candidate rev-parse HEAD
    $paths = @(Git-Checked -C $candidate ls-tree -r --name-only $first)
    Assert-SafeSnapshot $paths ((Git-Checked -C $candidate show "${first}:.github/workflows/ci.yml") -join "`n")
    $expected = @('.github/workflows/ci.yml', 'Cargo.toml', 'README.md', 'src/main.rs', $unix,
        'packaging/unix/tests/Test-NewRidgeCastUnixPackage.ps1', 'packaging/windows/public-path-dispositions.tsv',
        'packaging/windows/New-RidgeCastPublicSourceSnapshot.ps1', 'packaging/windows/Test-RidgeCastPublicationAncestry.ps1',
        'packaging/windows/Test-RidgeCastReleaseSecrets.ps1', 'packaging/windows/gitleaks.toml')
    Assert (-not (Compare-Object $paths $expected -CaseSensitive)) 'Unexpected committed snapshot inventory.'
    $guard = Join-Path $candidate 'packaging/windows/Test-RidgeCastPublicationAncestry.ps1'
    $scan = Join-Path $candidate 'packaging/windows/Test-RidgeCastReleaseSecrets.ps1'
    Assert ((Git-Checked -C $candidate show -s --format=%P HEAD) -ceq $base) 'Wrong public parent.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $candidate 'docs/development'))) 'Internal plans were exported.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $candidate 'docs/private'))) 'Private documentation was exported.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $candidate 'trailer'))) 'Local production files were exported.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $candidate 'untracked.txt'))) 'A working tree file was exported.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $candidate 'old-doc.md'))) 'Obsolete public tree content remained at the tip.'
    $nextCandidate = Join-Path $scratch 'next-candidate'
    & (Join-Path $privateScripts 'New-RidgeCastPublicSourceSnapshot.ps1') -Destination $nextCandidate -PublicRepository $candidate
    $next = Git-Checked -C $nextCandidate rev-parse HEAD
    Assert ((Git-Checked -C $nextCandidate show -s --format=%P $next) -ceq $first) 'Repeated snapshot did not use the public tip as its sole parent.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $nextCandidate 'docs/private'))) 'Repeated snapshot exported private documentation.'
    Assert ((Git-Checked -C $public rev-parse 'v0.4.0^{commit}') -ceq $base) 'The original release tag moved.'
    & git -C $candidate cat-file -e "$privateTip^{commit}" 2>$null
    Assert ($LASTEXITCODE -ne 0) 'The private commit object entered the candidate checkout.'

    Git-Checked -C $candidate commit --allow-empty -qm 'Second candidate commit'
    $second = Git-Checked -C $candidate rev-parse HEAD
    Expect-Failure { & $guard -PublicCommit $base -SourceCommit $second } 'sole parent'
    & $guard -PublicCommit $first -SourceCommit $second
    $tree = Git-Checked -C $candidate rev-parse 'HEAD^{tree}'
    $unrelated = Git-Checked -C $candidate commit-tree $tree -m 'Unrelated history'
    $merge = Git-Checked -C $candidate commit-tree $tree -p $second -p $unrelated -m 'Unsafe history merge'
    Expect-Failure { & $guard -PublicCommit $base -SourceCommit $merge } 'sole parent'
    Expect-Failure { & $guard -PublicCommit $first -SourceCommit $merge } 'unrelated Git history'

    Set-Content -LiteralPath (Join-Path $candidate $prototype) '{"synthetic":true}'
    Git-Checked -C $candidate add $prototype
    Git-Checked -C $candidate commit -qm 'Attempt to stage a private recording'
    Expect-Failure { & $scan -Commit (Git-Checked -C $candidate rev-parse HEAD) } 'Release path policy'
    Git-Checked -C $candidate rm -q $prototype
    Git-Checked -C $candidate commit -qm 'Remove private fixture'

    [void](New-Item -Type Directory (Join-Path $candidate 'trailer'))
    Copy-Item -LiteralPath (Join-Path $private $production) -Destination (Join-Path $candidate $production)
    Git-Checked -C $candidate add --force $production
    Git-Checked -C $candidate commit -qm 'Add a local production file'
    Expect-Failure { & $scan -Commit (Git-Checked -C $candidate rev-parse HEAD) } 'Release path policy'
    Git-Checked -C $candidate rm -q $production
    Git-Checked -C $candidate commit -qm 'Remove local production fixture'
    $scanBase = Git-Checked -C $candidate rev-parse HEAD

    # A format-valid but synthetic token, assembled to keep fixtures scannable.
    $exampleToken = 'ghp_' + 'A1b2Cd3Ef4Gh5Ij6Kl7Mn8Op9Qr0St1Uv2Wx'
    $fixture = Join-Path $candidate 'sample.txt'
    Set-Content -LiteralPath $fixture "GITHUB_TOKEN=$exampleToken"
    Git-Checked -C $candidate add sample.txt
    Git-Checked -C $candidate commit -qm 'Add a fixture token'
    $bad = Git-Checked -C $candidate rev-parse HEAD
    Expect-Failure { & $scan -Commit $bad } 'in the committed source'

    Git-Checked -C $candidate rm -q sample.txt
    Git-Checked -C $candidate commit -qm 'Remove the fixture token from the tip'
    $clean = Git-Checked -C $candidate rev-parse HEAD
    Expect-Failure { & $scan -Commit $clean -PublicCommit $scanBase } 'in newly published history'
    Git-Checked -C $candidate tag -a v1.2.3 -m "GITHUB_TOKEN=$exampleToken"
    Expect-Failure { & $scan -Commit $clean -Tag v1.2.3 } 'in commit and release tag metadata'
    Git-Checked -C $candidate -c advice.nestedTag=false tag -a v1.2.4 v1.2.3 -m 'Outer annotation'
    Expect-Failure { & $scan -Commit $clean -Tag v1.2.4 } 'directly target a commit'

    $nested = (New-Item -Type Directory (Join-Path $candidate 'nested')).FullName
    Set-Content -LiteralPath (Join-Path $nested 'fixture.txt') "GITHUB_TOKEN=$exampleToken"
    Compress-Archive -Path (Join-Path $nested 'fixture.txt') -DestinationPath (Join-Path $nested 'test.zip')
    Git-Checked -C $candidate add --force nested/test.zip
    Git-Checked -C $candidate commit -qm 'Add an archived fixture token'
    Git-Checked -C $candidate rm -q nested/test.zip
    Git-Checked -C $candidate commit -qm 'Remove the archive from the tip'
    $afterArchive = Git-Checked -C $candidate rev-parse HEAD
    Expect-Failure { & $scan -Commit $afterArchive -PublicCommit $clean } 'in newly published history'
    Git-Checked -C $candidate commit --allow-empty -qm "GITHUB_TOKEN=$exampleToken"
    $badMessage = Git-Checked -C $candidate rev-parse HEAD
    Expect-Failure { & $scan -Commit $badMessage -PublicCommit $afterArchive } 'in commit and release tag metadata'

    $notes = Join-Path $scratch 'private-notes.md'
    $fixtureKey = [guid]::NewGuid().ToString('N')
    $fixtureVariable = 'R2_' + 'ACCESS_KEY_ID'
    Set-Content -LiteralPath $notes ('config.get("{0}", "{1}")' -f $fixtureVariable, $fixtureKey)
    Expect-Failure { & $scan -Commit $clean -AdditionalFile $notes } 'in the additional release file'

    Set-Content -LiteralPath (Join-Path $candidate '.env') 'harmless path policy fixture'
    Git-Checked -C $candidate add --force .env
    Git-Checked -C $candidate commit -qm 'Add a local-only file'
    Expect-Failure { & $scan -Commit (Git-Checked -C $candidate rev-parse HEAD) } 'Release path policy'
    Write-Host 'Source publication fixtures passed.'
} finally {
    $env:GIT_AUTHOR_NAME, $env:GIT_AUTHOR_EMAIL = $oldGitAuthor
    $env:GIT_COMMITTER_NAME, $env:GIT_COMMITTER_EMAIL = $oldGitCommitter
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
