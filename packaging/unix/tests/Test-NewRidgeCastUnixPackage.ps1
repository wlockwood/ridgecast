# Run with: pwsh -NoProfile -File packaging/unix/tests/Test-NewRidgeCastUnixPackage.ps1
# Runs the real packaging script against this checkout with stand-in executables, then
# unpacks the archive the way a user would and checks what they would find.
#requires -Version 7.2
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$script = Join-Path $PSScriptRoot '../New-RidgeCastUnixPackage.ps1'
$scratch = Join-Path ([IO.Path]::GetTempPath()) ('ridgecast-unix-package-test-' + [guid]::NewGuid().ToString('N'))

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}
function Assert-Fails([scriptblock]$Action, [string]$Pattern) {
    try { & $Action }
    catch { Assert ($_.Exception.Message -like $Pattern) "Unexpected failure: $_"; return }
    throw "Expected failure matching: $Pattern"
}

try {
    [void](New-Item -ItemType Directory -Path $scratch)
    $application = Join-Path $scratch 'ridgecast-built'
    $cli = Join-Path $scratch 'ridgecast-cli-built'
    [IO.File]::WriteAllText($cli, "cli`n")
    $mcp = Join-Path $scratch 'ridgecast-mcp-built'
    [IO.File]::WriteAllText($application, "desktop`n")
    [IO.File]::WriteAllText($mcp, "mcp`n")
    $output = Join-Path $scratch 'package'

    & $script -Platform linux-x64 -ApplicationExecutable $application -CliExecutable $cli -McpExecutable $mcp `
        -OutputDirectory $output -Version 1.2.3 | Out-Null

    $archive = Join-Path $output 'RidgeCast-1.2.3-linux-x64.tar.gz'
    Assert (Test-Path -LiteralPath $archive -PathType Leaf) 'The archive was not written.'
    Assert (Test-Path -LiteralPath "$archive.sha256" -PathType Leaf) 'The checksum file was not written.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $output 'stage'))) 'Staging was left behind.'

    # The checksum file is "<hash>  <name>" and must match the archive.
    $line = (Get-Content -LiteralPath "$archive.sha256" -Raw).Trim()
    Assert ($line -match '^([0-9a-f]{64})  (RidgeCast-1\.2\.3-linux-x64\.tar\.gz)$') "Malformed checksum line: $line"
    Assert ($Matches[1] -ceq (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()) 'The checksum does not match the archive.'

    # Everything sits under one RidgeCast/ directory, so extracting never scatters files.
    $extract = Join-Path $scratch 'extract'
    [void](New-Item -ItemType Directory -Path $extract)
    Push-Location -LiteralPath $output
    try { & tar -xzf 'RidgeCast-1.2.3-linux-x64.tar.gz' -C '../extract' }
    finally { Pop-Location }
    Assert ($LASTEXITCODE -eq 0) 'The archive could not be extracted.'
    Assert (@(Get-ChildItem -LiteralPath $extract -Force).Count -eq 1) 'The archive does not have a single top-level directory.'
    $root = Join-Path $extract 'RidgeCast'
    foreach ($file in @('ridgecast', 'ridgecast-mcp', 'ridgecast-cli', 'example-seattlenet.yaml', 'LICENSE', 'README.md', 'THIRD_PARTY_NOTICES.md', 'docs/README.md')) {
        Assert (Test-Path -LiteralPath (Join-Path $root $file) -PathType Leaf) "The package lacks $file."
    }
    Assert ((Get-Content -LiteralPath (Join-Path $root 'ridgecast') -Raw) -ceq "desktop`n") 'The desktop executable was not copied intact.'
    Assert ((Get-Content -LiteralPath (Join-Path $root 'ridgecast-mcp') -Raw) -ceq "mcp`n") 'The MCP executable was not copied intact.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $root 'ridgecast.exe'))) 'The package contains a Windows executable name.'

    Assert ((Get-Content -LiteralPath (Join-Path $root 'ridgecast-cli') -Raw) -ceq "cli`n") 'The CLI executable was not copied intact.'
    Assert (@(Get-ChildItem -LiteralPath $output -Directory -Filter 'stage-*').Count -eq 0) 'Temporary directory left behind.'

    # Same exclusions as the Windows package: no source, no internal work plans.
    $rust = @(Get-ChildItem -LiteralPath $root -Recurse -File -Filter '*.rs')
    if ($rust.Count) { throw "The package contains Rust source: $($rust[0].FullName)" }
    Assert (-not (Test-Path -LiteralPath (Join-Path $root 'docs/development'))) 'The package contains internal work plans.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $root 'docs/superpowers'))) 'The package contains the internal roadmap.'
    Assert (-not (Get-ChildItem -LiteralPath $root -Recurse -File -Filter 'ridgecast-pugetmesh-prototype.json')) 'The package contains a private recording.'

    # The README refers to docs/ for the files that ship inside it.
    $readme = Get-Content -LiteralPath (Join-Path $root 'README.md') -Raw -Encoding utf8
    Assert ($readme -notmatch '\]\(<?(CONTRIBUTING|SECURITY)\.md') 'The README still links CONTRIBUTING/SECURITY outside docs/.'

    if (-not $IsWindows) {
        $mode = (Get-Item -LiteralPath (Join-Path $root 'ridgecast-cli')).UnixFileMode
        Assert ($mode.HasFlag([IO.UnixFileMode]::UserExecute)) 'The CLI executable lost its execute bit.'
        $mode = (Get-Item -LiteralPath (Join-Path $root 'ridgecast')).UnixFileMode
        Assert ($mode.HasFlag([IO.UnixFileMode]::UserExecute)) 'The desktop executable lost its execute bit.'
        $mode = (Get-Item -LiteralPath (Join-Path $root 'ridgecast-mcp')).UnixFileMode
        Assert ($mode.HasFlag([IO.UnixFileMode]::UserExecute)) 'The MCP executable lost its execute bit.'
    }

    # The default version comes from Cargo.toml, and the platform names the archive.
    $cargo = Get-Content -LiteralPath (Join-Path $PSScriptRoot '../../../Cargo.toml') -Raw
    $expected = [regex]::Match($cargo, '(?ms)^\[package\].*?^version\s*=\s*"([^"]+)"').Groups[1].Value
    $second = Join-Path $scratch 'second'
    & $script -Platform macos-arm64 -ApplicationExecutable $application -CliExecutable $cli -McpExecutable $mcp `
        -OutputDirectory $second | Out-Null
    Assert (Test-Path -LiteralPath (Join-Path $second "RidgeCast-$expected-macos-arm64.tar.gz")) 'The default version or platform name was wrong.'

    # Refusals: a missing executable, identical executables, a bad version and a platform typo.
    Assert-Fails { & $script -Platform linux-x64 -ApplicationExecutable (Join-Path $scratch 'missing') -CliExecutable $cli -McpExecutable $mcp -OutputDirectory (Join-Path $scratch 'x1') } '*does not exist*'
    Assert-Fails { & $script -Platform linux-x64 -ApplicationExecutable $application -CliExecutable $cli -McpExecutable $application -OutputDirectory (Join-Path $scratch 'x2') } '*different files*'
    Assert-Fails { & $script -Platform linux-x64 -ApplicationExecutable $application -CliExecutable $cli -McpExecutable $mcp -OutputDirectory (Join-Path $scratch 'x3') -Version 'one.two' } '*Invalid package version*'
    Assert-Fails { & $script -Platform windows-x64 -ApplicationExecutable $application -CliExecutable $cli -McpExecutable $mcp -OutputDirectory (Join-Path $scratch 'x4') } '*windows-x64*'

    Write-Host 'Unix package script tests passed.'
}
finally {
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
