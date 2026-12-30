#ifndef PayloadRoot
  #error PayloadRoot is required
#endif
#ifndef AppVersion
  #error AppVersion is required
#endif
#ifndef NumericVersion
  #define NumericVersion AppVersion
#endif
#ifndef AppIdentity
  #define AppIdentity "{{E47503B7-1546-4D8C-BBA6-410A944E130D}"
#endif
#ifndef MenuDirectory
  #define MenuDirectory "RidgeCast"
#endif
#ifndef WorkspaceDirectory
  #define WorkspaceDirectory "{localappdata}\RidgeCast\workspace"
#endif
#ifndef ProtocolScheme
  #define ProtocolScheme "ridgecast"
#endif

[Setup]
AppId={#AppIdentity}
AppName=RidgeCast
AppVersion={#AppVersion}
VersionInfoVersion={#NumericVersion}
AppPublisher=RidgeCast contributors
DefaultDirName={localappdata}\Programs\RidgeCast
DefaultGroupName={#MenuDirectory}
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
UninstallDisplayIcon={app}\ridgecast.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
ChangesAssociations=yes
LicenseFile={#PayloadRoot}\LICENSE
SetupLogging=yes

[Dirs]
Name: "{#WorkspaceDirectory}"; Flags: uninsneveruninstall

[Files]
Source: "{#PayloadRoot}\ridgecast.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadRoot}\ridgecast-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadRoot}\ridgecast-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadRoot}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadRoot}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadRoot}\example-seattlenet.yaml"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourcePath}\installed-layout.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadRoot}\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadRoot}\docs\*"; DestDir: "{app}\docs"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{userprograms}\{#MenuDirectory}\RidgeCast"; Filename: "{app}\ridgecast.exe"; WorkingDir: "{#WorkspaceDirectory}"
Name: "{userprograms}\{#MenuDirectory}\User documentation"; Filename: "{app}\docs\README.md"
Name: "{userprograms}\{#MenuDirectory}\Uninstall RidgeCast"; Filename: "{uninstallexe}"

[Registry]
Root: HKCU; Subkey: "Software\Classes\{#ProtocolScheme}"; ValueType: string; ValueData: "URL:RidgeCast shared network"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#ProtocolScheme}"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
; The URI is deliberately omitted. This opens only the empty invitation form.
Root: HKCU; Subkey: "Software\Classes\{#ProtocolScheme}\shell\open\command"; ValueType: string; ValueData: """{app}\ridgecast.exe"" --open-shared-network"

[Run]
Filename: "{app}\ridgecast.exe"; WorkingDir: "{#WorkspaceDirectory}"; Description: "Launch RidgeCast"; Flags: nowait postinstall skipifsilent

; Only packaged application files are removed. Projects, preferences and caches
; have no [UninstallDelete] entry and remain in their existing user locations.
