using System;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading.Tasks;
using System.Windows.Forms;

// Run as portal-desktop.exe (foreground parent) and as a separate test target.
class WindowHandoff : Form {
    [DllImport("user32", CharSet=CharSet.Unicode)] static extern uint RegisterWindowMessage(string name);
    [DllImport("user32", SetLastError=true)] static extern bool AllowSetForegroundWindow(uint pid);
    static readonly uint handoff = RegisterWindowMessage("PortalDesktop.GuardedCapture.1");
    int managedPid;
    protected override void WndProc(ref Message m) {
        if (m.Msg == handoff) {
            bool granted = managedPid != 0 && m.WParam.ToInt64() == managedPid && GetForegroundWindow() == Handle
                && AllowSetForegroundWindow((uint)managedPid);
            if (!granted) Console.WriteLine("Foreground permission declined, Win32=" + Marshal.GetLastWin32Error());
            m.Result = granted ? new IntPtr(1) : IntPtr.Zero;
            return;
        }
        base.WndProc(ref m);
    }
    [DllImport("user32")] static extern bool SetProcessDpiAwarenessContext(IntPtr context);
    [DllImport("user32")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32")] static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32")] static extern bool LockSetForegroundWindow(uint command);
    [DllImport("user32")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, IntPtr pid);
    [DllImport("kernel32")] static extern uint GetCurrentThreadId();
    [DllImport("user32")] static extern bool AttachThreadInput(uint a, uint b, bool attach);
    [DllImport("user32")] static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
    static readonly Color pattern = Color.FromArgb(37, 174, 81);

    static async Task Wait(Func<bool> ready) {
        var clock = Stopwatch.StartNew();
        while (!ready()) {
            if (clock.ElapsedMilliseconds > 15000) throw new TimeoutException();
            await Task.Delay(25);
        }
    }

    static ProcessStartInfo Hidden(string exe, string args) {
        return new ProcessStartInfo(exe, args) { UseShellExecute = false, CreateNoWindow = true };
    }

    static async Task FocusFixture(Form form) {
        uint from = GetCurrentThreadId(), to = GetWindowThreadProcessId(GetForegroundWindow(), IntPtr.Zero);
        bool attached = from != to && AttachThreadInput(from, to, true);
        try { SetForegroundWindow(form.Handle); form.Activate(); }
        finally { if (attached) AttachThreadInput(from, to, false); }
        await Wait(() => GetForegroundWindow() == form.Handle);
    }

    static async Task RunCase(WindowHandoff chat, string worker, string mode) {
        using (var target = mode == "missing" ? null : Process.Start(Hidden("portal-handoff-target.exe",
                "target " + mode + " " + chat.Handle.ToInt64()))) {
            try {
                if (target != null) await Wait(() => File.Exists("ready-" + mode));
                // Set up the initial condition only. The production worker performs the handoff.
                await FocusFixture(chat);
                // Model the user submitting a task in this foreground window. Attaching
                // input queues for setup alone need not give it the last input event.
                keybd_event((byte)Keys.F24, 0, 0, UIntPtr.Zero);
                keybd_event((byte)Keys.F24, 0, 2, UIntPtr.Zero);
                await Task.Yield();
                if (mode == "denied" && !LockSetForegroundWindow(1)) throw new Exception("Cannot lock fixture foreground");
                var start = Hidden(worker, "--exact tools::window_input::tests::job_handoff --ignored --nocapture");
                start.EnvironmentVariables["PORTAL_TEST_HANDOFF_CASE"] = mode;
                start.EnvironmentVariables["HEART_PORTAL_DESKTOP_PID"] = Process.GetCurrentProcess().Id.ToString();
                start.RedirectStandardError = true;
                using (var test = Process.Start(start)) {
                    chat.managedPid = test.Id;
                    File.WriteAllText("managed-" + mode, "");
                    var errors = test.StandardError.ReadToEndAsync();
                    await Wait(() => test.HasExited);
                    if (test.ExitCode != 0) throw new Exception(mode + " worker exited " + test.ExitCode + " " + await errors);
                }
                if (mode == "unique" || mode == "minimized") {
                    var point = File.ReadAllText("point-" + mode).Split(',');
                    using (var png = new Bitmap(mode + ".png")) {
                        if (png.GetPixel(int.Parse(point[0]), int.Parse(point[1])).ToArgb() != pattern.ToArgb())
                            throw new Exception("Captured pixels do not belong to the target");
                    }
                }
                if (GetForegroundWindow() != chat.Handle) throw new Exception("Unexpected final foreground");
                Console.WriteLine("PASS job handoff " + mode);
            } finally {
                chat.managedPid = 0;
                if (mode == "denied") LockSetForegroundWindow(2);
                if (target != null && !target.HasExited) { target.Kill(); target.WaitForExit(); }
            }
        }
    }

    [STAThread] static int Main(string[] args) {
        SetProcessDpiAwarenessContext(new IntPtr(-4));
        using (var form = new WindowHandoff { Text = "Job handoff fixture", BackColor = args[0] == "target" ? pattern : Color.DarkBlue,
                StartPosition = FormStartPosition.CenterScreen }) {
            int exitCode = 0;
            form.Shown += async delegate {
                try {
                    if (args[0] == "broker" || args[0] == "interrupt") {
                        if (args[0] == "broker") {
                            while (!File.Exists("resume-request")) await Task.Delay(25);
                            form.managedPid = int.Parse(File.ReadAllText("resume-request"));
                        }
                        await FocusFixture(form);
                        if (args[0] == "broker") {
                            keybd_event((byte)Keys.F24, 0, 0, UIntPtr.Zero);
                            keybd_event((byte)Keys.F24, 0, 2, UIntPtr.Zero);
                        }
                        File.WriteAllText(args[0] + "-foreground", "");
                        return;
                    }
                    if (args[0] == "target") {
                        var mode = args[1];
                        foreach (var screen in Screen.AllScreens) {
                            if (screen.Primary) continue;
                            form.Location = new Point(screen.WorkingArea.Left + 64, screen.WorkingArea.Top + 64);
                            break;
                        }
                        if (mode == "ambiguous") new Form { Text = "Second target" }.Show(form);
                        if (mode == "minimized") form.WindowState = FormWindowState.Minimized;
                        form.MouseClick += delegate(object sender, MouseEventArgs e) {
                            if (e.Button == MouseButtons.Left && e.Location == new Point(32, 32))
                                File.WriteAllText("clicked-" + mode, "");
                        };
                        if (args.Length > 3 && args[3] == "give-chat-focus")
                            SetForegroundWindow(new IntPtr(long.Parse(args[2])));
                        File.WriteAllText("ready-" + mode, "");
                        if (mode == "unique" || mode == "minimized") {
                            await Wait(() => File.Exists("captured-" + mode));
                            if (GetForegroundWindow() != form.Handle) throw new Exception("Target never received focus");
                            var point = form.PointToScreen(new Point(32, 32));
                            var monitor = Screen.FromHandle(form.Handle).Bounds;
                            File.WriteAllText("point-" + mode + ".tmp", (point.X - monitor.Left) + "," + (point.Y - monitor.Top));
                            File.Move("point-" + mode + ".tmp", "point-" + mode);
                            await Wait(() => File.Exists("return-" + mode));
                            if (mode == "unique") {
                                using (var second = new Form { Text = "Second target window" }) {
                                    second.Show();
                                    await FocusFixture(second);
                                    File.WriteAllText("second-foreground", "");
                                    await Wait(() => File.Exists("second-refused"));
                                    var chat = new IntPtr(long.Parse(args[2]));
                                    SetForegroundWindow(chat);
                                    await Wait(() => GetForegroundWindow() == chat);
                                }
                                File.WriteAllText("chat-restored", "");
                            } else SetForegroundWindow(new IntPtr(long.Parse(args[2])));
                        }
                        return;
                    }
                    foreach (string mode in new[] { "unique", "minimized", "missing", "ambiguous", "denied" })
                        await RunCase(form, args[0], mode);
                } catch (Exception e) { Console.Error.WriteLine(e); exitCode = 1; }
                form.Close();
            };
            Application.Run(form);
            return exitCode;
        }
    }
}
