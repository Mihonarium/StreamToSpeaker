<#
.SYNOPSIS
    One phase of the installer lifecycle test (installer-lifecycle.yml).

.DESCRIPTION
    Runs Setup (with its window for app-update) or the uninstaller and checks the machine
    state it should leave behind, failing on anything the installer itself
    controls: installed files (driver files byte-equal to the build's driver
    record), the Apps & Features entry, shortcuts, start-at-sign-in, the
    test certificate in the machine trust stores, the driver package in the
    driver store, the root-enumerated device (exactly one), the Windows
    Firewall rules, and a user-data
    sentinel in %APPDATA%\StreamToSpeaker, which no phase may touch
    (uninstall leaves user data in place).

    Hosted runners run Windows Server, which Setup refuses unless it gets
    /ALLOWSERVER: every run here passes that switch but the one of phase
    refuse-server. They start Windows with test signing on, so the
    test-signed driver loads, its device works, and Setup has no reason to
    refuse a test build: phase refuse-test-build takes TESTSIGNING out of
    Windows' record of its start options for the one run that must be
    refused, and puts it back. No run passes /ALLOWTESTBUILD.
    They come with Windows' two sound services stopped, and while
    those are stopped Windows makes no sound output for any device: phase
    start-audio starts them, as a PC has them, and phase no-audio stops
    them for the one case that is about them.

    What each run of this build's Setup must report is worked out here and
    not taken from Setup (Assert-SetupOutcome): the result in the
    "driver-step-result:" line of its log, whether a restart is due, and
    the exit code (0; 3010 for a silent run with a restart due; 20 when the sound driver
    isn't set up). A restart is due when a Stream To Speaker driver was
    loaded before the run and is not this installer's: Windows keeps a
    loaded driver until it restarts, also through an uninstall, so the
    runs after the first uninstall may end with a restart due. Windows must
    also have what the result says: one device that works, with a sound
    output that is on. The name of the sound output, and what happens after
    a restart, can't be seen here; the scripts' own tests (phase units)
    cover the decisions.

    The repair-output phase compares each repair with the fresh install.
    Even when the runner cannot load the driver, repair must restore the
    device and its original problem code. The render endpoint must return to
    its measured state. Enabling a device must preserve its instance ID.
    The device Repair leaves is recorded as the one the phases after it
    compare with.

    Each current-build setup run must add one Install-Driver.ps1 run to
    <install dir>\logs\install.log, leave install.log in
    %LOCALAPPDATA%\StreamToSpeaker (where earlier releases kept it) alone,
    and compile its Windows helpers in Windows' temp folder, not in the
    temp folder setup inherits from the user's profile.

    State shared between phases (sentinel hash, certificate thumbprint,
    device identity) lives in a JSON file under -WorkDir.

.PARAMETER Phase
    units           run the scripts' own tests in Windows PowerShell
    env             report the runner; create the sentinel
    refuse-server   run -Installer without /ALLOWSERVER: it must refuse
    refuse-test-build  run -Installer (test build) while Windows' record of
                    its start options shows no test signing: it must refuse
    start-audio     start Windows' two sound services, as a PC has them
    install         run -Installer on a clean machine (into -InstallDir when
                    given)
    repair-output   run the app's Repair after the device was removed, and
                    again after it was disabled
    repair-healthy  run the app's Repair on an install that works, from the
                    folder it is in: it must finish and leave the device
    repair          delete two installed files, re-run -Installer
    reinstall       install the sound driver again on purpose: through
                    Setup's task, Install-Driver.ps1 -Reinstall run by hand,
                    and the app's --reinstall-driver; the device stays
    reinstall-in-app  the app's --reinstall-driver while the app runs,
                    reads its sound from the driver and gets sound: the
                    device restarts under it, and the app goes on by itself
    file-hashes     verify the installed hashes, both helpers and uninstall
                    with changed files, then run -Installer to finish cleanup
    running-app     run silent Setup over this account's app and its watcher
    other-account   re-run -Installer while the app runs in another account
    app-update      run /APPUPDATE over the watched app and read its last
                    page before clicking Finish. Setup starts with administrator
                    rights here. The quiet end and the app starting again as
                    the person can only be seen when Setup asks for those rights.
    tasks           start-at-sign-in through /TASKS (install, then two re-runs)
    uninstall       run the registered uninstaller (over a watched app with -Watched)
    no-audio        stop the sound services, run -Installer on a clean
                    machine and once more: Setup must say that there is no
                    sound output, and keep the device it made
    previous        run -Installer (an older release, into -InstallDir when
                    given) with lighter checks
    person-file     put a file of the person's in -InstallDir (made when
                    missing), for Setup to install beside and leave alone
    plant           the same, and a fake uninstaller (it writes a marker
                    when run), in the earlier install folder
    upgrade         run -Installer over the previous install (without /DIR
                    when -NoDir: it must stay in -InstallDir); with
                    -EarlierDir, check what Setup did with that folder, as
                    one it stayed in or, with -InstallDir another folder,
                    one it moved out of
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet("units", "env", "refuse-server", "refuse-test-build", "start-audio", "install", "repair-output",
                 "repair-healthy", "repair", "file-hashes", "reinstall", "reinstall-in-app", "running-app", "other-account", "app-update", "tasks",
                 "uninstall", "no-audio", "previous", "person-file", "plant", "upgrade")]
    [string]$Phase,
    # Installer to run.
    [string]$Installer = "",
    # The installer's <name>.driver.json build record (current-build phases).
    [string]$DriverRecord = "",
    # DisplayVersion the Apps & Features entry must show afterwards.
    [string]$ExpectVersion = "",
    # The service exe the installer should have put in place (hash compare).
    [string]$ExpectExe = "",
    # The install folder (/DIR=) Setup is run with and must install in; the
    # default folder when empty. On a drive the runner doesn't have, the
    # same folder on the system drive.
    [string]$InstallDir = "",
    # Setup runs without /DIR= all the same: an update goes to the folder
    # the app is in, which must be -InstallDir.
    [switch]$NoDir,
    # upgrade: the folder an earlier release was installed in, which the
    # update keeps.
    [string]$EarlierDir = "",
    # uninstall: delete the installed test certificate file first, as an
    # interrupted earlier update could have.
    [switch]$DeleteCertificateFile,
    [switch]$Watched,
    [string]$WorkDir = (Join-Path $env:RUNNER_TEMP "lifecycle")
)

$ErrorActionPreference = "Stop"

$AppName = "Stream To Speaker"
$ExeName = "stream-to-speaker.exe"
$HardwareId = "Root\StreamToSpeaker"
$UninstallKey = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{8A6C7F92-3E1B-4A2B-9F1C-77F1B6B2A6E0}_is1"
$UninstallKeyWow = "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{8A6C7F92-3E1B-4A2B-9F1C-77F1B6B2A6E0}_is1"
$InstallerKey = "HKLM:\SOFTWARE\StreamToSpeaker"
# A folder asked for on a drive the runner doesn't have (D: on a runner
# with one drive) is the same folder on the system drive.
foreach ($name in "InstallDir", "EarlierDir") {
    $dir = Get-Variable -Name $name -ValueOnly
    if ($dir -and -not (Test-Path -LiteralPath ([IO.Path]::GetPathRoot($dir)))) {
        $moved = Join-Path $env:SystemDrive ($dir.Substring([IO.Path]::GetPathRoot($dir).Length))
        Write-Host "::warning::this runner has no drive $([IO.Path]::GetPathRoot($dir)); $dir is $moved here"
        Set-Variable -Name $name -Value $moved
    }
}
$DefaultAppDir = Join-Path $env:ProgramFiles $AppName
$ExpectedAppDir = if ($InstallDir) { $InstallDir.TrimEnd("\") } else { $DefaultAppDir }
$StartMenuDir = Join-Path ([Environment]::GetFolderPath("CommonPrograms")) $AppName
$StartMenuLink = Join-Path $StartMenuDir "$AppName.lnk"
$DesktopLink = Join-Path ([Environment]::GetFolderPath("CommonDesktopDirectory")) "$AppName.lnk"
$RunKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$FirewallRuleName = "StreamToSpeaker-Inbound"
$PublicFirewallRuleName = "StreamToSpeaker-Inbound-Public"
$ConfigDir = Join-Path $env:APPDATA "StreamToSpeaker"
$Sentinel = Join-Path $ConfigDir "lifecycle-sentinel.txt"
$LogDir = Join-Path $WorkDir "logs"
$StateFile = Join-Path $WorkDir "state.json"
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
# Where earlier releases keep install.log: the profile of the account that
# runs setup.
$ProfileLogDir = Join-Path $env:LOCALAPPDATA "StreamToSpeaker"
# Where Install-Driver.ps1 compiles its Windows helpers: Windows' own temp
# folder, not the temp folder setup inherits from this process, which is in
# the profile of the account that runs it.
$WindowsTemp = Join-Path ([Environment]::GetFolderPath("Windows")) "Temp"
$ProfileTemp = [IO.Path]::GetTempPath()
$WindowsPowerShell = Join-Path $env:SystemRoot "System32\WindowsPowerShell\v1.0\powershell.exe"
# Setup's exit codes (installer\StreamToSpeaker.iss): installed, but the
# sound driver isn't set up; a silent install that needs a restart.
$NotWorkingExitCode = 20
$RestartExitCode = 3010
$AppUserModelID = "StreamToSpeaker.App"
# The marker the fake uninstaller of phase plant writes when it is run.
$FakeUninstallerMarker = Join-Path $WorkDir "fake-uninstaller-ran.txt"

New-Item -ItemType Directory -Force -Path $WorkDir, $LogDir | Out-Null

$script:Failures = @()
function Fail([string]$msg) {
    Write-Host "::error::[$Phase] $msg"
    $script:Failures += $msg
}
function Warn([string]$msg) { Write-Host "::warning::[$Phase] $msg" }
function Ok([string]$msg) { Write-Host "  ok: $msg" }
function Check([bool]$cond, [string]$msg) { if ($cond) { Ok $msg } else { Fail $msg } }

function Read-State {
    if (Test-Path $StateFile) { Get-Content $StateFile -Raw | ConvertFrom-Json -AsHashtable } else { @{} }
}
function Write-State($s) { $s | ConvertTo-Json -Depth 5 | Set-Content $StateFile -Encoding utf8 }

function Get-Sha256([string]$path) { (Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash.ToLower() }

# Published names (oemNN.inf) of every package in the driver store that
# declares our hardware ID, the method scripts\InstallerFunctions.ps1 uses
# (pnputil's labels are localised, the INF copies are not).
function Get-DriverPackages {
    @(Get-ChildItem -Path (Join-Path $env:windir "INF") -Filter "oem*.inf" -ErrorAction SilentlyContinue |
        Where-Object { Select-String -LiteralPath $_.FullName -Pattern $HardwareId -SimpleMatch -Quiet -ErrorAction SilentlyContinue })
}

function Get-OurDevices([System.Management.Automation.ActionPreference]$onError = "SilentlyContinue") {
    @(Get-CimInstance Win32_PnPEntity -ErrorAction $onError |
        Where-Object { $_.HardwareID -and ($_.HardwareID -contains $HardwareId) })
}

function Get-DeviceProperty([string]$id, [string]$key) {
    try { (Get-PnpDeviceProperty -InstanceId $id -KeyName $key -ErrorAction Stop).Data } catch { $null }
}

# What identifies a device node across setup runs: recreating the device
# gives it a new first-install time even when Windows reuses the instance ID.
function Get-DeviceIdentity {
    @(Get-OurDevices | ForEach-Object {
        $first = Get-DeviceProperty $_.PNPDeviceID "DEVPKEY_Device_FirstInstallDate"
        "$($_.PNPDeviceID)|$(if ($first) { ([datetime]$first).ToUniversalTime().ToString('o') } else { 'unknown' })"
    })
}

# Windows' audio services: whether each runs, and in which process. Setup
# must leave them alone when it doesn't rebuild the sound output.
function Get-AudioServices {
    @(foreach ($n in "AudioEndpointBuilder", "AudioSrv") {
        $s = Get-CimInstance Win32_Service -Filter "Name='$n'" -ErrorAction SilentlyContinue
        if ($s) { "$n=$($s.State)/$($s.ProcessId)" } else { "$n=absent" }
    }) -join ", "
}

function Start-AudioServices {
    foreach ($n in "AudioEndpointBuilder", "AudioSrv") {
        try {
            if ((Get-Service -Name $n).StartType -eq "Disabled") { Set-Service -Name $n -StartupType Manual }
            Start-Service -Name $n
        } catch {
            Write-Host "  starting ${n}: $($_.Exception.Message)"
        }
        Check ((Get-Service -Name $n -ErrorAction SilentlyContinue).Status -eq "Running") "Windows' sound service $n runs"
    }
}

function Stop-AudioServices {
    foreach ($n in "AudioSrv", "AudioEndpointBuilder") {
        try {
            Stop-Service -Name $n -Force
        } catch {
            Write-Host "  stopping ${n}: $($_.Exception.Message)"
        }
        Check ((Get-Service -Name $n -ErrorAction SilentlyContinue).Status -eq "Stopped") "Windows' sound service $n is stopped"
    }
}

# Lists the files of the drivers Windows has loaded.
$KernelSource = @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class LifecycleKernel {
    [DllImport("psapi.dll", SetLastError = true)]
    static extern bool EnumDeviceDrivers([Out] IntPtr[] imageBases, uint cb, out uint needed);

    [DllImport("psapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern uint GetDeviceDriverFileNameW(IntPtr imageBase, StringBuilder name, uint size);

    // The files of the drivers Windows has loaded; none when it doesn't say.
    public static string[] LoadedDriverFiles() {
        var bases = new IntPtr[8192];
        uint needed;
        if (!EnumDeviceDrivers(bases, (uint)(bases.Length * IntPtr.Size), out needed)) {
            return new string[0];
        }
        var files = new List<string>();
        int count = Math.Min(bases.Length, (int)(needed / (uint)IntPtr.Size));
        for (int i = 0; i < count; i++) {
            if (bases[i] == IntPtr.Zero) {
                continue;
            }
            var name = new StringBuilder(1024);
            if (GetDeviceDriverFileNameW(bases[i], name, (uint)name.Capacity) > 0) {
                files.Add(name.ToString());
            }
        }
        return files.ToArray();
    }
}
'@

# The Stream To Speaker driver Windows has loaded, found here and not taken
# from Setup. Windows keeps a loaded driver until it restarts, also after
# its device and its package are gone.
function Get-LoadedDriver {
    $driver = @{ known = $false; loaded = $false; file = ""; sha256 = "" }
    $files = @()
    try {
        if (-not ("LifecycleKernel" -as [type])) { Add-Type -TypeDefinition $KernelSource }
        # Newer Windows gives the list only to a process that has turned
        # the debug privilege on.
        try { [System.Diagnostics.Process]::EnterDebugMode() } catch { }
        $files = @([LifecycleKernel]::LoadedDriverFiles())
    } catch {
        Write-Host "  could not list the loaded drivers: $($_.Exception.Message)"
    }
    if (-not $files.Count) { return $driver }
    $driver.known = $true
    $ours = @($files | Where-Object { [IO.Path]::GetFileName($_) -ieq "StreamToSpeaker.sys" })
    if (-not $ours.Count) { return $driver }
    $driver.loaded = $true
    $driver.file = $ours[0] -replace '^\\SystemRoot\\', "$($env:windir.TrimEnd('\'))\" -replace '^\\\?\?\\', ''
    if (Test-Path -LiteralPath $driver.file -PathType Leaf) { $driver.sha256 = Get-Sha256 $driver.file }
    $driver
}

# Whether the Setup run that follows must end with a restart due: when a
# Stream To Speaker driver is loaded now and it is not the one in the
# installer (per the build record), or its file is gone.
function Get-RestartExpectation {
    $driver = Get-LoadedDriver
    $new = ""
    if ($DriverRecord) {
        $new = "$((Get-Content -LiteralPath $DriverRecord -Raw | ConvertFrom-Json).files.'StreamToSpeaker.sys')".ToLower()
    }
    $due = [bool]($driver.loaded -and $driver.sha256 -ne $new)
    $text = if (-not $driver.known) {
        "the drivers Windows has loaded could not be listed"
    } elseif (-not $new) {
        "the build record names no StreamToSpeaker.sys"
    } elseif (-not $driver.loaded) {
        "no Stream To Speaker driver was loaded"
    } elseif (-not $driver.sha256) {
        "a Stream To Speaker driver was loaded whose file is gone ($($driver.file))"
    } elseif ($due) {
        "another Stream To Speaker driver than this installer's was loaded ($($driver.file))"
    } else {
        "this installer's driver was loaded already ($($driver.file))"
    }
    @{ known = [bool]($driver.known -and $new); due = $due; text = $text }
}

# The sound outputs Windows has for Stream To Speaker, read from where
# Windows keeps them: the key's name, the state (1: on, 2: turned off,
# 4: its device is gone) and what Windows records as the output's device.
function Get-SoundOutputs {
    $render = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render"
    $nameValues = "{a45c254e-df1c-4efd-8020-67d146a850e0},2", "{a45c254e-df1c-4efd-8020-67d146a850e0},14",
        "{b3f8fa53-0004-438e-9003-51a46e139bfc},6"
    @(Get-ChildItem -LiteralPath $render -ErrorAction SilentlyContinue | ForEach-Object {
        $key = $_
        $props = Get-ItemProperty -LiteralPath (Join-Path $key.PSPath "Properties") -ErrorAction SilentlyContinue
        if (-not $props) { return }
        $names = @($nameValues | ForEach-Object { "$($props.$_)" } |
            Where-Object { $_.IndexOf($AppName, [StringComparison]::OrdinalIgnoreCase) -ge 0 })
        if (-not $names.Count) { return }
        $state = (Get-ItemProperty -LiteralPath $key.PSPath -Name DeviceState -ErrorAction SilentlyContinue).DeviceState
        [pscustomobject]@{
            name   = $key.PSChildName
            state  = if ($null -ne $state) { ([int64]$state) -band 0xF } else { -1 }
            device = "$($props.'{b3f8fa53-0004-438e-9003-51a46e139bfc},2')"
        }
    })
}

function Get-DriverVer([string]$infPath) {
    $line = Select-String -LiteralPath $infPath -Pattern '^\s*DriverVer\s*=' | Select-Object -First 1
    if ($line) { ($line.Line -split "=", 2)[1].Trim() } else { "" }
}

# A command line taken apart: the program (quoted: up to the closing quote;
# unquoted: up to the first space) and what follows it.
function Split-CommandLine([string]$line) {
    $m = [regex]::Match("$line".Trim(), '^(?:"([^"]*)"|(\S+))\s*(.*)$')
    @{
        program   = if ($m.Success) { "$($m.Groups[1].Value)$($m.Groups[2].Value)" } else { "" }
        arguments = if ($m.Success) { $m.Groups[3].Value.Trim() } else { "" }
    }
}

# Whether a value that came from the registry is a plain full path on a
# drive: no quotes, wildcards or second colon, and no "." or ".." part.
function Test-PlainAbsolutePath([string]$path) {
    if ($path -notmatch '^[A-Za-z]:\\[^"*?<>|/:]+$') { return $false }
    @($path -split '\\' | Where-Object { $_ -in ".", ".." }).Count -eq 0
}

# The install folder as registered. It comes from the registry and becomes
# part of paths this test reads, deletes and runs, so anything but a plain
# full path stops the phase.
function Get-AppDir {
    $k = Get-ItemProperty -Path $UninstallKey -ErrorAction SilentlyContinue
    if ($k -and $k.PSObject.Properties["InstallLocation"] -and $k.InstallLocation) {
        $dir = "$($k.InstallLocation)".TrimEnd("\")
        if (-not (Test-PlainAbsolutePath $dir)) { throw "the registered install folder is not a plain full path: '$dir'" }
        return $dir
    }
    $ExpectedAppDir
}

# A phase that installs on a PC without the app says so when an earlier
# phase left something behind: what it then shows is an update, not an
# install, and the phase counts as failed.
function Assert-CleanStart {
    $left = @()
    if (Test-Path $UninstallKey) { $left += "the Apps & Features entry" }
    if (@(Get-OurDevices).Count) { $left += "a $HardwareId device" }
    if (@(Get-DriverPackages).Count) { $left += "a driver package" }
    Check ($left.Count -eq 0) "the phase starts on a PC without $AppName (an earlier phase left: $($left -join ', '))"
}

# Test certificates with our subject in the machine trust stores.
function Get-TrustedTestCertificates {
    @(foreach ($store in "Root", "TrustedPublisher") {
        Get-ChildItem "Cert:\LocalMachine\$store" -ErrorAction SilentlyContinue |
            Where-Object { $_.Subject -eq "CN=Stream To Speaker (test sign)" } |
            ForEach-Object { "$store\$($_.Thumbprint)" }
    })
}

function Assert-Sentinel {
    $s = Read-State
    if (-not $s.ContainsKey("sentinel")) { Fail "no sentinel recorded (env phase not run?)"; return }
    if (-not (Test-Path $Sentinel)) { Fail "user-data sentinel $Sentinel is gone"; return }
    Check ((Get-Sha256 $Sentinel) -eq $s.sentinel) "user-data sentinel unchanged"
}

# Ends a process and everything it started (Setup's loader starts Setup
# itself), by process ID.
function Stop-ProcessTree([int]$ProcessId) {
    foreach ($child in @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$ProcessId" -OperationTimeoutSec 3 -ErrorAction SilentlyContinue)) {
        Stop-ProcessTree $child.ProcessId
    }
    Stop-Process -Id $ProcessId -Force -ErrorAction SilentlyContinue
}

# Runs an installer; returns its exit code ($null when it didn't
# finish in time, after ending it).
function Invoke-Setup {
    param([string]$exe, [string]$label, [string[]]$Extra = @(), [int]$TimeoutMinutes = 15, [string[]]$Omit = @(), [switch]$AppUpdate)
    if (-not (Test-Path -LiteralPath $exe)) { throw "installer not found: $exe" }
    $log = Join-Path $LogDir "$label-setup.log"
    $setupArgs = @("/NORESTART", "/SP-", "/LOG=`"$log`"")
    if ($AppUpdate) {
        if (Test-Path -LiteralPath $log) { Remove-Item -LiteralPath $log }
        $setupArgs += "/APPUPDATE", "/DIR=`"$(Get-AppDir)`""
    } else {
        $setupArgs += "/VERYSILENT", "/SUPPRESSMSGBOXES"
    }
    # The runner is Windows Server, which Setup refuses unless told that
    # this is a test.
    if ($Omit -notcontains "ALLOWSERVER") { $setupArgs += "/ALLOWSERVER" }
    if (-not $AppUpdate -and $InstallDir -and -not $NoDir) { $setupArgs += "/DIR=`"$InstallDir`"" }
    $setupArgs += $Extra
    Write-Host "Running $(Split-Path $exe -Leaf) $($setupArgs -join ' ')"
    $p = Start-Process -FilePath $exe -PassThru -ArgumentList $setupArgs
    # Touching the handle keeps it open, so ExitCode is still readable after
    # the process exits (otherwise it can come back $null).
    $null = $p.Handle
    if ($AppUpdate) {
        if (-not (Wait-AppUpdate $p $log)) { return $null }
    } elseif (-not $p.WaitForExit($TimeoutMinutes * 60 * 1000)) {
        Stop-ProcessTree $p.Id
        Fail "setup did not finish within $TimeoutMinutes minutes (a question waiting for an answer nobody can give?)"
        return $null
    }
    Write-Host "  setup exit code $($p.ExitCode)"
    $p.ExitCode
}

function Save-DesktopPicture([string]$path) {
    try {
        Add-Type -AssemblyName System.Windows.Forms, System.Drawing
        $bounds = [Windows.Forms.SystemInformation]::VirtualScreen
        $bitmap = [Drawing.Bitmap]::new($bounds.Width, $bounds.Height)
        try {
            $graphics = [Drawing.Graphics]::FromImage($bitmap)
            try { $graphics.CopyFromScreen($bounds.Location, [Drawing.Point]::Empty, $bounds.Size) }
            finally { $graphics.Dispose() }
            $bitmap.Save($path, [Drawing.Imaging.ImageFormat]::Png)
        } finally { $bitmap.Dispose() }
    } catch { Warn "Could not save a picture of the desktop: $_" }
}

function Wait-AppUpdate($process, [string]$log) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $limit = [int][TimeSpan]::FromMinutes(8).TotalMilliseconds
    $clicked = $false
    try {
        while ($timer.ElapsedMilliseconds -lt $limit -and -not $process.HasExited) {
            $text = Read-Text $log
            if ($text -match 'Showing the last page of Setup \(process (\d+)\)\.') {
                $setupId = [uint32]$Matches[1]
                $left = $limit - $timer.ElapsedMilliseconds
                $page = [InstallerFinishedPage]::Read($setupId, [Math]::Min(1000L, $left))
                if ($page.HasFinish) {
                    Check ($text.Contains('Started by Stream To Speaker to update it (/APPUPDATE).')) "Setup recognized the update the app starts"
                    Check ($text.Contains("Showing the last page of Setup (process $setupId). Programs offered: 0.")) "Setup offered no program to start on the last page"
                    $copy = "Dest filename: $(Join-Path $ExpectedAppDir $ExeName)"
                    $at = $text.IndexOf($copy, [StringComparison]::OrdinalIgnoreCase)
                    $installed = $text.IndexOf('Installation process succeeded.')
                    Check ($at -ge 0 -and $installed -gt $at -and $installed -lt $text.IndexOf('Showing the last page of Setup')) "Setup installed $ExeName before the first click from the test"
                    $captions = $page.Captions -join "`n"
                    Write-Host "  Last page of Setup:`n$captions"
                    $sentence = if ($text.Contains('Need to restart Windows? Yes')) {
                        "Start Stream To Speaker again from the Start menu, now or after the restart."
                    } else {
                        "Start Stream To Speaker from the Start menu. Setup was started as administrator, so it doesn't start the app itself: the app would run as administrator too."
                    }
                    Check ($captions.Contains($sentence)) "the last page says how to start the app from the Start menu"
                    if (-not $page.ClickFinish()) { throw "could not click Finish" }
                    $clicked = $true
                    break
                }
            }
            $null = $process.WaitForExit([int][Math]::Clamp($limit - $timer.ElapsedMilliseconds, 0L, 250L))
        }
        if (-not $clicked -and $process.HasExited) { throw "Setup exited before its Finish button was found (exit $($process.ExitCode))" }
        if ($clicked -and $process.WaitForExit([int][Math]::Max(0L, $limit - $timer.ElapsedMilliseconds))) { return $true }
        throw "Setup did not finish in eight minutes (Finish clicked: $clicked)"
    } catch {
        $reason = $_.Exception.Message
        try {
            Save-DesktopPicture (Join-Path $LogDir "app-update-desktop.png")
            if (Test-Path -LiteralPath $log) {
                Copy-Item -LiteralPath $log -Destination (Join-Path $LogDir "app-update-at-failure.log") -Force
            }
        } catch {
            Warn "Could not copy the open Setup log: $_"
        } finally {
            if (-not $process.HasExited) { Stop-ProcessTree $process.Id }
        }
        $tail = Get-Content -LiteralPath $log -Tail 20 -ErrorAction SilentlyContinue
        Fail "$reason. End of Setup's log:`n$($tail -join "`n")"
        return $false
    }
}

# A file's text; "" when it is missing or empty.
function Read-Text([string]$path) {
    if (-not $path -or -not (Test-Path -LiteralPath $path)) { return "" }
    "$(Get-Content -LiteralPath $path -Raw)"
}

function Get-InstallLog { Join-Path (Get-AppDir) "logs\install.log" }

# How many Install-Driver.ps1 runs a transcript holds (by default the
# installed app's).
function Get-TranscriptStarts([string]$log = (Get-InstallLog)) {
    [regex]::Matches((Read-Text $log), '==== Install-Driver started at ').Count
}

# What the last Install-Driver.ps1 run in the transcript says about its
# Windows helpers: the folder it compiled them in and whether it loaded them.
function Get-WrapperCompile {
    $text = Read-Text (Get-InstallLog)
    $start = $text.LastIndexOf("==== Install-Driver started at ")
    $run = if ($start -ge 0) { $text.Substring($start) } else { "" }
    $m = [regex]::Match($run, '(?m)^Compiling the Windows helpers in (.*?)\r?$')
    @{
        folder = if ($m.Success) { $m.Groups[1].Value.Trim() } else { "" }
        loaded = $run.Contains("Loaded the Windows helpers.")
    }
}

# Watches $dir and its subfolders for the compiler inputs Windows
# PowerShell's Add-Type writes into its temp folder, <random>.cmdline and
# <random>.0.cs, which it deletes again when the compile ends. A probe file
# shows that the watch sees such files.
function Start-CompileWatch([string]$dir) {
    $w = [System.IO.FileSystemWatcher]::new($dir)
    $w.Filters.Add("*.cmdline")
    $w.Filters.Add("*.0.cs")
    $w.IncludeSubdirectories = $true
    $w.InternalBufferSize = 64KB
    $null = Register-ObjectEvent -InputObject $w -EventName Created -SourceIdentifier "compile-watch"
    $null = Register-ObjectEvent -InputObject $w -EventName Error -SourceIdentifier "compile-watch-error"
    $w.EnableRaisingEvents = $true
    $probe = Join-Path $dir "lifecycle-compile-watch-probe.cmdline"
    Set-Content -LiteralPath $probe -Value "probe"
    Remove-Item -LiteralPath $probe
    @{ watcher = $w; probe = $probe }
}

function Stop-CompileWatch($watch) {
    Start-Sleep -Seconds 1
    $watch.watcher.EnableRaisingEvents = $false
    $seen = @(Get-Event -SourceIdentifier "compile-watch" -ErrorAction SilentlyContinue |
        ForEach-Object { $_.SourceEventArgs.FullPath })
    $lost = @(Get-Event -SourceIdentifier "compile-watch-error" -ErrorAction SilentlyContinue).Count -gt 0
    foreach ($id in "compile-watch", "compile-watch-error") {
        Unregister-Event -SourceIdentifier $id -ErrorAction SilentlyContinue
        Remove-Event -SourceIdentifier $id -ErrorAction SilentlyContinue
    }
    $watch.watcher.Dispose()
    if ($lost -or $seen -notcontains $watch.probe) { return $null }
    , @($seen | Where-Object { $_ -ne $watch.probe })
}

# install.log in the per-user folder, where earlier releases kept it. Only
# that file: the app writes its own log and startup.txt in the same folder
# whenever it starts, also when Setup starts it again.
function Get-ProfileLogSnapshot {
    $file = Join-Path $ProfileLogDir "install.log"
    if (-not (Test-Path -LiteralPath $file)) { return "(absent)" }
    $item = Get-Item -LiteralPath $file -Force
    "$($item.Length)|$($item.LastWriteTimeUtc.Ticks)"
}

function Save-InstallLog([string]$label) {
    $copies = [ordered]@{
        "$label-install.log"         = Get-InstallLog
        "$label-install-profile.log" = Join-Path $ProfileLogDir "install.log"
    }
    foreach ($name in $copies.Keys) {
        if (Test-Path -LiteralPath $copies[$name]) {
            Copy-Item -LiteralPath $copies[$name] (Join-Path $LogDir $name) -Force
        }
    }
}

# What a run of this build's Setup must report, worked out here and not
# taken from Setup:
#   result     -Expect ("ok" unless the phase arranged otherwise); "ok" too
#              whenever a restart is due, because the new driver doesn't run
#              before the restart and Setup can't look for its sound output;
#   restart    due as $Before says (Get-RestartExpectation), or when Windows
#              asked for one while the driver was installed, which nothing
#              here can predict (said in a warning);
#   exit code  0; 3010 with a restart due; 20 for any result but "ok".
# And Windows must have what the result says: one device that works, with
# one sound output that is on for "ok", and none for "endpoint-missing".
function Assert-SetupOutcome($code, [string]$label, [string]$Expect, $Before, [switch]$AppUpdate) {
    $log = Read-Text (Join-Path $LogDir "$label-setup.log")
    $checkLine = 'Checking the Stream To Speaker sound driver...'
    $installLine = 'Installing the Stream To Speaker sound driver (sound on this PC may stop for a moment)...'
    $leftLine = 'the driver is the one already installed: left alone'
    $checkAt = $log.IndexOf($checkLine)
    Check ($checkAt -ge 0) "Setup showed '$checkLine'"
    if ($label -in 'install', 'install-chosen', 'reinstall-setup') {
        $reason = if ($label -eq 'reinstall-setup') { 'the device has this driver already, and it was asked to be installed again' } else { 'there is no Stream To Speaker device' }
        $reasonAt = $log.IndexOf("installing the driver: $reason")
        $installAt = $log.IndexOf($installLine)
        $stageAt = $log.IndexOf('> pnputil.exe /add-driver')
        Check ($reasonAt -gt $checkAt -and $installAt -gt $reasonAt -and $stageAt -gt $installAt) "Setup showed '$installLine' when installing the driver: $reason"
        Check (-not $log.Contains($leftLine)) "Setup did not report leaving the driver alone"
    } elseif ($label -in 'reinstall-not-again', 'reinstall-not-merged', 'running-app') {
        Check ($log.IndexOf($leftLine) -gt $checkAt) "Setup reported '$leftLine' after checking"
        Check (-not $log.Contains($installLine) -and -not $log.Contains('installing the driver: ')) "Setup skipped the installing status and its sound warning"
    }
    $m = [regex]::Match($log, 'driver-step-result: (\S+) restart=(\d) .*?problem=(\d+)')
    $devs = @(Get-OurDevices)
    $working = $devs.Count -eq 1 -and [int]$devs[0].ConfigManagerErrorCode -eq 0
    $state = if (-not $devs.Count) { "no device" } else { ($devs | ForEach-Object { "$($_.PNPDeviceID) problem $($_.ConfigManagerErrorCode)" }) -join "; " }
    if (-not $m.Success) {
        Fail "Setup's log has no driver-step result: Setup did not check its driver step (exit code $code; Windows has: $state)"
        return $null
    }
    $result = $m.Groups[1].Value
    Check ($log.IndexOf('Installation process succeeded.') -gt $m.Index) "Setup had the driver result before Inno finished installing the files and registry entries"
    $restart = $m.Groups[2].Value -eq "1"
    Write-Host "  driver step: $result, restart $restart, problem $($m.Groups[3].Value); Windows has: $state"
    Write-Host "  before the run: $($Before.text)"
    $outputs = @(Get-SoundOutputs)
    foreach ($o in $outputs) {
        Write-Host "  sound output $($o.name): state $($o.state); Windows records as its device: '$($o.device)'"
    }
    if (-not $outputs.Count) { Write-Host "  sound output: none" }

    Check ([bool]$Before.known) "whether a restart is due could be worked out before the run ($($Before.text))"
    $windowsAsked = $log.Contains("Windows asked for a restart")
    if ($windowsAsked) {
        Warn "Windows asked for a restart while the driver was installed; that can't be predicted here, so a restart is taken as due"
    }
    $wantRestart = [bool]($Before.due -or $windowsAsked)
    Check ($restart -eq $wantRestart) "Setup says a restart is $(if ($restart) { 'due' } else { 'not due' }) (expected: $(if ($wantRestart) { 'due' } else { 'not due' }); $($Before.text))"
    $wantResult = if ($wantRestart) { "ok" } else { $Expect }
    Check ($result -eq $wantResult) "Setup's result is '$result' (expected '$wantResult')"
    if ($AppUpdate) {
        $nativeRestart = $log.Contains('Need to restart Windows? Yes')
        Check ($nativeRestart -or $log.Contains('Need to restart Windows? No')) "Inno reported whether a restart is due"
        Check (-not $restart -or $nativeRestart) "Inno included the driver's restart request in its decision"
    }
    $wantCode = if ($wantResult -ne "ok") { $NotWorkingExitCode } elseif ($wantRestart -and -not $AppUpdate) { $RestartExitCode } else { 0 }
    Check ($code -eq $wantCode) "setup exit code $code (expected $wantCode)"
    Check $working "Windows has exactly one $HardwareId device, and it works ($state)"
    $on = @($outputs | Where-Object { $_.state -eq 1 })
    $present = @($outputs | Where-Object { $_.state -eq 1 -or $_.state -eq 2 })
    if ($wantRestart) {
        Write-Host "  a restart is due: the sound output can't be checked before it"
    } elseif ($wantResult -eq "ok") {
        Check ($on.Count -eq 1) "Windows has one $AppName sound output that is on (found $($on.Count))"
    } elseif ($wantResult -eq "endpoint-missing") {
        Check ($present.Count -eq 0) "Windows has no $AppName sound output, as Setup says (found $($present.Count))"
    }
    @{ result = $result; restart = $restart; log = $log; expected = $wantResult }
}

# Runs this build's installer with the checks every such run gets.
function Invoke-CurrentSetup([string]$label, [string[]]$Extra = @(), [int]$TimeoutMinutes = 15, [string]$Expect = "ok", [switch]$AppUpdate) {
    $restartBefore = Get-RestartExpectation
    # Counted in the folder this run is to install in, before and after: an
    # update that moves the app starts a transcript of its own there.
    $transcript = Join-Path $ExpectedAppDir "logs\install.log"
    $before = Get-TranscriptStarts $transcript
    $profileBefore = Get-ProfileLogSnapshot
    $watch = Start-CompileWatch $ProfileTemp
    $compiledInProfile = $null
    $code = $null
    try {
        $code = Invoke-Setup $Installer $label -Extra $Extra -TimeoutMinutes $TimeoutMinutes -AppUpdate:$AppUpdate
    } finally {
        $compiledInProfile = Stop-CompileWatch $watch
    }
    Save-InstallLog $label
    if ($null -eq $code) { return $null }
    $after = Get-TranscriptStarts $transcript
    Check ($after -eq $before + 1) "Install-Driver.ps1 logged to $transcript (runs recorded: $before before setup, $after after)"
    Check ((Get-ProfileLogSnapshot) -eq $profileBefore) "setup left $ProfileLogDir\install.log alone"
    $compile = Get-WrapperCompile
    Check ($compile.folder.TrimEnd("\") -eq $WindowsTemp) "Install-Driver.ps1 compiled its Windows helpers in $WindowsTemp, outside the user's profile (logged: '$($compile.folder)')"
    Check $compile.loaded "Install-Driver.ps1 loaded the helpers it compiled"
    if ($null -eq $compiledInProfile) {
        Warn "could not watch $ProfileTemp during setup; whether anything was compiled there is unknown"
    } else {
        Check ($compiledInProfile.Count -eq 0) "nothing was compiled in $ProfileTemp during setup (compiler inputs seen: $($compiledInProfile -join ', '))"
    }
    Assert-SetupOutcome $code $label $Expect $restartBefore -AppUpdate:$AppUpdate
}

# Runs Diagnose.ps1 as people do: from the install directory, as a copy in
# another folder, and from 32-bit Windows PowerShell. It must find the
# driver and the device, print the tail of the install log, and leave out
# the account's and the computer's names and the runner's addresses.
function Assert-DiagnoseReport([string]$label) {
    $installed = Join-Path (Get-AppDir) "scripts\Diagnose.ps1"
    $copyDir = Join-Path $WorkDir "diagnose-copy"
    New-Item -ItemType Directory -Force -Path $copyDir | Out-Null
    Copy-Item -LiteralPath $installed $copyDir -Force
    $copy = Join-Path $copyDir "Diagnose.ps1"
    $ps32 = Join-Path $env:SystemRoot "SysWOW64\WindowsPowerShell\v1.0\powershell.exe"
    $runs = [ordered]@{
        "from the install directory"                        = $WindowsPowerShell, $installed
        "from another folder"                               = $WindowsPowerShell, $copy
        "from another folder, in 32-bit Windows PowerShell" = $ps32, $copy
    }
    $image = (Get-ItemProperty "HKLM:\SYSTEM\CurrentControlSet\Services\StreamToSpeaker" -ErrorAction SilentlyContinue).ImagePath
    $imageFile = if ($image) { $image -replace '^\\SystemRoot\\', "$($env:windir.TrimEnd('\'))\" -replace '^\\\?\?\\', '' } else { "" }
    $addresses = @(Get-NetIPAddress -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress -notin "127.0.0.1", "::1" } | ForEach-Object { ($_.IPAddress -split '%')[0] })
    $n = 0
    foreach ($where in $runs.Keys) {
        $n++
        $exe, $file = $runs[$where]
        $out = Join-Path $LogDir "$label-diagnose-$n.txt"
        $p = Start-Process -FilePath $exe -PassThru -NoNewWindow `
            -RedirectStandardOutput $out -RedirectStandardError "$out.stderr" -ArgumentList @(
            "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", "`"$file`"")
        $null = $p.Handle
        if (-not $p.WaitForExit(5 * 60 * 1000)) {
            Stop-ProcessTree $p.Id
            Fail "Diagnose.ps1 $where did not finish within 5 minutes"
            continue
        }
        $text = Read-Text $out
        Check ($p.ExitCode -eq 0) "Diagnose.ps1 $where ran under Windows PowerShell (exit code $($p.ExitCode))"
        $errors = "$(Read-Text "$out.stderr")".Trim()
        Check (-not $errors) "Diagnose.ps1 $where printed no errors (first line: '$(($errors -split "`r?`n")[0])')"
        Check ($text.Contains("==== Install-Driver finished at ")) "Diagnose.ps1 $where printed the tail of $(Get-InstallLog)"
        Check ($text.Contains("Read the report through before you post it")) "Diagnose.ps1 $where asks for the report to be read before it is posted"
        if ($imageFile) {
            Check ($text.Contains($imageFile)) "Diagnose.ps1 $where names the driver file the service loads ($imageFile)"
        }
        foreach ($d in @(Get-OurDevices)) {
            Check ($text.Contains($d.PNPDeviceID)) "Diagnose.ps1 $where names the device $($d.PNPDeviceID)"
        }
        # A name counts wherever it stands, also joined to others by a dash
        # or an underscore; an address wherever it isn't part of a longer one.
        foreach ($private in @($env:USERNAME, $env:COMPUTERNAME)) {
            if (-not $private) { continue }
            $found = [regex]::IsMatch($text, '(?<![\p{L}\p{N}])' + [regex]::Escape($private) + '(?![\p{L}\p{N}])', 'IgnoreCase')
            Check (-not $found) "Diagnose.ps1 $where leaves out '$private'"
        }
        foreach ($private in $addresses) {
            $found = [regex]::IsMatch($text, '(?<![\w.:])' + [regex]::Escape($private) + '(?![\w:]|\.\d)', 'IgnoreCase')
            Check (-not $found) "Diagnose.ps1 $where leaves out the address '$private'"
        }
    }
    Remove-Item -LiteralPath $copyDir -Recurse -Force
}

function Invoke-Uninstall([string]$label) {
    $k = Get-ItemProperty -Path $UninstallKey -ErrorAction SilentlyContinue
    if (-not $k) { throw "no uninstall entry at $UninstallKey" }
    $dir = Get-AppDir
    # What Apps & Features would run. Setup registers the uninstaller with
    # the switch that makes it keep a log: "<folder>\unins000.exe" /LOG. The
    # value comes from the registry, so it is taken apart and checked before
    # anything runs: only unins###.exe in the registered install folder,
    # followed by that switch or by nothing.
    $registered = "$($k.UninstallString)"
    $command = Split-CommandLine $registered
    $exe = $command.program
    $where = [IO.Path]::GetDirectoryName($exe)
    if (-not (Test-PlainAbsolutePath $exe) -or $where -ine $dir -or
        [IO.Path]::GetFileName($exe) -notmatch '^unins\d{3}\.exe$' -or $command.arguments -notin "", "/LOG") {
        throw "the registered uninstall command is not unins###.exe in $dir, with /LOG or nothing after it: $registered"
    }
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "the registered uninstaller $exe is not there" }
    $log = Join-Path $LogDir "$label-uninstall.log"
    # The registered switch first: of two /LOG switches the later one, which
    # names the file, counts.
    $switches = @($command.arguments | Where-Object { $_ }) + @("/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/LOG=`"$log`"")
    Write-Host "Running $exe $($switches -join ' ')"
    $p = Start-Process -FilePath $exe -PassThru -ArgumentList $switches
    $null = $p.Handle
    if (-not $p.WaitForExit(15 * 60 * 1000)) {
        Stop-ProcessTree $p.Id
        throw "uninstaller did not finish within 15 minutes"
    }
    Check ($p.ExitCode -eq 0) "uninstaller exit code $($p.ExitCode)"
    # The uninstaller re-launches itself from %TEMP% and the first process
    # can return before the work is done: wait for its entry and exe to go.
    $deadline = (Get-Date).AddMinutes(5)
    while ((Test-Path $UninstallKey) -or (Test-Path -LiteralPath $exe)) {
        if ((Get-Date) -gt $deadline) { Fail "uninstall still in progress after 5 minutes"; break }
        Start-Sleep -Seconds 2
    }
    $deadline = (Get-Date).AddSeconds(15)
    while ((Test-Path -LiteralPath $dir) -and (Get-Date) -lt $deadline) { Start-Sleep -Seconds 1 }
    $log
}

function Get-FirewallRulesForApp([string]$exe) {
    @(Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue |
        Where-Object { $_.Program -and ([Environment]::ExpandEnvironmentVariables($_.Program).Trim('"') -ieq $exe) } |
        Get-NetFirewallRule -ErrorAction SilentlyContinue)
}

# The rules Setup adds: inbound, allowed, for the app; on private and work
# networks from any address, on public ones from this PC's own subnets only.
function Assert-FirewallRule([string]$app) {
    $exe = Join-Path $app $ExeName
    foreach ($name in $FirewallRuleName, $PublicFirewallRuleName) {
        $rule = Get-NetFirewallRule -Name $name -ErrorAction SilentlyContinue
        if (-not $rule) { Fail "no Windows Firewall rule '$name' for the app"; continue }
        $filter = $rule | Get-NetFirewallApplicationFilter
        $remote = @(($rule | Get-NetFirewallAddressFilter).RemoteAddress) -join ","
        Check ($rule.Enabled -eq "True" -and $rule.Direction -eq "Inbound" -and $rule.Action -eq "Allow") "firewall rule $name is an enabled inbound allow rule ($($rule.Enabled), $($rule.Direction), $($rule.Action))"
        Check ($filter.Program -ieq $exe) "firewall rule $name is for $exe (is: $($filter.Program))"
        $profiles = "$($rule.Profile)"
        if ($name -eq $FirewallRuleName) {
            Check ($profiles -match "Private" -and $profiles -match "Domain" -and $profiles -notmatch "Public|Any") "firewall rule $name covers private and work networks only ($profiles)"
            Check ($remote -eq "Any") "firewall rule $name lets in any address there (remote: $remote)"
        } else {
            Check ($profiles -eq "Public") "firewall rule $name covers public networks only ($profiles)"
            Check ($remote -eq "LocalSubnet") "firewall rule $name lets in this PC's own subnets only (remote: $remote)"
        }
    }
}


# Whether a shortcut carries this AppUserModelID: the .lnk file keeps it in
# its property store, as UTF-16 text.
function Test-ShortcutAppId([string]$link, [string]$id) {
    if (-not (Test-Path -LiteralPath $link)) { return $false }
    [Text.Encoding]::Unicode.GetString([IO.File]::ReadAllBytes($link)).Contains($id) -or
        [Text.Encoding]::Unicode.GetString([IO.File]::ReadAllBytes($link), 1, (Get-Item -LiteralPath $link).Length - 1).Contains($id)
}

# The thumbprints Setup recorded for the uninstaller.
function Get-RecordedCertificates {
    @((Get-ItemProperty -Path "$InstallerKey\Installer" -Name TestCertificates -ErrorAction SilentlyContinue).TestCertificates |
        Where-Object { $_ } | ForEach-Object { $_.ToUpperInvariant() })
}

function Get-ShortcutTarget([string]$link) {
    try { (New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath } catch { "" }
}

# The record describes just the payload installed by this Setup. Compare in
# both directions so an omitted file and a stale entry both fail the phase.
function Assert-FileHashes([string]$app) {
    $record = (Get-ItemProperty -LiteralPath "$InstallerKey\Setup" -Name FileHashes -ErrorAction Stop).FileHashes
    $hashes = @{}
    foreach ($line in ($record -split '\r?\n')) {
        if ($line -eq '') { continue }
        if ($line -match '^([0-9a-fA-F]{64}) ((?:scripts|driver)\\.+)$') {
            $hashes.Add($Matches[2], $Matches[1])
        } else {
            Fail "invalid file hash record line: $line"
        }
    }
    $files = @(Get-ChildItem -LiteralPath (Join-Path $app 'scripts'), (Join-Path $app 'driver') -Recurse -File)
    Check ($hashes.Count -eq $files.Count -and $files.Count -gt 0) "Setup recorded a hash for each installed script and driver file"
    foreach ($file in $files) {
        $relative = $file.FullName.Substring($app.TrimEnd('\').Length + 1)
        Check ($hashes[$relative] -eq (Get-Sha256 $file.FullName)) "Setup recorded the installed bytes of $relative"
    }
}

# Everything an install must leave behind. -Full adds the current build's
# expectations (exact payload list, driver files equal to the build record,
# test certificate trust, the firewall rule).
function Assert-Installed {
    param([switch]$Full, [switch]$SignInOn, $Outcome = $null)
    $k = Get-ItemProperty -Path $UninstallKey -ErrorAction SilentlyContinue
    Check ($null -ne $k) "Apps & Features entry present (64-bit view)"
    Check (-not (Test-Path $UninstallKeyWow)) "no 32-bit duplicate of the entry"
    if ($k) {
        Check ($k.DisplayName -like "$AppName*") "DisplayName '$($k.DisplayName)'"
        if ($ExpectVersion) {
            Check ($k.DisplayVersion -eq $ExpectVersion) "DisplayVersion '$($k.DisplayVersion)' (expected '$ExpectVersion')"
        }
    }
    $app = Get-AppDir
    Check ($app -eq $ExpectedAppDir) "installed to $ExpectedAppDir ($app)"

    $required = @($ExeName, "unins000.exe", "unins000.dat", "driver\StreamToSpeaker.inf", "driver\StreamToSpeaker.sys")
    if ($Full) {
        Assert-FileHashes $app
        $required += @(
            "driver\StreamToSpeaker.cat", "driver\devcon.exe",
            "scripts\InstallerFunctions.ps1", "scripts\Install-Driver.ps1", "scripts\Rename-Endpoint.ps1",
            "scripts\Reset-Install.ps1", "scripts\Diagnose.ps1", "scripts\Uninstall-Driver.ps1",
            "scripts\Remove-TestCertificate.ps1", "scripts\Set-FirewallRule.ps1", "scripts\Remove-SignInEntries.ps1",
            "scripts\Find-RunningCopies.ps1", "scripts\Remove-EarlierInstall.ps1",
            "README.md", "LICENSE", "LICENSE-BINARIES.md", "LICENSE-INSTALLER.txt")
        Check (-not (Test-Path -LiteralPath (Join-Path $app "scripts\Pre-Install.ps1"))) "no Pre-Install.ps1 left from an earlier version"
    }
    foreach ($f in $required) { Check (Test-Path -LiteralPath (Join-Path $app $f)) "installed $f" }
    # Files of the person's in the folder they chose (phase person-file) stay
    # theirs, and Setup recorded its document of that name as theirs.
    Assert-PersonFiles $app
    $s = Read-State
    if ($Full -and $s.readme -and $s.plantedDir -and $app -ieq $s.plantedDir) {
        $record = (Get-ItemProperty -LiteralPath "HKLM:\SOFTWARE\StreamToSpeaker\Setup" -Name PersonsFiles -ErrorAction SilentlyContinue).PersonsFiles
        Check ("$record" -match '\|readme\.md\|') "Setup recorded README.md as the person's (record: '$record')"
    }

    if ($ExpectExe) {
        Check ((Get-Sha256 (Join-Path $app $ExeName)) -eq (Get-Sha256 $ExpectExe)) "installed $ExeName is this build's"
    }

    $s = Read-State
    $rec = $null
    if ($DriverRecord) { $rec = Get-Content $DriverRecord -Raw | ConvertFrom-Json }
    if ($Full -and $rec) {
        foreach ($p in $rec.files.PSObject.Properties) {
            # A name from the build record becomes part of a path.
            if ($p.Name -notmatch '^[A-Za-z0-9._-]+$') {
                Fail "the build record lists a driver file that is not a plain file name: '$($p.Name)'"
                continue
            }
            $installed = Join-Path $app "driver\$($p.Name)"
            if (Test-Path -LiteralPath $installed) {
                Check ((Get-Sha256 $installed) -eq $p.Value) "driver\$($p.Name) matches the build record"
            } else {
                Fail "driver\$($p.Name) listed in the build record but not installed"
            }
        }
        $cer = Join-Path $app "driver\StreamToSpeaker.cer"
        if ($rec.test_cert) {
            Check (Test-Path -LiteralPath $cer) "test certificate shipped (test-signed build)"
            if (Test-Path -LiteralPath $cer) {
                $thumb = (New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $cer).Thumbprint
                $s.cert = $thumb
                Check (Test-Path "Cert:\LocalMachine\Root\$thumb") "test certificate in LocalMachine\Root"
                Check (Test-Path "Cert:\LocalMachine\TrustedPublisher\$thumb") "test certificate in LocalMachine\TrustedPublisher"
            }
        } else {
            Check (-not (Test-Path -LiteralPath $cer)) "no test certificate file after a Microsoft-signed install"
            # The earlier test build's certificate may stay while its driver
            # package does (Setup keeps that until the new driver runs, which
            # takes a restart when the earlier one is loaded); the check
            # below makes sure the uninstaller can still find it.
        }
        # Every Stream To Speaker test certificate Windows trusts is recorded
        # for the uninstaller.
        $recorded = @(Get-RecordedCertificates)
        $unrecorded = @(Get-TrustedTestCertificates | ForEach-Object { ($_ -split '\\')[-1].ToUpperInvariant() } |
            Where-Object { $recorded -notcontains $_ } | Select-Object -Unique)
        Check ($unrecorded.Count -eq 0) "every trusted test certificate is recorded for the uninstaller (not recorded: $($unrecorded -join ', '))"
        Assert-FirewallRule $app
    }

    Check (Test-Path -LiteralPath $StartMenuLink) "Start menu shortcut"
    if ($Full) {
        Check (Test-ShortcutAppId $StartMenuLink $AppUserModelID) "the Start-menu shortcut carries the AppUserModelID $AppUserModelID"
        $target = Get-ShortcutTarget $StartMenuLink
        Check ($target -ieq (Join-Path $app $ExeName)) "the Start-menu shortcut starts $app\$ExeName (starts: '$target')"
    }
    Check (-not (Test-Path -LiteralPath $DesktopLink)) "no desktop shortcut"
    $run = (Get-ItemProperty -Path $RunKey -Name $AppName -ErrorAction SilentlyContinue).$AppName
    if ($SignInOn) {
        $command = Split-CommandLine "$run"
        Check ($command.program -ieq (Join-Path $app $ExeName) -and $command.arguments -eq "--startup") "start-at-sign-in entry starts $app\$ExeName --startup (entry: $run)"
    } else {
        Check (-not $run) "start at sign-in is off (no Run entry)"
    }

    # Driver store and device: exactly one device after this build's Setup.
    # Whether it works, and what Setup said about it, is checked where Setup
    # ran (Assert-SetupOutcome).
    $pkgs = @(Get-DriverPackages)
    Write-Host "  driver store: $(@($pkgs | ForEach-Object Name) -join ', ')"
    if ($Full -and $rec) {
        $want = Get-DriverVer (Join-Path $app "driver\StreamToSpeaker.inf")
        $have = @($pkgs | ForEach-Object { Get-DriverVer $_.FullName })
        if ($rec.driver.kind -eq "test-signed") {
            Check ($have -contains $want) "this build's driver package is in the store (DriverVer $want; store: $($have -join ', '))"
        } elseif (-not $pkgs.Count) {
            Check ($Outcome -and $Outcome.result -ne "ok") "Setup reports a problem when no driver package is in the store"
        }
        if ($pkgs.Count -gt 1) {
            # Earlier packages stay only until the new driver runs, and Setup says so.
            Check ($Outcome -and "$($Outcome.log)".Contains("Keeping the earlier driver package")) "$($pkgs.Count) driver packages in the store, and Setup says it keeps the earlier one until the new driver runs"
        }
    } elseif ($pkgs.Count -eq 0) {
        Warn "no driver package staged by this installer on this runner"
    } elseif ($pkgs.Count -gt 1) {
        Fail "$($pkgs.Count) driver packages staged; the install should replace, not add"
    }
    $devs = @(Get-OurDevices)
    foreach ($d in $devs) {
        Write-Host "  device $($d.PNPDeviceID): status=$($d.Status) problem=$($d.ConfigManagerErrorCode)"
    }
    if ($Full) {
        Check ($devs.Count -eq 1) "exactly one $HardwareId device (found $($devs.Count))"
    } else {
        Check ($devs.Count -le 1) "at most one $HardwareId device (found $($devs.Count))"
    }
    $svc = Get-ItemProperty "HKLM:\SYSTEM\CurrentControlSet\Services\StreamToSpeaker" -ErrorAction SilentlyContinue
    Write-Host "  kernel service key: $(if ($svc) { "present (Start=$($svc.Start))" } else { 'absent' })"

    $s.device = @(Get-DeviceIdentity)
    Write-State $s
}

function Test-ActiveRenderEndpoint([string]$instance) {
    $render = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render"
    try {
        foreach ($endpoint in (Get-ChildItem -LiteralPath $render -ErrorAction Stop)) {
            $state = $endpoint.GetValue("DeviceState")
            if ($null -eq $state) { throw "Missing DeviceState on $($endpoint.Name)" }
            if ($state -ne 1) { continue }
            $id = "SWD\MMDEVAPI\{0.0.0.00000000}.$($endpoint.PSChildName)"
            $parent = Get-PnpDeviceProperty -InstanceId $id -KeyName DEVPKEY_Device_Parent -ErrorAction Stop
            if ([string]::IsNullOrWhiteSpace($parent.Data)) { throw "Missing parent on $id" }
            if ($parent.Data -eq $instance) { return "Active" }
        }
        return "Inactive"
    } catch {
        Write-Host "Could not read the render endpoint for ${instance}: $_"
        return "Unreadable"
    }
}

# PnP and WMI update asynchronously. Wait for two consecutive matching snapshots.
function Wait-OutputDevices([int]$count, [int]$problem = -1, [string]$expectedEndpoint, [int]$timeoutSeconds = 20) {
    $until = [DateTime]::UtcNow.AddSeconds($timeoutSeconds)
    $previous = $null
    do {
        $devices = @(Get-OurDevices -onError Stop | Where-Object Present)
        if ($devices.Count -eq $count -and
            ($count -eq 0 -or $problem -eq -1 -or $devices[0].ConfigManagerErrorCode -eq $problem)) {
            $readings = @(foreach ($device in $devices) {
                $endpoint = Test-ActiveRenderEndpoint $device.PNPDeviceID
                [pscustomobject]@{
                    PNPDeviceID = $device.PNPDeviceID
                    ConfigManagerErrorCode = $device.ConfigManagerErrorCode
                    Endpoint = $endpoint
                }
            })
            $snapshot = ($readings | ForEach-Object { "$($_.PNPDeviceID) $($_.ConfigManagerErrorCode) $($_.Endpoint)" }) -join ','
            if ($readings.Endpoint -contains "Unreadable") {
                $previous = $null
            } elseif ($null -ne $previous -and $snapshot -eq $previous -and
                (!$expectedEndpoint -or $readings[0].Endpoint -eq $expectedEndpoint)) {
                return $readings
            } else {
                $previous = $snapshot
            }
        } else {
            $previous = $null
            $snapshot = "Observed $($devices.Count) present device(s), problem code(s) $($devices.ConfigManagerErrorCode)"
        }
        Start-Sleep -Milliseconds 250
    } while ([DateTime]::UtcNow -lt $until)
    throw "PnP did not settle at $count present $HardwareId device(s) with expected problem code $problem and endpoint '$expectedEndpoint'. Last reading: $snapshot"
}

function Assert-OutputRepair([string]$from, [uint32]$installedProblem, [string]$installedEndpoint,
                             [bool]$installedWorking, [string]$sameInstance) {
    $app = Get-AppDir
    $runId = [guid]::NewGuid().ToString("N")
    $repair = Start-Process (Join-Path $app $ExeName) -ArgumentList "--repair-output $runId" -PassThru
    if (-not $repair.WaitForExit(120000)) { throw "Repair from $from exceeded two minutes" }
    if (-not $installedWorking) {
        $expectedExit = 2
        $ending = "Repair ended with the device present but not working"
    } elseif ($installedEndpoint -eq "Active") {
        $expectedExit = 0
        $ending = "Repair finished with a working device and active render endpoint"
    } else {
        $expectedExit = 1
        $ending = "Repair failed: No active render endpoint on a working $HardwareId device"
    }
    Check ($repair.ExitCode -eq $expectedExit) "repair from $from exited with $($repair.ExitCode) (expected $expectedExit)"
    $log = Get-Item (Join-Path $app "logs\repair-output-$runId.log")
    Copy-Item $log.FullName $LogDir
    $last = Get-Content -LiteralPath $log.FullName -Tail 1
    Check ($last -ceq $ending) "repair from $from ended its log with '$last' (expected '$ending')"

    $devices = @(Wait-OutputDevices 1 $installedProblem $installedEndpoint)
    $instance = $devices[0].PNPDeviceID
    Check ($devices[0].ConfigManagerErrorCode -ne 22) "device $instance enabled after repair from $from"
    if ($sameInstance) { Check ($instance -eq $sameInstance) "repair enabled the same instance $sameInstance" }
    Check ($devices[0].Endpoint -eq $installedEndpoint) "render endpoint on $instance returned to its installed state ($installedEndpoint)"
}

function Assert-Removed([string]$app, [string]$uninstallLog, [switch]$FirewallSkipped) {
    Check (-not (Test-Path $UninstallKey)) "Apps & Features entry removed"
    # Files of the person's (phases plant and person-file) keep the folder,
    # with only those files in it, untouched.
    $s = Read-State
    if ($s.plantedDir -and $app -ieq $s.plantedDir) {
        $want = if ($s.readme) { @("logs", "logs\mine.txt", "notes.txt", "README.md") } else { @("notes.txt") }
        $left = @(Get-ChildItem -LiteralPath $app -Recurse -Force -ErrorAction SilentlyContinue |
            ForEach-Object { $_.FullName.Substring($app.TrimEnd("\").Length + 1) } | Sort-Object)
        Check (($left -join ',') -eq (($want | Sort-Object) -join ',')) "the install directory holds only the person's own files now (holds: $($left -join ', '))"
        Assert-PersonFiles $app
    } else {
        Check (-not (Test-Path -LiteralPath $app)) "install directory removed"
        if (Test-Path -LiteralPath $app) {
            Get-ChildItem -LiteralPath $app -Recurse | ForEach-Object { Write-Host "  left behind: $($_.FullName)" }
        }
    }
    Check (-not (Test-Path -LiteralPath $StartMenuLink)) "Start menu shortcut removed"
    Check (-not (Test-Path -LiteralPath $StartMenuDir)) "Start menu folder removed"
    Check (-not (Test-Path -LiteralPath $DesktopLink)) "no desktop shortcut"
    Check ($null -eq (Get-ItemProperty -Path $RunKey -Name $AppName -ErrorAction SilentlyContinue)) "no start-at-sign-in entry"
    $pkgs = @(Get-DriverPackages)
    Check ($pkgs.Count -eq 0) "driver package(s) removed from the store (left: $(@($pkgs | ForEach-Object Name) -join ', '))"
    $devs = @(Get-OurDevices)
    Check ($devs.Count -eq 0) "$HardwareId device removed (left: $(@($devs | ForEach-Object PNPDeviceID) -join ', '))"
    $certs = @(Get-TrustedTestCertificates)
    Check ($certs.Count -eq 0) "no Stream To Speaker test certificate trusted after uninstall (left: $($certs -join ', '))"
    Check (-not (Test-Path $InstallerKey)) "the installer's record ($InstallerKey) removed"
    $rules = @(Get-FirewallRulesForApp (Join-Path $app $ExeName)) + @(Get-NetFirewallRule -Name $FirewallRuleName, $PublicFirewallRuleName -ErrorAction SilentlyContinue)
    if ($FirewallSkipped) {
        Assert-FirewallRule $app
    } else {
        Check ($rules.Count -eq 0) "no Windows Firewall rule for the app left (left: $(@($rules | ForEach-Object DisplayName) -join ', '))"
    }
    $text = Read-Text $uninstallLog
    Check ($text.Contains("[uninstall-driver]")) "the uninstall log records the driver removal"
    Check ($text.Contains("Loaded the Windows helpers.")) "the uninstaller loaded the helpers that move Windows off the app's sound output"
    # What the uninstaller says it couldn't remove ("left:").
    $left = @([regex]::Matches($text, '(?m) left: (.*?)\r?$') | ForEach-Object { $_.Groups[1].Value })
    Check ($left.Count -eq 0) "the uninstaller names nothing it couldn't remove (named: $($left -join '; '))"
    # A device whose driver was replaced and waits for a restart is removed
    # by Windows only at that restart. The uninstaller says so
    # ("removed-at-restart:"), and the device's sound output stays in
    # Windows' list until then. No runner restarts, so that the output goes
    # can't be checked here.
    $atRestart = @([regex]::Matches($text, '(?m) removed-at-restart: (.*?)\r?$') | ForEach-Object { $_.Groups[1].Value } | Select-Object -Unique)
    $outputs = @(Get-SoundOutputs)
    foreach ($o in $outputs) { Write-Host "  in Windows' cache of sound outputs: $($o.name), state $($o.state)" }
    $present = @($outputs | Where-Object { $_.state -eq 1 -or $_.state -eq 2 })
    if ($atRestart.Count) {
        Warn "Windows removes the device only when it restarts ($($atRestart -join '; ')): its sound output stays until then, which can't be checked on a runner"
        Check ($present.Count -le $atRestart.Count) "no more $AppName sound outputs stay than devices wait for the restart ($($present.Count) output(s), $($atRestart.Count) device(s))"
    } else {
        Check ($present.Count -eq 0) "Windows has no $AppName sound output after the uninstall"
    }
    Assert-Sentinel
}

# The sign-in launch starts the app's own watcher. The other account
# runs headless, which needs no desktop in that account.
function Start-TestApp([string]$app, [pscredential]$Credential = $null) {
    $exe = Join-Path $app $ExeName
    $argsForApp = @("--source", "sine", "--bind", "127.0.0.1", "--no-discovery", "--no-airplay", "--no-sendspin", "--no-interactive")
    $run = @{ folder = $app; since = Get-Date; app = $null; watcher = $null; events = "lifecycle-app-start" }
    $glLink = $null
    # A process-start event also records a replacement that exited before
    # Setup did. Allow only the original app and its own watcher.
    $null = Register-CimIndicationEvent -Query "SELECT * FROM Win32_ProcessStartTrace WHERE ProcessName='$ExeName'" -SourceIdentifier $run.events
    try {
        if ($Credential) {
            $run.app = Start-Process $exe -ArgumentList ($argsForApp + "--headless", "--port", "59012") -Credential $Credential -LoadUserProfile -PassThru -WorkingDirectory $app
        } else {
            # Where the workflow's software-opengl action put Mesa.
            $mesa = $env:STS_MESA_BIN
            if (-not $mesa) { throw "Mesa wasn't installed: STS_MESA_BIN is not set" }
            $gl = Join-Path $mesa "opengl32.dll"
            if (-not (Test-Path -LiteralPath $gl)) { throw "Mesa's OpenGL library is missing at $gl" }
            # Windows resolves the app's OpenGL imports beside the executable
            # before searching PATH. Remove the link once the app has loaded
            # Mesa so the install folder has only its own files during Setup.
            $glLink = New-Item -ItemType SymbolicLink -Path (Join-Path $app "opengl32.dll") -Target $gl
            $graphics = @{ GALLIUM_DRIVER = "llvmpipe"; PATH = "$mesa;$env:PATH" }
            $run.app = Start-Process $exe -ArgumentList ($argsForApp + "--startup", "--port", "59011") -Environment $graphics -WorkingDirectory $app -PassThru
        }
        $null = $run.app.Handle
        if (-not $Credential) {
            $until = [DateTime]::UtcNow.AddSeconds(30)
            do {
                $child = Get-CimInstance Win32_Process -Filter "ParentProcessId=$($run.app.Id) AND Name='$ExeName'" -OperationTimeoutSec 3 |
                    Where-Object { $_.ExecutablePath -ieq $exe -and $_.CommandLine -match " --watch $($run.app.Id) " } | Select-Object -First 1
                if ($child) {
                    $run.watcher = Get-Process -Id $child.ProcessId
                    $null = $run.watcher.Handle
                    break
                }
                Start-Sleep -Milliseconds 200
            } while (-not $run.app.HasExited -and [DateTime]::UtcNow -lt $until)
            if (-not $run.watcher) { throw "the installed app did not start its watcher within 30 seconds" }
            Write-Host "  watcher $($run.watcher.Id) watches app $($run.app.Id)"
        }
        Start-Sleep -Seconds 5
        if ($run.app.HasExited -or ($run.watcher -and $run.watcher.HasExited)) { throw "the app or its watcher exited during startup" }
        if ($glLink) { Remove-Item -LiteralPath $glLink.FullName }
        Write-Host "  app running as process $($run.app.Id)"
        return $run
    } catch {
        Stop-TestApp $run
        if ($glLink -and (Test-Path -LiteralPath $glLink.FullName)) { Remove-Item -LiteralPath $glLink.FullName }
        throw
    }
}

function Get-AppStartedSince($run) {
    $exe = Join-Path $run.folder $ExeName
    Get-CimInstance Win32_Process -Filter "Name='$ExeName'" -OperationTimeoutSec 3 |
        Where-Object { $_.ExecutablePath -ieq $exe -and $_.CreationDate -ge $run.since }
}

function Stop-TestApp($run) {
    Unregister-Event -SourceIdentifier $run.events
    Remove-Event -SourceIdentifier $run.events -ErrorAction SilentlyContinue
    foreach ($p in @(Get-AppStartedSince $run | Sort-Object { $_.CommandLine -notlike '* --watch *' })) {
        Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
    }
}

function Assert-AppClosed($run, [string]$log) {
    Check $run.app.HasExited "Setup closed the running app (process $($run.app.Id))"
    if ($run.watcher) {
        Check $run.watcher.HasExited "Setup closed its watcher (process $($run.watcher.Id))"
        $first = $log.IndexOf("Closing Stream To Speaker's watcher (process $($run.watcher.Id),")
        $second = $log.IndexOf("Closing Stream To Speaker (process $($run.app.Id),")
        Check ($first -ge 0 -and $second -gt $first) "Setup closed watcher $($run.watcher.Id) before app $($run.app.Id)"
    }
    $original = @($run.app.Id, $run.watcher.Id)
    $starts = @(Get-Event -SourceIdentifier $run.events -ErrorAction SilentlyContinue | ForEach-Object { [int]$_.SourceEventArgs.NewEvent.ProcessID })
    Check ($starts -contains $run.app.Id) "the process-start trace recorded the original app"
    $new = @($starts | Where-Object { $original -notcontains $_ })
    $left = @(Get-AppStartedSince $run)
    Check (-not $log.Contains("Started Stream To Speaker again.") -and -not $left.Count -and -not $new.Count) "no copy remained or started again (new processes: $($new -join ', '))"
}

# Re-runs this build's installer while a copy of the app runs. Setup runs with administrator
# rights here, started by a process that has them, so it can't start the app
# without those rights: it must start no copy, whoever's copy it closed, and
# say why. (Starting the app again for the person, which Setup does when
# Windows asked for administrator rights at its start, can't be seen here.)
# Nothing here depends on what the app writes when it starts.
function Invoke-SetupOverRunningApp([string]$label, [pscredential]$Credential = $null, [switch]$AppUpdate) {
    $app = Get-AppDir
    $run = Start-TestApp $app $Credential
    try {
        $outcome = Invoke-CurrentSetup $label -TimeoutMinutes 5 -AppUpdate:$AppUpdate
        if ($null -eq $outcome) { return }
        $log = "$($outcome.log)"
        Assert-AppClosed $run $log
        if ($Credential) {
            Check ($log.Contains("running-copies: mine=0 other=1 closed=ok closed-mine=0 closed-other=1 person=known start=no settings=yes signin=none")) "Setup saw the copy as another account's and closed it"
            Check ($log.Contains("Not starting Stream To Speaker again: the copy Setup closed ran in another account.")) "Setup's log says why it started none"
        } else {
            Check ($log.Contains("running-copies: mine=1 other=0 closed=ok closed-mine=1 closed-other=0 person=known start=no settings=yes signin=none")) "Setup saw the copy as this account's, closed it, and found that it can't start the app without administrator rights"
            Check ($log.Contains("Not starting Stream To Speaker again: Setup was started with administrator rights, and the app would run with them too.")) "Setup's log says why it started none"
        }
        Assert-Installed -Full -Outcome $outcome
    } finally {
        Stop-TestApp $run
    }
}

# A tone of $Seconds seconds as a WAV file (48 kHz, 16-bit stereo).
function Write-ToneWav([string]$path, [int]$Seconds = 1) {
    $rate = 48000
    $frames = $rate * $Seconds
    $dataBytes = $frames * 4
    $ms = New-Object IO.MemoryStream
    $w = New-Object IO.BinaryWriter $ms
    $w.Write([Text.Encoding]::ASCII.GetBytes("RIFF")); $w.Write([int](36 + $dataBytes)); $w.Write([Text.Encoding]::ASCII.GetBytes("WAVE"))
    $w.Write([Text.Encoding]::ASCII.GetBytes("fmt ")); $w.Write([int]16); $w.Write([int16]1); $w.Write([int16]2)
    $w.Write([int]$rate); $w.Write([int]($rate * 4)); $w.Write([int16]4); $w.Write([int16]16)
    $w.Write([Text.Encoding]::ASCII.GetBytes("data")); $w.Write([int]$dataBytes)
    for ($i = 0; $i -lt $frames; $i++) {
        $v = [int16][Math]::Round(6000 * [Math]::Sin(2 * [Math]::PI * 440 * $i / $rate))
        $w.Write($v); $w.Write($v)
    }
    $w.Flush()
    [IO.File]::WriteAllBytes($path, $ms.ToArray())
}

# A program of its own that plays a tone to Windows' default output over
# and over, as a person's player would, until it is ended; $null when
# nothing can play here.
function Start-TonePlayer {
    $wav = Join-Path $LogDir "tone.wav"
    Write-ToneWav $wav
    $command = "`$p = New-Object System.Media.SoundPlayer '$($wav.Replace("'", "''"))'; `$p.PlayLooping(); Start-Sleep -Seconds 900"
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command))
    $out = Join-Path $LogDir "tone-player.txt"
    $player = Start-Process -FilePath $WindowsPowerShell -PassThru -NoNewWindow -RedirectStandardOutput $out -RedirectStandardError "$out.stderr" `
        -ArgumentList @("-NoProfile", "-NonInteractive", "-EncodedCommand", $encoded)
    $null = $player.Handle
    Start-Sleep -Seconds 3
    if ($player.HasExited) {
        Warn "nothing could play to Windows' default output here (the player ended: $((Read-Text "$out.stderr").Trim()))"
        return $null
    }
    $player
}

# Windows' own log of driver installs (setupapi.dev.log): its length now.
function Get-SetupApiLength {
    $path = Join-Path $env:windir "INF\setupapi.dev.log"
    if (Test-Path -LiteralPath $path) { (Get-Item -LiteralPath $path).Length } else { 0 }
}

# What Windows wrote to its log of driver installs since it had $offset
# bytes: saved whole as $name in the logs, and the lines that say why a
# restart was or wasn't asked for are printed.
function Write-SetupApiSince([long]$offset, [string]$name) {
    $path = Join-Path $env:windir "INF\setupapi.dev.log"
    if (-not (Test-Path -LiteralPath $path)) { Write-Host "  (Windows keeps no setupapi.dev.log here)"; return }
    $stream = [IO.File]::Open($path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]'ReadWrite, Delete')
    try {
        if ($offset -gt $stream.Length) { $offset = 0 }
        $null = $stream.Seek($offset, [IO.SeekOrigin]::Begin)
        $reader = New-Object IO.StreamReader($stream, [Text.Encoding]::Default, $true)
        $text = $reader.ReadToEnd()
    } finally { $stream.Dispose() }
    [IO.File]::WriteAllText((Join-Path $LogDir $name), $text)
    $said = @($text -split "`r?`n" | Where-Object { $_ -match '^\s*!|Query-remove|veto|reboot|unload|Restarting Devices|Restart required' })
    Write-Host "  Windows' log of this driver install ($name, $($text.Length) characters):"
    $said | ForEach-Object { Write-Host "    $($_.Trim())" }
    if (-not $said.Count) { Write-Host "    (no line about a restart, a veto or an unload)" }
}

# The app's own button, as the app runs it: the app runs, reads its sound
# from the driver and gets sound, and the helper it starts after Windows'
# approval installs the driver on the device again under it. The device
# restarts in place, which ends the app's reads for a moment: the helper
# must finish without a restart, the device stay and work, and the app run
# on and read its sound again by itself.
# First the same with sound playing and no app, which shows whether a
# restart Windows asks for comes from the app or from the sound.
# One run of the app's --reinstall-driver with no app running: Windows' log
# of it saved as $name, the exit code returned.
# What Windows itself recorded while it refused to take a device away: its
# Plug and Play and sound logs since $since. Printed for whoever reads the
# run; nothing is checked against it.
function Write-RefusalRecords([datetime]$since) {
    Write-Host "  Windows' own records since $($since.ToString('HH:mm:ss')):"
    foreach ($log in 'System', 'Microsoft-Windows-Kernel-PnP/Configuration', 'Microsoft-Windows-Kernel-PnP/Device Management', 'Microsoft-Windows-Audio/Operational') {
        try {
            $events = @(Get-WinEvent -FilterHashtable @{ LogName = $log; StartTime = $since } -ErrorAction Stop |
                Where-Object { $log -ne 'System' -or $_.ProviderName -match 'PnP|Audio' } | Sort-Object TimeCreated)
        } catch {
            Write-Host "    ${log}: $("$($_.Exception.Message)".Trim())"
            continue
        }
        Write-Host "    ${log}: $($events.Count) record(s)"
        foreach ($e in @($events | Select-Object -First 12)) {
            $text = "$($e.Message)" -replace '\s+', ' '
            if ($text.Length -gt 260) { $text = $text.Substring(0, 260) }
            Write-Host "      $($e.TimeCreated.ToString('HH:mm:ss.fff')) $($e.ProviderName) $($e.Id): $text"
        }
    }
}

function Invoke-ReinstallWithoutApp([string]$name) {
    $at = Get-SetupApiLength
    $since = Get-Date
    $run = Invoke-AppElevated "--reinstall-driver" "reinstall-driver"
    Write-SetupApiSince $at $name
    if ((Read-Text (Join-Path $LogDir $name)) -match 'vetoed') { Write-RefusalRecords $since }
    # Windows refusing to restart the device shows above; the driver step
    # then tries once more, and its log says so.
    if ($run.log -match "couldn't restart the device just now") { Write-Host "  the driver step tried the device a second time" }
    $run.code
}

function Invoke-ReinstallUnderRunningApp {
    $app = Get-AppDir
    # Without the app first, in an order that tells what makes Windows ask
    # for a restart: sound that has played for a while on a device that has
    # been up for a while; at once again; a tone just started; no sound.
    $codes = [ordered]@{}
    $player = $null
    try {
        Start-Sleep -Seconds 20
        $player = Start-TonePlayer
        if ($player) {
            Start-Sleep -Seconds 5
            $codes["sound for 8 s, device up for 30 s"] = Invoke-ReinstallWithoutApp "reinstall-sound-settled.setupapi.log"
            Write-Host "  the tone's player $(if ($player.HasExited) { 'ended' } else { 'still runs' }) after that reinstall"
            $codes["at once again"] = Invoke-ReinstallWithoutApp "reinstall-sound-again.setupapi.log"
            if (-not $player.HasExited) { Stop-ProcessTree $player.Id }
            $player = Start-TonePlayer
            if ($player) {
                $codes["a tone started 3 s before"] = Invoke-ReinstallWithoutApp "reinstall-sound-fresh.setupapi.log"
            }
        }
    } finally {
        if ($player -and -not $player.HasExited) { Stop-ProcessTree $player.Id }
    }
    Start-Sleep -Seconds 3
    $codes["no sound"] = Invoke-ReinstallWithoutApp "reinstall-silent.setupapi.log"
    Write-Host "  the app's --reinstall-driver with no app running:"
    foreach ($name in $codes.Keys) { Write-Host "    $name`: exit code $($codes[$name])" }
    foreach ($name in $codes.Keys) {
        Check ($codes[$name] -eq 0) "with no app running ($name), the app's --reinstall-driver exited with $($codes[$name]) (expected 0: working, no restart)"
    }
    $before = @(Get-DeviceIdentity)
    $appLog = Join-Path $LogDir "reinstall-in-app.app.log"
    $p = Start-Process -FilePath (Join-Path $app $ExeName) -PassThru -NoNewWindow -WorkingDirectory $app `
        -RedirectStandardOutput "$appLog.stdout" -RedirectStandardError $appLog `
        -ArgumentList @("--headless", "--source", "driver", "--no-discovery", "--no-airplay", "--no-sendspin", "--no-interactive", "--port", "59013")
    $null = $p.Handle
    $player = $null
    try {
        Start-Sleep -Seconds 5
        if ($p.HasExited) {
            Fail "the app, reading its sound from the driver, ended at once (exit code $($p.ExitCode)): $(Read-Text $appLog)"
            return
        }
        Write-Host "  app running as process $($p.Id), reading its sound from the driver"
        $player = Start-TonePlayer
        if ($player) { Write-Host "  a tone plays to Windows' default output (process $($player.Id))" }
        $at = Get-SetupApiLength
        $run = Invoke-AppElevated "--reinstall-driver" "reinstall-driver"
        Write-SetupApiSince $at "reinstall-in-app.setupapi.log"
        Check ($run.code -eq 0) "with the app running, the app's --reinstall-driver exited with $($run.code) (expected 0: working, no restart)"
        Check ($run.log -match 'driver-step-result: ok .*action=Update .*reinstalled=1') "it installed the driver on the device again under the running app"
        Check (-not ($run.log -match 'Windows no longer plays to Stream To Speaker for role')) "Windows plays to the app's output for every role it did before"
        Check (((Get-DeviceIdentity) -join ';') -eq ($before -join ';')) "the device was kept, not made anew"
        $devs = @(Get-OurDevices)
        Check ($devs.Count -eq 1 -and [int]$devs[0].ConfigManagerErrorCode -eq 0) "one device, and it works"
        # Time to open its sound again (after 1, 2, then 4 s) and to count
        # it as back (3 s after that at most).
        Start-Sleep -Seconds 25
        Check (-not $p.HasExited) "the app still runs (exit code: $(if ($p.HasExited) { $p.ExitCode } else { 'none' }))"
    } finally {
        if ($player -and -not $player.HasExited) { Stop-ProcessTree $player.Id }
        if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
        $null = $p.WaitForExit(10000)
    }
    $text = Read-Text $appLog
    $text -split "`r?`n" | Where-Object { $_ -match "sound|source|driver:" } | ForEach-Object { Write-Host "  app: $_" }
    if ($text.Contains("Windows asks the app to let go of the sound device")) {
        Ok "the app heard Windows ask for the sound device and let go of it (its log says so)"
    } else {
        Warn "the app's log has no line about Windows asking for the sound device"
    }
    if ($text.Contains("driver: stream start")) {
        Ok "sound played to the app's output (the app's log: driver: stream start)"
    } else {
        Warn "no sound reached the app's output here (Windows played the tone elsewhere, or nothing could play): the reinstall ran while the app got only silence"
    }
    foreach ($pair in @(@("lost this PC's sound", "this PC's sound is back", "its sound"),
                        @("lost the sound device's events", "the sound device's events are back", "the driver's events"))) {
        $lost = $text.IndexOf($pair[0])
        if ($lost -ge 0) {
            Check ($text.LastIndexOf($pair[1]) -gt $lost) "the app read $($pair[2]) again by itself after the device restarted (its log: $($pair[0]), then $($pair[1]))"
        } else {
            Ok "the app's reading of $($pair[2]) went on through the device's restart (its log names no loss)"
        }
    }
}

# A file of the person's in -InstallDir (made when missing): Setup installs
# beside it, and neither an update nor the uninstall may touch it.
# With -Documents also a README.md of the person's (one of Setup's own
# documents has that name) and a file of theirs in a logs folder (where the
# app's tools write their logs).
function Write-PersonFile([switch]$Documents) {
    $null = New-Item -ItemType Directory -Force -Path $InstallDir
    $notes = Join-Path $InstallDir "notes.txt"
    Set-Content -LiteralPath $notes -Value "A file of the person's, kept in the install folder." -Encoding ascii
    $s = Read-State
    $s.planted = Get-Sha256 $notes
    $s.plantedDir = $InstallDir.TrimEnd("\")
    $s.readme = $null
    $s.mine = $null
    if ($Documents) {
        $readme = Join-Path $InstallDir "README.md"
        Set-Content -LiteralPath $readme -Value "The person's own notes on the tools in this folder." -Encoding ascii
        $mine = Join-Path $InstallDir "logs\mine.txt"
        $null = New-Item -ItemType Directory -Force -Path (Split-Path -Parent $mine)
        Set-Content -LiteralPath $mine -Value "A log of the person's own." -Encoding ascii
        $s.readme = Get-Sha256 $readme
        $s.mine = Get-Sha256 $mine
    }
    Write-State $s
    $notes
}

# The person's own files in the install folder (Write-PersonFile) are as
# they wrote them, and Setup recorded its document of that name as theirs.
function Assert-PersonFiles([string]$app) {
    $s = Read-State
    if (-not $s.plantedDir -or $app -ine $s.plantedDir) { return }
    $notes = Join-Path $app "notes.txt"
    Check ((Test-Path -LiteralPath $notes) -and (Get-Sha256 $notes) -eq $s.planted) "the person's own notes.txt is untouched"
    if (-not $s.readme) { return }
    $readme = Join-Path $app "README.md"
    $mine = Join-Path $app "logs\mine.txt"
    Check ((Test-Path -LiteralPath $readme) -and (Get-Sha256 $readme) -eq $s.readme) "the person's own README.md is untouched"
    Check ((Test-Path -LiteralPath $mine) -and (Get-Sha256 $mine) -eq $s.mine) "the person's own logs\mine.txt is untouched"
}

# What releases put in their install folder, by name (as
# scripts\InstallerFunctions.ps1 lists them for moving an earlier install).
$ReleaseFileNames = @(
    "stream-to-speaker.exe", "README.md", "LICENSE", "LICENSE-BINARIES.md", "LICENSE-INSTALLER.txt",
    "unins000.exe", "unins000.dat", "unins000.msg",
    "driver\StreamToSpeaker.sys", "driver\StreamToSpeaker.inf", "driver\StreamToSpeaker.cat",
    "driver\StreamToSpeaker.cer", "driver\devcon.exe",
    "scripts\Pre-Install.ps1", "scripts\Rename-Endpoint.ps1", "scripts\Reset-Install.ps1", "scripts\Diagnose.ps1",
    "scripts\Uninstall-Driver.ps1", "scripts\Remove-TestCertificate.ps1", "logs\install.log")

# After an update of the install in -EarlierDir. When it stayed there:
# nothing in that folder was run (the uninstaller planted there is Setup's
# own now), and the file the person keeps there is untouched. When the
# person chose another folder (-Moved): nothing in the earlier folder was
# run, nothing a release put there is left, and the person's file is
# untouched.
function Assert-EarlierFolder([string]$dir, $outcome, [switch]$Moved) {
    $s = Read-State
    Check (-not (Test-Path -LiteralPath $FakeUninstallerMarker)) "nothing in the earlier folder was run (the uninstaller planted there didn't run)"
    if ($Moved) {
        $left = @($ReleaseFileNames | Where-Object { Test-Path -LiteralPath (Join-Path $dir $_) })
        Check ($left.Count -eq 0) "the earlier folder holds nothing a release put there (left: $($left -join ', '))"
        Check ("$($outcome.log)" -match 'earlier-install-result: not-empty') "Setup says the earlier folder stays because it holds other files"
    } else {
        $uninstaller = Join-Path $dir "unins000.exe"
        Check ((Test-Path -LiteralPath $uninstaller) -and (Get-Sha256 $uninstaller) -ne $s.fake) "the uninstaller planted in $dir is replaced by Setup's own"
    }
    $notes = Join-Path $dir "notes.txt"
    Check ((Test-Path -LiteralPath $notes) -and (Get-Sha256 $notes) -eq $s.planted) "the person's own file in the folder is untouched"
}

# Runs one of the installed scripts by hand, elevated, as people do; returns
# its exit code and what it printed.
function Invoke-InstalledScript([string]$label, [string]$script, [string[]]$Arguments = @()) {
    $file = Join-Path (Get-AppDir) "scripts\$script"
    $out = Join-Path $LogDir "$label.txt"
    $p = Start-Process -FilePath $WindowsPowerShell -PassThru -NoNewWindow -RedirectStandardOutput $out -RedirectStandardError "$out.stderr" `
        -ArgumentList (@("-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", "`"$file`"") + $Arguments)
    $null = $p.Handle
    if (-not $p.WaitForExit(10 * 60 * 1000)) {
        Stop-ProcessTree $p.Id
        Fail "$script did not finish within 10 minutes"
        return @{ code = $null; text = (Read-Text $out) }
    }
    Write-Host "  $script exit code $($p.ExitCode)"
    @{ code = $p.ExitCode; text = (Read-Text $out) }
}

# Runs the installed app with one of its elevated modes (--repair-output,
# --reinstall-driver) and a new run id, as the app does after Windows'
# approval; returns the exit code and the run's log.
function Invoke-AppElevated([string]$mode, [string]$logPrefix) {
    $app = Get-AppDir
    $runId = [guid]::NewGuid().ToString("N")
    $p = Start-Process (Join-Path $app $ExeName) -ArgumentList "$mode $runId" -PassThru
    $null = $p.Handle
    if (-not $p.WaitForExit(6 * 60 * 1000)) {
        Stop-ProcessTree $p.Id
        Fail "$mode did not finish within 6 minutes"
        return @{ code = $null; log = "" }
    }
    $log = Join-Path $app "logs\$logPrefix-$runId.log"
    if (Test-Path -LiteralPath $log) { Copy-Item -LiteralPath $log $LogDir -Force }
    Write-Host "  $mode exit code $($p.ExitCode)"
    @{ code = $p.ExitCode; log = (Read-Text $log); file = $log }
}

function Write-PhaseResult {
    if ($script:Failures.Count -gt 0) {
        Write-Host ""
        Write-Host "$($script:Failures.Count) check(s) failed in phase '$Phase':"
        $script:Failures | ForEach-Object { Write-Host "  - $_" }
        exit 1
    }
    Write-Host "Phase '$Phase' passed."
}

switch ($Phase) {
    "units" {
        foreach ($t in @(Get-ChildItem -LiteralPath (Join-Path $RepoRoot "scripts\tests") -Filter "*.Tests.ps1")) {
            Write-Host "--- $($t.Name) (Windows PowerShell)"
            & $WindowsPowerShell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $t.FullName
            Check ($LASTEXITCODE -eq 0) "$($t.Name): $LASTEXITCODE test(s) failed"
        }
    }
    "env" {
        $os = Get-CimInstance Win32_OperatingSystem
        Write-Host "OS: $($os.Caption) $($os.Version) (product type $($os.ProductType))"
        $opts = (Get-ItemProperty "HKLM:\SYSTEM\CurrentControlSet\Control" -Name SystemStartOptions).SystemStartOptions
        Write-Host "Boot options: $opts"
        Check (@("$opts" -split '\s+') -contains "TESTSIGNING") "the runner started Windows with test signing on, which this build's test-signed driver needs"
        $sb = try { if (Confirm-SecureBootUEFI) { "on" } else { "off" } } catch { "unsupported/unknown" }
        Write-Host "Secure Boot: $sb"
        Write-Host "Audio services: $(Get-AudioServices)"
        Check (-not (Test-Path $UninstallKey)) "runner starts without an install"
        Check (@(Get-DriverPackages).Count -eq 0) "runner starts with no driver package"
        New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
        "lifecycle sentinel $([guid]::NewGuid())" | Set-Content -Path $Sentinel -Encoding ascii
        $s = Read-State
        $s.sentinel = Get-Sha256 $Sentinel
        Write-State $s
        Ok "sentinel written to $Sentinel"
    }
    "refuse-server" {
        Assert-CleanStart
        $certsBefore = @(Get-TrustedTestCertificates)
        $code = Invoke-Setup $Installer "refuse-server" -Omit "ALLOWSERVER" -TimeoutMinutes 5
        Check ($code -eq 7) "Setup refused Windows Server before changing anything (exit code $code, expected 7)"
        Check ("$(Read-Text (Join-Path $LogDir 'refuse-server-setup.log'))".Contains("Setup stops before changing anything: Stream To Speaker can't be installed on Windows Server")) "Setup's log says that it stops, and why"
        Check (-not (Test-Path $UninstallKey)) "nothing installed"
        Check (-not (Test-Path -LiteralPath $DefaultAppDir)) "no install folder"
        Check (@(Get-DriverPackages).Count -eq 0) "no driver package"
        Check (@(Get-OurDevices).Count -eq 0) "no device"
        Check ((($certsBefore | Sort-Object) -join ',') -eq ((@(Get-TrustedTestCertificates) | Sort-Object) -join ',')) "no certificate trusted"
        if (Test-Path $UninstallKey) {
            Write-Host "Setup installed anyway; uninstalling so that the next phases start clean."
            $null = Invoke-Uninstall "refuse-server-cleanup"
        }
    }
    "refuse-test-build" {
        Assert-CleanStart
        # The runner started Windows with test signing on, so Setup has no
        # reason to refuse a test build here. For this one run TESTSIGNING
        # is taken out of Windows' record of its start options, which is
        # what Setup reads, and put back afterwards: Setup must then stop
        # before it changes anything. Windows itself still loads test-signed
        # drivers all the while, so a Setup that went on would install a
        # working driver, and the checks below would show it.
        $control = "HKLM:\SYSTEM\CurrentControlSet\Control"
        $options = "$((Get-ItemProperty -Path $control -Name SystemStartOptions).SystemStartOptions)"
        $without = @($options -split '\s+' | Where-Object { $_ -and $_ -ine "TESTSIGNING" }) -join " "
        $certsBefore = @(Get-TrustedTestCertificates)
        $code = $null
        $changed = $false
        try {
            if (@($options -split '\s+') -contains "TESTSIGNING") {
                Set-ItemProperty -Path $control -Name SystemStartOptions -Value $without
                $changed = $true
                Write-Host "Windows' record of its start options for this run: '$without' (was: '$options')"
            }
            $code = Invoke-Setup $Installer "refuse-test-build" -TimeoutMinutes 5
        } finally {
            if ($changed) { Set-ItemProperty -Path $control -Name SystemStartOptions -Value $options }
        }
        $now = "$((Get-ItemProperty -Path $control -Name SystemStartOptions).SystemStartOptions)"
        Check ($now -ceq $options) "Windows' record of its start options is as it was ('$now')"
        Check ($code -eq 7) "Setup refused a test build on a PC that shows no test signing, before changing anything (exit code $code, expected 7)"
        $log = Read-Text (Join-Path $LogDir "refuse-test-build-setup.log")
        Check ($log.Contains("Setup stops before changing anything: This is a test build")) "Setup's log says that it stops, and why"
        Check ($log.Contains("run Setup with /ALLOWTESTBUILD")) "Setup's log names the switch for a PC that loads test-signed drivers in another way"
        Check (-not (Test-Path $UninstallKey)) "nothing installed"
        Check (-not (Test-Path -LiteralPath $DefaultAppDir)) "no install folder"
        Check (@(Get-DriverPackages).Count -eq 0) "no driver package"
        Check (@(Get-OurDevices).Count -eq 0) "no device"
        Check ((($certsBefore | Sort-Object) -join ',') -eq ((@(Get-TrustedTestCertificates) | Sort-Object) -join ',')) "no certificate trusted"
        if (Test-Path $UninstallKey) {
            Write-Host "Setup installed anyway; uninstalling so that the next phases start clean."
            $null = Invoke-Uninstall "refuse-test-build-cleanup"
        }
    }
    "start-audio" {
        Write-Host "Before: $(Get-AudioServices)"
        Start-AudioServices
        Write-Host "After: $(Get-AudioServices)"
    }
    "install" {
        Assert-CleanStart
        $audio = Get-AudioServices
        $label = if ($InstallDir) { "install-chosen" } else { "install" }
        $outcome = Invoke-CurrentSetup $label
        Assert-Installed -Full -Outcome $outcome
        Check ((Get-AudioServices) -eq $audio) "Windows' audio services left alone on a first install ($audio)"
        Assert-DiagnoseReport $label
        Assert-Sentinel
    }
    "repair-healthy" {
        # The app's Repair, from the folder the app is in, on an install that
        # works: it finds its files there, finishes and keeps the device.
        $before = @(Get-DeviceIdentity)
        $run = Invoke-AppElevated "--repair-output" "repair-output"
        Check ($run.code -eq 0) "Repair from $(Get-AppDir) exited with $($run.code) (expected 0)"
        Check ($run.log.Contains("Repair finished with a working device and active render endpoint")) "Repair ended its log with its result"
        Check (((Get-DeviceIdentity) -join ';') -eq ($before -join ';')) "the device stays"
        Assert-Sentinel
    }
    "repair-output" {
        try {
            $devcon = Join-Path (Get-AppDir) "driver\devcon.exe"
            $installed = @(Wait-OutputDevices 1)
            $installedProblem = $installed[0].ConfigManagerErrorCode
            if ($null -eq $installedProblem -or $installedProblem -eq 22) {
                throw "Expected an enabled device after install, found problem code '$installedProblem'"
            }
            $status = (Get-PnpDeviceProperty -InstanceId $installed[0].PNPDeviceID -KeyName DEVPKEY_Device_DevNodeStatus -ErrorAction Stop).Data
            if ($null -eq $status) { throw "Could not read the installed device's status flags" }
            # DN_STARTED (0x8) set and DN_HAS_PROBLEM (0x400) clear.
            $working = $installedProblem -eq 0 -and ($status -band 0x408) -eq 8
            $endpoint = $installed[0].Endpoint
            Write-Host "Installed $($installed[0].PNPDeviceID) has problem code $installedProblem. Render endpoint: $endpoint"
            & $devcon remove $HardwareId
            Check ($LASTEXITCODE -eq 0) "devcon removed $HardwareId"
            $null = Wait-OutputDevices 0
            Assert-OutputRepair "removed" $installedProblem $endpoint $working

            $devices = @(Wait-OutputDevices 1 $installedProblem)
            $instance = $devices[0].PNPDeviceID
            & pnputil.exe /disable-device $instance
            Check ($LASTEXITCODE -eq 0) "pnputil disabled $instance"
            $disabled = @(Wait-OutputDevices 1 22)
            Check ($disabled[0].PNPDeviceID -eq $instance) "the intended instance is disabled"
            Assert-OutputRepair "disabled" $installedProblem $endpoint $working $instance
        } finally {
            # Repair makes the device anew after its removal: the phases
            # after this one compare with the device this one leaves.
            $s = Read-State
            $s.device = @(Get-DeviceIdentity)
            Write-State $s
        }
        Assert-Sentinel
    }
    "repair" {
        $app = Get-AppDir
        # Two installed files are deleted below: only in the folder this
        # test installed to.
        if ($app -ine $DefaultAppDir) { throw "the install to repair is registered in '$app', not in $DefaultAppDir" }
        $before = @((Read-State).device)
        $audio = Get-AudioServices
        $victims = @("README.md", "scripts\Diagnose.ps1")
        foreach ($v in $victims) { Remove-Item -LiteralPath (Join-Path $app $v) -Force }
        $outcome = Invoke-CurrentSetup "repair"
        foreach ($v in $victims) { Check (Test-Path -LiteralPath (Join-Path $app $v)) "repair restored $v" }
        $after = @(Get-DeviceIdentity)
        Check (($before -join ';') -eq ($after -join ';')) "the device was kept, not recreated (before: $($before -join '; '); after: $($after -join '; '))"
        Check ((Get-AudioServices) -eq $audio) "Windows' audio services left alone ($audio)"
        Assert-Installed -Full -Outcome $outcome
        Assert-Sentinel
    }
    "reinstall" {
        # Installing the sound driver again on purpose, where the device
        # has this one already and works: through Setup's task, by hand,
        # and from the app. Each time the driver goes onto the same device
        # again, which keeps its sound output.
        $before = @(Get-DeviceIdentity)
        # Start at sign-in, turned on in the app since the last Setup run
        # (whose box was unticked): the switch names no sign-in task, so
        # Setup must leave the entry as it is.
        $signIn = "`"$(Join-Path (Get-AppDir) $ExeName)`" --startup"
        Set-ItemProperty -Path $RunKey -Name $AppName -Value $signIn
        $outcome = Invoke-CurrentSetup "reinstall-setup" -Extra @("/MERGETASKS=reinstalldriver")
        if ($outcome) {
            Check ("$($outcome.log)" -match 'driver-step-result: ok .*action=Update .*reinstalled=1') "Setup installed the driver on the device again (action Update, reinstalled)"
            Check ("$($outcome.log)".Contains("Plan: Update (the device has this driver already, and it was asked to be installed again)")) "because it was asked to"
        }
        $now = (Get-ItemProperty -Path $RunKey -Name $AppName -ErrorAction SilentlyContinue).$AppName
        Check ($now -eq $signIn) "start at sign-in, turned on since the last Setup run, stays on (entry: '$now')"
        Remove-ItemProperty -Path $RunKey -Name $AppName -ErrorAction SilentlyContinue
        Check (((Get-DeviceIdentity) -join ';') -eq ($before -join ';')) "the device was kept, not made anew (Setup)"
        Assert-Installed -Full -Outcome $outcome
        # A later silent update that names no tasks leaves the driver alone:
        # the task is not taken again from the last run.
        $outcome = Invoke-CurrentSetup "reinstall-not-again"
        if ($outcome) {
            Check ("$($outcome.log)" -match 'driver-step-result: ok .*action=Keep .*reinstalled=0') "a later update leaves the driver alone (action Keep)"
        }
        # Nor does one that names another task: only naming this one asks.
        $outcome = Invoke-CurrentSetup "reinstall-not-merged" -Extra @("/MERGETASKS=!desktopicon")
        if ($outcome) {
            Check ("$($outcome.log)" -match 'driver-step-result: ok .*action=Keep .*reinstalled=0') "an update that names another task leaves the driver alone (action Keep)"
        }
        $hand = Invoke-InstalledScript "reinstall-by-hand" "Install-Driver.ps1" @("-Reinstall")
        Check ($hand.code -eq 0) "Install-Driver.ps1 -Reinstall exited with $($hand.code) (expected 0)"
        Check ($hand.text -match 'driver-step-result: ok .*action=Update .*reinstalled=1') "run by hand, it installed the driver on the device again"
        Check (((Get-DeviceIdentity) -join ';') -eq ($before -join ';')) "the device was kept, not made anew (by hand)"
        $app = Invoke-AppElevated "--reinstall-driver" "reinstall-driver"
        Check ($app.code -eq 0) "the app's --reinstall-driver exited with $($app.code) (expected 0)"
        Check ($app.log -match 'driver-step-result: ok .*action=Update .*reinstalled=1') "the app had the driver installed on the device again"
        Check (((Get-DeviceIdentity) -join ';') -eq ($before -join ';')) "the device was kept, not made anew (the app)"
        $devs = @(Get-OurDevices)
        Check ($devs.Count -eq 1 -and [int]$devs[0].ConfigManagerErrorCode -eq 0) "one device, and it works"
        Assert-Sentinel
    }
    "file-hashes" {
        $app = Get-AppDir
        Assert-FileHashes $app
        $scriptFile = Join-Path $app 'scripts\Install-Driver.ps1'
        $original = [IO.File]::ReadAllBytes($scriptFile)
        $before = Get-TranscriptStarts
        $key = "$InstallerKey\Setup"
        $record = (Get-ItemProperty -LiteralPath $key -Name FileHashes).FileHashes
        try {
            Remove-ItemProperty -LiteralPath $key -Name FileHashes
            $run = Invoke-AppElevated "--reinstall-driver" "reinstall-driver"
            Check ($run.code -eq 29) "the helper identified an install without a record"
            Check ((Get-TranscriptStarts) -eq $before) "the driver script did not start without a record"
        } finally {
            Set-ItemProperty -LiteralPath $key -Name FileHashes -Value $record
        }
        try {
            [IO.File]::WriteAllBytes($scriptFile, [byte[]]($original + 10))
            $run = Invoke-AppElevated "--reinstall-driver" "reinstall-driver"
            Check ($run.code -eq 28) "the helper declined the changed script (exit $($run.code))"
            Check ($run.log.Contains('scripts\Install-Driver.ps1: SHA-256 differs')) "the helper named the changed file"
            Check ((Get-TranscriptStarts) -eq $before) "the driver script did not start"
            $repair = Invoke-AppElevated "--repair-output" "repair-output"
            Check ($repair.code -eq 28) "Repair checked the same record before changing the device"
        } finally {
            [IO.File]::WriteAllBytes($scriptFile, $original)
        }
        $extra = Join-Path $app ("scripts\{0}.ps1" -f [guid]::NewGuid())
        try {
            [IO.File]::WriteAllText($extra, '# A file outside the installed payload.')
            $run = Invoke-AppElevated "--reinstall-driver" "reinstall-driver"
            Check ($run.code -in @(0, 3010)) "the helper ran the restored driver script with an unrelated file present (exit $($run.code))"
            Check ((Get-TranscriptStarts) -eq $before + 1) "the restored script added one run to the transcript"
        } finally {
            if (Test-Path -LiteralPath $extra) { Remove-Item -LiteralPath $extra }
        }

        $firewall = Join-Path $app 'scripts\Set-FirewallRule.ps1'
        $original = [IO.File]::ReadAllBytes($firewall)
        try {
            [IO.File]::WriteAllBytes($firewall, [byte[]]($original + 10))
            $log = Invoke-Uninstall "file-hashes"
            $said = Read-Text $log
            Check ($said.Contains('Skipped removing the firewall rule: scripts\Set-FirewallRule.ps1')) "uninstall logged the skipped step and changed file"
            Check ($said.Contains('Run the current Setup, then uninstall Stream To Speaker again to finish.')) "uninstall explained how to finish"
            Assert-Removed $app $log -FirewallSkipped
        } finally {
            if (Test-Path -LiteralPath $firewall) { [IO.File]::WriteAllBytes($firewall, $original) }
        }
        # Follow the recovery message. The next phase uninstalls this copy.
        $outcome = Invoke-CurrentSetup "after-file-hashes" -Extra @("/TASKS=autostart")
        Assert-Installed -Full -SignInOn -Outcome $outcome
    }
    "reinstall-in-app" {
        Invoke-ReinstallUnderRunningApp
        Assert-Sentinel
    }
    "running-app" {
        Invoke-SetupOverRunningApp "running-app"
        Assert-Sentinel
    }
    "other-account" {
        $user = "stslifecycle"
        # 14 characters: net.exe asks a question about a longer password,
        # and nobody is there to answer it.
        $password = "St1!" + [guid]::NewGuid().ToString("N").Substring(0, 9) + "z"
        $said = @(& net.exe user $user $password /add /comment:"installer lifecycle test" 2>&1)
        if ($LASTEXITCODE -ne 0) { throw "could not create the local account ${user}: $($said -join ' ')" }
        try {
            Start-Service seclogon -ErrorAction SilentlyContinue
            $cred = New-Object System.Management.Automation.PSCredential($user, (ConvertTo-SecureString $password -AsPlainText -Force))
            Invoke-SetupOverRunningApp "other-account" $cred
        } finally {
            & net.exe user $user /delete | Out-Null
            Get-CimInstance Win32_UserProfile -ErrorAction SilentlyContinue |
                Where-Object { $_.LocalPath -and (Split-Path -Leaf $_.LocalPath) -eq $user } |
                Remove-CimInstance -ErrorAction SilentlyContinue
        }
        Assert-Sentinel
    }
    "app-update" {
        # Leave Setup's remembered choices different from what the person
        # has now. The app's update has no tasks page to change them on.
        $prior = Invoke-CurrentSetup "app-update-tasks" -Extra @("/TASKS=autostart,desktopicon,reinstalldriver") -TimeoutMinutes 5
        if (-not $prior -or $prior.log -notmatch 'action=Update .*reinstalled=1') { throw "Setup did not install the driver again when asked" }
        $entry = (Get-ItemProperty -LiteralPath $RunKey -Name $AppName).$AppName
        Check ($entry -eq "`"$(Join-Path (Get-AppDir) $ExeName)`" --startup") "the preceding Setup turned on start at sign-in"
        Remove-ItemProperty -LiteralPath $RunKey -Name $AppName
        Remove-Item -LiteralPath $DesktopLink
        $before = @(Get-DeviceIdentity)
        $device = @(Get-OurDevices)
        if ($device.Count -ne 1) { throw "expected one installed sound device before the update" }
        $id = $device[0].PNPDeviceID
        $installedAt = Get-DeviceProperty $id "DEVPKEY_Device_InstallDate"
        if (-not $installedAt) { throw "Windows did not give the device's last install date" }
        Write-Host "  Before the app update: $id last installed at $installedAt"
        $tempBefore = $env:TEMP, $env:TMP
        try {
            $env:TEMP = $env:TMP = $WindowsTemp
            Add-Type -Path (Join-Path $PSScriptRoot "InstallerFinishedPage.cs")
        } finally { $env:TEMP, $env:TMP = $tempBefore }
        Invoke-SetupOverRunningApp "app-update" -AppUpdate
        Check (((Get-DeviceIdentity) -join ';') -eq ($before -join ';') -and
            (Get-DeviceProperty $id "DEVPKEY_Device_InstallDate") -eq $installedAt) "the device and its last install date stayed the same"
        $transcript = Read-Text (Get-InstallLog)
        $start = $transcript.LastIndexOf("==== Install-Driver started at ")
        $latest = if ($start -ge 0) { $transcript.Substring($start) } else { "" }
        Check ($latest -match 'driver-step-result: ok .*action=Keep .*reinstalled=0' -and $latest -notmatch 'reinstalled=1') "this update's install.log says the driver was kept"
        Assert-Sentinel
    }
    "tasks" {
        Assert-CleanStart
        $tasks = "/TASKS=autostart"
        $outcome = Invoke-CurrentSetup "tasks-install" -Extra @($tasks)
        Assert-Installed -Full -SignInOn -Outcome $outcome
        # Switched off in the app (or in Windows), then Setup run again with
        # the task asked for: it must be on again.
        Remove-ItemProperty -Path $RunKey -Name $AppName -ErrorAction SilentlyContinue
        # Windows' own question about the app, answered at home, leaves Block
        # rules for public networks (one for TCP, one for UDP), and a Block
        # rule wins over Setup's Allow rule. Setup removes those two; a Block
        # rule made by hand, for every protocol, stays.
        $planted = @{ Direction = "Inbound"; Action = "Block"; Program = (Join-Path (Get-AppDir) $ExeName); Profile = "Public"; Enabled = "True" }
        $plantedNames = "sts-test-asked-tcp", "sts-test-asked-udp", "sts-test-by-hand"
        try {
            $null = New-NetFirewallRule -Name $plantedNames[0] -DisplayName "stream-to-speaker.exe" -Protocol TCP @planted
            $null = New-NetFirewallRule -Name $plantedNames[1] -DisplayName "stream-to-speaker.exe" -Protocol UDP @planted
            $null = New-NetFirewallRule -Name $plantedNames[2] -DisplayName "Stream To Speaker, blocked by hand" @planted
            $outcome = Invoke-CurrentSetup "tasks-again" -Extra @($tasks)
            $left = @($plantedNames | Where-Object { Get-NetFirewallRule -Name $_ -ErrorAction SilentlyContinue })
            Check (($left -join ", ") -eq $plantedNames[2]) "Setup removed the Block rules Windows' question leaves and kept the one made by hand (left: $($left -join ', '))"
        } finally {
            foreach ($name in $plantedNames) { Remove-NetFirewallRule -Name $name -ErrorAction SilentlyContinue }
        }
        Assert-Installed -Full -SignInOn -Outcome $outcome
        # Switched off, then a silent update that names no tasks: it stays off.
        Remove-ItemProperty -Path $RunKey -Name $AppName -ErrorAction SilentlyContinue
        $outcome = Invoke-CurrentSetup "tasks-none"
        Assert-Installed -Full -Outcome $outcome
        # On again for the uninstall phase, which must remove it.
        $outcome = Invoke-CurrentSetup "tasks-on" -Extra @($tasks)
        Assert-Installed -Full -SignInOn -Outcome $outcome
        Assert-Sentinel
    }
    "uninstall" {
        $app = Get-AppDir
        if ($DeleteCertificateFile) {
            $cer = Join-Path $app "driver\StreamToSpeaker.cer"
            if (Test-Path -LiteralPath $cer) {
                Remove-Item -LiteralPath $cer -Force
                Write-Host "Deleted ${cer}; the uninstaller must still remove the certificate it stands for."
            }
        }
        $run = $null
        if ($Watched) {
            try { $run = Start-TestApp $app }
            catch { Fail "Could not start the watched app for uninstall: $_" }
        }
        try {
            $label = if ($Watched) { "watched" } else { "uninstall-$((Get-Date).ToString('HHmmss'))" }
            $log = Invoke-Uninstall $label
            if ($run) {
                $text = Read-Text $log
                Assert-AppClosed $run $text
                # Uninstall asks for no Setup person, so the one app counts as other.
                Check ($text.Contains("running-copies: mine=0 other=1 closed=ok closed-mine=0 closed-other=1 person=unknown")) "uninstall counted and closed one copy"
            }
        } finally {
            if ($run) { Stop-TestApp $run }
        }
        Assert-Removed $app $log
    }
    "no-audio" {
        # Windows' sound services stopped, as on a PC where someone turned
        # them off: Windows makes no sound output for the device, and Setup
        # must say so, not report success. And it must not make a new device
        # in the hope of an output, on the first run or on the next. A run
        # with a restart due (the driver an uninstall left loaded, or a
        # restart Windows asked for) is held to "ok" with the restart and
        # can't show the missing output, so at least one of the two runs
        # must have been held to it.
        Assert-CleanStart
        Stop-AudioServices
        try {
            $audio = Get-AudioServices
            $first = Invoke-CurrentSetup "no-audio-install" -Expect "endpoint-missing"
            Assert-Installed -Full -Outcome $first
            $before = @((Read-State).device)
            $outcome = Invoke-CurrentSetup "no-audio-again" -Expect "endpoint-missing"
            $after = @(Get-DeviceIdentity)
            $held = @(@($first, $outcome) | Where-Object { $_ -and $_.expected -eq "endpoint-missing" })
            Check ($held.Count -ge 1) "at least one of the two runs was held to 'the sound output is missing' ($($held.Count) of 2; a run with a restart due is held to 'ok')"
            Check ($before.Count -eq 1 -and ($before -join ';') -eq ($after -join ';')) "the device was kept, not made anew, when Setup ran again (before: $($before -join '; '); after: $($after -join '; '))"
            Check ((Get-AudioServices) -eq $audio) "Setup left Windows' sound services as they were ($audio)"
            if ($outcome) {
                Check ("$($outcome.log)".Contains("sound services (Windows Audio, Windows Audio Endpoint Builder) are not running")) "Setup's log says that Windows' sound services are not running"
            }
            Assert-Installed -Full -Outcome $outcome
        } finally {
            Start-AudioServices
        }
        Assert-Sentinel
    }
    "previous" {
        Assert-CleanStart
        $code = Invoke-Setup $Installer "previous-$((Get-Date).ToString('HHmmss'))"
        Write-Host "  earlier release's setup exit code $code"
        Save-InstallLog "previous"
        Assert-Installed
        Assert-Sentinel
    }
    "person-file" {
        $notes = Write-PersonFile -Documents
        Ok "put $notes, README.md and logs\mine.txt in $InstallDir"
    }
    "plant" {
        # What a person (or another program) left in the earlier install's
        # folder: a file of their own, and an uninstaller that isn't the one
        # the release installed; Setup must not run it.
        $notes = Write-PersonFile
        if (Test-Path -LiteralPath $FakeUninstallerMarker) { Remove-Item -LiteralPath $FakeUninstallerMarker -Force }
        $fake = Join-Path $WorkDir "fake-unins000.exe"
        $maker = Join-Path $WorkDir "make-fake-uninstaller.ps1"
        $source = @(
            'Add-Type -OutputType ConsoleApplication -OutputAssembly $args[0] -TypeDefinition @"',
            'public static class FakeUninstaller {',
            '    public static void Main() {',
            '        System.IO.File.WriteAllText(@"$($args[1])", "The uninstaller planted in the earlier folder ran.");',
            '    }',
            '}',
            '"@')
        Set-Content -LiteralPath $maker -Value $source -Encoding ascii
        & $WindowsPowerShell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $maker $fake $FakeUninstallerMarker
        if (-not (Test-Path -LiteralPath $fake)) { throw "could not build the fake uninstaller" }
        Copy-Item -LiteralPath $fake -Destination (Join-Path $InstallDir "unins000.exe") -Force
        $s = Read-State
        $s.fake = Get-Sha256 $fake
        Write-State $s
        Ok "planted $notes and a fake unins000.exe in $InstallDir"
    }
    "upgrade" {
        $outcome = Invoke-CurrentSetup "upgrade-$((Get-Date).ToString('HHmmss'))"
        Assert-Installed -Full -Outcome $outcome
        if ($EarlierDir) { Assert-EarlierFolder $EarlierDir $outcome -Moved:((Get-AppDir) -ine $EarlierDir.TrimEnd("\")) }
        Assert-Sentinel
    }
}

Write-PhaseResult
