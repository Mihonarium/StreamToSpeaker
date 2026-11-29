using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;

// Read only visible controls in the wizard belonging to this Setup process.
public sealed class InstallerFinishedPage {
    private delegate bool EnumProc(IntPtr window, IntPtr unused);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string type, string title);
    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
    [DllImport("user32.dll")]
    private static extern bool EnumChildWindows(IntPtr window, EnumProc visit, IntPtr unused);
    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")]
    private static extern bool IsWindowEnabled(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassName(IntPtr window, StringBuilder name, int length);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessageTimeout(IntPtr window, uint message, IntPtr length,
        [Out] StringBuilder text, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll")]
    private static extern bool PostMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);

    public readonly List<string> Captions = new List<string>();
    private IntPtr finish;
    public bool HasFinish { get { return finish != IntPtr.Zero; } }
    public bool ClickFinish() { return HasFinish && PostMessage(finish, 0x00F5, IntPtr.Zero, IntPtr.Zero); } // BM_CLICK

    public static InstallerFinishedPage Read(uint processId, int milliseconds) {
        var page = new InstallerFinishedPage();
        var timer = Stopwatch.StartNew();
        var wizard = IntPtr.Zero;
        while (timer.ElapsedMilliseconds < milliseconds) {
            wizard = FindWindowEx(IntPtr.Zero, wizard, "TWizardForm", null);
            if (wizard == IntPtr.Zero) break;
            uint owner;
            GetWindowThreadProcessId(wizard, out owner);
            if (owner != processId || !IsWindowVisible(wizard)) continue;
            EnumChildWindows(wizard, (window, unused) => {
                var left = milliseconds - timer.ElapsedMilliseconds;
                if (left <= 0) return false;
                if (!IsWindowVisible(window)) return true;
                var text = new StringBuilder(4096);
                IntPtr count;
                // WM_GETTEXT also reads controls owned by another process.
                if (SendMessageTimeout(window, 0x000D, (IntPtr)text.Capacity, text, 2,
                    (uint)Math.Min(200, left), out count) == IntPtr.Zero || count == IntPtr.Zero) return true;
                var caption = text.ToString();
                page.Captions.Add(caption);
                if (caption.Replace("&", "") == "Finish" && IsWindowEnabled(window)) {
                    var type = new StringBuilder(100);
                    GetClassName(window, type, type.Capacity);
                    if (type.ToString() == "TNewButton") page.finish = window;
                }
                return true;
            }, IntPtr.Zero);
            break;
        }
        return page;
    }
}
