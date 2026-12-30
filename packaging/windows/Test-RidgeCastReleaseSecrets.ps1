#requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$Commit,
    [ValidatePattern('^[0-9a-f]{40}$')][string]$PublicCommit,
    [ValidatePattern('^v\d+\.\d+\.\d+([-.][0-9A-Za-z.-]+)?$')][string]$Tag,
    [string]$GitleaksPath,
    [string]$AdditionalFile
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path

function Invoke-Git {
    $output = & git --no-replace-objects -C $repo @args
    if ($LASTEXITCODE -ne 0) { throw "Git failed during release scanning ($($args[0]))." }
    $output
}

function Assert-PublicPaths([string[]]$Paths) {
    $blocked = '^(?:target|amateur|networks|output|trailer|worldpop_tiles|chatgpt-tunnel-client|\.(?:feature-work|review|superpowers)|docs/(?:development|superpowers|private))(?:/|$)' +
        '|(?:^|/)ridgecast-pugetmesh-prototype\.json$' +
        '|^(?:tools/worldpop\.py|docs/review/mcp-limitations\.md|node_sources\.json|links\.csv|ridgecast_export_[^/]+|[^/]+\.zip)$' +
        '|(?:^|/)(?:\.aws|\.ssh)(?:/|$)' +
        '|(?:^|/)(?:network\.(?:json|yaml)|(?:terrain|window)_config\.json|amateur\.sqlite(?:-shm|-wal)?)$' +
        '|(?:^|/)\.env(?:\.(?!example$|sample$)[^/]+)?$' +
        '|\.(?:p12|pfx|pem|pkcs8|key|der|ppk|7z)$'
    $violations = @($Paths | Where-Object { $_.Trim('"') -match $blocked })
    if ($violations.Count) {
        throw "Release path policy blocked $($violations.Count) cache, export, key, or local configuration path(s)."
    }
}

function Get-GitFiles([string]$Tree) {
    foreach ($line in (Invoke-Git -c core.quotePath=false ls-tree -r --full-tree $Tree)) {
        if ($line -cnotmatch '^(?<mode>\d{6}) (?:blob|commit) (?<oid>[0-9a-f]{40})\t(?<path>[^"\x00-\x1f]+)$') {
            throw 'A Git tree entry has an unsupported path or object format.'
        }
        [pscustomobject]@{ Mode = $Matches.mode; Id = $Matches.oid; Path = $Matches.path }
    }
}

function Export-GitFiles([object[]]$Files, [string]$Directory, [switch]$GroupByBlob) {
    [IO.Directory]::CreateDirectory($Directory) | Out-Null
    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = 'git'
    $start.UseShellExecute = $false
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    foreach ($arg in @('--no-replace-objects', '-C', $repo, 'cat-file', '--batch')) {
        $start.ArgumentList.Add($arg)
    }
    $batch = [Diagnostics.Process]::Start($start)
    try {
        $reader = $batch.StandardOutput.BaseStream
        $batch.StandardInput.NewLine = "`n"
        $buffer = [byte[]]::new(65536)
        foreach ($file in $Files) {
            if ($file.Mode -notin '100644', '100755' -or $file.Path -match '\\|(?:^|/)\.\.?(?:/|$)|:') {
                throw 'Release source contains an unsupported file path, symbolic link, or submodule.'
            }
            $path = $file.Path
            if ($GroupByBlob) { $path = "$($file.Id)/$path" }
            $destination = [IO.Path]::GetFullPath((Join-Path $Directory $path))
            $relative = [IO.Path]::GetRelativePath($Directory, $destination)
            if ([IO.Path]::IsPathRooted($relative) -or $relative -match '^\.\.(?:[/\\]|$)') {
                throw 'A Git path escapes the scan workspace.'
            }
            $batch.StandardInput.WriteLine($file.Id)
            $batch.StandardInput.Flush()
            $header = [Text.StringBuilder]::new()
            while (($byte = $reader.ReadByte()) -ne 10) {
                if ($byte -eq -1 -or $header.Length -gt 80) { throw 'Git did not return a blob header.' }
                [void]$header.Append([char]$byte)
            }
            if ($header.ToString() -cnotmatch "^$($file.Id) blob (\d+)$") {
                throw 'Git did not return the expected blob.'
            }
            $remaining = [long]$Matches[1]
            [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($destination)) | Out-Null
            $output = [IO.File]::Open($destination, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
            try {
                while ($remaining -gt 0) {
                    $read = $reader.Read($buffer, 0, [int][Math]::Min($buffer.Length, $remaining))
                    if ($read -le 0) { throw 'Git returned an incomplete blob.' }
                    $output.Write($buffer, 0, $read)
                    $remaining -= $read
                }
            } finally { $output.Dispose() }
            if ($reader.ReadByte() -ne 10) { throw 'Git returned an incomplete blob delimiter.' }
        }
        $batch.StandardInput.Close()
        $batch.WaitForExit()
        if ($batch.ExitCode -ne 0) { throw 'Git failed while exporting blobs for scanning.' }
    } finally {
        if (-not $batch.HasExited) { $batch.Kill(); $batch.WaitForExit() }
        $batch.Dispose()
    }
}

function Get-Scanner([string]$Scratch) {
    if ($GitleaksPath) { return (Get-Item -LiteralPath $GitleaksPath).FullName }
    $installed = Get-Command gitleaks -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($installed) { return $installed.Source }
    if (-not $IsWindows -or [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
        throw 'Gitleaks 8.30 or newer must be available on PATH for release checks on this platform.'
    }

    $archiveName = 'gitleaks_8.30.1_windows_x64.zip'
    $archive = Join-Path $Scratch $archiveName
    $expected = 'd29144deff3a68aa93ced33dddf84b7fdc26070add4aa0f4513094c8332afc4e'
    Write-Host 'Downloading the checksum-pinned Gitleaks release from GitHub.'
    Invoke-WebRequest -Uri "https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/$archiveName" `
        -TimeoutSec 90 -OutFile $archive
    if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ine $expected) {
        throw 'The Gitleaks download did not match its expected SHA-256.'
    }
    $directory = Join-Path $Scratch 'gitleaks'
    Expand-Archive -LiteralPath $archive -DestinationPath $directory
    Join-Path $directory 'gitleaks.exe'
}

function Invoke-Scan([string]$Scope, [string[]]$Arguments) {
    $report = Join-Path $scratch 'findings.json'
    & $scanner @Arguments --config $config --gitleaks-ignore-path $emptyIgnore `
        --ignore-gitleaks-allow --no-banner --redact=100 --max-archive-depth=2 `
        --exit-code=23 --report-format=json --report-path $report *> $null
    if ($LASTEXITCODE -eq 0) { return }
    if ($LASTEXITCODE -ne 23 -or -not (Test-Path -LiteralPath $report -PathType Leaf)) {
        throw "Gitleaks failed while scanning $Scope. Confirm that Gitleaks 8.30 or newer runs on this platform."
    }
    foreach ($finding in (Get-Content -LiteralPath $report -Raw | ConvertFrom-Json)) {
        $path = $finding.File
        if ([IO.Path]::IsPathRooted($path)) {
            $path = [IO.Path]::GetRelativePath($scratch, $path)
        }
        if ($path -match '^\.\.(?:[/\\]|$)') { $path = '[additional file]' }
        $path = $path -replace '[0-9a-zA-Z_-]{24,}', '[redacted]'
        # Print locations and rule IDs only. Scanner output and match fields stay private.
        Write-Warning ('{0}:{1} [{2}]' -f $path, $finding.StartLine, $finding.RuleID)
    }
    throw "Gitleaks blocked publication after finding credential-like data in $Scope."
}

$scratch = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) (
    'ridgecast-release-secrets-' + [guid]::NewGuid()))).FullName
$previousNoReplace = $env:GIT_NO_REPLACE_OBJECTS
try {
    $env:GIT_NO_REPLACE_OBJECTS = '1'
    $config = Join-Path $PSScriptRoot 'gitleaks.toml'
    $emptyIgnore = (New-Item -ItemType Directory -Path (Join-Path $scratch 'empty-ignore')).FullName
    $metadata = (New-Item -ItemType Directory -Path (Join-Path $scratch 'metadata')).FullName
    $sourceFiles = @(Get-GitFiles $Commit)
    Assert-PublicPaths $sourceFiles.Path
    $scanner = Get-Scanner $scratch
    $pathMetadata = Join-Path $metadata 'paths.txt'
    $sourceFiles.Path | Set-Content -LiteralPath $pathMetadata -Encoding utf8
    Invoke-Scan 'committed filenames' @('dir', $metadata)
    $tree = Join-Path $scratch 'source'
    Export-GitFiles $sourceFiles $tree
    Invoke-Scan 'the committed source' @('dir', $tree)

    $commits = @($Commit)
    if ($PublicCommit) {
        $revisions = "$PublicCommit..$Commit"
        $changedPaths = @(Invoke-Git -c core.quotePath=false log --format= --name-only --no-renames --diff-filter=ACMRT `
            --diff-merges=first-parent $revisions | Where-Object { $_ })
        Assert-PublicPaths $changedPaths
        if ($changedPaths.Count) {
            $changedPaths | Set-Content -LiteralPath $pathMetadata -Encoding utf8
            Invoke-Scan 'newly published filenames' @('dir', $metadata)
        }
        $commits = @(Invoke-Git rev-list $revisions)
        $surplus = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
        foreach ($oid in (Invoke-Git rev-list --objects --no-object-names $revisions)) {
            [void]$surplus.Add($oid)
        }
        $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
        foreach ($file in $sourceFiles) { [void]$seen.Add("$($file.Id):$($file.Path)") }
        $historyFiles = @(foreach ($sha in $commits) {
            foreach ($file in (Get-GitFiles $sha)) {
                if ($surplus.Contains($file.Id) -and $seen.Add("$($file.Id):$($file.Path)")) { $file }
            }
        })
        if ($historyFiles.Count) {
            $history = Join-Path $scratch 'history'
            Export-GitFiles $historyFiles $history -GroupByBlob
            Invoke-Scan 'newly published history' @('dir', $history)
        }
    }
    foreach ($sha in $commits) {
        Invoke-Git cat-file commit $sha | Set-Content -LiteralPath (Join-Path $metadata "$sha.txt") -Encoding utf8
    }
    if ($Tag -and (Invoke-Git for-each-ref '--format=%(objecttype)' "refs/tags/$Tag") -ceq 'tag') {
        $tagObject = @(Invoke-Git cat-file tag "refs/tags/$Tag")
        if ($tagObject.Count -lt 2 -or $tagObject[1] -cne 'type commit') {
            throw 'An annotated release tag must directly target a commit.'
        }
        $tagObject | Set-Content -LiteralPath (Join-Path $metadata 'release-tag.txt') -Encoding utf8
    }
    Remove-Item -LiteralPath $pathMetadata -Force
    if (Get-ChildItem -LiteralPath $metadata -File) {
        Invoke-Scan 'commit and release tag metadata' @('dir', $metadata)
    }
    if ($AdditionalFile) {
        $file = Get-Item -LiteralPath $AdditionalFile
        if ($file.PSIsContainer) { throw 'Additional release content must be a file.' }
        Invoke-Scan 'the additional release file' @('dir', $file.FullName)
    }
    Write-Host "Release secret scan passed for $Commit."
} finally {
    $env:GIT_NO_REPLACE_OBJECTS = $previousNoReplace
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
