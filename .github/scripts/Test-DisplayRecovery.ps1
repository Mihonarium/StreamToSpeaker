<#
.SYNOPSIS
    Starts Stream To Speaker with its ordinary window open and puts it
    through what a laptop's lid and a display driver do to a running app:
    the display turned off and on, the display adapter stopped and started,
    made-up refusals to draw, and last a locked session. After each the app
    must still run, with no panic and no ended windows in its log; its
    window is pictured.

.DESCRIPTION
    The made-up refusals come from the app's copy of eframe, which reads
    EFRAME_FAIL_GL_SWITCH=<f>/<p> only in a build with debug assertions:
    every OpenGL context switch then fails for the last f seconds of every
    p seconds, as a refusing display driver's does. A build that doesn't
    read it is run all the same; the summary then says no refusals were
    made up.

    OpenGL here is Mesa's, drawn in software, not a PC's display driver:
    the run shows how the app gets through these moments and through
    refusals, not what a given GPU driver does in them.

    Windows PowerShell 5.1.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)] [string]$Exe,
    [Parameter(Mandatory = $true)] [string]$Out,
    [string]$FailPattern = "2/6"
)

$ErrorActionPreference = "Stop"

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$PictureDir = Join-Path $Out "pictures"
New-Item -ItemType Directory -Force -Path $PictureDir | Out-Null
$RigLog = Join-Path $Out "rig.log"
$LogDir = Join-Path $env:LOCALAPPDATA "StreamToSpeaker"
$AppLog = Join-Path $LogDir "stream-to-speaker.log"
$SettingsDir = Join-Path $env:APPDATA "StreamToSpeaker"
# The ordinary window's title: the app's name.
$MainTitle = "Stream To Speaker"

function Say([string]$msg) {
    $line = "{0} {1}" -f [DateTime]::UtcNow.ToString("yyyy-MM-ddTHH:mm:ss.fffZ"), $msg
    Write-Host $line
    Add-Content -LiteralPath $RigLog -Value $line -Encoding UTF8
}

Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;

public static class DisplayRig
{
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }

    public delegate bool EnumWindowsProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")]
    public static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);
    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern int GetWindowTextW(IntPtr hwnd, StringBuilder text, int count);
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")]
    public static extern bool PostMessageW(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")]
    public static extern bool LockWorkStation();

    // The top-level window of process pid titled exactly title, shown or
    // not; zero when it has none. (Called from C#, so no string turns into
    // an empty one on the way, as PowerShell's $null does.)
    public static IntPtr FindOwnWindow(int pid, string title)
    {
        IntPtr found = IntPtr.Zero;
        EnumWindows(delegate (IntPtr hwnd, IntPtr lParam)
        {
            uint owner;
            GetWindowThreadProcessId(hwnd, out owner);
            if (owner != (uint)pid) { return true; }
            StringBuilder text = new StringBuilder(256);
            GetWindowTextW(hwnd, text, text.Capacity);
            if (text.ToString() != title) { return true; }
            found = hwnd;
            return false;
        }, IntPtr.Zero);
        return found;
    }

    // WM_SYSCOMMAND with SC_MONITORPOWER to every top-level window: 2 turns
    // the display off, -1 on again.
    public static bool MonitorPower(int state)
    {
        return PostMessageW(new IntPtr(0xffff), 0x0112, new IntPtr(0xF170), new IntPtr(state));
    }
}
"@

# What each moment did to the app.
$script:Results = @()
$script:Run = 0

function Get-AppLogText {
    if (-not (Test-Path -LiteralPath $AppLog)) { return "" }
    # The app keeps its log open for writing: share it while reading.
    $stream = [IO.File]::Open($AppLog, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete)
    try {
        $reader = New-Object IO.StreamReader($stream)
        return $reader.ReadToEnd()
    } finally {
        $stream.Dispose()
    }
}

function Save-Picture($proc, [string]$name) {
    $hwnd = [DisplayRig]::FindOwnWindow($proc.Id, $MainTitle)
    if ($hwnd -eq [IntPtr]::Zero) { Say "  no window to picture"; return }
    $r = New-Object DisplayRig+RECT
    if (-not [DisplayRig]::GetWindowRect($hwnd, [ref]$r)) { Say "  its rectangle can't be read"; return }
    $w = $r.Right - $r.Left; $h = $r.Bottom - $r.Top
    if ($w -le 0 -or $h -le 0) { Say "  it has no size ($w x $h)"; return }
    try {
        $bmp = New-Object System.Drawing.Bitmap $w, $h
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        $g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
        $file = Join-Path $PictureDir ("run{0}-{1}.png" -f $script:Run, $name)
        $bmp.Save($file, [System.Drawing.Imaging.ImageFormat]::Png)
        $g.Dispose(); $bmp.Dispose()
        Say "  pictured: $file"
    } catch {
        Say "  picture failed: $_"
    }
}

# Whether the app got through `$moment`: still running, no panic and no
# ended windows in its log, its window there and shown.
function Test-App([string]$moment, $proc, [switch]$NoPicture) {
    $log = Get-AppLogText
    $alive = -not $proc.HasExited
    $panic = $log.Contains("panic at ")
    $ended = $log.Contains("GUI exited with error")
    $hwnd = [IntPtr]::Zero
    if ($alive) { $hwnd = [DisplayRig]::FindOwnWindow($proc.Id, $MainTitle) }
    $shown = ($hwnd -ne [IntPtr]::Zero) -and [DisplayRig]::IsWindowVisible($hwnd)
    $ok = $alive -and (-not $panic) -and (-not $ended) -and $shown
    $what = @()
    if (-not $alive) { $what += "the app ended (exit code $($proc.ExitCode))" }
    if ($panic) { $what += "a panic is in its log" }
    if ($ended) { $what += "its windows ended with an error" }
    if ($alive -and $hwnd -eq [IntPtr]::Zero) {
        $what += "it has no window titled '$MainTitle'"
    } elseif ($alive -and -not $shown) {
        $what += "its window '$MainTitle' is hidden"
    }
    if ($ok) { $what = @("running, its window shown") }
    $line = "run {0}, {1}: {2}" -f $script:Run, $moment, ($what -join "; ")
    Say $line
    $script:Results += [pscustomobject]@{ Run = $script:Run; Moment = $moment; Ok = $ok; What = ($what -join "; ") }
    if (-not $NoPicture) { Save-Picture $proc ($moment -replace '[^A-Za-z0-9]+', '-') }
    $ok
}

function Start-App([hashtable]$environment) {
    $script:Run += 1
    foreach ($name in $environment.Keys) {
        [Environment]::SetEnvironmentVariable($name, $environment[$name], "Process")
    }
    $argv = @("--source", "sine", "--bind", "127.0.0.1", "--no-discovery", "--no-airplay", "--no-sendspin", "--no-tray")
    $since = Get-Date
    $p = Start-Process -FilePath $Exe -ArgumentList $argv -PassThru
    $null = $p.Handle
    Say "run $($script:Run): started the app, pid $($p.Id), arguments: $($argv -join ' ')"
    $deadline = (Get-Date).AddSeconds(90)
    $state = "never came"
    while ((Get-Date) -lt $deadline -and -not $p.HasExited) {
        $hwnd = [DisplayRig]::FindOwnWindow($p.Id, $MainTitle)
        if ($hwnd -ne [IntPtr]::Zero) {
            $state = "is there, hidden"
            if ([DisplayRig]::IsWindowVisible($hwnd)) { $state = "is shown"; break }
        }
        Start-Sleep -Milliseconds 250
    }
    Say ("run {0}: its window {1} after {2:N1} s" -f $script:Run, $state, ((Get-Date) - $since).TotalSeconds)
    $p
}

function Stop-App($proc, [string]$keepLogAs) {
    if (-not $proc.HasExited) {
        Stop-Process -Id $proc.Id -Force
        $proc.WaitForExit(15000) | Out-Null
    }
    if (Test-Path -LiteralPath $AppLog) {
        Move-Item -LiteralPath $AppLog -Destination (Join-Path $Out $keepLogAs) -Force
    }
    Say "run $($script:Run): stopped the app; its log is $keepLogAs"
}

# ---------------------------------------------------------------------------

Say "Exe: $Exe"
Say "Refusals asked for: EFRAME_FAIL_GL_SWITCH=$FailPattern"
New-Item -ItemType Directory -Force -Path $SettingsDir, $LogDir | Out-Null
Set-Content -LiteralPath (Join-Path $SettingsDir "config.json") -Value '{"onboarding_dismissed": true}' -Encoding Ascii
if (Test-Path -LiteralPath $AppLog) { Move-Item -LiteralPath $AppLog -Destination (Join-Path $Out "app-before.log") -Force }

$common = @{
    "RUST_LOG"       = "eframe=debug,stream_to_speaker::shell=debug"
    "GALLIUM_DRIVER" = "llvmpipe"
}

# Run 1: the display's moments, the ordinary window open (it redraws about
# 30 times a second while open).
$env1 = $common.Clone()
$env1["EFRAME_FAIL_GL_SWITCH"] = $null
$app = Start-App $env1
Start-Sleep -Seconds 8
$null = Test-App "at start" $app

Say "Turning the display off for 6 s"
[void][DisplayRig]::MonitorPower(2)
Start-Sleep -Seconds 6
[void][DisplayRig]::MonitorPower(-1)
Start-Sleep -Seconds 4
$null = Test-App "display off and on" $app

$adapters = @(Get-PnpDevice -Class Display -PresentOnly -ErrorAction SilentlyContinue | Where-Object { $_.Status -eq "OK" })
if ($adapters.Count -eq 0) {
    Say "No display adapter to stop"
} else {
    foreach ($a in $adapters) {
        Say "Stopping the display adapter $($a.FriendlyName) ($($a.InstanceId))"
        try { Disable-PnpDevice -InstanceId $a.InstanceId -Confirm:$false -ErrorAction Stop } catch { Say "  it couldn't be stopped: $_" }
    }
    Start-Sleep -Seconds 6
    $null = Test-App "display adapter stopped" $app -NoPicture
    foreach ($a in $adapters) {
        Say "Starting the display adapter $($a.FriendlyName) again"
        try { Enable-PnpDevice -InstanceId $a.InstanceId -Confirm:$false -ErrorAction Stop } catch { Say "  it couldn't be started: $_" }
    }
    Start-Sleep -Seconds 8
    $null = Test-App "display adapter started again" $app
}
Stop-App $app "app-run1.log"

# Run 2: made-up refusals to draw, for 40 s.
$env2 = $common.Clone()
$env2["EFRAME_FAIL_GL_SWITCH"] = $FailPattern
$app = Start-App $env2
for ($i = 1; $i -le 8; $i++) {
    Start-Sleep -Seconds 5
    $null = Test-App ("refusals, {0} s" -f ($i * 5)) $app
}
$log2 = Get-AppLogText
$refused = ([regex]::Matches($log2, "Couldn't draw viewport")).Count
$recovered = ([regex]::Matches($log2, "works again, after")).Count
$madeUp = $log2.Contains("EFRAME_FAIL_GL_SWITCH: every OpenGL context switch fails")
Say "run 2: refusals made up: $madeUp; windows that couldn't be drawn: $refused; drawn again after failing: $recovered"
if ($madeUp) {
    # Refusals that never reached a frame, or windows never drawn again
    # after one, would make the run above prove nothing.
    $reached = ($refused -gt 0) -and ($recovered -gt 0)
    $what = "refusals reached $refused window(s), $recovered drawn again after failing"
    if (-not $reached) { $what = "the made-up refusals reached $refused window(s) and $recovered were drawn again: the refusal run proves nothing" }
    Say "run 2, refusals reaching frames: $what"
    $script:Results += [pscustomobject]@{ Run = 2; Moment = "refusals reaching frames"; Ok = $reached; What = $what }
}

# Last, as nothing can unlock the session again: lock it with the app running.
Say "Locking the session"
[void][DisplayRig]::LockWorkStation()
Start-Sleep -Seconds 15
$null = Test-App "session locked" $app -NoPicture
Stop-App $app "app-run2.log"

# ---------------------------------------------------------------------------

$failed = @($script:Results | Where-Object { -not $_.Ok })
$verdict = if ($failed.Count -eq 0) { "The app got through every moment." } else { "The app didn't get through $($failed.Count) moment(s)." }
$summary = @("### Display recovery", "", $verdict, "", "| Run | Moment | What the app did |", "|---|---|---|")
foreach ($r in $script:Results) { $summary += "| $($r.Run) | $($r.Moment) | $($r.What) |" }
$summary += ""
if ($madeUp) {
    $summary += "Run 2 made up refusals ($FailPattern): $refused window(s) couldn't be drawn, $recovered were drawn again after failing."
} else {
    $summary += "Run 2 made up no refusals: this build doesn't read EFRAME_FAIL_GL_SWITCH (it needs debug assertions and the app's copy of eframe)."
}
$summary | Set-Content -LiteralPath (Join-Path $Out "verdict.txt") -Encoding UTF8
if ($env:GITHUB_STEP_SUMMARY) { $summary | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Encoding UTF8 }
Say $verdict
if ($failed.Count -gt 0) { exit 1 }
