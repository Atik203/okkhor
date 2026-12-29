; Per-user installer for Okkhor 0.10.
;
; Built from the staged portable layout plus the two int8 next-word models.
; The models are installed into the daemon's data home, not the program
; directory, so the uninstaller can leave user settings and learning intact.
;
; Build with scripts/build-installer.ps1, which supplies Version, StageDir,
; ModelsDir, OutputDir and RepoRoot.

#ifndef AppId
  #define AppId "{{3F1F0E52-9C61-4B7F-9C1E-2E5B7E4A0C10}"
#endif
#ifndef Version
  #define Version "0.0.0"
#endif
#ifndef StageDir
  #define StageDir "dist\Okkhor-" + Version + "-win64"
#endif
#ifndef ModelsDir
  #define ModelsDir "dist\models"
#endif
#ifndef OutputDir
  #define OutputDir "dist"
#endif
#ifndef RepoRoot
  #define RepoRoot "."
#endif

[Setup]
AppId={#AppId}
AppName=Okkhor
AppVersion={#Version}
AppVerName=Okkhor {#Version}
AppPublisher=Okkhor
AppPublisherURL=https://github.com/Atik203/okkhor
AppSupportURL=https://github.com/Atik203/okkhor
DefaultDirName={localappdata}\Programs\Okkhor
DefaultGroupName=Okkhor
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutputDir}
OutputBaseFilename=Okkhor-{#Version}-win64-setup
SetupIconFile={#RepoRoot}\assets\branding\okkhor.ico
UninstallDisplayIcon={app}\Okkhor.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
VersionInfoVersion={#Version}.0
; Unsigned build: SmartScreen will warn until an Authenticode certificate is used.

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[InstallDelete]
; Up to 1.0.4 the installer created a Startup-folder shortcut while the
; in-app "Start Okkhor with Windows" toggle only managed the Run key.
; Autostart is owned by the Settings toggle now; remove any legacy shortcut
; on upgrade so off really means off.
Type: files; Name: "{userstartup}\Okkhor.lnk"

[Files]
; The portable stage now bundles data\models; the installer installs those
; into the user data home instead, so exclude the duplicate from {app}.
Source: "{#StageDir}\*"; DestDir: "{app}"; Excludes: "data\models\*,data\models"; Flags: recursesubdirs createallsubdirs ignoreversion
#ifndef WithoutModels
Source: "{#ModelsDir}\onet-bn-i8.oknm"; DestDir: "{localappdata}\Okkhor\data\models"; Flags: ignoreversion
Source: "{#ModelsDir}\onet-en-i8.oknm"; DestDir: "{localappdata}\Okkhor\data\models"; Flags: ignoreversion
#endif

[Icons]
Name: "{group}\Okkhor"; Filename: "{app}\Okkhor.exe"
Name: "{group}\Uninstall Okkhor"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Okkhor"; Filename: "{app}\Okkhor.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\Okkhor.exe"; Description: "Launch Okkhor"; Flags: nowait postinstall skipifsilent

; %LOCALAPPDATA%\Okkhor\settings.json, data\learning.bin and data\models are
; intentionally not listed here: an uninstall keeps the user's local data.
