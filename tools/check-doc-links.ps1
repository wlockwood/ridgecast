[CmdletBinding(DefaultParameterSetName = 'Checkout')]
param(
    [Parameter(ParameterSetName = 'Checkout')]
    [string]$RepositoryRoot = (Split-Path -Parent $PSScriptRoot),

    [Parameter(Mandatory, ParameterSetName = 'Staged')]
    [string]$StagedRoot
)

$ErrorActionPreference = 'Stop'
$staged = $PSCmdlet.ParameterSetName -eq 'Staged'
if ($staged) {
    $repository = [IO.Path]::GetFullPath($StagedRoot)
    $inputs = @(Get-ChildItem -LiteralPath $repository -Recurse -File -Filter '*.md' |
        ForEach-Object { $_.FullName })
    if ($inputs.Count -eq 0) { throw "No staged Markdown files found in '$repository'." }
} else {
    $repository = [IO.Path]::GetFullPath($RepositoryRoot)
    $inputs = @(
        (Join-Path $repository 'README.md'),
        (Join-Path $repository 'CONTRIBUTING.md'),
        (Join-Path $repository 'SECURITY.md')
    )
    $inputs += Get-ChildItem -LiteralPath (Join-Path $repository 'docs') -Recurse -File -Filter '*.md' |
        ForEach-Object { $_.FullName }
}

$failures = [System.Collections.Generic.List[string]]::new()
$linkPattern = '!?' + '\[[^\]]*\]\((?<target>[^)]+)\)'
if ($staged) { $linkPattern += '|<img\b[^>]*\bsrc="(?<target>[^"]+)"' }

foreach ($document in $inputs) {
    $lineNumber = 0
    foreach ($line in Get-Content -LiteralPath $document) {
        $lineNumber++
        foreach ($match in [regex]::Matches($line, $linkPattern)) {
            $target = $match.Groups['target'].Value.Trim()
            if ($target.StartsWith('<') -and $target.EndsWith('>')) {
                $target = $target.Substring(1, $target.Length - 2)
            }

            if ($target -match '^(https?://|mailto:)' -or $target.StartsWith('#')) {
                continue
            }

            $pathPart = ($target -split '#', 2)[0]
            if ([string]::IsNullOrWhiteSpace($pathPart)) {
                continue
            }

            $decoded = [System.Uri]::UnescapeDataString($pathPart)
            if ([System.IO.Path]::IsPathRooted($decoded)) {
                $resolved = Join-Path $repository $decoded.TrimStart('/', '\')
            } else {
                $resolved = Join-Path (Split-Path -Parent $document) $decoded
            }

            $relativeTarget = [IO.Path]::GetRelativePath($repository, $resolved)
            $escapesArchive = $staged -and ($relativeTarget -eq '..' -or $relativeTarget -match '^\.\.[/\\]' -or [IO.Path]::IsPathRooted($relativeTarget))
            if ($escapesArchive -or -not (Test-Path -LiteralPath $resolved)) {
                $relativeDocument = [IO.Path]::GetRelativePath($repository, $document)
                $failures.Add("${relativeDocument}:${lineNumber}: missing local link target '$target'")
            }
        }
    }
}

if (-not $staged) {
    $docsRoot = Join-Path $repository 'docs'
    $documentationHome = Join-Path $docsRoot 'README.md'
    $homeText = Get-Content -LiteralPath $documentationHome -Raw
    foreach ($section in @('tutorials', 'how-to', 'reference')) {
        $sectionRoot = Join-Path $docsRoot $section
        foreach ($page in Get-ChildItem -LiteralPath $sectionRoot -File -Filter '*.md') {
            $relativePage = [IO.Path]::GetRelativePath($docsRoot, $page.FullName).Replace('\', '/')
            $linkPatternForPage = '\(' + [regex]::Escape($relativePage) + '(?:#[^)]+)?\)'
            if ($homeText -notmatch $linkPatternForPage) {
                $failures.Add("docs/README.md: missing navigation link to '$relativePage'")
            }
        }
    }
}

if ($failures.Count -gt 0) {
    $failures | ForEach-Object { Write-Error $_ -ErrorAction Continue }
    exit 1
}

Write-Output "Checked local links in $($inputs.Count) Markdown files."
