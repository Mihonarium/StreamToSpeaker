; -----------------------------------------------------------------------------
; Stream To Speaker: Inno Setup script.
;
; The person chooses the install folder at the first install (Program Files
; by default, or /DIR= on the command line); an update goes to the folder
; the app is in, without the folder page, unless /DIR= names another one.
; Every step, the uninstaller's included, finds its files by where the app
; is. Files of the person's in the folder they chose stay theirs: Setup
; writes a document of its own only where no file of theirs has the name
; (OwnsDoc), and uninstall removes only what Setup and the app's own tools
; wrote, by name.
;
; What Setup does, in order:
;   1. Refuses, before it changes anything (exit code 7): Windows Server,
;      where the driver doesn't run (/ALLOWSERVER lets the installer
;      lifecycle test run on its Windows Server machines); a test build on a
;      PC whose Windows isn't in test-signing mode, where its driver can't
;      start (/ALLOWTESTBUILD installs it all the same: for a developer's PC
;      that loads test-signed drivers in another way, a kernel debugger or
;      signature enforcement turned off at boot, which Setup can't see).
;   2. If Stream To Speaker runs from its install folder, in this account or
;      another one, asks to close it (only once the person has clicked
;      Install; a silent install doesn't ask) and closes it. A copy started
;      from elsewhere is left alone.
;   3. Copies the app, the driver package (.sys, .inf, .cat, devcon.exe and,
;      in test builds only, the test certificate) and the scripts.
;   4. Runs scripts\Install-Driver.ps1, which installs the driver and its
;      sound output without disturbing a device that already has this
;      driver (see that script), and reads back what happened. The task
;      "reinstalldriver", offered on an update and off unless asked for
;      (/MERGETASKS=reinstalldriver in a silent run), installs the driver on
;      the device again although it has this one already.
;   5. Adds the Windows Firewall rules for the app: private and work networks,
;      and public ones from this PC's own subnets (scripts\Set-FirewallRule.ps1).
;   6. Turns "start at sign-in" on or off for the account that ran Setup.
;   7. When the person chose another folder than the earlier install's,
;      removes from that folder what releases put there
;      (scripts\Remove-EarlierInstall.ps1); nothing in it is run, and the
;      person's own files stay.
;   8. Says on its last page what happened, starts the app again for the
;      person whose copy it closed, and asks for a restart when the new driver
;      needs one. Setup starts the app only as that person, without
;      administrator rights, which it can when it asked for those rights
;      itself; started with them ("Run as administrator", an elevated
;      prompt), it starts nothing and says to use the Start menu.
; An update the app starts itself (its "Update now" runs Setup with
; /APPUPDATE and /DIR= naming the folder the app is in) goes straight to
; installing: it passes the pages before that without a click, and asks nothing the
; person answered in the app already (it still asks before it closes a copy
; that runs in another account). There is no tasks page, so start at
; sign-in stays as the app has it, the driver isn't installed again where
; it is the one already installed, and the desktop shortcut is kept only
; if it is still there. Setup starts the app again when it's done, and
; shows its last page only when that has something to say: a restart, a
; step that didn't work, Windows playing to another output, or an app it
; can't start.
; Uninstall closes the app, moves Windows off the app's sound output where
; the PC has another output that works, removes the device, the driver
; packages, the test certificates, the firewall rules and the
; start-at-sign-in entries of signed-in accounts, and says what it couldn't
; remove. Windows' cached entry of a sound output whose device is gone is
; deleted where Windows allows it. Settings and speakers (each account's
; AppData\Roaming\StreamToSpeaker) stay.
;
; Build with installer\build-installer.ps1, or: ISCC.exe installer\StreamToSpeaker.iss
; after staging the files in installer\staging\.
; Output:     installer\out\StreamToSpeakerSetup-<ver>.exe
;
; Exit codes besides Inno Setup's own: 20 = installed, but Setup couldn't
; finish setting up the sound driver (the reason is in Setup's log and in
; <install dir>\logs\install.log); 3010 = a silent install that needs a
; restart (a silent install never restarts the PC).
;
; Microsoft-signed builds (the release ones) ship no .cer and load on stock
; Windows 10/11 with Secure Boot on. Test-signed builds ship the .cer
; that signed their driver, which loads only while Windows' test-signing
; mode is on. The same script builds both.
; -----------------------------------------------------------------------------

#if Ver < EncodeVer(6, 3, 0)
  #error Inno Setup 6.3 or later is needed (x64os, ExecAndLogOutput, logoutput)
#endif

#define MyAppName        "Stream To Speaker"
#define MyAppShortName   "StreamToSpeaker"
#define MyAppExeName     "stream-to-speaker.exe"
; The app's identity in Windows (Start menu, notifications). The app must use
; the same string when it raises Windows notifications.
#define MyAppUserModelID "StreamToSpeaker.App"
; AppVersion: free-form (e.g. "0.1.0", "0.1.0-rc.1", "0.1.0-abcdef0").
; Override on the command line: ISCC /DAppVersion=0.1.0
#ifndef AppVersion
  #define AppVersion     "0.1.0"
#endif
; VersionInfoVersion: strict X.Y.Z.W numeric, required by the Win32
; resource format. The build script / CI derives this from AppVersion's
; numeric prefix and passes it separately so pre-release suffixes
; ("-rc.1", "-abc1234") don't break the compile.
#ifndef VersionInfoVersion
  #define VersionInfoVersion "0.1.0.0"
#endif
#define MyAppPublisher   "Stream To Speaker"
#define MyAppURL         "https://github.com/Mihonarium/StreamToSpeaker"
; Whether this build ships a test certificate, which makes it a test build.
#define TestSignedBuild  FileExists(AddBackslash(SourcePath) + "staging\StreamToSpeaker.cer")

#define HasDriverCatalog FileExists(AddBackslash(SourcePath) + "staging\StreamToSpeaker.cat")

#if Ver >= EncodeVer(6, 4, 0)
  #define PayloadHash(str Folder, str Name) GetSHA256OfFile(AddBackslash(Folder) + Name)
#else
  ; Inno 6.3 has the runtime SHA-256 function. Windows PowerShell supplies
  ; the matching build-time hash of the same source file.
  #define PayloadHash(str Folder, str Name) ExecAndGetFirstLine(AddBackslash(GetEnv("SystemRoot")) + "System32\WindowsPowerShell\v1.0\powershell.exe", "-NoProfile -NonInteractive -Command ""(Get-FileHash -Algorithm SHA256 -LiteralPath '" + Name + "').Hash""", Folder)
#endif
#define ScriptHash(str Name) PayloadHash(AddBackslash(SourcePath) + "..\scripts", Name) + " scripts\" + Name
#define DriverHash(str Name) PayloadHash(AddBackslash(SourcePath) + "staging", Name) + " driver\" + Name

[Setup]
; AppId is a fixed GUID so future installer versions detect us as an upgrade
; instead of installing side-by-side. Generated once; do not change.
AppId={{8A6C7F92-3E1B-4A2B-9F1C-77F1B6B2A6E0}
AppName={#MyAppName}
AppVersion={#AppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
VersionInfoVersion={#VersionInfoVersion}
; The person chooses the folder, Program Files by default. An update goes
; to the folder the app is in, without the folder page. No network drives
; or shares (Inno Setup checks this on the folder page, so an update with
; /DIR= isn't checked): Setup and the uninstaller run with administrator
; rights, and a drive the person mapped is usually not there for them.
DefaultDirName={autopf}\{#MyAppName}
DisableDirPage=auto
UsePreviousAppDir=yes
AllowUNCPath=no
AllowNetworkDrive=no
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
; The wizard's license page shows the terms for what this installer
; actually delivers: the signed binaries (all rights reserved; see
; LICENSE-BINARIES.md) plus the MPL-2.0 source-availability notice
; that MPL 3.2 requires for executable-form distribution. Showing
; the raw MPL here would misstate the user's rights over the signed
; binaries; showing the binary terms alone would omit the source
; notice. LICENSE-INSTALLER.txt covers both, plus third-party credits.
LicenseFile={#SourcePath}\LICENSE-INSTALLER.txt
OutputDir={#SourcePath}\out
OutputBaseFilename={#MyAppShortName}Setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
PrivilegesRequired=admin
; x64os, not x64compatible: the kernel driver is x64-only, and
; x64compatible would also admit ARM64 hosts (where x64 apps run under
; emulation but an x64 .sys cannot load). Requires Inno Setup 6.3+.
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.17763
WizardStyle=modern
; The setup executable's own icon, and the icon shown in Add/Remove
; Programs. The installed shortcuts pick theirs up from the exe's embedded
; resource (service/build.rs), so all four surfaces show the same mark.
SetupIconFile={#SourcePath}\..\assets\StreamToSpeaker.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
SetupLogging=yes
; An uninstall started from Settings writes a log too (in %TEMP%), with the
; output of each step.
UninstallLogging=yes
; pnputil and devcon can set Windows' "restart needed" flag after staging
; or installing a driver, which Inno Setup would turn into a restart
; prompt. Whether a restart is needed is decided from what
; Install-Driver.ps1 reports (NeedRestart in [Code]).
RestartIfNeededByRun=no
AlwaysRestart=no
; Setup closes a running Stream To Speaker itself, in PrepareToInstall
; (see CloseCopies). Restart Manager stays on as the fallback for any other
; program from {app} that holds a file Setup replaces.
CloseApplications=force
CloseApplicationsFilter=*.exe
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
WinVersionTooLowError=Stream To Speaker needs Windows 10 version 1809 or later, or Windows 11.
OnlyOnTheseArchitectures=Stream To Speaker can't be installed on this PC. Its sound driver needs 64-bit Windows on an Intel or AMD processor; it doesn't run on ARM processors or on 32-bit Windows.
FinishedRestartMessage=Windows must restart to finish installing Stream To Speaker's sound driver.%n%nRestart now?
ConfirmUninstall=Remove %1 from this PC?%n%nIt is closed in every account on this PC. Each account's settings and speakers are kept.
UninstalledAll=%1 was removed from this PC.%n%nEach account's settings and speakers stay in its AppData\Roaming\StreamToSpeaker folder, and its log in AppData\Local\StreamToSpeaker, so installing it again brings them back. To remove them too, delete those folders.
UninstalledMost=%1 was removed from this PC, but some of its files couldn't be removed: delete them by hand, in the folder it was installed in.%n%nEach account's settings and speakers stay in its AppData\Roaming\StreamToSpeaker folder, and its log in AppData\Local\StreamToSpeaker. To remove them too, delete those folders.
UninstalledAndNeedsRestart=%1 was removed from this PC. Until Windows restarts, its sound driver stays loaded and its output device can still show in Windows' sound settings.%n%nEach account's settings and speakers stay in its AppData\Roaming\StreamToSpeaker folder, and its log in AppData\Local\StreamToSpeaker. To remove them too, delete those folders.%n%nRestart now?

[CustomMessages]
ServerRefused=Stream To Speaker can't be installed on Windows Server: its sound driver runs only on Windows 10 and Windows 11. Nothing was changed.
TestBuildRefused=This is a test build of Stream To Speaker. Its sound driver runs only on PCs set up for testing drivers (Windows' test-signing mode), and this PC isn't, so the driver couldn't start here.%n%nInstall the release instead, from github.com/Mihonarium/StreamToSpeaker/releases. Nothing was changed.
CloseInstruction=Close Stream To Speaker to update it?
CloseMine=Stream To Speaker is running. Setup closes it to update it and starts it again when it's done; until then, the speakers it plays on are silent.
CloseMineNoStart=Stream To Speaker is running. Setup closes it to update it; start it again from the Start menu when Setup is done. Until then, the speakers it plays on are silent.
CloseOther=Stream To Speaker is running in another account on this PC. Setup closes it there to update it and doesn't start it again in that account; the speakers it plays on there are silent until someone starts it in that account.
CloseBoth=Stream To Speaker is running in your account and in another account on this PC. Setup closes both to update it. It starts yours again when it's done; in the other account it starts again only when someone starts it there.
CloseBothNoStart=Stream To Speaker is running in your account and in another account on this PC. Setup closes both to update it; start yours again from the Start menu when Setup is done. In the other account it starts again only when someone starts it there.
CloseUnknown=Stream To Speaker is running on this PC. Setup closes it to update it; the speakers it plays on are silent until it is started again.
CloseButton=Close Stream To Speaker and install
ClosePermission=Another copy of Stream To Speaker started before Setup could install the update. Go back and click Install to choose whether to close it.
CheckCopiesFailed=Setup couldn't check which copies of Stream To Speaker are running. Close Setup and try the update again. If your app has closed, open it from the Start menu.
CloseFailedMine=Setup couldn't close Stream To Speaker, so it installed nothing.%n%nQuit Stream To Speaker (right-click its icon in the system tray on the taskbar, then choose Quit), then run Setup again.
CloseFailedOther=Setup couldn't close Stream To Speaker, which runs in another account on this PC, so it installed nothing.%n%nAsk the person who uses that account to quit it, or restart the PC, then run Setup again.
CloseFailedUnknown=Setup couldn't close Stream To Speaker, so it installed nothing.%n%nQuit Stream To Speaker wherever it runs on this PC (right-click its icon in the system tray on the taskbar, then choose Quit), or restart the PC, then run Setup again.
ClosedYoursStarts=Setup closed the copy that ran in your account, and starts it again when you close Setup.
ClosedYoursStartIt=Setup closed the copy that ran in your account: start it again from the Start menu.
StatusCheckDriver=Checking the Stream To Speaker sound driver...
StatusDriver=Installing the Stream To Speaker sound driver (sound on this PC may stop for a moment)...
ReadyDriver=Setup installs the Stream To Speaker sound driver (sound on this PC may stop for a moment).
StatusFirewall=Adding the Windows Firewall rules for Stream To Speaker...
StatusEarlier=Removing the earlier copy of Stream To Speaker...
DoneNew=Stream To Speaker is installed.%n%nNext: pick a speaker in the app. By default, the app switches Windows' sound output for you.
NextAfterRestart=After the restart: open Stream To Speaker from the Start menu and pick a speaker.
DoneUpdated=Stream To Speaker is installed.
DoneStillDefault=Stream To Speaker is installed, and Windows still plays to the Stream To Speaker output device.
DoneLostDefault=Stream To Speaker is installed, but Windows now plays sound on another output device. To play on a speaker again, pick it in the app.
DoneReinstalled=Stream To Speaker is installed, and Setup reinstalled its sound driver.
DoneReinstalledLost=Stream To Speaker is installed and Setup reinstalled its sound driver, but Windows now plays sound on another output device. To play on a speaker again, pick it in the app.
ReinstallGroup=Sound driver:
ReinstallTask=Reinstall the sound driver, even if it is the one already installed (your sound may play on this PC for a moment)
ExtrasRemoved=Windows showed more than one Stream To Speaker output device; Setup removed the extra ones.
ExtrasLeft=Windows still shows more than one Stream To Speaker output device, and only one of them plays: Setup couldn't remove the others. To fix it, uninstall Stream To Speaker, restart the PC and install it again.
SoundMoved=Setup closed Stream To Speaker and doesn't start it again, so Windows now plays to the output device it used before.
EarlierNotEmpty=Stream To Speaker is now in %1. The folder it was in before, %2, still holds other files, so Setup left the folder in place.
EarlierLeftAlone=Stream To Speaker is now in %1. Setup left the folder it was in before, %2, as it was: it couldn't make sure that deleting there would remove only Stream To Speaker's earlier files. Delete that folder yourself when you no longer need it.
StageFailedKept=Stream To Speaker is installed, but Windows didn't accept its new sound driver, so this PC keeps the driver it had.
StageFailed=Stream To Speaker is installed, but Windows didn't accept its sound driver. The app can't play this PC's sound.
TrustFailed=Stream To Speaker is installed, but Windows didn't accept this test build's certificate, so its sound driver isn't installed.
DeviceFailedKept=Windows couldn't update the Stream To Speaker sound device. It still has its previous driver.
DeviceFailed=Stream To Speaker is installed, but Windows couldn't set up its sound device.
NotStartedTestBuild=Stream To Speaker is installed, but Windows didn't start its sound driver: this is a test build, whose driver starts only in Windows' test-signing mode. Windows now trusts the build's test certificate; uninstalling Stream To Speaker removes it.%n%nInstall the release instead, from github.com/Mihonarium/StreamToSpeaker/releases.
NotStartedSignature=Stream To Speaker is installed, but Windows didn't accept its sound driver's signature, so the driver didn't start.%n%nUpdate Windows (Settings, Windows Update), then restart the PC: Windows tries the driver again when it starts.
NotStartedPolicy=Stream To Speaker is installed, but a policy on this PC blocks its sound driver. Ask whoever manages this PC to allow it.
NotStartedTurnedOff=Stream To Speaker is installed, but its sound device is turned off in Device Manager. Turn on Stream To Speaker there, under Sound, video and game controllers.
NotStarted=Stream To Speaker is installed, but Windows didn't start its sound driver (Device Manager shows problem code %1).%n%nRestart the PC so Windows can try again.
EndpointMissing=Windows doesn't show the Stream To Speaker output device. Restart the PC. If the output device is still missing, open Stream To Speaker and choose Repair.
EndpointOff=The Stream To Speaker output device is turned off in Windows. To turn it back on, open Stream To Speaker and choose Repair.
ReportSaved=Setup saved a report without names or addresses to %1. To get help, read it and share it in a new issue on GitHub.
ReportFallback=Setup couldn't save the report. You can run this command in PowerShell and read the report before sharing it.%n%1
RunOpenReport=Open the report
RunOpenIssues=Open GitHub to report the problem
ScriptFailed=Stream To Speaker's files are installed, but its driver step couldn't run to the end (a policy on this PC may block PowerShell scripts), so Setup can't tell whether the Stream To Speaker output device works.%n%nDetails are in %1.
TestSigningOff=Stream To Speaker is installed, but its sound driver wasn't: this is a test build, whose driver runs only in Windows' test-signing mode.%n%nInstall the release instead, from github.com/Mihonarium/StreamToSpeaker/releases.
FirewallFailed=Setup couldn't add the Windows Firewall rules for Stream To Speaker. If speakers stay silent, allow it in Windows Security, under Firewall & network protection, Allow an app through firewall.
RestartReplacing=Windows must restart to start Stream To Speaker's new sound driver; until then, the driver it replaces keeps running.
RestartStarting=Windows must restart before Stream To Speaker's sound driver starts.
RestartWindows=Windows must restart to finish installing Stream To Speaker.
RestartAppAgain=Stream To Speaker starts again after the restart, or when Setup closes if you restart later.
RestartStartYourself=Start Stream To Speaker again from the Start menu, now or after the restart.
StartYourself=Start Stream To Speaker from the Start menu. Setup was started as administrator, so it doesn't start the app itself: the app would run as administrator too.
StartYourselfUnknown=Start Stream To Speaker from the Start menu. Setup couldn't tell which Windows account started it, so it doesn't start the app itself.
SignInNotSet=Setup didn't set Stream To Speaker to start when you sign in, because it runs in another Windows account than yours. Turn that on in the app instead.
SignInNotSetUnknown=Setup didn't set Stream To Speaker to start when you sign in, because it couldn't tell which Windows account started it. Turn that on in the app instead.
UpdateStartsAgain=Stream To Speaker starts again when Setup closes.
StartFailed=Setup couldn't start Stream To Speaker again. Start it from the Start menu.
StartAfterRestartFailed=Setup couldn't set Stream To Speaker to start after the restart. When you sign in, start it from the Start menu.
RestartNow=Restart now?
UninstallLeft=The uninstall couldn't remove everything Stream To Speaker put on this PC. Still there:%n%n%1
UninstallSkipped=The uninstall couldn't check some of the app's files. It left this work unfinished.%n%n%1
UninstallFinish=Run the current Setup, then uninstall Stream To Speaker again to finish.
UninstallRetry=To remove the rest, restart the PC, install Stream To Speaker again and uninstall it.

[Tasks]
Name: "desktopicon";   Description: "Create a desktop shortcut";       GroupDescription: "Shortcuts:"; Flags: unchecked
Name: "autostart";     Description: "Start {#MyAppName} when I sign in"; GroupDescription: "Startup:";   Flags: unchecked
; Offered on an update only, and never ticked by itself: Setup unticks it
; each time, also where an earlier run had it ticked (CurPageChanged), and
; a silent run does it only when /TASKS or /MERGETASKS names it
; (ReinstallAsked).
Name: "reinstalldriver"; Description: "{cm:ReinstallTask}"; GroupDescription: "{cm:ReinstallGroup}"; Flags: unchecked; Check: IsUpgrade

[InstallDelete]
; Replaced by Install-Driver.ps1.
Type: files; Name: "{app}\scripts\Pre-Install.ps1"

[Files]
; All artifacts come from installer\staging\, populated by
; installer\build-installer.ps1 (or the CI workflow's staging step)
; before ISCC runs. This decouples the .iss from WDK / Cargo output
; path conventions that vary by toolchain version.

; --- Scripts Setup also runs before installing ---
; Setup extracts these two to its own temporary folder to find a running
; copy before anything is installed (ExtractTemporaryFile); with solid
; compression, the files listed first are the quickest to extract.
Source: "{#SourcePath}\..\scripts\InstallerFunctions.ps1";    DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("InstallerFunctions.ps1")}')
Source: "{#SourcePath}\..\scripts\Find-RunningCopies.ps1";    DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Find-RunningCopies.ps1")}')

; --- Service binary ---
Source: "{#SourcePath}\staging\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion

; --- Driver package ---
Source: "{#SourcePath}\staging\StreamToSpeaker.sys"; DestDir: "{app}\driver"; Flags: ignoreversion; Check: RememberPayload('{#DriverHash("StreamToSpeaker.sys")}')
Source: "{#SourcePath}\staging\StreamToSpeaker.inf"; DestDir: "{app}\driver"; Flags: ignoreversion; Check: RememberPayload('{#DriverHash("StreamToSpeaker.inf")}')
; The .cat file only exists when the driver has been signed; an unsigned
; local build still produces an installer, whose driver Windows won't take.
#if HasDriverCatalog
Source: "{#SourcePath}\staging\StreamToSpeaker.cat"; DestDir: "{app}\driver"; Flags: ignoreversion; Check: RememberPayload('{#DriverHash("StreamToSpeaker.cat")}')
#endif

; --- The other scripts ---
Source: "{#SourcePath}\..\scripts\Install-Driver.ps1";        DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Install-Driver.ps1")}')
Source: "{#SourcePath}\..\scripts\Rename-Endpoint.ps1";       DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Rename-Endpoint.ps1")}')
Source: "{#SourcePath}\..\scripts\Reset-Install.ps1";         DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Reset-Install.ps1")}')
Source: "{#SourcePath}\..\scripts\Diagnose.ps1";              DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Diagnose.ps1")}')
Source: "{#SourcePath}\..\scripts\Set-FirewallRule.ps1";      DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Set-FirewallRule.ps1")}')
Source: "{#SourcePath}\..\scripts\Remove-SignInEntries.ps1";  DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Remove-SignInEntries.ps1")}')
Source: "{#SourcePath}\..\scripts\Remove-EarlierInstall.ps1"; DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Remove-EarlierInstall.ps1")}')
Source: "{#SourcePath}\..\scripts\Uninstall-Driver.ps1";      DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Uninstall-Driver.ps1")}')
Source: "{#SourcePath}\..\scripts\Remove-TestCertificate.ps1"; DestDir: "{app}\scripts"; Flags: ignoreversion; Check: RememberPayload('{#ScriptHash("Remove-TestCertificate.ps1")}')

; --- devcon.exe, from the Windows Driver Kit ---
; Creates the root-enumerated Stream To Speaker device and installs the
; driver on it. pnputil /add-driver /install only matches drivers against
; devices that already exist, and a root-enumerated device has to be
; created explicitly (devcon, or the SetupDi API). devcon install adds a
; device every time it runs, so Install-Driver.ps1 calls it only when it
; means to.
Source: "{#SourcePath}\staging\devcon.exe"; DestDir: "{app}\driver"; Flags: ignoreversion; Check: RememberPayload('{#DriverHash("devcon.exe")}')

; --- Test-signing certificate (test builds only) ---
; The certificate that signed a test build's driver. Install-Driver.ps1
; records it and then makes Windows trust it (LocalMachine Root and
; TrustedPublisher) before staging the driver; the uninstaller removes it.
#if TestSignedBuild
Source: "{#SourcePath}\staging\StreamToSpeaker.cer"; DestDir: "{app}\driver"; Flags: ignoreversion; Check: RememberPayload('{#DriverHash("StreamToSpeaker.cer")}')
#endif

; --- Docs ---
; LICENSE (MPL-2.0) covers the source; LICENSE-BINARIES.md covers the
; signed artifacts; LICENSE-INSTALLER.txt is the combined summary the
; user accepted on the wizard's license page. Install all three so the
; accepted terms stay on disk. A file of the person's with one of these
; names, in the folder they chose, stays theirs (OwnsDoc).
Source: "{#SourcePath}\..\README.md";           DestDir: "{app}"; Flags: ignoreversion; Check: OwnsDoc('README.md')
Source: "{#SourcePath}\..\LICENSE";             DestDir: "{app}"; Flags: ignoreversion; Check: OwnsDoc('LICENSE')
Source: "{#SourcePath}\..\LICENSE-BINARIES.md"; DestDir: "{app}"; Flags: ignoreversion; Check: OwnsDoc('LICENSE-BINARIES.md')
Source: "{#SourcePath}\LICENSE-INSTALLER.txt";  DestDir: "{app}"; Flags: ignoreversion; Check: OwnsDoc('LICENSE-INSTALLER.txt')

[Registry]
Root: HKLM64; Subkey: "SOFTWARE\StreamToSpeaker\Setup"; ValueType: string; ValueName: "FileHashes"; ValueData: "{code:InstalledFileHashes}"; AfterInstall: InstallCheckedDriver

[Icons]
; The Start-menu entry is always made: people find the app there, and it
; carries the app's AppUserModelID, which Windows needs to show the app's
; notifications under its name.
Name: "{group}\{#MyAppName}";         Filename: "{app}\{#MyAppExeName}"; AppUserModelID: "{#MyAppUserModelID}"
Name: "{commondesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; AppUserModelID: "{#MyAppUserModelID}"; Tasks: desktopicon; Check: DesktopIconWanted

[Run]
; The driver, the firewall rules and start-at-sign-in are set up in [Code]
; (InstallCheckedDriver and CurStepChanged), which reads back whether each step
; worked; [Run] entries can't.
; An update the app started has no box for it: Setup starts the app again
; itself then (CurStepChanged, ssDone).
Filename: "{app}\{#MyAppExeName}"; Description: "Start {#MyAppName}"; \
    Flags: nowait postinstall skipifsilent; Check: StartBoxOffered
Filename: "{sys}\notepad.exe"; Parameters: """{app}\logs\setup-problem.txt"""; Description: "{cm:RunOpenReport}"; Flags: nowait postinstall skipifsilent runasoriginaluser; Check: OfferReport
Filename: "{#MyAppURL}/issues/new"; Description: "{cm:RunOpenIssues}"; Flags: shellexec nowait postinstall skipifsilent runasoriginaluser; Check: OfferReport

[UninstallRun]
; Only CurUninstallStepChanged runs installed tools. Supersede each command
; saved by an earlier Setup so Inno cannot run it after the checked step.
Filename: "{sys}\cmd.exe"; Parameters: "/D /C exit 0"; Flags: runhidden waituntilterminated; RunOnceId: "KillService"
Filename: "{sys}\cmd.exe"; Parameters: "/D /C exit 0"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveDevice"
Filename: "{sys}\cmd.exe"; Parameters: "/D /C exit 0"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveDriver"
Filename: "{sys}\cmd.exe"; Parameters: "/D /C exit 0"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveTestCert"
Filename: "{sys}\cmd.exe"; Parameters: "/D /C exit 0"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveFirewallRules"
Filename: "{sys}\cmd.exe"; Parameters: "/D /C exit 0"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveSignInEntries"

[UninstallDelete]
; What the app's own tools write in the install folder, by name: the
; scripts' transcript, and the logs of the app's Repair and of installing
; the driver again. The logs folder goes only when that leaves it empty:
; in a folder the person chose it can hold files of their own.
Type: files; Name: "{app}\logs\install.log"
Type: files; Name: "{app}\logs\setup-problem.txt"
Type: files; Name: "{app}\logs\repair-output-*.log"
Type: files; Name: "{app}\logs\reinstall-driver-*.log"
Type: dirifempty; Name: "{app}\logs"

[Code]

const
  RunKey = 'HKCU\Software\Microsoft\Windows\CurrentVersion\Run';
  RunOnceKey = 'HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce';
  StartupApprovedKey = 'HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run';
  InstallerKey = 'SOFTWARE\StreamToSpeaker\Installer';
  // Setup's file hashes and the names of documents that belong to the
  // person. The driver step manages its certificate records separately.
  SetupKey = 'SOFTWARE\StreamToSpeaker\Setup';
  PersonsFilesValue = 'PersonsFiles';
  HashesValue = 'FileHashes';

type
#if Ver >= EncodeVer(7, 0, 0)
  TPayloadHandle = THandle;
#else
  TPayloadHandle = LongWord;
#endif
  TLockHandles = array of TPayloadHandle;
  TFileLocks = record
    Names: TStringList;
    Handles: TLockHandles;
  end;

var
  // Stream To Speaker was installed before this run, and where.
  Upgrading: Boolean;
  EarlierDir: String;
  // The person chose another folder than the earlier install's (set once
  // the folder is known, in PrepareToInstall).
  Moving: Boolean;
  // The close succeeded; the files are in place; Setup reached ssDone.
  Prepared, Installed, Finished: Boolean;
  // The app started this Setup to update itself (/APPUPDATE): the person
  // chose the update there. ReadyPassed: Setup has clicked Install for them.
  UpdatingFromApp, ReadyPassed, OtherCloseAgreed: Boolean;
  CheckedStartBox: Boolean;
  // Setup's documents that are the person's files in the install folder
  // ('|name|...|', in lower case), the same for the earlier install's
  // folder as recorded, the documents decided so far, and the folder they
  // were decided for (OwnsDoc).
  DocsTheirs, EarlierTheirs, DocsDecided, DocsFolder: String;
  DocsRead: Boolean;
  // Copies of the app Setup closes: the person's own, and another account's;
  // and how many of each the last try closed.
  CopiesMine, CopiesOther, CopiesMineClosed, CopiesOtherClosed: Integer;
  CopiesClosed: String;
  // PersonKnown: Setup could tell which account ran it. CanStartAsPerson:
  // it can start a program as that person, without administrator rights.
  // CanActAsPerson: what it runs as the original user changes that
  // person's own settings. ClosedMine, ClosedOther: Setup closed a copy of
  // the person's, of another account's (in this try or an earlier one).
  PersonKnown, CanStartAsPerson, CanActAsPerson, ClosedMine, ClosedOther: Boolean;
  // The person's start-at-sign-in entry is there, but turned off in Task
  // Manager or Settings.
  SignInTurnedOff: Boolean;
  ScriptsExtracted: Boolean;
  Payloads, UninstallHashes: TStringList;
  HasHashRecord, SkippedStep: Boolean;
  TasksPageSeen: Boolean;
  // What the scripts printed last.
  DriverResultLine, FirewallResultLine, CopiesLine, EarlierLine: String;
  // Uninstall: what couldn't be removed and uninstalling again may remove.
  LeftLines: String;
  // Uninstall: Windows removes a device of ours only when it restarts.
  RemovedAtRestart: Boolean;
  DriverOutcome, DriverProblem: String;
  DriverRestart, DriverReplaced, DriverNewOutput, DriverKeptBefore, DriverReinstalled: Boolean;
  DriverWasDefault, DriverIsDefault, DriverSoundMoved: Boolean;
  DriverExtrasRemoved, DriverExtrasLeft: Integer;
  FirewallOk, SignInSkipped: Boolean;
  EarlierResult: String;
  // Uninstall: the driver was running for a device when uninstall started.
  DriverWasLoaded: Boolean;

function GetCurrentProcessId: Cardinal;
  external 'GetCurrentProcessId@kernel32.dll stdcall';

function IsTestBuild(): Boolean;
begin
  Result := {#TestSignedBuild} <> 0;
end;

// A command-line switch such as /ALLOWSERVER, with or without "=value".
function HasSwitch(const Name: String): Boolean;
var
  I: Integer;
  P: String;
begin
  Result := False;
  for I := 1 to ParamCount do begin
    P := Uppercase(ParamStr(I));
    if (P = '/' + Uppercase(Name)) or (Pos('/' + Uppercase(Name) + '=', P) = 1) then begin
      Result := True;
      Exit;
    end;
  end;
end;

// Whether /TASKS or /MERGETASKS on the command line selects Task by name
// ("Task" or "*Task" in its comma-separated list).
function SwitchNamesTask(const Task: String): Boolean;
var
  I, Cut: Integer;
  P, List, Item: String;
begin
  Result := False;
  for I := 1 to ParamCount do begin
    P := ParamStr(I);
    List := '';
    if Pos('/TASKS=', Uppercase(P)) = 1 then
      List := Copy(P, Length('/TASKS=') + 1, Length(P))
    else if Pos('/MERGETASKS=', Uppercase(P)) = 1 then
      List := Copy(P, Length('/MERGETASKS=') + 1, Length(P));
    List := RemoveQuotes(List) + ',';
    Cut := Pos(',', List);
    while Cut > 0 do begin
      Item := Trim(Copy(List, 1, Cut - 1));
      List := Copy(List, Cut + 1, Length(List));
      if (CompareText(Item, Task) = 0) or (CompareText(Item, '*' + Task) = 0) then begin
        Result := True;
        Exit;
      end;
      Cut := Pos(',', List);
    end;
  end;
end;

// The command line speaks of start at sign-in: /TASKS, which sets every
// task, or /MERGETASKS naming autostart. Only then does a silent run
// change it, and only then does an update's tasks page keep the box as the
// switch set it rather than show the entry as it is.
// Setup shows no tasks page: a silent run, and an update the app started.
// The tasks then are the earlier install's, which say nothing of what the
// person wants now.
function NoTasksPage(): Boolean;
begin
  Result := WizardSilent or UpdatingFromApp;
end;

// The box on the last page that starts the app ([Run]).
function StartBoxOffered(): Boolean;
begin
  // Inno builds the list only when no restart is due. With /NORESTART
  // this distinguishes a pending restart even though both radios are hidden.
  CheckedStartBox := True;
  Result := not UpdatingFromApp;
end;

// The desktop shortcut on an update the app started: the earlier install's
// choice stands only while the shortcut is still there (the person may
// have deleted it since, and has no tasks page to say so).
function DesktopIconWanted(): Boolean;
begin
  Result := not UpdatingFromApp or FileExists(ExpandConstant('{commondesktop}\{#MyAppName}.lnk'));
end;

function SignInNamed(): Boolean;
begin
  Result := HasSwitch('TASKS') or SwitchNamesTask('autostart') or SwitchNamesTask('!autostart');
end;

// Setup runs as SYSTEM (a deployment tool): there is no person whose
// sign-in or session Setup could act for.
function RunningAsSystem(): Boolean;
begin
  Result := Pos('\config\systemprofile', Lowercase(GetEnv('USERPROFILE'))) > 0;
end;

function InstallLogPath(): String;
begin
  Result := ExpandConstant('{app}\logs\install.log');
end;

function SamePath(const A, B: String): Boolean;
begin
  Result := CompareText(RemoveBackslashUnlessRoot(A), RemoveBackslashUnlessRoot(B)) = 0;
end;

// The folder Setup installs in, once it is known (after the folder page, or
// from /DIR or the earlier install in a silent run).
function AppDir(): String;
begin
  Result := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
end;

// An argument in double quotes, as Windows reads a command line back:
// backslashes in front of the closing quote are doubled, so that a folder
// at a drive's root ("D:\") doesn't take the quote, and the arguments after
// it, into its name.
function Quoted(const S: String): String;
var
  Tail: String;
  I: Integer;
begin
  Tail := '';
  I := Length(S);
  while (I > 0) and (S[I] = '\') do begin
    Tail := Tail + '\';
    I := I - 1;
  end;
  Result := '"' + S + Tail + '"';
end;

// The person chose another folder than the earlier install's.
function IsMoving(): Boolean;
begin
  Result := (EarlierDir <> '') and not SamePath(EarlierDir, AppDir());
end;

// For [Tasks]: offered on an update only.
function IsUpgrade(): Boolean;
begin
  Result := Upgrading;
end;

// Setup's record of the person's own files in the earlier install's
// folder, and where the install stays in that folder, the starting point
// for this one (OwnsDoc).
procedure ReadDocsRecord();
var
  Recorded: String;
begin
  if DocsRead then
    Exit;
  DocsRead := True;
  EarlierTheirs := '|';
  if Upgrading and RegQueryStringValue(HKLM64, SetupKey, PersonsFilesValue, Recorded) and (Recorded <> '') then
    EarlierTheirs := Recorded;
  if (EarlierDir <> '') and not IsMoving() then
    DocsTheirs := EarlierTheirs
  else
    DocsTheirs := '|';
end;

// Setup's four documents (README.md and the licence files) go into the
// install folder only where they can't be files of the person's. At the
// first install in a folder (a new install, or one in another folder than
// the earlier install's), a file with one of their names that is there
// already is the person's: Setup leaves it as it is and records its name
// (WriteDocsRecord), and later updates leave it alone too. Inno Setup
// removes at uninstall only the files it wrote, so it never removes one of
// theirs either. Setup can call this more than once for each document:
// the first call for the folder decides.
function OwnsDoc(const Name: String): Boolean;
var
  Here, Key: String;
begin
  Result := True;
  Here := '';
  try
    Here := AppDir();
  except
    Here := '';
  end;
  // The folder isn't known yet: nothing is decided now.
  if Here = '' then
    Exit;
  // Asked before for another folder (the person chose again): decided anew.
  if CompareText(Here, DocsFolder) <> 0 then begin
    DocsFolder := Here;
    DocsDecided := '';
    DocsRead := False;
  end;
  ReadDocsRecord();
  Key := '|' + Lowercase(Name) + '|';
  if Pos(Key, '|' + DocsDecided) = 0 then begin
    DocsDecided := DocsDecided + Lowercase(Name) + '|';
    if not FileExists(AddBackslash(Here) + Name) then
      // Not there (any more): Setup's own from now on.
      StringChangeEx(DocsTheirs, Key, '|', True)
    else if (EarlierDir = '') or IsMoving() then begin
      DocsTheirs := DocsTheirs + Lowercase(Name) + '|';
      Log('Leaving ' + Name + ' in ' + Here + ' as it is: a file of the person''s own.');
    end;
  end;
  Result := Pos(Key, DocsTheirs) = 0;
end;

// Once the files are in place: which of Setup's documents in the folder
// are the person's, for the next update and for moving the app elsewhere.
procedure WriteDocsRecord();
begin
  if not DocsRead then
    Exit;
  if DocsTheirs = '|' then begin
    RegDeleteValue(HKLM64, SetupKey, PersonsFilesValue);
    RegDeleteKeyIfEmpty(HKLM64, SetupKey);
  end else if not RegWriteStringValue(HKLM64, SetupKey, PersonsFilesValue, DocsTheirs) then
    Log('Could not record the person''s own files: ' + DocsTheirs);
end;

// The record goes with the install.
procedure RemoveSetupRecord();
begin
  RegDeleteValue(HKLM64, SetupKey, HashesValue);
  RegDeleteValue(HKLM64, SetupKey, PersonsFilesValue);
  RegDeleteKeyIfEmpty(HKLM64, SetupKey);
  RegDeleteKeyIfEmpty(HKLM64, 'SOFTWARE\StreamToSpeaker');
end;

function UninstallKeyName(): String;
begin
  Result := ExpandConstant('Software\Microsoft\Windows\CurrentVersion\Uninstall\{#emit SetupSetting("AppId")}_is1');
end;

// Whether Windows started with test signing on: SystemStartOptions holds
// the options of the current boot, and isn't translated.
function TestSigningOn(): Boolean;
var
  Options: String;
begin
  Result := False;
  if RegQueryStringValue(HKLM64, 'SYSTEM\CurrentControlSet\Control', 'SystemStartOptions', Options) then
    Result := Pos(' TESTSIGNING ', ' ' + Uppercase(Options) + ' ') > 0;
end;

// The value after "Key=" in a result line.
function ResultField(const Line, Key: String): String;
var
  S: String;
  P: Integer;
begin
  Result := '';
  P := Pos(' ' + Key + '=', Line);
  if P = 0 then
    Exit;
  S := Copy(Line, P + Length(Key) + 2, Length(Line));
  P := Pos(' ', S);
  if P > 0 then
    S := Copy(S, 1, P - 1);
  Result := S;
end;

// The first word after a line's "name: ".
function ResultWord(const Line, Name: String): String;
begin
  Result := '';
  if Line = '' then
    Exit;
  Result := Copy(Line, Length(Name) + 3, Length(Line));
  if Pos(' ', Result) > 0 then
    Result := Copy(Result, 1, Pos(' ', Result) - 1);
end;

procedure DriverStatus(const MessageKey: String);
begin
  WizardForm.StatusLabel.Caption := CustomMessage(MessageKey);
  Log(WizardForm.StatusLabel.Caption);
  WizardForm.StatusLabel.Refresh;
end;

procedure ScriptOutput(const S: String; const Error, FirstLine: Boolean);
begin
  if Error then begin
    Log('Reading the script''s output failed: ' + S);
    Exit;
  end;
  Log(S);
  if Pos('installing the driver: ', S) = 1 then
    DriverStatus('StatusDriver')
  else if Pos('driver-step-result: ', S) = 1 then
    DriverResultLine := S
  else if Pos('firewall-rule-result: ', S) = 1 then
    FirewallResultLine := S
  else if Pos('running-copies: ', S) = 1 then
    CopiesLine := S
  else if Pos('earlier-install-result: ', S) = 1 then
    EarlierLine := S
  else if Pos('left: ', S) = 1 then
    LeftLines := LeftLines + '- ' + Copy(S, 7, Length(S)) + #13#10
  else if Pos('removed-at-restart: ', S) = 1 then
    RemovedAtRestart := True;
end;

// Runs a script in 64-bit Windows PowerShell (the one whose registry view
// and System32 are the real ones) and logs what it prints. Returns False
// when it couldn't be started.
function RunPowerShell(const ScriptPath, Params: String; var ResultCode: Integer): Boolean;
begin
  try
#if Ver >= EncodeVer(7, 0, 0)
    Result := ExecAndLogOutputWithNativeSysDir(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
#else
    Result := ExecAndLogOutput(ExpandConstant('{sysnative}\WindowsPowerShell\v1.0\powershell.exe'),
#endif
      '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + ScriptPath + '"' + Params,
      ExtractFileDir(ScriptPath), SW_HIDE, ewWaitUntilTerminated, ResultCode, @ScriptOutput);
  except
    Log('Running ' + ScriptPath + ' failed: ' + GetExceptionMessage);
    Result := False;
  end;
  if Result then
    Log(ExtractFileName(ScriptPath) + ' exit code ' + IntToStr(ResultCode))
  else
    Log(ExtractFileName(ScriptPath) + ' could not be started');
end;

// One of the installed scripts, in the install folder.
function RunScript(const Script, Params: String; var ResultCode: Integer): Boolean;
begin
  Result := RunPowerShell(ExpandConstant('{app}\scripts\') + Script, Params, ResultCode);
end;

// Enroll each packaged file before Inno attempts its copy. Even if a copy
// is skipped, the installed bytes must match before Setup can use them.
function RememberPayload(const Entry: String): Boolean;
begin
  if Payloads = nil then
    Payloads := TStringList.Create;
  if Payloads.IndexOf(Entry) < 0 then
    Payloads.Add(Entry);
  Result := True;
end;

function OpenName(Name: String; Access, Share: Cardinal; Security: TPayloadHandle;
  Disposition, Flags: Cardinal; Template: TPayloadHandle): TPayloadHandle;
  external 'CreateFileW@kernel32.dll stdcall';
function CloseName(Handle: TPayloadHandle): Integer;
  external 'CloseHandle@kernel32.dll stdcall';

#if Ver < EncodeVer(7, 0, 0)
function DisableWow64Redirection(var Previous: TPayloadHandle): Integer;
  external 'Wow64DisableWow64FsRedirection@kernel32.dll stdcall';
function RestoreWow64Redirection(Previous: TPayloadHandle): Integer;
  external 'Wow64RevertWow64FsRedirection@kernel32.dll stdcall';
#endif

// Use the same native filesystem view as [Files], GetSHA256OfFile and
// 64-bit PowerShell, including when the chosen path is under System32.
function OpenPayloadName(const Name: String): TPayloadHandle;
var
  Path: String;
  Error: Integer;
#if Ver < EncodeVer(7, 0, 0)
  Previous: TPayloadHandle;
#endif
begin
#if Ver >= EncodeVer(7, 0, 0)
  Path := ApplyPathRedirRulesForCurrentProcess(True, Name);
#else
  if Copy(Name, 1, 4) = '\\?\' then Path := Name
  else if Copy(Name, 1, 2) = '\\' then Path := '\\?\UNC\' + Copy(Name, 3, Length(Name))
  else Path := '\\?\' + Name;
  if DisableWow64Redirection(Previous) = 0 then RaiseException(SysErrorMessage(DLLGetLastError));
  try
#endif
    // GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING, BACKUP_SEMANTICS |
    // OPEN_REPARSE_POINT.
    Result := OpenName(Path, $80000000, 1, 0, 3, $02200000, 0);
    Error := DLLGetLastError;
#if Ver < EncodeVer(7, 0, 0)
  finally
    RestoreWow64Redirection(Previous);
  end;
#endif
  if Result = TPayloadHandle(-1) then RaiseException(Name + ': ' + SysErrorMessage(Error));
end;

// What Setup runs later opens these files by their ordinary paths: keep each
// one open, shared for reading only, so that it can't be changed meanwhile.
procedure LockName(const Name: String; var Locks: TFileLocks);
var
  I, N: Integer;
  H: TPayloadHandle;
begin
  if Locks.Names = nil then Locks.Names := TStringList.Create;
  for I := 0 to Locks.Names.Count - 1 do
    if Locks.Names[I] = Name then Exit;
  H := OpenPayloadName(Name);
  N := GetArrayLength(Locks.Handles);
  SetArrayLength(Locks.Handles, N + 1);
  Locks.Handles[N] := H;
  Locks.Names.Add(Name);
end;

function LockedHash(const Relative: String; var Locks: TFileLocks): String;
var
  Path: String;
#if Ver < EncodeVer(7, 0, 0)
  Previous: Boolean;
#endif
begin
  Path := AddBackslash(AppDir()) + Relative;
  LockName(Path, Locks);
#if Ver >= EncodeVer(7, 0, 0)
  Result := GetSHA256OfFile(ApplyPathRedirRulesForCurrentProcess(True, Path));
#else
  Previous := EnableFsRedirection(False);
  try
    Result := GetSHA256OfFile(Path);
  finally
    EnableFsRedirection(Previous);
  end;
#endif
end;

procedure UnlockFiles(var Locks: TFileLocks);
var
  I: Integer;
begin
  for I := GetArrayLength(Locks.Handles) - 1 downto 0 do CloseName(Locks.Handles[I]);
  SetArrayLength(Locks.Handles, 0);
  if Locks.Names <> nil then Locks.Names.Free;
  Locks.Names := nil;
end;

function PayloadHashes(var Locks: TFileLocks): String;
var
  I: Integer;
  Path, Hash, RecordText: String;
begin
  RecordText := '';
  for I := 0 to Payloads.Count - 1 do begin
    Path := Copy(Payloads[I], 66, Length(Payloads[I]));
    Hash := LockedHash(Path, Locks);
    if CompareText(Hash, Copy(Payloads[I], 1, 64)) <> 0 then
      RaiseException('The installed file differs from the copy in Setup: ' + Path);
    RecordText := RecordText + Hash + ' ' + Path + #13#10;
  end;
  Result := RecordText;
end;

// Inno writes this value after copying the files, while an error can still
// roll the install back. Setup reacquires the locks before it runs a script.
function InstalledFileHashes(Param: String): String;
var
  Locks: TFileLocks;
begin
  try
    Result := PayloadHashes(Locks);
  finally
    UnlockFiles(Locks);
  end;
end;

function RecordedHash(const Relative: String): String;
var
  I: Integer;
begin
  Result := '';
  for I := 0 to UninstallHashes.Count - 1 do
    if (Copy(UninstallHashes[I], 65, 1) = ' ') and
        (CompareText(Copy(UninstallHashes[I], 66, Length(UninstallHashes[I])), Relative) = 0) then begin
      Result := Copy(UninstallHashes[I], 1, 64);
      Exit;
    end;
end;

procedure CheckUninstallFile(const Relative: String; var Locks: TFileLocks);
var
  Expected: String;
begin
  Expected := RecordedHash(Relative);
  if Expected = '' then
    RaiseException(Relative + ' is missing from Setup''s record.');
  if CompareText(LockedHash(Relative, Locks), Expected) <> 0 then
    RaiseException(Relative + ' differs from Setup''s record.');
end;

procedure UninstallScript(const Script, Step, Params: String);
var
  Locks: TFileLocks;
  Code: Integer;
  Args, Cer: String;
begin
  Args := Params;
  Cer := 'driver\StreamToSpeaker.cer';
  try
    try
      if HasHashRecord then begin
        CheckUninstallFile('scripts\' + Script, Locks);
        CheckUninstallFile('scripts\InstallerFunctions.ps1', Locks);
        if Script = 'Uninstall-Driver.ps1' then
          CheckUninstallFile('driver\devcon.exe', Locks);
      end;
      if Script = 'Remove-TestCertificate.ps1' then begin
        // With no certificate file the script uses the thumbprints in HKLM.
        if not HasHashRecord then
          Args := ' -CerPath ' + Quoted(AddBackslash(AppDir()) + Cer)
        else if (RecordedHash(Cer) <> '') and FileExists(AddBackslash(AppDir()) + Cer) then begin
          CheckUninstallFile(Cer, Locks);
          Args := ' -CerPath ' + Quoted(AddBackslash(AppDir()) + Cer);
        end;
      end;
    except
      Log('Skipped ' + Step + ': ' + GetExceptionMessage);
      LeftLines := LeftLines + '- Skipped ' + Step + '.' + #13#10;
      SkippedStep := True;
      Exit;
    end;
    RunScript(Script, Args, Code);
  finally
    UnlockFiles(Locks);
  end;
end;

// reg.exe as the account that ran Setup (the person, not the
// administrator who may have approved the elevation). Returns its exit
// code, -1 when it couldn't be started.
function RegAsOriginalUser(const Params: String): Integer;
var
  Code: Integer;
begin
  Result := -1;
  try
    if ExecAsOriginalUser(ExpandConstant('{sys}\reg.exe'), Params + ' /reg:64', '', SW_HIDE,
                          ewWaitUntilTerminated, Code) then
      Result := Code;
  except
    Log('reg.exe as the original user failed: ' + GetExceptionMessage);
  end;
end;

function SignInEntryExists(): Boolean;
begin
  Result := RegAsOriginalUser('query "' + RunKey + '" /v "{#MyAppName}"') = 0;
end;

// The folders a copy that Setup closes runs from: the install folder, and
// the earlier install's when the person chose another one.
function CopyFolders(): String;
begin
  Result := AppDir();
  if IsMoving() then
    Result := Result + '|' + EarlierDir;
end;

// Finds the running copies (and with Close, closes them) through
// Find-RunningCopies.ps1, extracted to Setup's own temporary folder (only
// administrators can change files there while Setup runs elevated).
function FindCopies(const Close: Boolean): Boolean;
var
  Code: Integer;
  Params: String;
begin
  if not ScriptsExtracted then begin
    ExtractTemporaryFile('InstallerFunctions.ps1');
    ExtractTemporaryFile('Find-RunningCopies.ps1');
    ScriptsExtracted := True;
  end;
  Params := ' -Folders ' + Quoted(CopyFolders()) + ' -SetupProcessId ' + IntToStr(GetCurrentProcessId());
  if Close then begin
    Params := Params + ' -Close';
    if UpdatingFromApp and not WizardSilent and not OtherCloseAgreed then
      Params := Params + ' -OnlyMine';
  end;
  CopiesLine := '';
  RunPowerShell(ExpandConstant('{tmp}\Find-RunningCopies.ps1'), Params, Code);
  CopiesMine := StrToIntDef(ResultField(CopiesLine, 'mine'), 0);
  CopiesOther := StrToIntDef(ResultField(CopiesLine, 'other'), 0);
  CopiesMineClosed := StrToIntDef(ResultField(CopiesLine, 'closed-mine'), 0);
  CopiesOtherClosed := StrToIntDef(ResultField(CopiesLine, 'closed-other'), 0);
  CopiesClosed := ResultField(CopiesLine, 'closed');
  PersonKnown := ResultField(CopiesLine, 'person') = 'known';
  CanStartAsPerson := ResultField(CopiesLine, 'start') = 'yes';
  CanActAsPerson := ResultField(CopiesLine, 'settings') = 'yes';
  SignInTurnedOff := ResultField(CopiesLine, 'signin') = 'off';
  if (CopiesLine = '') or (CopiesClosed = 'error') then begin
    if UpdatingFromApp and not WizardSilent then begin
      CopiesClosed := 'error';
      Log('Could not check running copies for the update.');
      Result := False;
      Exit;
    end;
    // The script couldn't run (a policy may block PowerShell): Setup goes
    // on as Inno Setup does by itself, and Windows' Restart Manager closes a
    // copy that holds a file Setup replaces. It starts no app: it can't
    // tell whether the app would run with administrator rights.
    Log('Could not look for running copies of Stream To Speaker; going on without.');
    CopiesMine := 0;
    CopiesOther := 0;
    CopiesMineClosed := 0;
    CopiesOtherClosed := 0;
    CopiesClosed := 'none';
    PersonKnown := False;
    CanStartAsPerson := False;
    CanActAsPerson := True;
    SignInTurnedOff := False;
  end;
  // Also when another copy couldn't be closed, and kept from an earlier
  // try: Install can be clicked again after a close that failed.
  if CopiesMineClosed > 0 then
    ClosedMine := True;
  if CopiesOtherClosed > 0 then
    ClosedOther := True;
  Result := (CopiesClosed <> 'failed') and not (Close and (CopiesOther > 0) and (CopiesClosed = 'none'));
end;

// Records the thumbprint of a test certificate an earlier build left (its
// .cer file), before anything can make the file go away, so that the
// uninstaller can always remove the certificate. A file that isn't one of
// our certificates is recorded too, and ignored at removal (subject check).
procedure RecordCertificate(const CerFile: String);
var
  Thumb, Existing: String;
begin
  if not FileExists(CerFile) then
    Exit;
  try
    Thumb := Uppercase(GetSHA1OfFile(CerFile));
  except
    Log('Could not read ' + CerFile + ': ' + GetExceptionMessage);
    Exit;
  end;
  if not RegQueryMultiStringValue(HKLM64, InstallerKey, 'TestCertificates', Existing) then
    Existing := '';
  if Pos(Thumb, Uppercase(Existing)) > 0 then
    Exit;
  if Existing <> '' then
    Existing := Existing + #0;
  if RegWriteMultiStringValue(HKLM64, InstallerKey, 'TestCertificates', Existing + Thumb) then
    Log('Recorded the earlier test certificate ' + Thumb)
  else
    Log('Could not record the earlier test certificate ' + Thumb);
end;

// Where the earlier build's files are (and its .cer, if a test build).
function EarlierAppDir(): String;
begin
  if Moving then
    Result := EarlierDir
  else
    Result := ExpandConstant('{app}');
end;

function InitializeSetup(): Boolean;
begin
  Result := True;
  Upgrading := RegKeyExists(HKLM64, UninstallKeyName());
  EarlierDir := '';
  if Upgrading and RegQueryStringValue(HKLM64, UninstallKeyName(), 'Inno Setup: App Path', EarlierDir) then
    EarlierDir := RemoveBackslashUnlessRoot(EarlierDir);
  if EarlierDir <> '' then
    Log('The earlier install is in ' + EarlierDir);
  UpdatingFromApp := HasSwitch('APPUPDATE');
  if UpdatingFromApp then
    Log('Started by Stream To Speaker to update it (/APPUPDATE).');
end;

// Setup starts the app again: it closed the person's own copy, and can
// start a program as that person, without administrator rights (not when
// Setup was started with those rights, by "Run as administrator" or from an
// elevated prompt: the app would run with them; and not as SYSTEM).
function StartsAgain(): Boolean;
begin
  Result := ClosedMine and CanStartAsPerson and not RunningAsSystem();
end;

// The lines that follow the outcome on the last page.
function ExtraLines(): String;
begin
  Result := '';
  if DriverExtrasRemoved > 0 then
    Result := Result + #13#10#13#10 + CustomMessage('ExtrasRemoved');
  if DriverExtrasLeft > 0 then
    Result := Result + #13#10#13#10 + CustomMessage('ExtrasLeft');
  if DriverSoundMoved then
    Result := Result + #13#10#13#10 + CustomMessage('SoundMoved');
  if EarlierResult = 'not-empty' then
    Result := Result + #13#10#13#10 + FmtMessage(CustomMessage('EarlierNotEmpty'), [ExpandConstant('{app}'), EarlierDir])
  else if EarlierResult = 'left-alone' then
    Result := Result + #13#10#13#10 + FmtMessage(CustomMessage('EarlierLeftAlone'), [ExpandConstant('{app}'), EarlierDir]);
  if not FirewallOk then
    Result := Result + #13#10#13#10 + CustomMessage('FirewallFailed');
  if SignInSkipped then begin
    if PersonKnown then
      Result := Result + #13#10#13#10 + CustomMessage('SignInNotSet')
    else
      Result := Result + #13#10#13#10 + CustomMessage('SignInNotSetUnknown');
  end;
end;

function ReportSaved(): Boolean;
begin
  Result := (ResultField(DriverResultLine, 'report') = '1') and
    FileExists(ExpandConstant('{app}\logs\setup-problem.txt'));
end;

function OfferReport(): Boolean;
begin
  Result := CanStartAsPerson and not RunningAsSystem() and ReportSaved();
end;

function FailureText(): String;
var
  LogPath, Diagnose: String;
begin
  LogPath := InstallLogPath();
  // For a report, what the diagnosis script prints and not the install log
  // itself: the log names the account and the PC, which the script
  // replaces where it finds them.
  Diagnose := 'powershell -NoProfile -ExecutionPolicy Bypass -File "' + ExpandConstant('{app}\scripts\Diagnose.ps1') + '"';
  if DriverOutcome = 'stage-failed' then begin
    if DriverKeptBefore then
      Result := CustomMessage('StageFailedKept')
    else
      Result := CustomMessage('StageFailed');
  end else if DriverOutcome = 'trust-failed' then
    Result := CustomMessage('TrustFailed')
  else if DriverOutcome = 'test-signing-off' then
    Result := CustomMessage('TestSigningOff')
  else if DriverOutcome = 'device-failed' then begin
    if DriverKeptBefore then
      Result := CustomMessage('DeviceFailedKept')
    else
      Result := CustomMessage('DeviceFailed');
  end else if DriverOutcome = 'driver-not-started' then begin
    if (DriverProblem = '52') and IsTestBuild() then
      Result := CustomMessage('NotStartedTestBuild')
    else if DriverProblem = '52' then
      Result := CustomMessage('NotStartedSignature')
    else if DriverProblem = '48' then
      Result := CustomMessage('NotStartedPolicy')
    else if DriverProblem = '22' then
      Result := CustomMessage('NotStartedTurnedOff')
    else
      Result := FmtMessage(CustomMessage('NotStarted'), [DriverProblem]);
  end else if DriverOutcome = 'endpoint-missing' then
    Result := CustomMessage('EndpointMissing')
  else if DriverOutcome = 'endpoint-off' then
    Result := CustomMessage('EndpointOff')
  else
    Result := FmtMessage(CustomMessage('ScriptFailed'), [LogPath]);
  if ReportSaved() then
    Result := Result + #13#10#13#10 + FmtMessage(CustomMessage('ReportSaved'), [ExpandConstant('{app}\logs\setup-problem.txt')])
  else if DriverOutcome <> 'script-failed' then
    Result := Result + #13#10#13#10 + FmtMessage(CustomMessage('ReportFallback'), [Diagnose]);
end;

function OutcomeText(): String;
begin
  if DriverOutcome <> 'ok' then
    Result := FailureText()
  else if not Upgrading then
    Result := CustomMessage('DoneNew')
  else if DriverReinstalled and DriverWasDefault and not DriverIsDefault and not DriverSoundMoved then
    Result := CustomMessage('DoneReinstalledLost')
  else if DriverReinstalled then
    Result := CustomMessage('DoneReinstalled')
  else if DriverSoundMoved then
    // The line that says so follows (ExtraLines).
    Result := CustomMessage('DoneUpdated')
  else if DriverWasDefault and DriverIsDefault then
    Result := CustomMessage('DoneStillDefault')
  else if DriverWasDefault then
    Result := CustomMessage('DoneLostDefault')
  else
    Result := CustomMessage('DoneUpdated');
  Result := Result + ExtraLines();
end;

function RestartOnFinishedPage(): Boolean;
begin
  Result := DriverRestart or WizardForm.YesRadio.Visible or
    (UpdatingFromApp and not WizardSilent and not CheckedStartBox);
end;

// An update the app started ended with nothing to say: the app is updated
// and starts again, the driver step worked without installing the driver
// again, Windows plays where it played, and no restart is due.
function QuietEnd(): Boolean;
begin
  Result := UpdatingFromApp and Upgrading and StartsAgain() and not RestartOnFinishedPage() and
    (DriverOutcome = 'ok') and not DriverReinstalled and
    not (DriverWasDefault and not DriverIsDefault) and (ExtraLines() = '');
end;

// An update the app started goes straight to installing: the person chose
// it in the app, it goes to the folder the app is in (/DIR=), and there is
// nothing to choose. Its last page shows only when it has something to say.
function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := False;
  if not UpdatingFromApp then
    Exit;
  case PageID of
    wpWelcome, wpLicense, wpSelectDir, wpSelectProgramGroup, wpSelectTasks:
      Result := True;
    wpFinished:
      Result := QuietEnd();
  end;
end;

procedure UpdateFinishedPage();
var
  Text: String;
  Grow: Integer;
  OffersStart: Boolean;
begin
  WizardForm.FinishedLabel.ShowAccelChar := False;
  // The box that starts the app is offered only when Setup can start the
  // app as the person, without administrator rights: otherwise the box
  // would start it as the account Setup runs as, with those rights. Inno
  // Setup starts a ticked entry whether or not its list is shown, so the
  // entry is unticked before the list is hidden.
  OffersStart := CanStartAsPerson and not RunningAsSystem();
  if not UpdatingFromApp and (WizardForm.RunList.Items.Count > 0) then begin
    if not OffersStart then begin
      WizardForm.RunList.Checked[0] := False;
      WizardForm.RunList.Visible := False;
    end else if Upgrading and not ClosedMine then
      // On an update, the box is ticked only when Setup closed the
      // person's own copy: it starts no copy for someone who ran none.
      WizardForm.RunList.Checked[0] := False;
  end;
  if RestartOnFinishedPage() then begin
    // What happened comes first, then why Windows must restart, then what
    // to do about the app.
    if (DriverOutcome = 'ok') and DriverReinstalled then
      Text := CustomMessage('DoneReinstalled') + ExtraLines()
    else if DriverOutcome = 'ok' then
      Text := CustomMessage('DoneUpdated') + ExtraLines()
    else
      Text := OutcomeText();
    if not DriverRestart then
      Text := Text + #13#10#13#10 + CustomMessage('RestartWindows')
    else if DriverReplaced then
      Text := Text + #13#10#13#10 + CustomMessage('RestartReplacing')
    else
      Text := Text + #13#10#13#10 + CustomMessage('RestartStarting');
    if StartsAgain() then begin
      if WizardForm.YesRadio.Visible then
        Text := Text + ' ' + CustomMessage('RestartAppAgain')
      else
        Text := Text + ' ' + CustomMessage('UpdateStartsAgain');
    end else if ClosedMine then
      Text := Text + ' ' + CustomMessage('RestartStartYourself')
    else if (DriverOutcome = 'ok') and not Upgrading then
      Text := Text + #13#10#13#10 + CustomMessage('NextAfterRestart');
    if WizardForm.YesRadio.Visible then
      Text := Text + #13#10#13#10 + CustomMessage('RestartNow')
    else
      Text := Text + #13#10#13#10 + SetupMessage(msgClickFinish);
  end else begin
    Text := OutcomeText();
    if not OffersStart then begin
      if PersonKnown then
        Text := Text + #13#10#13#10 + CustomMessage('StartYourself')
      else
        Text := Text + #13#10#13#10 + CustomMessage('StartYourselfUnknown');
    end else if UpdatingFromApp and StartsAgain() then
      // No box to tick here: the app comes back by itself.
      Text := Text + #13#10#13#10 + CustomMessage('UpdateStartsAgain');
    Text := Text + #13#10#13#10 + SetupMessage(msgClickFinish);
  end;
  WizardForm.FinishedLabel.Caption := Text;
  Grow := WizardForm.AdjustLabelHeight(WizardForm.FinishedLabel);
  WizardForm.RunList.Top := WizardForm.RunList.Top + Grow;
  WizardForm.YesRadio.Top := WizardForm.YesRadio.Top + Grow;
  WizardForm.NoRadio.Top := WizardForm.NoRadio.Top + Grow;
  Log('Showing the last page of Setup (process ' + IntToStr(GetCurrentProcessId()) + '). Programs offered: ' +
      IntToStr(WizardForm.RunList.Items.Count) + '.');
end;

// A first install adds the sound driver, and this PC's sound may stop for
// a moment while it does: the page with Install says so, under its own
// sentence, before the person clicks. The label keeps the height it grew
// to, so the list under it moves down once however often the page shows.
procedure SayDriverOnReadyPage();
var
  Notice: String;
  Grow: Integer;
begin
  Notice := CustomMessage('ReadyDriver');
  if Pos(Notice, WizardForm.ReadyLabel.Caption) > 0 then
    Exit;
  WizardForm.ReadyLabel.Caption := WizardForm.ReadyLabel.Caption + #13#10#13#10 + Notice;
  Grow := WizardForm.AdjustLabelHeight(WizardForm.ReadyLabel);
  WizardForm.ReadyMemo.Top := WizardForm.ReadyMemo.Top + Grow;
  WizardForm.ReadyMemo.Height := WizardForm.ReadyMemo.Height - Grow;
end;

// On an update the "start at sign-in" box shows what is set now for the
// account that ran Setup (the person may have changed it in the app since),
// unless the command line speaks of it (SignInNamed), and Setup then does
// what the box says. The box that installs the driver again starts
// unticked on every update.
procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID = wpSelectTasks) and not TasksPageSeen then begin
    TasksPageSeen := True;
    if Upgrading and not SwitchNamesTask('reinstalldriver') then
      WizardSelectTasks('!reinstalldriver');
    if Upgrading and not WizardSilent and not RunningAsSystem() and not SignInNamed() then begin
      if SignInEntryExists() then
        WizardSelectTasks('autostart')
      else
        WizardSelectTasks('!autostart');
    end;
  end else if (CurPageID = wpReady) and UpdatingFromApp and not WizardSilent and not ReadyPassed then begin
    // Use the ordinary Install button, which asks about other accounts.
    // Post the click so the wizard can finish showing the page first.
    // After Cancel or Back the person decides whether to click it again.
    ReadyPassed := True;
    PostMessage(WizardForm.NextButton.Handle, $00F5, 0, 0); // BM_CLICK
  end else if (CurPageID = wpReady) and not Upgrading and not WizardSilent then
    SayDriverOnReadyPage()
  else if CurPageID = wpFinished then
    UpdateFinishedPage();
end;

// The question comes once the person has clicked Install, never before
// they have chosen to install; Cancel keeps them on this page with
// Stream To Speaker running. Silent installs don't ask, and an update the
// app started asks only when a copy runs in another account too.
function NextButtonClick(CurPageID: Integer): Boolean;
var
  Body: String;
begin
  Result := True;
  if (CurPageID <> wpReady) or WizardSilent then
    Exit;
  OtherCloseAgreed := False;
  FindCopies(False);
  if CopiesMine + CopiesOther = 0 then
    Exit;
  // An update the app started: the person chose it in their own copy, which
  // said that it closes. Setup asks only for a copy in another account.
  if UpdatingFromApp and (CopiesOther = 0) then
    Exit;
  // "Another account" only when Setup could tell whose copies they are;
  // "starts it again" only when it can.
  if not PersonKnown then
    Body := CustomMessage('CloseUnknown')
  else if (CopiesMine > 0) and (CopiesOther > 0) and CanStartAsPerson then
    Body := CustomMessage('CloseBoth')
  else if (CopiesMine > 0) and (CopiesOther > 0) then
    Body := CustomMessage('CloseBothNoStart')
  else if CopiesOther > 0 then
    Body := CustomMessage('CloseOther')
  else if CanStartAsPerson then
    Body := CustomMessage('CloseMine')
  else
    Body := CustomMessage('CloseMineNoStart');
  Result := SuppressibleTaskDialogMsgBox(CustomMessage('CloseInstruction'), Body, mbConfirmation,
    MB_OKCANCEL, [CustomMessage('CloseButton')], 0, IDOK) = IDOK;
  OtherCloseAgreed := Result and (CopiesOther > 0);
end;

// Runs once the person has clicked Install (or right away when silent),
// before anything on the PC changes. A non-empty result stops Setup with
// that message and exit code 7.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Version: TWindowsVersion;
begin
  Result := '';
  Prepared := False;
  Moving := IsMoving();
  if Moving then
    Log('The earlier install is in ' + EarlierDir + '; Stream To Speaker goes to ' + AppDir());
  GetWindowsVersionEx(Version);
  if (Version.ProductType <> VER_NT_WORKSTATION) and not HasSwitch('ALLOWSERVER') then
    Result := CustomMessage('ServerRefused')
  else if IsTestBuild() and not TestSigningOn() and not HasSwitch('ALLOWTESTBUILD') then begin
    Result := CustomMessage('TestBuildRefused');
    // For whoever tests drivers and reads the log; not on the page.
    Log('On a PC that loads test-signed drivers in another way (a kernel debugger, signature enforcement turned off at boot), run Setup with /ALLOWTESTBUILD.');
  end;
  if Result <> '' then begin
    Log('Setup stops before changing anything: ' + Result);
    Exit;
  end;
  // Closing the app comes last but one before the files go in, so that
  // nothing can stop Setup between the two.
  if not FindCopies(True) then begin
    // By what still runs: a copy of the person's, or only another account's.
    if CopiesClosed = 'error' then
      Result := CustomMessage('CheckCopiesFailed')
    else if CopiesClosed = 'none' then
      Result := CustomMessage('ClosePermission')
    else if CopiesMine > CopiesMineClosed then
      Result := CustomMessage('CloseFailedMine')
    else if PersonKnown and (CopiesOther > CopiesOtherClosed) then
      Result := CustomMessage('CloseFailedOther')
    else
      Result := CustomMessage('CloseFailedUnknown');
    // The person's own copy is closed although another couldn't be: it
    // starts again when Setup closes (DeinitializeSetup), or the person
    // is told to start it.
    if ClosedMine then begin
      if StartsAgain() then
        Result := Result + #13#10#13#10 + CustomMessage('ClosedYoursStarts')
      else
        Result := Result + #13#10#13#10 + CustomMessage('ClosedYoursStartIt');
    end;
    Log('Setup stops: ' + Result);
    Exit;
  end;
  // An update the app started: the person's copy ran when they chose the
  // update, so it starts again afterwards also when it had ended by itself
  // before Setup looked.
  if UpdatingFromApp and not ClosedMine then begin
    Log('The app requested this update before its copy ended.');
    ClosedMine := True;
  end;
  Prepared := True;
  // Before anything can lose it, the earlier build's test certificate.
  RecordCertificate(AddBackslash(EarlierAppDir()) + 'driver\StreamToSpeaker.cer');
end;

// Copies the test certificate the build being replaced shipped, so that
// Install-Driver.ps1 can remove it once nothing needs it. The file itself
// is deleted only after the driver step ran.
procedure SavePreviousCertificate();
var
  OldCer: String;
begin
  OldCer := AddBackslash(EarlierAppDir()) + 'driver\StreamToSpeaker.cer';
  if FileExists(OldCer) then
    FileCopy(OldCer, ExpandConstant('{tmp}\previous-test-cert.cer'), False);
end;

// Installing the sound driver again was asked for: ticked on the tasks
// page, or named by /TASKS or /MERGETASKS in a run without that page (which
// would otherwise take the last run's tasks again).
function ReinstallAsked(): Boolean;
begin
  Result := Upgrading and WizardIsTaskSelected('reinstalldriver') and
    (not NoTasksPage() or SwitchNamesTask('reinstalldriver'));
end;

// No copy of the app runs after Setup: the one it closed belonged to
// another account (or Setup couldn't tell whose it was), or Setup can't
// start the person's own again without administrator rights, or it runs
// as SYSTEM.
function NoAppAfterwards(): Boolean;
begin
  Result := (ClosedMine or ClosedOther) and not StartsAgain();
end;

procedure InstallDriver();
var
  Code: Integer;
  Params, SavedCer: String;
begin
  DriverStatus('StatusCheckDriver');
  WizardForm.FilenameLabel.Caption := '';
  Params := ' -SetupReportVersion {#VersionInfoVersion}';
  if not IsTestBuild() then Params := Params + ' -SkipTestCertificate';
#if !HasDriverCatalog
  Params := Params + ' -NoCatalog';
#endif
  SavedCer := ExpandConstant('{tmp}\previous-test-cert.cer');
  if FileExists(SavedCer) then
    Params := Params + ' -PreviousCertificate ' + Quoted(SavedCer);
  if HasSwitch('ALLOWTESTBUILD') then
    Params := Params + ' -AllowTestBuild';
  if ReinstallAsked() then begin
    Params := Params + ' -Reinstall';
    Log('Reinstalling the sound driver, as asked.');
  end;
  if NoAppAfterwards() then begin
    Params := Params + ' -NoAppAfterwards';
    if RunningAsSystem() then
      Log('Not starting Stream To Speaker again: Setup runs as SYSTEM, with no person to start it for.')
    else if ClosedMine then
      Log('Not starting Stream To Speaker again: Setup was started with administrator rights, and the app would run with them too.')
    else if not PersonKnown then
      Log('Not starting Stream To Speaker again: Setup could not tell which account the copy it closed ran in.')
    else
      Log('Not starting Stream To Speaker again: the copy Setup closed ran in another account.');
  end;
  DriverResultLine := '';
  RunScript('Install-Driver.ps1', Params, Code);
  DriverOutcome := ResultWord(DriverResultLine, 'driver-step-result');
  if DriverOutcome = '' then
    DriverOutcome := 'script-failed';
  DriverRestart := ResultField(DriverResultLine, 'restart') = '1';
  DriverReplaced := ResultField(DriverResultLine, 'replaced') = '1';
  DriverNewOutput := ResultField(DriverResultLine, 'new-output') = '1';
  DriverKeptBefore := ResultField(DriverResultLine, 'kept-before') = '1';
  DriverProblem := ResultField(DriverResultLine, 'problem');
  DriverExtrasRemoved := StrToIntDef(ResultField(DriverResultLine, 'extras-removed'), 0);
  DriverExtrasLeft := StrToIntDef(ResultField(DriverResultLine, 'extras-left'), 0);
  DriverWasDefault := ResultField(DriverResultLine, 'was-default') = '1';
  DriverIsDefault := ResultField(DriverResultLine, 'is-default') = '1';
  DriverSoundMoved := ResultField(DriverResultLine, 'sound-moved') = '1';
  DriverReinstalled := ResultField(DriverResultLine, 'reinstalled') = '1';
  Log('Driver step: ' + DriverOutcome + ', restart ' + IntToStr(Ord(DriverRestart)) +
      ', problem ' + DriverProblem);
end;

// Inno asks NeedRestart after writing the registry, before ssPostInstall.
// The driver result must be known then. Hold the checked files throughout.
procedure InstallCheckedDriver();
var
  Locks: TFileLocks;
begin
  try
    PayloadHashes(Locks);
    InstallDriver();
  finally
    UnlockFiles(Locks);
  end;
end;

procedure AddFirewallRule();
var
  Code: Integer;
begin
  WizardForm.StatusLabel.Caption := CustomMessage('StatusFirewall');
  FirewallResultLine := '';
  RunScript('Set-FirewallRule.ps1', '', Code);
  FirewallOk := FirewallResultLine = 'firewall-rule-result: ok';
end;

// Removes from the earlier folder what releases put there (nothing in it
// is run).
procedure RemoveEarlierInstall();
var
  Code: Integer;
  Params: String;
begin
  if not Moving then
    Exit;
  WizardForm.StatusLabel.Caption := CustomMessage('StatusEarlier');
  EarlierLine := '';
  ReadDocsRecord();
  Params := ' -Folder ' + Quoted(EarlierDir);
  // The person's own files there with the names of Setup's documents stay.
  if EarlierTheirs <> '|' then
    Params := Params + ' -KeepFiles ' + Quoted(EarlierTheirs);
  RunScript('Remove-EarlierInstall.ps1', Params, Code);
  EarlierResult := ResultWord(EarlierLine, 'earlier-install-result');
  if EarlierResult = '' then
    EarlierResult := 'left-alone';
end;

// "Start at sign-in" belongs to the account that ran Setup, so it is
// written as that account (an elevated Setup's own HKCU can be the
// administrator's). An interactive Setup does what the box on the tasks
// page says; one without that page (a silent run, an update the app
// started) only when its command line speaks of it (SignInNamed: /TASKS,
// or /MERGETASKS naming autostart), and leaves the setting as it is
// otherwise: /MERGETASKS=reinstalldriver changes nothing the app may have
// set since the last Setup run.
// When what Setup runs doesn't act on the person's account (started with
// "Run as administrator" from another account, or the person couldn't be
// told), it leaves the setting alone and says so. When the look for running
// copies, which tells this, couldn't run at all, Setup writes the setting
// as it always did: as the original user (ExecAsOriginalUser), who is the
// person when Setup asked for administrator rights itself, and Setup's own
// account when it was started with them.
procedure ApplySignIn();
var
  Wanted: Boolean;
  Exe: String;
begin
  if RunningAsSystem() then
    Exit;
  if NoTasksPage() and not SignInNamed() then
    Exit;
  Wanted := WizardIsTaskSelected('autostart');
  if not CanActAsPerson then begin
    Log('Start at sign-in: left as it is; Setup runs as another account than the person who ran it, or could not tell who that is.');
    SignInSkipped := Wanted;
    Exit;
  end;
  Exe := ExpandConstant('{app}\{#MyAppExeName}');
  if Wanted then begin
    Log('Start at sign-in: on, reg.exe exit code ' + IntToStr(RegAsOriginalUser(
      'add "' + RunKey + '" /v "{#MyAppName}" /t REG_SZ /d "\"' + Exe + '\" --startup" /f')));
    // Turned off in Task Manager or Settings earlier: the person has now
    // asked for it again.
    RegAsOriginalUser('delete "' + StartupApprovedKey + '" /v "{#MyAppName}" /f');
    SignInTurnedOff := False;
  end else if SignInEntryExists() then
    Log('Start at sign-in: off, reg.exe exit code ' + IntToStr(RegAsOriginalUser(
      'delete "' + RunKey + '" /v "{#MyAppName}" /f')));
end;

// When Windows must restart and the person's copy was closed, the app
// runs again after the restart too, once, for that account; when start at
// sign-in is on, that already does it (an entry the person turned off in
// Task Manager or Settings doesn't).
procedure ScheduleAfterRestart();
var
  Code: Integer;
begin
  if SignInEntryExists() and not SignInTurnedOff then begin
    Log('Start at sign-in will start Stream To Speaker after the restart.');
    Exit;
  end;
  Code := RegAsOriginalUser('add "' + RunOnceKey + '" /v "{#MyAppName}" /t REG_SZ /d "\"' +
    ExpandConstant('{app}\{#MyAppExeName}') + '\" --startup" /f');
  Log('Starting Stream To Speaker once after the restart: reg.exe exit code ' + IntToStr(Code));
  if (Code <> 0) and UpdatingFromApp and not WizardSilent then
    MsgBox(CustomMessage('StartAfterRestartFailed'), mbInformation, MB_OK);
end;

// Starts the person's copy of the app in Dir again, as the person:
// quietly, as at sign-in, where Setup closed a copy that ran in the
// background; with its window after an update the person started in that
// window.
procedure StartAppAgain(const Dir: String);
var
  Code: Integer;
  Params: String;
begin
  Params := '--startup';
  if UpdatingFromApp then
    Params := '';
  try
    if ExecAsOriginalUser(AddBackslash(Dir) + '{#MyAppExeName}', Params, Dir,
                          SW_SHOWNORMAL, ewNoWait, Code) then begin
      Log('Started Stream To Speaker again.');
      Exit;
    end;
    Log('Starting Stream To Speaker again failed: ' + SysErrorMessage(Code));
  except
    Log('Starting Stream To Speaker again failed: ' + GetExceptionMessage);
  end;
  if UpdatingFromApp and not WizardSilent then
    MsgBox(CustomMessage('StartFailed'), mbError, MB_OK);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Locks: TFileLocks;
  RestartNow: Boolean;
begin
  if CurStep = ssInstall then
    SavePreviousCertificate()
  else if CurStep = ssPostInstall then begin
    Installed := True;
    try
      PayloadHashes(Locks);
      // Keep the earlier certificate until the install can no longer roll back.
      if (DriverOutcome <> '') and (DriverOutcome <> 'script-failed') and (not IsTestBuild()) and FileExists(ExpandConstant('{app}\driver\StreamToSpeaker.cer')) then
        DeleteFile(ExpandConstant('{app}\driver\StreamToSpeaker.cer'));
      WriteDocsRecord();
      AddFirewallRule();
      ApplySignIn();
      RemoveEarlierInstall();
    finally
      UnlockFiles(Locks);
    end;
  end else if CurStep = ssDone then begin
    Finished := True;
    // The person's copy that Setup closed starts again: after a silent
    // install, after an update the app started, and after an interactive
    // install that needs a restart (which has no box for it on its last
    // page) unless the person restarts now; an interactive one without a
    // restart offers the box.
    if StartsAgain() then begin
      RestartNow := not WizardSilent and WizardForm.YesRadio.Visible and WizardForm.YesRadio.Checked;
      if RestartNow or (DriverRestart and not UpdatingFromApp) then
        ScheduleAfterRestart();
      if not RestartNow and (WizardSilent or UpdatingFromApp or DriverRestart or WizardForm.YesRadio.Visible) then
        StartAppAgain(AppDir());
    end;
  end;
end;

// If Setup stopped after closing the app, start the copy that survived
// rollback. After the files are committed, an interrupted app update
// starts the installed version from its new folder.
procedure DeinitializeSetup();
begin
  if Payloads <> nil then Payloads.Free;
  if not Finished and StartsAgain() then begin
    if not Installed then
      StartAppAgain(EarlierAppDir())
    else if UpdatingFromApp then
      StartAppAgain(AppDir());
  end else if not Finished and Prepared and UpdatingFromApp and ClosedMine and not WizardSilent then begin
    if PersonKnown then
      MsgBox(CustomMessage('StartYourself'), mbInformation, MB_OK)
    else
      MsgBox(CustomMessage('StartYourselfUnknown'), mbInformation, MB_OK);
  end;
end;

// Only an interactive install restarts the PC: a silent one returns 3010
// instead (GetCustomSetupExitCode), so that a deployment tool decides when.
function NeedRestart(): Boolean;
begin
  Result := DriverRestart and not WizardSilent;
end;

// Setup's exit code: 20 when Setup couldn't finish setting up the sound
// driver; 3010 for a silent install that needs a restart.
function GetCustomSetupExitCode(): Integer;
begin
  Result := 0;
  if DriverOutcome <> 'ok' then
    Result := 20
  else if WizardSilent and DriverRestart then
    Result := 3010;
end;

function QueryHashRecord(Root: TPayloadHandle; Subkey, Value: String; Flags: Cardinal;
  ValueType, Data: TPayloadHandle; var Bytes: Cardinal): Integer;
  external 'RegGetValueW@advapi32.dll stdcall';

function InitializeUninstall(): Boolean;
var
  Count, Bytes: Cardinal;
  Status: Integer;
  RecordText: String;
begin
  // Only a missing key or value identifies an install with no record.
  // Access errors or a value of the wrong type leave all script steps closed.
  Bytes := 0;
  Status := QueryHashRecord(HKLM, SetupKey, HashesValue, $00010002, 0, 0, Bytes);
  HasHashRecord := (Status <> 2) and (Status <> 3);
  if HasHashRecord and (Status <> 0) then Log('Cannot read the file hashes: ' + SysErrorMessage(Status));
  if HasHashRecord then begin
    UninstallHashes := TStringList.Create;
    if (Status = 0) and RegQueryStringValue(HKLM64, SetupKey, HashesValue, RecordText) then
      UninstallHashes.Text := RecordText;
  end;
  // While the driver runs for a device, Windows keeps it loaded after the
  // device is gone, until a restart.
  DriverWasLoaded := RegQueryDWordValue(HKLM64, 'SYSTEM\CurrentControlSet\Services\StreamToSpeaker\Enum',
                                        'Count', Count) and (Count > 0);
  Result := True;
end;

// The app is closed and the driver, the certificates, the firewall rules
// and the start-at-sign-in entries removed here, before [UninstallRun] and
// before any file is deleted, reading back what is left.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  MessageText: String;
begin
  if CurUninstallStep = usUninstall then begin
    LeftLines := '';
    RemovedAtRestart := False;
    UninstallScript('Find-RunningCopies.ps1', 'closing the app', ' -Folders ' + Quoted(AppDir()) + ' -Close');
    UninstallScript('Uninstall-Driver.ps1', 'removing the sound driver', '');
    UninstallScript('Remove-TestCertificate.ps1', 'removing the test certificate', '');
    UninstallScript('Set-FirewallRule.ps1', 'removing the firewall rule', ' -Remove');
    UninstallScript('Remove-SignInEntries.ps1', 'removing start at sign-in', '');
  end else if CurUninstallStep = usPostUninstall then begin
    if UninstallHashes <> nil then UninstallHashes.Free;
    RemoveSetupRecord();
  end;
  if (CurUninstallStep = usPostUninstall) and (LeftLines <> '') then begin
    // Said before Inno Setup's own last message, which then no longer
    // reads as if everything went.
    Log('Left on this PC:' + #13#10 + LeftLines);
    if SkippedStep then begin
      MessageText := FmtMessage(CustomMessage('UninstallSkipped'), [Trim(LeftLines)]) + #13#10#13#10 + CustomMessage('UninstallFinish');
      Log(MessageText);
      if not UninstallSilent then MsgBox(MessageText, mbError, MB_OK);
    end else if not UninstallSilent then
      MsgBox(FmtMessage(CustomMessage('UninstallLeft'), [Trim(LeftLines)]) + #13#10#13#10 +
             CustomMessage('UninstallRetry'), mbError, MB_OK);
  end;
end;

// Only an interactive uninstall asks for the restart: a very silent one
// without /NORESTART would restart the PC without asking. Until the restart
// the loaded driver does no harm. A device Windows removes only then keeps
// its sound output in Windows' list; Uninstall-Driver.ps1 has moved Windows
// to another output where there is one.
function UninstallNeedRestart(): Boolean;
begin
  Result := (DriverWasLoaded or RemovedAtRestart) and not UninstallSilent;
end;
