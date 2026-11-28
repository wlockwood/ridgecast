#requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$PublicCommit,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$SourceCommit
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
& git --no-replace-objects -C $repo merge-base --is-ancestor $PublicCommit $SourceCommit
if ($LASTEXITCODE -ne 0) {
    throw 'The release must fast-forward live public main. Fetch public main and follow the source transition in packaging/README.md.'
}

$publicSource = @(git --no-replace-objects -C $repo ls-tree --name-only $PublicCommit -- Cargo.toml src)
if ($LASTEXITCODE -ne 0) { throw 'Could not inspect the live public main tree.' }
if ($publicSource -contains 'Cargo.toml' -and $publicSource -contains 'src') {
    $newRoots = @(git --no-replace-objects -C $repo rev-list --max-parents=0 "$PublicCommit..$SourceCommit")
    if ($LASTEXITCODE -ne 0 -or $newRoots.Count) {
        throw 'The release would bring unrelated Git history into public main.'
    }
    return
}

$parents = git --no-replace-objects -C $repo show -s --format=%P $SourceCommit
if ($LASTEXITCODE -ne 0 -or $parents -cne $PublicCommit) {
    throw 'The first source release must be one snapshot commit with live public main as its sole parent. See packaging/README.md.'
}
