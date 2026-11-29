<#
.SYNOPSIS
    Checks the app's watcher on a hosted Windows machine (watcher.yml).

.DESCRIPTION
    Starts the app as the sign-in entry does, ends it in the ways its
    watcher (the same program, started by the app with --watch) must tell
    apart, and checks what the watcher did. The app is a build with debug
    assertions, which alone has the made panic: it panics, through its own
    panic hook, when the file named by STREAM_TO_SPEAKER_TEST_PANIC appears.

      1. A panic: the watcher reads it as a crash and starts the app again,
         a copy with --restarted and --startup that starts as one after a
         crash, reads the panic's record and says it runs. The exit code the
         panic left is written to the summary, and it must be one Windows
         ends a failing program with, so that a crash whose record is lost
         still isn't read as a kill.
      2. A panic of that copy within a minute of its start: the watcher
         starts nothing, keeps the record that the next start begins on this
         PC (gave_up, with the panic's message), and shows its window with
         exactly the sentences the app has for it: "Stream To Speaker
         stopped because of an error." and the one for where the watcher
         says it put the sound. The details name the panic, where it was and
         on which thread, and its stack as offsets into the program.
         Pictures of the window go to -Out.
      3. The window's "Start it again": a copy starts as a person's start
         does (no --startup), begins on this PC, and the record goes.
      4. A kill, by Stop-Process and then by taskkill /F: the watcher reads
         it as a kill, starts nothing, shows no window, gives the sound back
         and keeps the record that the next start begins on this PC, as after
         Quit. The exit codes go to the summary.
      5. A kill of the app and its watcher in the same moment: nothing runs
         afterwards.
      6. An end the app announces (Windows ending the session, as the
         Restart Manager tells it), then a panic: the watcher leaves and
         nothing is started.

    Hosted machines have no output of the app's (it comes with the driver)
    and no other sound output: moving Windows off the app's output and its
    not-running name are checked only where the machine has that output;
    elsewhere the summary says they weren't shown. So is whether the app's
    own hook gave the sound back after the announced end.

    The window's buttons are pressed as an assistive tool presses them:
    UI Automation's Invoke (on the element with the button's name, or the
    one around it), else the default action Windows' older accessibility
    interface (MSAA) gives the button. A button neither presses fails its
    check; a real mouse click then presses it, so that the rest can be
    checked. The window's UI Automation tree goes to window-tree.txt.

    Writes its findings to the step summary and to -Out (the app's log,
    the record, the pictures, verdict.txt). Exits with 1 when a check
    fails.

    Keep this file ASCII: Windows PowerShell reads it in the ANSI code page.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Out
)

$ErrorActionPreference = "Stop"
$ExeName = "stream-to-speaker.exe"
$LogDir = Join-Path $env:LOCALAPPDATA "StreamToSpeaker"
$AppLog = Join-Path $LogDir "stream-to-speaker.log"
$Record = Join-Path $LogDir "ended.json"
$SettingsDir = Join-Path $env:APPDATA "StreamToSpeaker"
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$RigLog = Join-Path $Out "rig.log"
# The made panic's switch: every copy started from here on, and every copy
# its watcher starts, has it.
$PanicFile = Join-Path ([IO.Path]::GetTempPath()) "stream-to-speaker-panic-now"
$env:STREAM_TO_SPEAKER_TEST_PANIC = $PanicFile
# The app's typographic apostrophe, in an ASCII file.
$Apos = [string][char]0x2019

$script:Results = New-Object System.Collections.Generic.List[object]
function Say([string]$msg) {
    $line = "{0} {1}" -f [DateTime]::UtcNow.ToString("yyyy-MM-ddTHH:mm:ss.fffZ"), $msg
    Write-Host $line
    Add-Content -LiteralPath $RigLog -Value $line -Encoding UTF8
}
function Check([string]$what, [bool]$met, [string]$seen) {
    $script:Results.Add([pscustomobject]@{ What = $what; Met = $met; Seen = $seen })
    Say ("{0}: {1} ({2})" -f $(if ($met) { "ok" } else { "FAILED" }), $what, $seen)
}
function Note([string]$what) {
    $script:Results.Add([pscustomobject]@{ What = $what; Met = $null; Seen = "" })
    Say "note: $what"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
using Accessibility;

namespace WatcherRig {
    // What an assistive tool that uses MSAA does: the object at a point of
    // the screen, its name, and its default action (a button's press).
    public static class Msaa {
        [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
        [DllImport("oleacc.dll")] static extern int AccessibleObjectFromPoint(POINT pt, [MarshalAs(UnmanagedType.Interface)] out IAccessible acc, out object child);

        public static string NameAt(int x, int y) {
            IAccessible acc; object child;
            if (AccessibleObjectFromPoint(new POINT { X = x, Y = y }, out acc, out child) != 0 || acc == null) return null;
            try { return acc.get_accName(child); } catch { return null; }
        }

        public static bool PressAt(int x, int y, string name) {
            IAccessible acc; object child;
            if (AccessibleObjectFromPoint(new POINT { X = x, Y = y }, out acc, out child) != 0 || acc == null) return false;
            try {
                if (acc.get_accName(child) != name) return false;
                acc.accDoDefaultAction(child);
                return true;
            } catch { return false; }
        }
    }

    public class Win {
        public IntPtr Handle; public string Class; public string Title; public bool Visible;
        public int Left, Top, Right, Bottom;
    }

    public static class Native {
        delegate bool EnumProc(IntPtr h, IntPtr l);
        [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
        [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
        [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
        [StructLayout(LayoutKind.Sequential)] struct RECT { public int L, T, R, B; }
        [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
        [DllImport("user32.dll")] static extern IntPtr SendMessageTimeout(IntPtr h, uint msg, IntPtr w, IntPtr l, uint flags, uint ms, out IntPtr result);
        [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
        [DllImport("user32.dll")] static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
        [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr value);
        [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();

        // Screen coordinates in pixels, as UI Automation gives them.
        public static bool BecomeDpiAware() { return SetProcessDpiAwarenessContext((IntPtr)(-4)); }

        // A person's click: the pointer moves there and the left button
        // goes down and up.
        public static void Click(int x, int y) {
            SetCursorPos(x, y);
            mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero);
            mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero);
        }

        // The top-level windows of a process, hidden ones too.
        public static List<Win> Of(uint pid) {
            var found = new List<Win>();
            EnumWindows((h, l) => {
                uint p;
                GetWindowThreadProcessId(h, out p);
                if (p != pid) return true;
                var c = new StringBuilder(256); GetClassName(h, c, 256);
                var t = new StringBuilder(512); GetWindowText(h, t, 512);
                RECT r; GetWindowRect(h, out r);
                found.Add(new Win { Handle = h, Class = c.ToString(), Title = t.ToString(), Visible = IsWindowVisible(h),
                    Left = r.L, Top = r.T, Right = r.R, Bottom = r.B });
                return true;
            }, IntPtr.Zero);
            return found;
        }

        // What Windows sends a window when the session ends, or when the
        // Restart Manager closes a program (ENDSESSION_CLOSEAPP).
        public static void EndSession(IntPtr h) {
            IntPtr r;
            SendMessageTimeout(h, 0x0011, IntPtr.Zero, (IntPtr)1, 2, 5000, out r);
            SendMessageTimeout(h, 0x0016, (IntPtr)1, (IntPtr)1, 2, 5000, out r);
        }
    }
}
"@ -ReferencedAssemblies ([Reflection.Assembly]::LoadWithPartialName("Accessibility").Location)
$null = [WatcherRig.Native]::BecomeDpiAware()

# ---------------------------------------------------------------------------
# The app's processes

function Get-Copies {
    # A process just created can be listed before Windows gives its command
    # line, and a watcher without one would be taken for the app: look again.
    for ($try = 0; $try -lt 20; $try++) {
        $all = @(Get-CimInstance Win32_Process -Filter "Name='$ExeName'" -ErrorAction SilentlyContinue)
        if (-not ($all | Where-Object { -not $_.CommandLine })) { break }
        Start-Sleep -Milliseconds 100
    }
    @($all | ForEach-Object {
        [pscustomobject]@{
            Id      = [int]$_.ProcessId
            Parent  = [int]$_.ParentProcessId
            Line    = "$($_.CommandLine)"
            Watcher = "$($_.CommandLine)" -like '* --watch *'
        }
    })
}
function Get-Apps { @(Get-Copies | Where-Object { -not $_.Watcher }) }
function Get-Watchers { @(Get-Copies | Where-Object { $_.Watcher }) }
function Test-Running([int]$id) { [bool](Get-Process -Id $id -ErrorAction SilentlyContinue) }

function Wait-For([scriptblock]$Condition, [int]$Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        $r = & $Condition
        if ($r) { return $r }
        Start-Sleep -Milliseconds 250
    }
    $null
}

function Read-Log {
    if (Test-Path -LiteralPath $AppLog) { "$(Get-Content -LiteralPath $AppLog -Raw -Encoding UTF8)" } else { "" }
}
# The number of times $text is in the app's log.
function Count-InLog([string]$text) { [regex]::Matches((Read-Log), [regex]::Escape($text)).Count }
# The log from the first line that has $text on; "" when none has.
function Read-LogFrom([string]$text) {
    $log = Read-Log
    $at = $log.IndexOf($text)
    if ($at -lt 0) { "" } else { $log.Substring($at) }
}

function Read-Record {
    if (-not (Test-Path -LiteralPath $Record)) { return $null }
    try { Get-Content -LiteralPath $Record -Raw -Encoding UTF8 | ConvertFrom-Json } catch { $null }
}

# End every copy, watchers first, so that ending the app starts nothing.
function Stop-All {
    foreach ($c in (Get-Watchers)) { Stop-Process -Id $c.Id -Force -ErrorAction SilentlyContinue }
    $null = Wait-For { -not (Get-Watchers) } 10
    foreach ($c in (Get-Apps)) { Stop-Process -Id $c.Id -Force -ErrorAction SilentlyContinue }
    $null = Wait-For { -not (Get-Copies) } 15
}

$AppArgs = @("--source", "sine", "--bind", "127.0.0.1", "--no-discovery", "--no-airplay", "--no-sendspin", "--startup")
# Mesa draws the app's windows in software on these machines.
$env:GALLIUM_DRIVER = "llvmpipe"

# Start the app as the sign-in entry does; wait until it runs (its engine
# started, whichever way) and its watcher is there. Returns both.
function Start-Watched([string]$label) {
    if (Test-Path -LiteralPath $PanicFile) { Remove-Item -LiteralPath $PanicFile -Force }
    $starts = Count-InLog "engine: start "
    $p = Start-Process -FilePath $Exe -ArgumentList $AppArgs -PassThru
    Say "Started the app ($label): pid $($p.Id)"
    $w = Wait-For { Get-Watchers | Where-Object { $_.Parent -eq $p.Id } | Select-Object -First 1 } 30
    $up = Wait-For { (Count-InLog "engine: start ") -gt $starts } 60
    if (-not $w -or -not $up) { throw "the app ($label) didn't come up with its watcher (watcher: $([bool]$w), engine started: $([bool]$up))" }
    Say "Its watcher: pid $($w.Id): $($w.Line)"
    # The shell's windows come up after the engine.
    Start-Sleep -Seconds 3
    @{ App = $p.Id; Watcher = $w.Id }
}

# Make the copy $id panic through the switch, and wait until it has ended.
function Invoke-Panic([int]$id, [string]$label) {
    Set-Content -LiteralPath $PanicFile -Value "now" -Encoding ASCII
    $ended = Wait-For { -not (Test-Running $id) } 20
    if (-not $ended) { throw "$label (pid $id) didn't panic when asked: is the app a build with debug assertions?" }
    Say "Made $label panic (pid $id)"
}

# The watcher's line for an end of $id it wasn't told of: "process <id>
# ended without saying so, exit code <code>: <what> (<how it read it>)".
function Get-EndLine([int]$id) {
    $m = [regex]::Match((Read-Log), "process $id ended without saying so, exit code [^\r\n]*")
    if ($m.Success) { $m.Value.Trim() } else { $null }
}
# The exit code in such a line, as a number; $null when it has none.
function Get-ExitCode([string]$line) {
    $m = [regex]::Match("$line", 'exit code (0x[0-9A-F]{8}|\d+)')
    if (-not $m.Success) { return $null }
    $v = $m.Groups[1].Value
    if ($v.StartsWith("0x")) { [Convert]::ToInt64($v.Substring(2), 16) } else { [int64]$v }
}
# An error status of Windows' own (its top bits 110), not Ctrl+C's
# 0xC000013A: what Windows ends a failing program with.
function Test-FailureStatus($code) {
    if ($null -eq $code) { return $false }
    (([int64]$code -band [int64]3758096384) -eq [int64]3221225472) -and ([int64]$code -ne [int64]3221225786)
}

# The sentence the watcher's window has for where the sound is, from the
# watcher's own line "gave the sound back: <where>"; $null for a line it
# can't read.
function Get-SoundSentence([string]$gave) {
    if ($gave -eq "NoOutput") { return "This PC has nothing to play on right now." }
    if ($gave -eq "MayBeOnApp") {
        return "This PC${Apos}s sound may still be going to the Stream To Speaker output device. Start the app again, or choose another output device in Windows${Apos} sound settings."
    }
    $m = [regex]::Match($gave, '^On \{ output: "(.*)", moved: (true|false) \}$')
    if ($m.Success) { return "This PC${Apos}s sound is on $($m.Groups[1].Value)." }
    $null
}

# Until the watcher $id ends or $seconds pass: whether it ended, and any
# window it showed meanwhile.
function Watch-Watcher([int]$id, [int]$seconds) {
    $deadline = (Get-Date).AddSeconds($seconds)
    $window = $null
    while ((Get-Date) -lt $deadline) {
        if (-not $window) { $window = Find-Window $id }
        if (-not (Test-Running $id)) { return @{ Ended = $true; Window = $window } }
        Start-Sleep -Milliseconds 250
    }
    @{ Ended = $false; Window = $window }
}

# A kill the watcher must read as one: nothing started, no window, the
# sound given back, the record that the next start begins on this PC.
function Test-Kill([string]$how, [scriptblock]$kill) {
    $k = Start-Watched "the kill by $how"
    & $kill $k.App
    Say "Killed the app by $how (pid $($k.App))"
    $line = Wait-For { Get-EndLine $k.App } 15
    Check "the watcher reads a kill by $how as a kill" ("$line".EndsWith("(Killed)")) "$line"
    $code = Get-ExitCode $line
    if ($null -ne $code) { Note ("a kill by {0} leaves exit code 0x{1:X8}" -f $how, $code) }
    $seen = Watch-Watcher $k.Watcher 20
    Check "after a kill by $how the watcher shows no window and ends" ($seen.Ended -and -not $seen.Window) "ended: $($seen.Ended); window: $(if ($seen.Window) { "'$($seen.Window.Title)'" } else { 'none' })"
    Start-Sleep -Seconds 1
    $apps = @(Get-Apps)
    Check "and starts nothing" ($apps.Count -eq 0) "copies of the app: $($apps.Count)"
    $after = if ($line) { Read-LogFrom $line } else { "" }
    $gave = [regex]::Match($after, 'gave the sound back: ([^\r\n]*)')
    Check "it gives the sound back as Quit does" ($after.Contains("ended by a person or another program") -and $gave.Success) "$(if ($gave.Success) { $gave.Value.Trim() } else { 'no hand-back after the end' })"
    $rec = Read-Record
    Check "the record says the next start begins on this PC" ([bool]($rec -and $rec.gave_up)) "$(if ($rec) { $rec | ConvertTo-Json -Compress } else { 'no record' })"
    Stop-All
}

# ---------------------------------------------------------------------------
# Windows' output (from the registry: the active output that last became
# the default for the console role)

function Get-Outputs {
    $render = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render"
    if (-not (Test-Path $render)) { return @() }
    @(Get-ChildItem -LiteralPath $render -ErrorAction SilentlyContinue | ForEach-Object {
        $key = Get-ItemProperty -LiteralPath $_.PSPath -ErrorAction SilentlyContinue
        $props = Get-ItemProperty -LiteralPath (Join-Path $_.PSPath "Properties") -ErrorAction SilentlyContinue
        $name = "$($props.'{a45c254e-df1c-4efd-8020-67d146a850e0},2') ($($props.'{b3f8fa53-0004-438e-9003-51a46e139bfc},6'))"
        $role = $key.'Role:0'
        $ticks = [int64]0
        if ($role -is [byte[]] -and $role.Length -ge 16) {
            $w = @(0..7 | ForEach-Object { [BitConverter]::ToUInt16($role, $_ * 2) })
            try { $ticks = (New-Object DateTime ([int]$w[0]), ([int]$w[1]), ([int]$w[3]), ([int]$w[4]), ([int]$w[5]), ([int]$w[6]), ([int]$w[7])).Ticks } catch { }
        }
        [pscustomobject]@{
            Name   = $name
            Active = ($null -ne $key.DeviceState) -and ((([int64]$key.DeviceState) -band 0xF) -eq 1)
            Ours   = $name -like "*Stream To Speaker*"
            Ticks  = $ticks
        }
    })
}
function Get-DefaultOutput { Get-Outputs | Where-Object { $_.Active } | Sort-Object Ticks -Descending | Select-Object -First 1 }

# ---------------------------------------------------------------------------
# The watcher's window

function Find-Window([int]$watcherId) {
    [WatcherRig.Native]::Of([uint32]$watcherId) | Where-Object { $_.Visible -and $_.Class -eq "#32770" } | Select-Object -First 1
}

# The texts and buttons UI Automation sees in a window.
function Get-Texts($win) {
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($win.Handle)
    $all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    @($all | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
}

# The elements named $name in a window, as UI Automation sees it.
function Find-Named($win, [string]$name) {
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($win.Handle)
    $cond = New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::NameProperty), $name
    @($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond))
}

# The middle of an element on the screen; $null when it has no place.
function Get-Middle($element) {
    $r = $element.Current.BoundingRectangle
    if ($r.IsEmpty -or $r.Width -le 0 -or $r.Height -le 0) { return $null }
    @{ X = [int]($r.X + $r.Width / 2); Y = [int]($r.Y + $r.Height / 2) }
}

# Press a button of the window as an assistive tool does: UI Automation's
# Invoke (or, for the details, Expand or Toggle) on the element named
# $name or one around it; else MSAA's default action of what is at its
# middle. Returns how it was pressed; $null when neither could.
function Press-Button($win, [string]$name) {
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($win.Handle)
    $walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
    $found = Find-Named $win $name
    foreach ($f in $found) {
        $e = $f
        for ($up = 0; $e -and $up -le 2; $up++) {
            $p = $null
            $what = "$($e.Current.ControlType.ProgrammaticName) '$($e.Current.Name)' ($($e.Current.ClassName))"
            if ($e.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$p)) { $p.Invoke(); return "UI Automation's Invoke on $what" }
            if ($e.TryGetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern, [ref]$p)) { $p.Expand(); return "UI Automation's Expand on $what" }
            if ($e.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$p)) { $p.Toggle(); return "UI Automation's Toggle on $what" }
            if ($e -eq $root) { break }
            $e = $walker.GetParent($e)
        }
    }
    foreach ($f in $found) {
        $m = Get-Middle $f
        if ($m -and [WatcherRig.Msaa]::PressAt($m.X, $m.Y, $name)) { return "MSAA's default action of '$name' at $($m.X),$($m.Y)" }
    }
    $null
}

# A person's click on the element named $name; whether there was one.
function Click-Named($win, [string]$name) {
    foreach ($f in (Find-Named $win $name)) {
        $m = Get-Middle $f
        if ($m) {
            [WatcherRig.Native]::Click($m.X, $m.Y)
            Say "Clicked '$name' at $($m.X),$($m.Y) (MSAA there: '$([WatcherRig.Msaa]::NameAt($m.X, $m.Y))')"
            return $true
        }
    }
    $false
}

# Press $name as an assistive tool does, as a check; when it can't, click it
# as a person does, so that the rest can be checked.
function Press-Checked($win, [string]$name) {
    $how = Press-Button $win $name
    Check "'$name' can be pressed by an assistive tool" ([bool]$how) $(if ($how) { $how } else { "neither UI Automation nor MSAA pressed it: see window-tree.txt" })
    if (-not $how -and -not (Click-Named $win $name)) { throw "'$name' has no place on the screen to click" }
}

# The window's UI Automation tree: each element's control type, name,
# class, automation id, window handle and patterns.
function Save-Tree($win, [string]$file) {
    $lines = New-Object System.Collections.Generic.List[string]
    $raw = [System.Windows.Automation.TreeWalker]::RawViewWalker
    $walk = {
        param($e, [int]$depth)
        $c = $e.Current
        $patterns = @($e.GetSupportedPatterns() | ForEach-Object { $_.ProgrammaticName -replace 'PatternIdentifiers\.Pattern', '' })
        $lines.Add(("{0}{1} '{2}' class={3} id={4} hwnd={5} [{6}]" -f ('  ' * $depth), $c.ControlType.ProgrammaticName, $c.Name, $c.ClassName, $c.AutomationId, $c.NativeWindowHandle, ($patterns -join ',')))
        $child = $raw.GetFirstChild($e)
        while ($child) {
            & $walk $child ($depth + 1)
            $child = $raw.GetNextSibling($child)
        }
    }
    try { & $walk ([System.Windows.Automation.AutomationElement]::FromHandle($win.Handle)) 0 } catch { $lines.Add("(the tree stopped: $_)") }
    Set-Content -LiteralPath (Join-Path $Out $file) -Value $lines -Encoding UTF8
}

function Save-Picture($win, [string]$name) {
    $width = $win.Right - $win.Left
    $height = $win.Bottom - $win.Top
    if ($width -le 0 -or $height -le 0) { Say "no picture of $name (the window has no size)"; return }
    $bmp = New-Object System.Drawing.Bitmap $width, $height
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($win.Left, $win.Top, 0, 0, $bmp.Size)
    $path = Join-Path $Out "$name.png"
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
    Say "Picture: $path"
}

# ---------------------------------------------------------------------------
# The run

$failedEarly = $null
try {
    Stop-All
    foreach ($d in $LogDir, $SettingsDir) { if (Test-Path -LiteralPath $d) { Remove-Item -LiteralPath $d -Recurse -Force } }
    $outputs = @(Get-Outputs)
    Say "Outputs: $(@($outputs | ForEach-Object { "$($_.Name) active=$($_.Active)" }) -join '; ')"
    $hasOurs = [bool]($outputs | Where-Object { $_.Ours })

    # 1. A panic: started again.
    $first = Start-Watched "the run"
    Check "the watcher is a child of the app" ((Get-Watchers | Where-Object { $_.Id -eq $first.Watcher }).Parent -eq $first.App) "watcher $($first.Watcher), app $($first.App)"
    $starts = Count-InLog "engine: start "
    $duplicateArgs = @($AppArgs | Where-Object { $_ -ne "--startup" }) + @("--headless", "--no-interactive")
    $duplicate = Start-Process -FilePath $Exe -ArgumentList $duplicateArgs -PassThru
    $exited = $duplicate.WaitForExit(10000)
    Check "a headless launch hands over to the running app" ($exited -and $duplicate.ExitCode -eq 0) "pid $($duplicate.Id), exited=$exited"
    $activated = Wait-For { (Read-Log).Contains("another launch asked this instance to show itself") } 5
    Check "the running tray app receives the request to show its window" ([bool]$activated) "activation event in the log"
    Check "the duplicate never starts an engine" ((Count-InLog "engine: start ") -eq $starts) "engine starts before launch: $starts"
    if (-not $exited) { Stop-Process -Id $duplicate.Id -Force }
    $before = Get-DefaultOutput
    Invoke-Panic $first.App "the app"
    $line = Wait-For { Get-EndLine $first.App } 15
    Check "the watcher reads a panic as a crash" ("$line".EndsWith("(Stopped)") -and "$line".Contains("a check asked for this panic")) "$line"
    $code = Get-ExitCode $line
    Note ("a panic in this build (the release profile, with debug assertions) ends the program with exit code {0}" -f $(if ($null -ne $code) { "0x{0:X8}" -f $code } else { "unknown" }))
    Check "a panic's exit code is one Windows ends a failing program with, so a crash reads as one even without its record" (Test-FailureStatus $code) "$line"
    $again = Wait-For { Get-Apps | Where-Object { $_.Line -like '* --restarted *' } | Select-Object -First 1 } 20
    Check "after a panic the watcher starts the app again" ([bool]$again) $(if ($again) { "pid $($again.Id): $($again.Line)" } else { "no copy with --restarted within 20 s" })
    if ($again) {
        Check "the copy started again is the watcher's child and starts in the tray" (($again.Parent -eq $first.Watcher) -and ($again.Line -like '* --startup *')) $again.Line
        $crashStart = Wait-For { (Count-InLog "engine: start AfterCrash") -gt 0 } 60
        Check "it starts as a copy after a crash" ([bool]$crashStart) "engine: start AfterCrash in the log"
        $read = [regex]::Match((Read-Log), "the last run ended: Panic of process $($first.App) [^\r\n]*")
        Check "it reads the panic's record, written by the panic hook" ($read.Success -and $read.Value.Contains("a check asked for this panic") -and $read.Value.Contains("in thread stream-to-speaker-test-panic")) $(if ($read.Success) { $read.Value.Trim() } else { "no such line" })
        $runs = Wait-For { (Read-Log).Contains("process $($again.Id) runs") } 25
        Check "it says it runs, and its watcher hears it" ([bool]$runs) "process $($again.Id) runs, in the log"
        Check "the same watcher watches it" ((Test-Running $first.Watcher)) "watcher $($first.Watcher)"
        Start-Sleep -Seconds 3

        # 2. Again within a minute: the watcher gives up.
        Invoke-Panic $again.Id "the copy started again"
        $win = Wait-For { Find-Window $first.Watcher } 30
        Check "a second panic within a minute brings the watcher's window" ([bool]$win) $(if ($win) { "'$($win.Title)'" } else { "no window within 30 s" })
        $third = @(Get-Apps)
        Check "and starts nothing" ($third.Count -eq 0) "copies of the app: $($third.Count)"
        $rec = Read-Record
        Check "the record says the next start begins on this PC, and keeps the panic" ([bool]($rec -and $rec.gave_up -and $rec.kind -eq "Panic" -and $rec.message -eq "a check asked for this panic")) "$(if ($rec) { $rec | ConvertTo-Json -Compress } else { 'no record' })"
        if ($rec) { $rec | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $Out "record-after-give-up.json") -Encoding UTF8 }
        $gave = [regex]::Match((Read-LogFrom "giving up: "), 'gave the sound back: ([^\r\n]*)')
        $where = $gave.Groups[1].Value.Trim()
        Note "the watcher said: gave the sound back: $where"
        $after = Get-DefaultOutput
        if ($before -and $before.Ours) {
            Check "Windows is on the PC's own output after the give-up" ([bool]($after -and -not $after.Ours)) "before: $($before.Name); after: $(if ($after) { $after.Name } else { 'none' })"
        } else {
            Note "Windows' output before the give-up wasn't the app's ($(if ($before) { $before.Name } else { 'no output' })): moving it off the app's output isn't shown on this runner"
        }
        if ($hasOurs) {
            Check "the app's output has its not-running name" ([bool](Get-Outputs | Where-Object { $_.Name -like "*(not running)*" })) "$(@(Get-Outputs | ForEach-Object { $_.Name }) -join '; ')"
        } else {
            Note "this runner has no output of the app's: its not-running name isn't shown here"
        }
        if ($win) {
            Check "its title" ($win.Title -eq "Stream To Speaker stopped") "'$($win.Title)'"
            Note "the window opened in front: $([WatcherRig.Native]::GetForegroundWindow() -eq $win.Handle)"
            $texts = Get-Texts $win
            Set-Content -LiteralPath (Join-Path $Out "window-texts.txt") -Value $texts -Encoding UTF8
            Check "it says what happened" ($texts -contains "Stream To Speaker stopped because of an error.") ($texts -join " | ")
            $sentence = Get-SoundSentence $where
            if (@(Get-Outputs).Count -eq 0) {
                Check "on a PC with no sound output, the watcher says so" ($where -eq "NoOutput") $where
            }
            Check "it says where the sound is, in the watcher's own words for it" ([bool]$sentence -and ($texts -contains $sentence)) "expected: $sentence; seen: $($texts -join ' | ')"
            Check "it offers to start it again, and to close" (($texts -contains "Start it again") -and ($texts -contains "Close")) ($texts -join " | ")
            Save-Picture $win "window"
            Save-Tree $win "window-tree.txt"
            try {
                Press-Checked $win "Show details"
                Start-Sleep -Seconds 1
                $open = Find-Window $first.Watcher
                if ($open) {
                    Save-Picture $open "window-details"
                    Save-Tree $open "window-details-tree.txt"
                }
                $details = @(Get-Texts $open)
                $all = $details -join " | "
                Check "its details name the panic, where it was and on which thread" ($all.Contains("a check asked for this panic (at ") -and $all.Contains("in thread stream-to-speaker-test-panic")) $all
                Check "and its stack as offsets into the program" ($all -match "Stack, as offsets into the program: 0x[0-9a-f]+") $all
            } catch {
                Check "its details open" $false "$_"
            }

            # 3. Start it again: a person's start, on this PC.
            $givenUp = Count-InLog "engine: start AfterGivingUp"
            Press-Checked (Find-Window $first.Watcher) "Start it again"
            $fresh = Wait-For { Get-Apps | Select-Object -First 1 } 20
            Check "Start it again starts the app as a person does" ([bool]($fresh -and $fresh.Line -notlike '* --startup*' -and $fresh.Line -notlike '* --restarted *')) $(if ($fresh) { $fresh.Line } else { "nothing started" })
            $onPc = Wait-For { (Count-InLog "engine: start AfterGivingUp") -gt $givenUp } 60
            Check "that start begins on this PC" ([bool]$onPc) "engine: start AfterGivingUp in the log"
            $gone = Wait-For { -not (Test-Path -LiteralPath $Record) } 20
            Check "and the record goes once it has" ([bool]$gone) $Record
            $oldWatcher = Wait-For { -not (Test-Running $first.Watcher) } 10
            Check "the watcher that gave up ends" ([bool]$oldWatcher) "watcher $($first.Watcher)"
            $freshWatcher = Wait-For { Get-Watchers | Where-Object { $fresh -and $_.Parent -eq $fresh.Id } | Select-Object -First 1 } 20
            Check "the new copy has a watcher of its own" ([bool]$freshWatcher) $(if ($freshWatcher) { "pid $($freshWatcher.Id)" } else { "none" })
        }
    }
    Stop-All

    # 4. A kill is not a crash: nothing is started, and nothing is said.
    Test-Kill "Stop-Process" { param($id) Stop-Process -Id $id -Force }
    Test-Kill "taskkill /F" { param($id) & (Join-Path $env:SystemRoot "System32\taskkill.exe") /F /PID $id | Out-Null }

    # 5. The app and its watcher ended in the same moment.
    $both = Start-Watched "the kill of both"
    Stop-Process -Id $both.App, $both.Watcher -Force
    Say "Killed the app (pid $($both.App)) and its watcher (pid $($both.Watcher)) together"
    Start-Sleep -Seconds 8
    $left = @(Get-Copies)
    Check "a kill of the app and its watcher together leaves nothing running" ($left.Count -eq 0) "$(@($left | ForEach-Object { "$($_.Id): $($_.Line)" }) -join '; ')"
    Stop-All

    # 6. An announced end, then a panic: nothing is started.
    $told = Start-Watched "the announced end"
    $session = [WatcherRig.Native]::Of([uint32]$told.App) | Where-Object { $_.Class -eq "StreamToSpeakerSession" } | Select-Object -First 1
    if ($session) {
        $announced = Count-InLog "this end is announced (SessionEnd)"
        [WatcherRig.Native]::EndSession($session.Handle)
        $heard = Wait-For { (Count-InLog "this end is announced (SessionEnd)") -gt $announced } 10
        Check "the app announces the end when Windows ends the session" ([bool]$heard) "this end is announced (SessionEnd), in the log"
        Invoke-Panic $told.App "the app, after it announced its end,"
        $seen = Watch-Watcher $told.Watcher 15
        Check "after an announced end and a panic the watcher ends, without a window" ($seen.Ended -and -not $seen.Window) "ended: $($seen.Ended); window: $(if ($seen.Window) { "'$($seen.Window.Title)'" } else { 'none' })"
        Check "it took the end as announced" ((Read-Log).Contains("process $($told.App) ended as it said it would")) "process $($told.App) ended as it said it would, in the log"
        Start-Sleep -Seconds 4
        $left = @(Get-Apps)
        Check "and nothing is started" ($left.Count -eq 0) "copies of the app: $($left.Count)"
        Note "whether the app's own hook gave the sound back after the announced end isn't shown on a runner without the app's output"
    } else {
        Check "the app has its window for sign-out and shutdown" $false "no StreamToSpeakerSession window in pid $($told.App)"
    }
} catch {
    $failedEarly = "$_"
    Say "The check stopped: $failedEarly"
} finally {
    Stop-All
    if (Test-Path -LiteralPath $PanicFile) { Remove-Item -LiteralPath $PanicFile -Force }
    if (Test-Path -LiteralPath $AppLog) { Copy-Item -LiteralPath $AppLog (Join-Path $Out "app-stream-to-speaker.log") -Force }
}

$failed = @($script:Results | Where-Object { $_.Met -eq $false })
$verdict = if ($failedEarly) { "none: the check stopped: $failedEarly" } elseif ($failed.Count) { "FAILED" } else { "passed" }
Set-Content -LiteralPath (Join-Path $Out "verdict.txt") -Value $verdict -Encoding UTF8
if ($env:GITHUB_STEP_SUMMARY) {
    $lines = @("### Watcher: $verdict", "")
    foreach ($r in $script:Results) {
        $mark = if ($null -eq $r.Met) { "Note" } elseif ($r.Met) { "Met" } else { "**Not met**" }
        $seen = if ($r.Seen) { " ($($r.Seen))" } else { "" }
        $lines += "- $($mark): $($r.What)$seen"
    }
    $lines | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Encoding UTF8
}
if ($failedEarly -or $failed.Count) {
    throw "the watcher check failed: $(@($failed | ForEach-Object { $_.What }) -join '; ') $failedEarly"
}
Say "Done"
