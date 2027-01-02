#ifndef AppVersion
  #define AppVersion "0.8.0"
#endif
#ifndef AssetTag
  #define AssetTag "v" + AppVersion
#endif
#ifndef BinaryPath
  #define BinaryPath "..\..\target\dist\aerodrop.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\release-assets"
#endif

[Setup]
AppId={{8F4B9A2C-7E1D-4C3A-9B52-6A1E3D8F4C20}}
AppName=aerodrop
AppVersion={#AppVersion}
AppVerName=aerodrop {#AssetTag}
AppPublisher=jeremyaliparo
AppPublisherURL=https://github.com/jeremyaliparo/aerodrop
AppSupportURL=https://github.com/jeremyaliparo/aerodrop/issues
AppUpdatesURL=https://github.com/jeremyaliparo/aerodrop/releases
DefaultDirName={autopf}\aerodrop
DefaultGroupName=aerodrop
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=aerodrop-setup-windows-{#AssetTag}
SetupIconFile=..\..\crates\desktop\assets\aerodrop.ico
UninstallDisplayIcon={app}\aerodrop.exe
AppMutex=Local\aerodrop-desktop-running
CloseApplications=yes
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
DisableProgramGroupPage=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "startup"; Description: "Start aerodrop in the system tray when Windows starts"
Name: "contextmenu"; Description: "Add ""Send with aerodrop"" to the right-click menu"
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
Source: "{#BinaryPath}"; DestDir: "{app}"; DestName: "aerodrop.exe"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE"; Flags: ignoreversion
Source: "..\..\NOTICE"; DestDir: "{app}"; DestName: "NOTICE"; Flags: ignoreversion
Source: "..\..\THIRD_PARTY_LICENSES.txt"; DestDir: "{app}"; DestName: "THIRD_PARTY_LICENSES.txt"; Flags: ignoreversion

[Icons]
Name: "{group}\aerodrop"; Filename: "{app}\aerodrop.exe"
Name: "{autodesktop}\aerodrop"; Filename: "{app}\aerodrop.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "aerodrop"; ValueData: """{app}\aerodrop.exe"" --minimized"; Tasks: startup; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\*\shell\Aerodrop"; ValueType: string; ValueName: ""; ValueData: "Send with aerodrop"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\Aerodrop"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\aerodrop.exe"",0"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\Aerodrop\command"; ValueType: string; ValueName: ""; ValueData: """{app}\aerodrop.exe"" --send ""%1"""; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Aerodrop"; ValueType: string; ValueName: ""; ValueData: "Send with aerodrop"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Aerodrop"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\aerodrop.exe"",0"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Aerodrop\command"; ValueType: string; ValueName: ""; ValueData: """{app}\aerodrop.exe"" --send ""%1"""; Tasks: contextmenu; Flags: uninsdeletekey

[Run]
Filename: "{app}\aerodrop.exe"; Description: "Launch aerodrop"; Flags: nowait postinstall skipifsilent
