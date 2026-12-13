[Setup]
AppId={#AppId}
AppName={#AppName}
AppVerName={#AppDisplayName}
AppPublisher=Zed Industries
AppPublisherURL=https://www.zed.dev/
AppSupportURL=https://www.zed.dev/
AppUpdatesURL=https://www.zed.dev/
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableReadyPage=yes
AllowNoIcons=yes
OutputDir={#OutputDir}
OutputBaseFilename={#AppSetupName}
Compression=lzma
SolidCompression=yes
UninstallLogMode=append
AppMutex={code:GetAppMutex}
SetupMutex={#AppMutex}Setup
; WizardImageFile="{#ResourcesDir}\inno-100.bmp,{#ResourcesDir}\inno-125.bmp,{#ResourcesDir}\inno-150.bmp,{#ResourcesDir}\inno-175.bmp,{#ResourcesDir}\inno-200.bmp,{#ResourcesDir}\inno-225.bmp,{#ResourcesDir}\inno-250.bmp"
; WizardSmallImageFile="{#ResourcesDir}\inno-small-100.bmp,{#ResourcesDir}\inno-small-125.bmp,{#ResourcesDir}\inno-small-150.bmp,{#ResourcesDir}\inno-small-175.bmp,{#ResourcesDir}\inno-small-200.bmp,{#ResourcesDir}\inno-small-225.bmp,{#ResourcesDir}\inno-small-250.bmp"
SetupIconFile={#ResourcesDir}\{#AppIconName}.ico
UninstallDisplayIcon={app}\{#AppExeName}.exe
ChangesEnvironment=true
ChangesAssociations=true
MinVersion=10.0.16299
SourceDir={#SourceDir}
AppVersion={#Version}
VersionInfoVersion={#Version}
ShowLanguageDialog=auto
WizardStyle=modern

CloseApplications=force

#if GetEnv("ZED_SIGN_BUNDLE") != ""
SignTool=Defaultsign
#endif

DefaultDirName={autopf}\{#AppName}
PrivilegesRequired=lowest

ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl,{#ResourcesDir}\messages\en.isl"; LicenseFile: "script\terms\terms.rtf"
Name: "simplifiedChinese"; MessagesFile: "{#ResourcesDir}\messages\Default.zh-cn.isl,{#ResourcesDir}\messages\zh-cn.isl"; LicenseFile: "script\terms\terms.rtf"

[UninstallDelete]
; Delete logs
Type: filesandordirs; Name: "{app}\tools"
Type: filesandordirs; Name: "{app}\updates"
; Delete newer files which may not have been added by the initial installation
Type: filesandordirs; Name: "{app}\x64"
Type: filesandordirs; Name: "{app}\arm64"


[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addcontextmenufiles"; Description: "{cm:AddContextMenuFiles,{#AppDisplayName}}"; GroupDescription: "{cm:Other}"; Check: CanAddContextMenu
Name: "addcontextmenufolders"; Description: "{cm:AddContextMenuFolders,{#AppDisplayName}}"; GroupDescription: "{cm:Other}"; Flags: unchecked; Check: not IsWindows11OrLater
Name: "associatewithfiles"; Description: "{cm:AssociateWithFiles,{#AppDisplayName}}"; GroupDescription: "{cm:Other}"
Name: "addtopath"; Description: "{cm:AddToPath}"; GroupDescription: "{cm:Other}"

[Dirs]
Name: "{app}"; AfterInstall: DisableAppDirInheritance

[Files]
Source: "{#ResourcesDir}\Zed.exe"; DestDir: "{code:GetInstallDir}"; Flags: ignoreversion
Source: "{#ResourcesDir}\bin\*"; DestDir: "{code:GetInstallDir}\bin"; Flags: ignoreversion
Source: "{#ResourcesDir}\tools\*"; DestDir: "{app}\tools"; Flags: ignoreversion
#ifdef WithExplorerExtension
; Inno calls install hooks once per matched file, so bracket the package files explicitly.
Source: "{#ResourcesDir}\appx\Zed.appx"; DestDir: "{app}\appx"; BeforeInstall: RemoveAppxPackage; Flags: ignoreversion; Check: IsWindows11OrLater
Source: "{#ResourcesDir}\appx\Logo.png"; DestDir: "{app}\appx"; Flags: ignoreversion; Check: IsWindows11OrLater
Source: "{#ResourcesDir}\appx\explorer_command.dll"; DestDir: "{app}\appx"; AfterInstall: AddAppxPackage; Flags: ignoreversion; Check: IsWindows11OrLater
#endif
#ifexist ResourcesDir + "\x64\OpenConsole.exe"
Source: "{#ResourcesDir}\x64\OpenConsole.exe"; DestDir: "{code:GetInstallDir}\x64"; Flags: ignoreversion
#endif
#ifexist ResourcesDir + "\arm64\OpenConsole.exe"
Source: "{#ResourcesDir}\arm64\OpenConsole.exe"; DestDir: "{code:GetInstallDir}\arm64"; Flags: ignoreversion
#endif
Source: "{#ResourcesDir}\conpty.dll"; DestDir: "{code:GetInstallDir}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}.exe"; AppUserModelID: "{#AppUserId}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}.exe"; Tasks: desktopicon; AppUserModelID: "{#AppUserId}"

[Run]
Filename: "{app}\{#AppExeName}.exe"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall; Check: WizardNotSilent

#ifdef WithExplorerExtension
#define UnregisterExplorerExtension "--unregister-explorer-extension"
[UninstallRun]
Filename: "{app}\tools\auto_update_helper.exe"; Parameters: "{#UnregisterExplorerExtension}"; RunOnceId: "RemoveExplorerCommandAppx"; Check: IsWindows11OrLater; Flags: waituntilterminated runhidden
#endif

; Use Windows' text document icon, not the icon of the user's default .txt editor.
#define TextFileIcon "{reg:HKLM\Software\Classes\SystemFileAssociations\text\DefaultIcon,|{sys}\shell32.dll%2c0}"

#define FileAssociation(str Extension, str FileType, int AlwaysShowExtension = 0) \
  'Root: HKCU; Subkey: "Software\Classes\.' + Extension + '\OpenWithProgids"; ValueType: none; ValueName: "' + RegValueName + '"; Flags: deletevalue uninsdeletevalue; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\.' + Extension + '\OpenWithProgids"; ValueType: string; ValueName: "' + RegValueName + '.' + Extension + '"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '"; ValueType: string; ValueName: ""; ValueData: "{cm:SourceFile,' + FileType + '}"; Flags: uninsdeletekey; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '"; ValueType: string; ValueName: "AppUserModelID"; ValueData: "' + AppUserId + '"; Flags: uninsdeletekey; Tasks: associatewithfiles' + NewLine + \
  (AlwaysShowExtension ? 'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '"; ValueType: string; ValueName: "AlwaysShowExt"; ValueData: ""; Flags: uninsdeletekey; Tasks: associatewithfiles' + NewLine : '') + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '\DefaultIcon"; ValueType: expandsz; ValueName: ""; ValueData: "' + TextFileIcon + '"; Flags: uninsdeletekey; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '\shell\open"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\' + AppExeName + '.exe"""; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\' + AppExeName + '.exe"" ""%1"""; Tasks: associatewithfiles'

; PerceivedType describes the format, not Zed. Leave it on uninstall and let
; Explorer fall back to the text previewer only when no specific handler exists.
#define TextFileAssociation(str Extension, str FileType, int AlwaysShowExtension = 0) \
  FileAssociation(Extension, FileType, AlwaysShowExtension) + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\.' + Extension + '"; ValueType: string; ValueName: "PerceivedType"; ValueData: "text"; Flags: createvalueifdoesntexist; Tasks: associatewithfiles; Check: NeedsTextType(''.' + Extension + ''')'

[Registry]
#emit TextFileAssociation("ascx", "ASCX")
#emit TextFileAssociation("asp", "ASP")
#emit TextFileAssociation("aspx", "ASPX")
#emit TextFileAssociation("bash", "Bash")
#emit TextFileAssociation("bash_login", "Bash Login")
#emit TextFileAssociation("bash_logout", "Bash Logout")
#emit TextFileAssociation("bash_profile", "Bash Profile")
#emit TextFileAssociation("bashrc", "Bash RC")
#emit TextFileAssociation("bib", "BibTeX")
#emit TextFileAssociation("bowerrc", "Bower RC")
#emit TextFileAssociation("c++", "C++")
#emit TextFileAssociation("c", "C")
#emit TextFileAssociation("cc", "C++")
#emit FileAssociation("cfg", "Configuration")
#emit TextFileAssociation("cjs", "JavaScript")
#emit TextFileAssociation("clj", "Clojure")
#emit TextFileAssociation("cljs", "ClojureScript")
#emit TextFileAssociation("cljx", "CLJX")
#emit TextFileAssociation("clojure", "Clojure")
#emit TextFileAssociation("cls", "LaTeX")
#emit TextFileAssociation("code-workspace", "Code Workspace")
#emit TextFileAssociation("cmake", "CMake")
#emit TextFileAssociation("coffee", "CoffeeScript")
#emit FileAssociation("config", "Configuration")
#emit TextFileAssociation("containerfile", "Containerfile")
#emit TextFileAssociation("cpp", "C++")
#emit TextFileAssociation("cs", "C#")
#emit TextFileAssociation("cshtml", "CSHTML")
#emit TextFileAssociation("csproj", "C# Project")
#emit TextFileAssociation("css", "CSS")
#emit TextFileAssociation("csv", "Comma Separated Values")
#emit TextFileAssociation("csx", "C# Script")
#emit TextFileAssociation("ctp", "CakePHP Template")
#emit TextFileAssociation("cxx", "C++")
#emit TextFileAssociation("dart", "Dart")
#emit TextFileAssociation("diff", "Diff")
#emit TextFileAssociation("dockerfile", "Dockerfile")
#emit FileAssociation("dot", "Dot")
#emit TextFileAssociation("dtd", "Document Type Definition")
#emit TextFileAssociation("editorconfig", "Editor Config")
#emit TextFileAssociation("edn", "Extensible Data Notation")
#emit TextFileAssociation("erb", "Ruby")
#emit TextFileAssociation("eyaml", "Hiera Eyaml")
#emit TextFileAssociation("eyml", "Hiera Eyaml")
#emit FileAssociation("fs", "F#")
#emit TextFileAssociation("fsi", "F# Signature")
#emit TextFileAssociation("fsscript", "F# Script")
#emit TextFileAssociation("fsx", "F# Script")
#emit TextFileAssociation("gemspec", "Gemspec")
#emit TextFileAssociation("gitattributes", "Git Attributes", 1)
#emit TextFileAssociation("gitconfig", "Git Config", 1)
#emit TextFileAssociation("gitignore", "Git Ignore", 1)
#emit TextFileAssociation("go", "Go")
#emit TextFileAssociation("gradle", "Gradle")
#emit TextFileAssociation("groovy", "Groovy")
#emit TextFileAssociation("h", "C Header")
#emit TextFileAssociation("handlebars", "Handlebars")
#emit TextFileAssociation("hbs", "Handlebars")
#emit TextFileAssociation("h++", "C++ Header")
#emit TextFileAssociation("hh", "C++ Header")
#emit TextFileAssociation("hpp", "C++ Header")
#emit FileAssociation("htm", "HTML")
#emit FileAssociation("html", "HTML")
#emit TextFileAssociation("hxx", "C++ Header")
#emit TextFileAssociation("ini", "INI")
#emit TextFileAssociation("ipynb", "Jupyter")
#emit TextFileAssociation("jade", "Jade")
#emit TextFileAssociation("jav", "Java")
#emit TextFileAssociation("java", "Java")
#emit TextFileAssociation("js", "JavaScript")
#emit TextFileAssociation("jsx", "JavaScript")
#emit TextFileAssociation("jscsrc", "JSCS RC")
#emit TextFileAssociation("jshintrc", "JSHint RC")
#emit TextFileAssociation("jshtm", "JavaScript HTML Template")
#emit TextFileAssociation("json", "JSON")
#emit TextFileAssociation("jsp", "Java Server Pages")
#emit TextFileAssociation("less", "LESS")
#emit FileAssociation("log", "Log file")
#emit TextFileAssociation("lua", "Lua")
#emit TextFileAssociation("m", "Objective C")
#emit TextFileAssociation("makefile", "Makefile")
#emit TextFileAssociation("markdown", "Markdown")
#emit TextFileAssociation("md", "Markdown")
#emit FileAssociation("mdoc", "MDoc")
#emit TextFileAssociation("mdown", "Markdown")
#emit TextFileAssociation("mdtext", "Markdown")
#emit TextFileAssociation("mdtxt", "Markdown")
#emit TextFileAssociation("mdwn", "Markdown")
#emit TextFileAssociation("mk", "Makefile")
#emit TextFileAssociation("mkd", "Markdown")
#emit TextFileAssociation("mkdn", "Markdown")
#emit TextFileAssociation("ml", "OCaml")
#emit TextFileAssociation("mli", "OCaml")
#emit TextFileAssociation("mjs", "JavaScript")
#emit TextFileAssociation("npmignore", "NPM Ignore", 1)
#emit TextFileAssociation("php", "PHP")
#emit TextFileAssociation("phtml", "PHP HTML")
#emit TextFileAssociation("pl", "Perl")
#emit TextFileAssociation("pl6", "Perl 6")
#emit FileAssociation("plist", "Properties file")
#emit TextFileAssociation("pm", "Perl Module")
#emit FileAssociation("pm6", "Perl 6 Module")
#emit FileAssociation("pod", "Perl POD")
#emit FileAssociation("pp", "Perl")
#emit FileAssociation("profile", "Profile")
#emit TextFileAssociation("properties", "Properties")
#emit TextFileAssociation("ps1", "PowerShell")
#emit TextFileAssociation("psd1", "PowerShell Module Manifest")
#emit TextFileAssociation("psgi", "Perl CGI")
#emit TextFileAssociation("psm1", "PowerShell Module")
#emit TextFileAssociation("py", "Python")
#emit TextFileAssociation("pyi", "Python")
#emit TextFileAssociation("r", "R")
#emit TextFileAssociation("rb", "Ruby")
#emit TextFileAssociation("rhistory", "R History")
#emit TextFileAssociation("rprofile", "R Profile")
#emit TextFileAssociation("rs", "Rust")
#emit TextFileAssociation("rst", "Restructured Text")
#emit FileAssociation("rt", "Rich Text")
#emit TextFileAssociation("sass", "Sass")
#emit TextFileAssociation("scss", "Sass")
#emit TextFileAssociation("sh", "SH")
#emit FileAssociation("shtml", "SHTML")
#emit TextFileAssociation("sql", "SQL")
#emit FileAssociation("svg", "SVG")
#emit FileAssociation("t", "Perl")
#emit FileAssociation("tex", "LaTeX")
#emit FileAssociation("ts", "TypeScript")
#emit TextFileAssociation("toml", "Toml")
#emit TextFileAssociation("tsx", "TypeScript")
#emit TextFileAssociation("txt", "Text")
#emit FileAssociation("vb", "Visual Basic")
#emit TextFileAssociation("vue", "VUE")
#emit TextFileAssociation("wxi", "WiX Include")
#emit TextFileAssociation("wxl", "WiX Localization")
#emit TextFileAssociation("wxs", "WiX")
#emit TextFileAssociation("xaml", "XAML")
#emit FileAssociation("xhtml", "HTML")
#emit TextFileAssociation("xml", "XML")
#emit TextFileAssociation("yaml", "Yaml")
#emit TextFileAssociation("yml", "Yaml")
#emit TextFileAssociation("zsh", "ZSH")

Root: HKCU; Subkey: "Software\Classes\{#RegValueName}SourceFile"; ValueType: string; ValueName: ""; ValueData: "{cm:SourceFile,{#AppName}}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#RegValueName}SourceFile\DefaultIcon"; ValueType: expandsz; ValueName: ""; ValueData: "{#TextFileIcon}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#RegValueName}SourceFile\shell\open"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"""
Root: HKCU; Subkey: "Software\Classes\{#RegValueName}SourceFile\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%1"""

Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}.exe"; ValueType: none; ValueName: ""; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}.exe\DefaultIcon"; ValueType: none; Flags: deletekey
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}.exe\shell\open"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\{#AppExeName}.exe"""
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}.exe\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%1"""

Root: HKCU; Subkey: "Software\Classes\{#RegValueName}ContextMenu"; ValueType: expandsz; ValueName: "Title"; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufiles; Flags: uninsdeletekey; Check: IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\*\shell\{#RegValueName}"; ValueType: expandsz; ValueName: ""; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufiles; Flags: uninsdeletekey; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\*\shell\{#RegValueName}"; ValueType: expandsz; ValueName: "Icon"; ValueData: "{app}\{#AppExeName}.exe"; Tasks: addcontextmenufiles; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\*\shell\{#RegValueName}\command"; ValueType: expandsz; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%1"""; Tasks: addcontextmenufiles; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\directory\shell\{#RegValueName}"; ValueType: expandsz; ValueName: ""; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufolders; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\directory\shell\{#RegValueName}"; ValueType: expandsz; ValueName: "Icon"; ValueData: "{app}\{#AppExeName}.exe"; Tasks: addcontextmenufolders; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\directory\shell\{#RegValueName}\command"; ValueType: expandsz; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%V"""; Tasks: addcontextmenufolders; Check: not IsWindows11OrLater
; Also clean up keys left by older installers if the folder task has since been deselected.
Root: HKCU; Subkey: "Software\Classes\directory\shell\{#RegValueName}"; ValueType: none; Flags: dontcreatekey uninsdeletekey; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\directory\background\shell\{#RegValueName}"; ValueType: expandsz; ValueName: ""; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufolders; Flags: uninsdeletekey; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\directory\background\shell\{#RegValueName}"; ValueType: expandsz; ValueName: "Icon"; ValueData: "{app}\{#AppExeName}.exe"; Tasks: addcontextmenufolders; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\directory\background\shell\{#RegValueName}\command"; ValueType: expandsz; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%V"""; Tasks: addcontextmenufolders; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\Drive\shell\{#RegValueName}"; ValueType: expandsz; ValueName: ""; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufolders; Flags: uninsdeletekey; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\Drive\shell\{#RegValueName}"; ValueType: expandsz; ValueName: "Icon"; ValueData: "{app}\{#AppExeName}.exe"; Tasks: addcontextmenufolders; Check: not IsWindows11OrLater
Root: HKCU; Subkey: "Software\Classes\Drive\shell\{#RegValueName}\command"; ValueType: expandsz; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%V"""; Tasks: addcontextmenufolders; Check: not IsWindows11OrLater

; Environment
Root: HKCU; Subkey: "Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{code:AddToPath|{app}\bin}"; Tasks: addtopath; Check: NeedsAddToPath(ExpandConstant('{app}\bin'))

; URI Scheme
Root: HKCU; Subkey: "Software\Classes\zed"; ValueType: "string"; ValueData: "URL:zed Protocol"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\zed"; ValueType: "string"; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\zed\DefaultIcon"; ValueType: "string"; ValueData: """{app}\{#AppExeName}.exe"",-1"
Root: HKCU; Subkey: "Software\Classes\zed\shell\open\command"; ValueType: "string"; ValueData: """{app}\Zed.exe"" ""%1"""

[Code]
function NeedsTextType(Extension: String): Boolean;
begin
  // createvalueifdoesntexist only checks HKCU. Don't shadow a machine-wide type.
  Result := not RegValueExists(HKLM, 'Software\Classes\' + Extension, 'PerceivedType');
end;

function WizardNotSilent(): Boolean;
begin
  Result := not WizardSilent();
end;

function IsWindows11OrLater(): Boolean;
begin
  Result := (GetWindowsVersion >= $0A0055F0);
end;

function CanAddContextMenu(): Boolean;
begin
#ifdef WithExplorerExtension
  Result := True;
#else
  Result := not IsWindows11OrLater;
#endif
end;

// https://stackoverflow.com/a/23838239/261019
procedure Explode(var Dest: TArrayOfString; Text: String; Separator: String);
var
  i, p: Integer;
begin
  i := 0;
  repeat
    SetArrayLength(Dest, i+1);
    p := Pos(Separator,Text);
    if p > 0 then begin
      Dest[i] := Copy(Text, 1, p-1);
      Text := Copy(Text, p + Length(Separator), Length(Text));
      i := i + 1;
    end else begin
      Dest[i] := Text;
      Text := '';
    end;
  until Length(Text)=0;
end;

function NeedsAddToPath(path: string): boolean;
var
  OrigPath: string;
begin
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', OrigPath)
  then begin
    Result := True;
    exit;
  end;
  Result := Pos(';' + path + ';', ';' + OrigPath + ';') = 0;
end;

function AddToPath(path: string): string;
var
  OrigPath: string;
begin
  RegQueryStringValue(HKCU, 'Environment', 'Path', OrigPath)

  if (Length(OrigPath) > 0) and (OrigPath[Length(OrigPath)] = ';') then
    Result := OrigPath + path
  else
    Result := OrigPath + ';' + path
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Path: string;
  InstalledPath: string;
  Parts: TArrayOfString;
  NewPath: string;
  i: Integer;
begin
  if not CurUninstallStep = usUninstall then begin
    exit;
  end;
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', Path)
  then begin
    exit;
  end;
  NewPath := '';
  InstalledPath := ExpandConstant('{app}\bin')
  Explode(Parts, Path, ';');
  for i:=0 to GetArrayLength(Parts)-1 do begin
    if CompareText(Parts[i], InstalledPath) <> 0 then begin
      NewPath := NewPath + Parts[i];

      if i < GetArrayLength(Parts) - 1 then begin
        NewPath := NewPath + ';';
      end;
    end;
  end;
  RegWriteExpandStringValue(HKCU, 'Environment', 'Path', NewPath);
end;

// https://docs.microsoft.com/en-us/windows-server/administration/windows-commands/icacls
// https://docs.microsoft.com/en-US/windows/security/identity-protection/access-control/security-identifiers
procedure DisableAppDirInheritance();
var
  ResultCode: Integer;
  Permissions: string;
begin
  Permissions := '/grant:r "*S-1-5-18:(OI)(CI)F" /grant:r "*S-1-5-32-544:(OI)(CI)F" /grant:r "*S-1-5-11:(OI)(CI)RX" /grant:r "*S-1-5-32-545:(OI)(CI)RX"';

  Permissions := Permissions + Format(' /grant:r "*S-1-3-0:(OI)(CI)F" /grant:r "%s:(OI)(CI)F"', [GetUserNameString()]);

  Exec(ExpandConstant('{sys}\icacls.exe'), ExpandConstant('"{app}" /inheritancelevel:r ') + Permissions, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

#ifdef WithExplorerExtension
function RunAppxHelper(Argument: String): Boolean;
var
  ResultCode: Integer;
begin
  Result := Exec(ExpandConstant('{app}\tools\auto_update_helper.exe'), Argument, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  if not Result then
    Log(Format('Could not start Explorer extension helper: %s', [SysErrorMessage(ResultCode)]))
  else if ResultCode <> 0 then begin
    Log(Format('Explorer extension %s failed (exit code %d)', [Argument, ResultCode]));
    Result := False;
  end;
end;

procedure AddAppxPackage();
begin
  if WizardIsTaskSelected('addcontextmenufiles') then begin
    if not RunAppxHelper('--register-explorer-extension') then
      exit;
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\*\shell\{#RegValueName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\directory\shell\{#RegValueName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\directory\background\shell\{#RegValueName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Drive\shell\{#RegValueName}');
  end;
end;

procedure RemoveAppxPackage();
begin
  if not RunAppxHelper('{#UnregisterExplorerExtension}') then
    exit;
  // Older installations registered these files relative to the appx subdirectory.
  DeleteFile(ExpandConstant('{app}\appx\zed_explorer_command_injector.appx'));
  DeleteFile(ExpandConstant('{app}\appx\zed_explorer_command_injector.dll'));
  if not WizardIsTaskSelected('addcontextmenufiles') then begin
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\{#RegValueName}ContextMenu');
  end;
end;
#endif

function SwitchHasValue(Name: string; Value: string): Boolean;
begin
  Result := CompareText(ExpandConstant('{param:' + Name + '}'), Value) = 0;
end;

function IsUpdating(): Boolean;
begin
  Result := SwitchHasValue('update', 'true') and WizardSilent();
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    if IsUpdating() then
    begin
      SaveStringToFile(ExpandConstant('{app}\updates\versions.txt'), '{#Version}' + #13#10, True);
    end
  end;
end;

function GetAppMutex(Param: string): string;
begin
  if IsUpdating() then
    Result := ''
  else
    Result := '{#AppMutex}';
end;

function GetInstallDir(Param: string): string;
begin
  if IsUpdating() then
    Result := ExpandConstant('{app}\install')
  else
    Result := ExpandConstant('{app}');
end;
