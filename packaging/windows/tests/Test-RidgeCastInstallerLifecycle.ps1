[CmdletBinding()]
param([Parameter(Mandatory = $true)][string]$CompilerPath)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$compiler = (Resolve-Path -LiteralPath $CompilerPath).Path
$root = Join-Path ([IO.Path]::GetTempPath()) ('RidgeCast installer lifecycle ' + [guid]::NewGuid())
$identity = 'RidgeCastInstallerTest-' + [guid]::NewGuid().ToString('N')
$menuName = $identity
$protocol = 'ridgecast-installertest-' + [guid]::NewGuid().ToString('N')
$payload = Join-Path $root 'payload'
$installed = Join-Path $root 'application with spaces'
$workspace = Join-Path $root 'user workspace with spaces'
$registryPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\${identity}_is1"
$protocolPath = "HKCU:\Software\Classes\$protocol"
$menu = Join-Path ([Environment]::GetFolderPath('Programs')) $menuName
function Invoke-TestSetup([string]$Executable) {
    $setupProcess = Start-Process -FilePath $Executable -ArgumentList @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART',('/DIR="' + $installed + '"')) -WindowStyle Hidden -Wait -PassThru
    if ($setupProcess.ExitCode -ne 0) { throw "Installer failed: $($setupProcess.ExitCode)" }
}
function Build-TestSetup([string]$Version) {
    foreach ($name in @('ridgecast.exe','ridgecast-mcp.exe', 'ridgecast-cli.exe')) { Set-Content -LiteralPath (Join-Path $payload $name) -Value "$Version $name" }
    & $compiler '/Qp' "/DPayloadRoot=$payload" "/DAppVersion=$Version" "/DNumericVersion=$Version" "/DAppIdentity=$identity" "/DMenuDirectory=$menuName" "/DWorkspaceDirectory=$workspace" "/DProtocolScheme=$protocol" "/O$root" "/Fsetup-$Version" (Join-Path $PSScriptRoot '../RidgeCast.iss') | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Real compiler failed.' }
    Join-Path $root "setup-$Version.exe"
}
New-Item -ItemType Directory -Path (Join-Path $payload 'docs') -Force | Out-Null
try {
    $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Run this lifecycle test from a nonadmin account.' }
    foreach ($name in @('LICENSE','README.md','docs/README.md')) { Set-Content -LiteralPath (Join-Path $payload $name) -Value 'fixture documentation' }
    Invoke-TestSetup (Build-TestSetup '0.1.0')
    if ((Get-ItemProperty -LiteralPath $registryPath).DisplayVersion -ne '0.1.0') { throw 'Per-user uninstall registration is missing/wrong.' }
    $urlProtocol = (Get-Item -LiteralPath $protocolPath).GetValue('URL Protocol')
    $openCommand = (Get-Item -LiteralPath "$protocolPath\shell\open\command").GetValue('')
    if ($null -eq $urlProtocol -or $openCommand -cne ('"' + (Join-Path $installed 'ridgecast.exe') + '" --open-shared-network')) {
        throw 'The per-user URL registration must use the fixed desktop action and omit the URI argument.'
    }
    foreach ($name in @('ridgecast.exe','ridgecast-mcp.exe', 'ridgecast-cli.exe','docs/README.md','installed-layout.json')) {
        if (-not (Test-Path -LiteralPath (Join-Path $installed $name) -PathType Leaf)) { throw "Installed inventory missing $name." }
    }
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut((Join-Path $menu 'RidgeCast.lnk'))
    if ($shortcut.WorkingDirectory -ne $workspace -or $shortcut.TargetPath -ne (Join-Path $installed 'ridgecast.exe')) { throw 'Shortcut workspace/executable is wrong.' }
    Set-Content -LiteralPath (Join-Path $workspace 'network.yaml') -Value 'user authored project'
    Set-Content -LiteralPath (Join-Path $workspace 'preferences.json') -Value 'user preferences'
    New-Item -ItemType Directory -Path (Join-Path $workspace 'cache') | Out-Null
    Set-Content -LiteralPath (Join-Path $workspace 'cache/tile.bin') -Value 'cached terrain'
    $upgraded = Build-TestSetup '0.2.0'
    Invoke-TestSetup $upgraded
    if ((Get-ItemProperty -LiteralPath $registryPath).DisplayVersion -ne '0.2.0') { throw 'Upgrade did not preserve identity/update version.' }
    if ((Get-Content -LiteralPath (Join-Path $installed 'ridgecast-mcp.exe') -Raw).Trim() -ne '0.2.0 ridgecast-mcp.exe') { throw 'Upgrade omitted MCP.' }
    if ((Get-Content -LiteralPath (Join-Path $installed 'ridgecast-cli.exe') -Raw).Trim() -ne '0.2.0 ridgecast-cli.exe') { throw 'Upgrade omitted CLI.' }
    Set-Content -LiteralPath (Join-Path $installed 'ridgecast.exe') -Value 'damaged app'
    Invoke-TestSetup $upgraded
    if ((Get-Content -LiteralPath (Join-Path $installed 'ridgecast.exe') -Raw).Trim() -ne '0.2.0 ridgecast.exe') { throw 'Repair failed.' }
    $uninstallProcess = Start-Process -FilePath (Join-Path $installed 'unins000.exe') -ArgumentList @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART') -WindowStyle Hidden -Wait -PassThru
    if ($uninstallProcess.ExitCode -ne 0) { throw 'Uninstall failed.' }
    if ((Test-Path -LiteralPath $registryPath) -or (Test-Path -LiteralPath $protocolPath) -or (Test-Path -LiteralPath (Join-Path $installed 'ridgecast.exe')) -or (Test-Path -LiteralPath (Join-Path $menu 'RidgeCast.lnk'))) { throw 'Uninstall left registered application files/shortcuts.' }
    foreach ($entry in @(@('network.yaml','user authored project'),@('preferences.json','user preferences'),@('cache/tile.bin','cached terrain'))) {
        if ((Get-Content -LiteralPath (Join-Path $workspace $entry[0]) -Raw).Trim() -ne $entry[1]) { throw "User data changed: $($entry[0])" }
    }
    Write-Host 'PASS: real nonadmin install, spaced paths, registry/shortcut inventory, upgrade, repair and uninstall preserving user data. Executables are inventory fixtures; GUI launch is a separate check.'
} finally {
    $uninstaller = Join-Path $installed 'unins000.exe'
    if (Test-Path -LiteralPath $uninstaller -PathType Leaf) { Start-Process -FilePath $uninstaller -ArgumentList @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART') -WindowStyle Hidden -Wait }
    $absolute = [IO.Path]::GetFullPath($root)
    if (-not $absolute.StartsWith([IO.Path]::GetFullPath([IO.Path]::GetTempPath()),[StringComparison]::OrdinalIgnoreCase)) { throw 'Unexpected test cleanup target.' }
    if (Test-Path -LiteralPath $absolute) { Remove-Item -LiteralPath $absolute -Recurse -Force }
}
