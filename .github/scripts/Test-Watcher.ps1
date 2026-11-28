<#
.SYNOPSIS
    Checks the app's watcher on a hosted Windows machine (watcher.yml).

.DESCRIPTION
    Starts the app as the sign-in entry does and ends it the ways a crash
    does, then checks what its watcher (the same program, started by the
    app with --watch) did:

      1. A kill: the watcher starts the app again, a copy with --restarted
         and --startup, and that copy starts as one after a crash.
      2. A second kill within a minute of that start: the watcher starts
         nothing, gives Windows the PC's own output, keeps the record that
         the next start begins on this PC (gave_up), and shows its window,
         "Stream To Speaker stopped". A picture of it, closed and with its
         details open, goes to -Out.
      3. The window's "Start it again": a copy starts as a person's start
         does (no --startup), begins on this PC, and the record goes.
      4. A kill of the app and its watcher in the same moment (as Setup or
         a task manager ends both): nothing is started.
      5. An end the app announces (Windows ending the session, as the
         Restart Manager tells it), then a kill: nothing is started.

    Where Windows' output was the app's before the give-up, it must be
    another output after it. A runner without the app's sound output, or
    without any other output, can't show that: the summary says so.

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

namespace WatcherRig {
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
"@

# ---------------------------------------------------------------------------
# The app's processes

function Get-Copies {
    @(Get-CimInstance Win32_Process -Filter "Name='$ExeName'" -ErrorAction SilentlyContinue | ForEach-Object {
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
    if (Test-Path -LiteralPath $AppLog) { "$(Get-Content -LiteralPath $AppLog -Raw)" } else { "" }
}
# The number of times $text is in the app's log.
function Count-InLog([string]$text) { [regex]::Matches((Read-Log), [regex]::Escape($text)).Count }

function Read-Record {
    if (-not (Test-Path -LiteralPath $Record)) { return $null }
    try { Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json } catch { $null }
}

# End every copy, watchers first.
function Stop-All {
    foreach ($c in (Get-Watchers)) { Stop-Process -Id $c.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 300
    foreach ($c in (Get-Apps)) { Stop-Process -Id $c.Id -Force -ErrorAction SilentlyContinue }
    $null = Wait-For { -not (Get-Copies) } 15
}

$AppArgs = @("--source", "sine", "--bind", "127.0.0.1", "--no-discovery", "--no-airplay", "--no-sendspin", "--startup")
# Mesa draws the app's windows in software on these machines.
$env:GALLIUM_DRIVER = "llvmpipe"

# Start the app as the sign-in entry does; wait until it runs (its engine
# started) and its watcher is there. Returns both.
function Start-Watched([string]$label) {
    $starts = Count-InLog "engine: start Normal"
    $p = Start-Process -FilePath $Exe -ArgumentList $AppArgs -PassThru
    Say "Started the app ($label): pid $($p.Id)"
    $w = Wait-For { Get-Watchers | Where-Object { $_.Parent -eq $p.Id } | Select-Object -First 1 } 30
    $up = Wait-For { (Count-InLog "engine: start Normal") -gt $starts } 60
    if (-not $w -or -not $up) { throw "the app ($label) didn't come up with its watcher (watcher: $([bool]$w), engine started: $([bool]$up))" }
    Say "Its watcher: pid $($w.Id): $($w.Line)"
    # The shell's windows come up after the engine.
    Start-Sleep -Seconds 3
    @{ App = $p.Id; Watcher = $w.Id }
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

function Invoke-Button($win, [string]$name) {
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($win.Handle)
    $cond = New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::NameProperty), $name
    $b = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
    if (-not $b) { throw "no '$name' in the window" }
    $p = $null
    if ($b.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$p)) { $p.Invoke(); return }
    if ($b.TryGetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern, [ref]$p)) { $p.Expand(); return }
    if ($b.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$p)) { $p.Toggle(); return }
    throw "'$name' can't be pressed through UI Automation"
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
    Say "Outputs: $(@(Get-Outputs | ForEach-Object { "$($_.Name) active=$($_.Active)" }) -join '; ')"

    # 1. A kill: started again.
    $first = Start-Watched "the run"
    Check "the watcher is a child of the app" ((Get-Watchers | Where-Object { $_.Id -eq $first.Watcher }).Parent -eq $first.App) "watcher $($first.Watcher), app $($first.App)"
    $before = Get-DefaultOutput
    Stop-Process -Id $first.App -Force
    Say "Killed the app (pid $($first.App))"
    $again = Wait-For { Get-Apps | Where-Object { $_.Line -like '* --restarted *' } | Select-Object -First 1 } 20
    Check "after a kill the watcher starts the app again" ([bool]$again) $(if ($again) { "pid $($again.Id): $($again.Line)" } else { "no copy with --restarted within 20 s" })
    if ($again) {
        Check "the copy started again is the watcher's child and starts in the tray" (($again.Parent -eq $first.Watcher) -and ($again.Line -like '* --startup *')) $again.Line
        $crashStart = Wait-For { (Count-InLog "engine: start AfterCrash") -gt 0 } 60
        Check "it starts as a copy after a crash" ([bool]$crashStart) "engine: start AfterCrash in the log"
        Check "the same watcher watches it" ([bool](Get-Watchers | Where-Object { $_.Id -eq $first.Watcher })) "watcher $($first.Watcher)"
        Start-Sleep -Seconds 3

        # 2. Again within a minute: the watcher gives up.
        Stop-Process -Id $again.Id -Force
        Say "Killed the copy started again (pid $($again.Id)), within a minute of its start"
        $win = Wait-For { Find-Window $first.Watcher } 30
        Check "a second kill within a minute brings the watcher's window" ([bool]$win) $(if ($win) { "'$($win.Title)'" } else { "no window within 30 s" })
        $third = @(Get-Apps)
        Check "and starts nothing" ($third.Count -eq 0) "copies of the app: $($third.Count)"
        $rec = Read-Record
        Check "the record says the next start begins on this PC" ([bool]($rec -and $rec.gave_up)) "$(if ($rec) { $rec | ConvertTo-Json -Compress } else { 'no record' })"
        if ($rec) { $rec | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $Out "record-after-give-up.json") -Encoding UTF8 }
        $gave = [regex]::Match((Read-Log), 'gave the sound back: (.*)')
        Note "the watcher said: gave the sound back: $($gave.Groups[1].Value.Trim())"
        $after = Get-DefaultOutput
        if ($before -and $before.Ours) {
            Check "Windows is on the PC's own output after the give-up" ([bool]($after -and -not $after.Ours)) "before: $($before.Name); after: $(if ($after) { $after.Name } else { 'none' })"
        } else {
            Note "Windows' output before the give-up wasn't the app's ($(if ($before) { $before.Name } else { 'no output' })): moving it off the app's output isn't shown on this runner"
        }
        if ($win) {
            Check "its title" ($win.Title -eq "Stream To Speaker stopped") "'$($win.Title)'"
            $texts = Get-Texts $win
            Set-Content -LiteralPath (Join-Path $Out "window-texts.txt") -Value $texts -Encoding UTF8
            Check "it says what happened" ($texts -contains "Stream To Speaker stopped because of an error.") ($texts -join " | ")
            Check "it says where the sound is" ([bool]($texts | Where-Object { $_ -like "This PC*sound*" })) ($texts -join " | ")
            Check "it offers to start it again, and to close" (($texts -contains "Start it again") -and ($texts -contains "Close")) ($texts -join " | ")
            Save-Picture $win "window"
            try {
                Invoke-Button $win "Show details"
                Start-Sleep -Seconds 1
                $open = Find-Window $first.Watcher
                if ($open) { Save-Picture $open "window-details" }
                $details = Get-Texts $open
                Check "its details name the ends it saw" ([bool]($details | Where-Object { $_ -like "*Exit code*" })) ($details -join " | ")
            } catch {
                Check "its details open" $false "$_"
            }

            # 3. Start it again: a person's start, on this PC.
            $givenUp = Count-InLog "engine: start AfterGivingUp"
            Invoke-Button (Find-Window $first.Watcher) "Start it again"
            $fresh = Wait-For { Get-Apps | Select-Object -First 1 } 20
            Check "Start it again starts the app as a person does" ([bool]($fresh -and $fresh.Line -notlike '* --startup*' -and $fresh.Line -notlike '* --restarted *')) $(if ($fresh) { $fresh.Line } else { "nothing started" })
            $onPc = Wait-For { (Count-InLog "engine: start AfterGivingUp") -gt $givenUp } 60
            Check "that start begins on this PC" ([bool]$onPc) "engine: start AfterGivingUp in the log"
            $gone = Wait-For { -not (Test-Path -LiteralPath $Record) } 20
            Check "and the record goes once it has" ([bool]$gone) $Record
            $oldWatcher = Wait-For { -not (Get-Watchers | Where-Object { $_.Id -eq $first.Watcher }) } 10
            Check "the watcher that gave up ends" ([bool]$oldWatcher) "watcher $($first.Watcher)"
            $freshWatcher = Wait-For { Get-Watchers | Where-Object { $fresh -and $_.Parent -eq $fresh.Id } | Select-Object -First 1 } 20
            Check "the new copy has a watcher of its own" ([bool]$freshWatcher) $(if ($freshWatcher) { "pid $($freshWatcher.Id)" } else { "none" })
        }
    }
    Stop-All

    # 4. The app and its watcher ended in the same moment.
    $both = Start-Watched "the kill of both"
    Stop-Process -Id $both.App, $both.Watcher -Force
    Say "Killed the app (pid $($both.App)) and its watcher (pid $($both.Watcher)) together"
    Start-Sleep -Seconds 8
    $left = @(Get-Copies)
    Check "a kill of the app and its watcher together leaves nothing running" ($left.Count -eq 0) "$(@($left | ForEach-Object { "$($_.Id): $($_.Line)" }) -join '; ')"
    Stop-All

    # 5. An announced end, then a kill: nothing is started.
    $told = Start-Watched "the announced end"
    $session = [WatcherRig.Native]::Of([uint32]$told.App) | Where-Object { $_.Class -eq "StreamToSpeakerSession" } | Select-Object -First 1
    if ($session) {
        [WatcherRig.Native]::EndSession($session.Handle)
        Start-Sleep -Seconds 2
        Stop-Process -Id $told.App -Force -ErrorAction SilentlyContinue
        Say "Told the app the session ends, then killed it (pid $($told.App))"
        $ended = Wait-For { -not (Get-Watchers | Where-Object { $_.Id -eq $told.Watcher }) } 15
        Check "after an announced end the watcher ends" ([bool]$ended) "watcher $($told.Watcher)"
        Start-Sleep -Seconds 4
        $left = @(Get-Apps)
        Check "and nothing is started" ($left.Count -eq 0) "copies of the app: $($left.Count)"
    } else {
        Check "the app has its window for sign-out and shutdown" $false "no StreamToSpeakerSession window in pid $($told.App)"
    }
} catch {
    $failedEarly = "$_"
    Say "The check stopped: $failedEarly"
} finally {
    Stop-All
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
