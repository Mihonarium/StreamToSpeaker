<#
.SYNOPSIS
    Starts Stream To Speaker with its ordinary window open and puts it
    through what a laptop's lid and a display driver do to a running app:
    the display turned off and on, the display adapter stopped and started,
    made-up refusals to draw, refusals when the app starts, and last a
    locked session. After each the app must still run, with no panic and no
    ended windows in its log, its window shown and answering, and still
    drawing: pointing at the window must change what it shows.

.DESCRIPTION
    The made-up refusals come from the app's copy of eframe, which reads
    them only in a build with debug assertions:
    - EFRAME_FAIL_GL_SWITCH=<f>/<p>: for the last f seconds of every p
      seconds, every other context switch fails, and the frame after each
      switch that works isn't shown (a refused SwapBuffers);
    - EFRAME_FAIL_FIRST_GL_SWITCHES=<n>: the first n context switches fail,
      starting with the switch to the app's root window.
    - EFRAME_FAIL_FIRST_GL_SETUP and EFRAME_FAIL_FIRST_GL_SURFACE refuse the
      first display configuration and the first window surface.
    - EFRAME_FAIL_FIRST_GL_TEXTURE refuses the first texture name.
    - EFRAME_FAIL_FIRST_GL_FONT_UPLOAD makes GL reject the first font image
      after it has a texture name.
    Both runs require logged refusals. Use -AllowMissingRefusals to compare
    a build that predates these switches.

    OpenGL here is Mesa's, drawn in software, not a PC's display driver:
    the run shows how the app gets through these moments and through
    refusals, not what a given GPU driver does in them.

    Windows PowerShell 5.1.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)] [string]$Exe,
    [Parameter(Mandatory = $true)] [string]$Out,
    [string]$FailPattern = "2/6",
    [ValidateRange(1, 2147483647)] [int]$FailFirst = 10,
    [switch]$AllowMissingRefusals
)

$ErrorActionPreference = "Stop"

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$PictureDir = Join-Path $Out "pictures"
New-Item -ItemType Directory -Force -Path $PictureDir | Out-Null
$RigLog = Join-Path $Out "rig.log"
$LogDir = Join-Path $env:LOCALAPPDATA "StreamToSpeaker"
$AppLog = Join-Path $LogDir "stream-to-speaker.log"
$SettingsDir = Join-Path $env:APPDATA "StreamToSpeaker"
# The ordinary window: the app's name as its title, and the window class
# winit gives every window it makes ("Window Class", winit's default). The
# app's message boxes carry the same title, in another class.
$MainTitle = "Stream To Speaker"
$WindowClass = "Window Class"

function Say([string]$msg) {
    $line = "{0} {1}" -f [DateTime]::UtcNow.ToString("yyyy-MM-ddTHH:mm:ss.fffZ"), $msg
    Write-Host $line
    Add-Content -LiteralPath $RigLog -Value $line -Encoding UTF8
}

Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @"
using System;
using System.Drawing;
using System.Drawing.Imaging;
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
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern int GetClassNameW(IntPtr hwnd, StringBuilder text, int count);
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")]
    public static extern bool GetClientRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")]
    public static extern bool ClientToScreen(IntPtr hwnd, ref Point point);
    [DllImport("user32.dll")]
    public static extern IntPtr WindowFromPoint(Point point);
    [DllImport("user32.dll")]
    public static extern bool PostMessageW(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")]
    public static extern IntPtr SendMessageTimeoutW(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll")]
    private static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")]
    public static extern bool LockWorkStation();

    public static bool PointAt(IntPtr hwnd, int x, int y)
    {
        return WindowFromPoint(new Point(x, y)) == hwnd && SetCursorPos(x, y);
    }

    // The top-level window of process pid in window class cls titled exactly
    // title, shown or not; zero when it has none. (Called from C#, so no
    // string turns into an empty one on the way, as PowerShell's $null does.)
    public static IntPtr FindOwnWindow(int pid, string cls, string title)
    {
        IntPtr found = IntPtr.Zero;
        EnumWindows(delegate (IntPtr hwnd, IntPtr lParam)
        {
            uint owner;
            GetWindowThreadProcessId(hwnd, out owner);
            if (owner != (uint)pid) { return true; }
            StringBuilder text = new StringBuilder(256);
            GetClassNameW(hwnd, text, text.Capacity);
            if (text.ToString() != cls) { return true; }
            text.Length = 0;
            GetWindowTextW(hwnd, text, text.Capacity);
            if (text.ToString() != title) { return true; }
            found = hwnd;
            return false;
        }, IntPtr.Zero);
        return found;
    }

    // Whether the window's thread handles a message within the time: WM_NULL
    // with SMTO_ABORTIFHUNG, which gives up at once on a hung window.
    public static bool Answers(IntPtr hwnd, uint timeoutMs)
    {
        IntPtr result;
        return SendMessageTimeoutW(hwnd, 0x0000, IntPtr.Zero, IntPtr.Zero, 0x0002, timeoutMs, out result) != IntPtr.Zero;
    }

    // What the screen shows in rect, as 32-bit pixels.
    public static byte[] Grab(RECT r)
    {
        int w = r.Right - r.Left, h = r.Bottom - r.Top;
        using (Bitmap bmp = new Bitmap(w, h, PixelFormat.Format32bppArgb))
        {
            using (Graphics g = Graphics.FromImage(bmp)) { g.CopyFromScreen(r.Left, r.Top, 0, 0, new Size(w, h)); }
            BitmapData data = bmp.LockBits(new Rectangle(0, 0, w, h), ImageLockMode.ReadOnly, PixelFormat.Format32bppArgb);
            byte[] bytes = new byte[data.Stride * h];
            Marshal.Copy(data.Scan0, bytes, 0, bytes.Length);
            bmp.UnlockBits(data);
            return bytes;
        }
    }

    public static bool Same(byte[] a, byte[] b)
    {
        if (a.Length != b.Length) { return false; }
        for (int i = 0; i < a.Length; i++) { if (a[i] != b[i]) { return false; } }
        return true;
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

function Find-Window($proc) {
    if ($proc.HasExited) { return [IntPtr]::Zero }
    [DisplayRig]::FindOwnWindow($proc.Id, $WindowClass, $MainTitle)
}

function Get-WindowRect([IntPtr]$hwnd) {
    $r = New-Object DisplayRig+RECT
    if (-not [DisplayRig]::GetWindowRect($hwnd, [ref]$r)) { return $null }
    if ($r.Right - $r.Left -le 0 -or $r.Bottom - $r.Top -le 0) { return $null }
    $r
}

function Save-Picture($proc, [string]$name) {
    $hwnd = Find-Window $proc
    if ($hwnd -eq [IntPtr]::Zero) { Say "  no window to picture"; return }
    $r = Get-WindowRect $hwnd
    if ($null -eq $r) { Say "  its rectangle can't be read"; return }
    try {
        $bmp = New-Object System.Drawing.Bitmap ($r.Right - $r.Left), ($r.Bottom - $r.Top)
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

# Hold the pointer still while a refused frame is retried. Both transitions
# get longer than the six-second injection cycle.
function Wait-RowPixels([IntPtr]$hwnd, $patch, [byte[]]$away, [bool]$same) {
    $point = [Drawing.Point]::new($patch.Left, $patch.Top)
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        Start-Sleep -Milliseconds 200
        if ([DisplayRig]::WindowFromPoint($point) -ne $hwnd) { return $false }
        if ([DisplayRig]::Same($away, [DisplayRig]::Grab($patch)) -eq $same) { return $true }
    } while ($timer.Elapsed.TotalSeconds -lt 8)
    return $false
}

# The ordinary window opens on the panel. This PC is its first row. In the
# 382-point-wide client its centre is 143 points from the top (116 header,
# 1 rule, 6 inset, half a 40-point row). The notice and footer are below it.
function Test-Drawing([IntPtr]$hwnd) {
    $client = New-Object DisplayRig+RECT
    $origin = [Drawing.Point]::Empty
    if (-not [DisplayRig]::GetClientRect($hwnd, [ref]$client) -or
        -not [DisplayRig]::ClientToScreen($hwnd, [ref]$origin)) { return $false }
    $rowY = $origin.Y + [int]($client.Right * 143 / 382)
    $x = $origin.X + [int]($client.Right / 2)
    $offY = $origin.Y + [int]($client.Right / 4) # empty space in the header
    # Watch the row fill beside the pointer, inside the client on both moves.
    $patch = New-Object DisplayRig+RECT
    $patch.Left = $origin.X + [int]($client.Right / 3)
    $patch.Right = $patch.Left + 4
    $patch.Top = $rowY - 2
    $patch.Bottom = $rowY + 2
    if ($patch.Bottom -gt $origin.Y + $client.Bottom -or
        -not [DisplayRig]::PointAt($hwnd, $x, $offY)) { return $false }

    Start-Sleep -Seconds 6 # let the unhovered frame reach the screen first
    $away = [DisplayRig]::Grab($patch)
    if (-not [DisplayRig]::PointAt($hwnd, $x, $rowY)) { return $false }
    try {
        $changed = Wait-RowPixels $hwnd $patch $away $false
    } finally {
        $moved = [DisplayRig]::PointAt($hwnd, $x, $offY)
    }
    $restored = $changed -and $moved -and (Wait-RowPixels $hwnd $patch $away $true)
    Say "  This PC row ($x,$rowY) changed=$changed restored=$restored"
    return $restored
}

# Whether the app got through `$moment`: still running, no panic and no
# ended windows in its log, its window there, shown and answering, and (but
# with -NoDrawing) still drawing.
function Test-App([string]$moment, $proc, [switch]$NoPicture, [switch]$NoDrawing) {
    $log = Get-AppLogText
    $alive = -not $proc.HasExited
    $panic = $log.Contains("panic at ")
    $ended = $log.Contains("GUI exited with error")
    $hwnd = Find-Window $proc
    $shown = ($hwnd -ne [IntPtr]::Zero) -and [DisplayRig]::IsWindowVisible($hwnd)
    $answers = $shown -and [DisplayRig]::Answers($hwnd, 3000)
    $draws = $true
    if ($answers -and -not $NoDrawing) { $draws = Test-Drawing $hwnd }
    $ok = $alive -and (-not $panic) -and (-not $ended) -and $shown -and $answers -and $draws
    $what = @()
    if (-not $alive) { $what += "the app ended (exit code $($proc.ExitCode))" }
    if ($panic) { $what += "a panic is in its log" }
    if ($ended) { $what += "its windows ended with an error" }
    if ($alive -and $hwnd -eq [IntPtr]::Zero) {
        $what += "it has no window titled '$MainTitle' of class '$WindowClass'"
    } elseif ($alive -and -not $shown) {
        $what += "its window is hidden"
    } elseif ($alive -and -not $answers) {
        $what += "its window doesn't answer (hung)"
    } elseif ($alive -and -not $draws) {
        $what += "its window doesn't change when pointed at (not drawing)"
    }
    if ($ok) {
        $what = @("running, its window shown and answering")
        if (-not $NoDrawing) { $what = @("running, its window shown, answering and drawing") }
    }
    $line = "run {0}, {1}: {2}" -f $script:Run, $moment, ($what -join "; ")
    Say $line
    $script:Results += [pscustomobject]@{ Run = $script:Run; Moment = $moment; Ok = $ok; What = ($what -join "; ") }
    if (-not $NoPicture) { Save-Picture $proc ($moment -replace '[^A-Za-z0-9]+', '-') }
    $ok
}

# A step that ends no later than $seconds: in a job of its own, stopped if it
# runs on. Whether it finished.
function Invoke-Limited([string]$what, [scriptblock]$block, $argument, [int]$seconds) {
    $job = Start-Job -ScriptBlock $block -ArgumentList $argument
    $done = $null -ne (Wait-Job $job -Timeout $seconds)
    if ($done) {
        try { Receive-Job $job -ErrorAction Stop | Out-Null } catch { Say "  $what failed: $_"; $done = $false }
    } else {
        Say "  $what didn't finish within $seconds s; stopped waiting"
        Stop-Job $job
    }
    Remove-Job $job -Force
    $done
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
        $hwnd = Find-Window $p
        if ($hwnd -ne [IntPtr]::Zero) {
            $state = "is there, hidden"
            if ([DisplayRig]::IsWindowVisible($hwnd)) { $state = "is shown"; break }
        }
        Start-Sleep -Milliseconds 250
    }
    Say ("run {0}: its window {1} after {2:N1} s" -f $script:Run, $state, ((Get-Date) - $since).TotalSeconds)
    $p
}

# The app's watchers: the same program, started with --watch. A watcher
# outlives a kill of the app, hands the sound back, records the end for the
# next start and goes on writing to the app's log.
function Get-Watchers {
    $name = [IO.Path]::GetFileName($Exe)
    @(Get-CimInstance Win32_Process -Filter "Name='$name'" -ErrorAction SilentlyContinue |
        Where-Object { "$($_.CommandLine)" -like '* --watch *' })
}

# Ends the watchers first and waits until they are gone, so that this run's
# end leaves nothing in the next run's log or start, then ends the app.
function Stop-App($proc, [string]$keepLogAs) {
    # With --no-tray, closing the ordinary window asks the app to Quit.
    $hwnd = Find-Window $proc
    $asked = ($hwnd -ne [IntPtr]::Zero) -and [DisplayRig]::PostMessageW($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
    $closed = $asked -and $proc.WaitForExit(15000)
    $code = if ($proc.HasExited) { $proc.ExitCode } else { "still running" }
    $shutdown = (Get-AppLogText).Contains("shutdown: complete")
    Add-Result "Quit" ($closed -and $code -eq 0 -and $shutdown) "closed on request: $closed, exit code: $code, shutdown completed: $shutdown"
    # A watcher that outlived the app would start it again when it is ended below.
    Get-Watchers | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    $deadline = (Get-Date).AddSeconds(15)
    while ((Get-Watchers).Count -gt 0 -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200 }
    if ((Get-Watchers).Count -gt 0) { throw "The app's watcher was still running 15 s after it was ended." }
    if (-not $proc.HasExited) {
        Stop-Process -Id $proc.Id -Force
        $proc.WaitForExit(15000) | Out-Null
    }
    if (Test-Path -LiteralPath $AppLog) {
        Move-Item -LiteralPath $AppLog -Destination (Join-Path $Out $keepLogAs) -Force
    }
    Say "run $($script:Run): stopped the app; its log is $keepLogAs"
}

# A moment that isn't about the app's window: what a log shows.
function Add-Result([string]$moment, [bool]$ok, [string]$what) {
    Say "run $($script:Run), ${moment}: $what"
    $script:Results += [pscustomobject]@{ Run = $script:Run; Moment = $moment; Ok = $ok; What = $what }
}

# ---------------------------------------------------------------------------

Say "Exe: $Exe"
Say "Refusals asked for: EFRAME_FAIL_GL_SWITCH=$FailPattern, EFRAME_FAIL_FIRST_GL_SWITCHES=$FailFirst"
New-Item -ItemType Directory -Force -Path $SettingsDir, $LogDir | Out-Null
Set-Content -LiteralPath (Join-Path $SettingsDir "config.json") -Value '{"onboarding_dismissed": true}' -Encoding Ascii
if (Test-Path -LiteralPath $AppLog) { Move-Item -LiteralPath $AppLog -Destination (Join-Path $Out "app-before.log") -Force }

$common = @{
    "RUST_LOG"                      = "eframe=debug,stream_to_speaker::shell=debug"
    "GALLIUM_DRIVER"                = "llvmpipe"
    "EFRAME_FAIL_GL_SWITCH"         = $null
    "EFRAME_FAIL_FIRST_GL_SWITCHES" = $null
    "EFRAME_FAIL_FIRST_GL_SETUP"    = $null
    "EFRAME_FAIL_FIRST_GL_SURFACE"  = $null
    "EFRAME_FAIL_FIRST_GL_TEXTURE"  = $null
    "EFRAME_FAIL_FIRST_GL_FONT_UPLOAD" = $null
}

# Run 1: the display's moments, the ordinary window open (it redraws about
# 30 times a second while open).
$app = Start-App $common.Clone()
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
        $null = Invoke-Limited "stopping it" { param($id) Disable-PnpDevice -InstanceId $id -Confirm:$false -ErrorAction Stop } $a.InstanceId 90
    }
    Start-Sleep -Seconds 6
    $null = Test-App "display adapter stopped" $app -NoPicture -NoDrawing
    foreach ($a in $adapters) {
        Say "Starting the display adapter $($a.FriendlyName) again"
        $null = Invoke-Limited "starting it" { param($id) Enable-PnpDevice -InstanceId $id -Confirm:$false -ErrorAction Stop } $a.InstanceId 90
    }
    Start-Sleep -Seconds 8
    $null = Test-App "display adapter started again" $app
}
Stop-App $app "app-run1.log"

# Run 2: made-up refusals to draw, for 40 s: context switches refused, and
# frames not shown.
$env2 = $common.Clone()
$env2["EFRAME_FAIL_GL_SWITCH"] = $FailPattern
$app = Start-App $env2
for ($i = 1; $i -le 4; $i++) {
    Start-Sleep -Seconds 5
    $null = Test-App ("refusals, {0} s" -f ($i * 10)) $app
}
$log2 = Get-AppLogText
$madeUp = $log2.Contains("EFRAME_FAIL_GL_SWITCH: ")
$switches = ([regex]::Matches($log2, "couldn't be made current on its window")).Count
$swaps = ([regex]::Matches($log2, "its frame couldn't be shown")).Count
$recovered = ([regex]::Matches($log2, "works again, after")).Count
Say "run 2: refusals made up: $madeUp; refused switches: $switches; frames not shown: $swaps; drawn again after failing: $recovered"
if ($madeUp -or -not $AllowMissingRefusals) {
    # Refusals that never reached a frame, or windows never drawn again
    # after one, would make the run above prove nothing.
    $reached = $madeUp -and ($switches -gt 0) -and ($swaps -gt 0) -and ($recovered -gt 0)
    Add-Result "refusals reaching frames" $reached "$switches refused switches and $swaps frames not shown were logged; $recovered windows were drawn again after failing"
} else {
    Add-Result "refusals reaching frames" $true "Comparison build did not inject frame refusals."
}
Stop-App $app "app-run2.log"

# Run 3: refuse switches to the root window for longer than ten seconds.
$env3 = $common.Clone()
$env3["EFRAME_FAIL_FIRST_GL_SWITCHES"] = "$FailFirst"
$env3["EFRAME_FAIL_FIRST_GL_SETUP"] = "1"
$env3["EFRAME_FAIL_FIRST_GL_SURFACE"] = "1"
$env3["EFRAME_FAIL_FIRST_GL_TEXTURE"] = "1"
$env3["EFRAME_FAIL_FIRST_GL_FONT_UPLOAD"] = "1"
$app = Start-App $env3
Start-Sleep -Seconds 5
$null = Test-App "refused at start" $app
$log3 = Get-AppLogText
if (-not $AllowMissingRefusals -or $log3.Contains("EFRAME_FAIL_FIRST_GL_SETUP:")) {
    Add-Result "initial display setup" ($log3.Contains("EFRAME_FAIL_FIRST_GL_SETUP:") -and $log3.Contains("unavailable during OpenGL setup")) "The app retried display setup before drawing its window."
}
if (-not $AllowMissingRefusals -or $log3.Contains("EFRAME_FAIL_FIRST_GL_SURFACE:")) {
    Add-Result "first window surface" ($log3.Contains("EFRAME_FAIL_FIRST_GL_SURFACE:") -and $log3.Contains("a surface for its window couldn't be made")) "The app retried making its first window surface."
}
$startupInjection = $log3.Contains("EFRAME_FAIL_FIRST_GL_SWITCHES: ")
if (-not $AllowMissingRefusals -or $log3.Contains("EFRAME_FAIL_FIRST_GL_TEXTURE:")) {
    Add-Result "first texture" ($log3.Contains("EFRAME_FAIL_FIRST_GL_TEXTURE:") -and $log3.Contains("a texture for its window couldn't be made")) "The app retried drawing its first texture."
}
if (-not $AllowMissingRefusals -or $log3.Contains("EFRAME_FAIL_FIRST_GL_FONT_UPLOAD:")) {
    $refused = $log3.IndexOf("texture upload failed (GL error 0x501)")
    $accepted = $log3.IndexOf("EFRAME_FAIL_FIRST_GL_FONT_UPLOAD: GL accepted the font image")
    Add-Result "first font upload" ($refused -ge 0 -and $accepted -gt $refused) "The driver refused the first font upload and accepted its retry."
}
if ($startupInjection -or -not $AllowMissingRefusals) {
    $refusedAtStart = ([regex]::Matches($log3, "couldn't be made current on its window")).Count
    Add-Result "refusals at start" ($startupInjection -and $refusedAtStart -ge $FailFirst) "$refusedAtStart refused switches were logged before the app drew"
} else {
    Add-Result "refusals at start" $true "Comparison build did not inject startup refusals."
}

# Last, as nothing can unlock the session again: lock it with the app running.
Say "Locking the session"
[void][DisplayRig]::LockWorkStation()
Start-Sleep -Seconds 15
$null = Test-App "session locked" $app -NoPicture -NoDrawing
Stop-App $app "app-run3.log"

# ---------------------------------------------------------------------------

$failed = @($script:Results | Where-Object { -not $_.Ok })
$verdict = if ($failed.Count -eq 0) { "The app got through every moment." } else { "The app didn't get through $($failed.Count) moment(s)." }
$summary = @("### Display recovery", "", $verdict, "", "| Run | Moment | What the app did |", "|---|---|---|")
foreach ($r in $script:Results) { $summary += "| $($r.Run) | $($r.Moment) | $($r.What) |" }
$summary += ""
if (-not $madeUp) {
    $summary += "No refusals were made up: this build doesn't read EFRAME_FAIL_GL_SWITCH (it needs debug assertions and the app's copy of eframe)."
}
$summary | Set-Content -LiteralPath (Join-Path $Out "verdict.txt") -Encoding UTF8
if ($env:GITHUB_STEP_SUMMARY) { $summary | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Encoding UTF8 }
Say $verdict
if ($failed.Count -gt 0) { exit 1 }
