//! Task-owned Windows input. Messages are addressed to the checked HWND, never
//! injected into the system input queue where a focus change could retarget them.
#[cfg(test)]
mod tests;
use anyhow::{anyhow, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    mem::size_of,
    path::{Path, PathBuf},
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HWND, POINT, RECT},
    Graphics::{
        Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
        Gdi::{
            GetMonitorInfoW, MonitorFromWindow, ScreenToClient, MONITORINFO, MONITOR_DEFAULTTONULL,
        },
    },
    System::Threading::{
        GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

pub(crate) fn schema() -> Value {
    json!({"type":"object","required":["screenshot_id","action","x","y"],"additionalProperties":false,"properties":{
        "screenshot_id":{"type":"string"},
        "action":{"type":"string","enum":["click","double_click","drag","text","key"]},
        "x":{"type":"integer"},"y":{"type":"integer"},
        "to_x":{"type":"integer","description":"Drag destination X"},"to_y":{"type":"integer","description":"Drag destination Y"},
        "text":{"type":"string","minLength":1,"maxLength":4096},
        "key":{"type":"string","enum":["Enter","Escape","Tab","Backspace","Delete","Home","End","Left","Up","Right","Down"]}
    }})
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Click {
        x: i32,
        y: i32,
    },
    DoubleClick {
        x: i32,
        y: i32,
    },
    Drag {
        x: i32,
        y: i32,
        to_x: i32,
        to_y: i32,
    },
    Text {
        x: i32,
        y: i32,
        text: String,
    },
    Key {
        x: i32,
        y: i32,
        key: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Window {
    root: usize,
    pid: u32,
    process_started: u64,
    focus: usize,
    rect: [i32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
pub(crate) struct WindowTarget {
    root: usize,
    pid: u32,
    process_started: u64,
}

struct Observation {
    id: Option<uuid::Uuid>,
    path: PathBuf,
    digest: [u8; 32],
    window: Window,
    origin: (i32, i32),
    size: (u32, u32),
}

/// Input refused before any message reached the window, so its state is no
/// less certain than before. `screenshot` means the authorizing observation is
/// missing, stale or unread; otherwise the call's own arguments were invalid.
#[derive(Debug)]
pub(crate) struct InputNotSent {
    pub(crate) screenshot: bool,
    reason: String,
}

impl std::fmt::Display for InputNotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for InputNotSent {}

fn not_sent(reason: impl Into<String>) -> anyhow::Error {
    InputNotSent { screenshot: false, reason: reason.into() }.into()
}

/// Screenshots captured since the last delivered input all show the same UI
/// state, so any of them that has been read may authorize the next input.
const OBSERVATION_LIMIT: usize = 8;

pub(crate) struct WindowGuard {
    executable: &'static str,
    observations: Mutex<Vec<Observation>>,
    first_capture: AtomicBool,
    pub(crate) target: OnceLock<WindowTarget>,
}

fn process_info(pid: u32) -> Option<(String, u64)> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut path = vec![0u16; 32768];
        let mut len = path.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len);
        let (mut start, mut end, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let timed = GetProcessTimes(process, &mut start, &mut end, &mut kernel, &mut user);
        CloseHandle(process);
        if ok == 0 || timed == 0 {
            return None;
        }
        Some((
            Path::new(&String::from_utf16_lossy(&path[..len as usize]))
                .file_name()?
                .to_string_lossy()
                .into_owned(),
            (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime),
        ))
    }
}

struct Candidates {
    executable: &'static str,
    windows: Vec<WindowTarget>,
    unknown_cloak: bool,
}

impl Candidates {
    fn select(&self, saved: Option<&WindowTarget>) -> Result<WindowTarget> {
        if let Some(saved) = saved {
            return self.windows.iter().find(|window| *window == saved).copied()
                .context("上轮确认的 Arco 窗口已关闭或不可用");
        }
        ensure!(!self.unknown_cloak || self.windows.is_empty(), "另一个匹配窗口的可见状态未知，无法唯一确定目标");
        let [target] = self.windows.as_slice() else {
            anyhow::bail!("找到 {} 个可见的 {} 窗口，无法唯一确定目标", self.windows.len(), self.executable);
        };
        Ok(*target)
    }
}

unsafe extern "system" fn collect_candidate(hwnd: HWND, data: isize) -> i32 {
    let candidates = unsafe { &mut *(data as *mut Candidates) };
    unsafe {
        if IsWindowVisible(hwnd) == 0
            || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) != 0
        {
            return 1;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if let Some((_, process_started)) =
            process_info(pid).filter(|(name, _)| candidates.executable.eq_ignore_ascii_case(name))
        {
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            ) != 0
            {
                candidates.unknown_cloak = true;
                return 1;
            }
            if cloaked == 0 {
                candidates.windows.push(WindowTarget {
                    root: hwnd as usize,
                    pid,
                    process_started,
                });
            }
        }
    }
    1
}

impl WindowGuard {
    pub(crate) fn new(executable: &'static str) -> Self {
        Self {
            executable,
            observations: Mutex::new(Vec::new()),
            first_capture: AtomicBool::new(true),
            target: OnceLock::new(),
        }
    }

    pub(crate) fn bind_window(&self, target: WindowTarget, allow_handoff: bool) -> Result<()> {
        self.target.set(target).map_err(|_| anyhow!("本轮已指定恢复窗口"))?;
        self.first_capture.store(allow_handoff, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn remember(
        &self,
        window: Window,
        origin: (i32, i32),
        size: (u32, u32),
        path: PathBuf,
        bytes: &[u8],
    ) -> Result<()> {
        let captured = WindowTarget {
            root: window.root,
            pid: window.pid,
            process_started: window.process_started,
        };
        ensure!(*self.target.get_or_init(|| captured) == captured, "当前 Arco 窗口与已确认的窗口不同");
        let mut observations = self.observations.lock().unwrap();
        if observations.len() == OBSERVATION_LIMIT {
            observations.remove(0);
        }
        observations.push(Observation {
            id: None,
            path,
            digest: Sha256::digest(bytes).into(),
            window,
            origin,
            size,
        });
        Ok(())
    }

    // Only the read result containing these exact PNG bytes can reveal the token.
    pub(super) fn read_image(&self, path: &Path, bytes: &[u8]) -> Result<Option<String>> {
        let mut observations = self.observations.lock().unwrap();
        let Some(shot) = observations.iter_mut().rev().find(|shot| shot.path == path) else {
            return Ok(None);
        };
        shot.id = None;
        ensure!(
            shot.digest == <[u8; 32]>::from(Sha256::digest(bytes)),
            "截图文件在读取前已改变"
        );
        let id = uuid::Uuid::new_v4();
        shot.id = Some(id);
        Ok(Some(id.to_string()))
    }

    pub(super) async fn begin_capture(&self) -> Result<Window> {
        let first = self.first_capture.swap(false, Ordering::Relaxed);
        let initial = self.foreground();
        if !first || initial.is_ok() {
            return initial;
        }
        // Only hand off from the desktop client that submitted the task. Later
        // screenshots and all input must never reacquire focus after the user leaves.
        let (root, pid) = unsafe {
            let chat = GetForegroundWindow();
            let mut chat_pid = 0;
            GetWindowThreadProcessId(chat, &mut chat_pid);
            let desktop_pid = std::env::var("HEART_PORTAL_DESKTOP_PID")
                .ok()
                .and_then(|id| id.parse().ok());
            if chat_pid == 0 || Some(chat_pid) != desktop_pid {
                return initial;
            }
            let mut candidates = Candidates {
                executable: self.executable,
                windows: Vec::new(),
                unknown_cloak: false,
            };
            ensure!(
                EnumWindows(Some(collect_candidate), &mut candidates as *mut _ as isize) != 0,
                "无法枚举桌面窗口"
            );
            let WindowTarget { root, pid, process_started } = candidates.select(self.target.get())?;
            let hwnd = root as HWND;
            // The foreground desktop grants only its own supervised worker permission.
            // Windows may still decline activation, e.g. after newer user input.
            let message = RegisterWindowMessageW(windows_sys::w!("PortalDesktop.GuardedCapture.1"));
            ensure!(message != 0, "无法请求前台授权");
            // Console workers may not have initialized a Win32 message queue yet.
            PeekMessageW(&mut MSG::default(), ptr::null_mut(), 0, 0, PM_NOREMOVE);
            let mut allowed = 0;
            let delivered = SendMessageTimeoutW(
                chat,
                message,
                std::process::id() as usize,
                0,
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                500,
                &mut allowed,
            );
            ensure!(delivered != 0, "客户端未响应前台授权请求");
            ensure!(allowed == 1, "Windows 未允许客户端移交前台权限");
            let mut current_pid = 0;
            ensure!(
                GetForegroundWindow() == chat
                    && GetWindowThreadProcessId(hwnd, &mut current_pid) != 0
                    && current_pid == pid
                    && process_info(pid).is_some_and(|(_, started)| started == process_started)
                    && IsWindowVisible(hwnd) != 0
                    && GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_DISABLED == 0,
                "切换前窗口已变化或目标不可用"
            );
            ensure!(
                SetForegroundWindow(hwnd) != 0,
                "Windows 未允许将目标窗口切到前台"
            );
            if IsIconic(hwnd) != 0 {
                ensure!(ShowWindowAsync(hwnd, SW_RESTORE) != 0, "无法还原目标窗口");
            }
            (root, pid)
        };
        // Activation in another GUI thread can finish after SetForegroundWindow returns.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            if let Ok(window) = self.foreground() {
                if window.root == root
                    && window.pid == pid
                    && unsafe { IsIconic(root as HWND) } == 0
                {
                    return Ok(window);
                }
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "切换后未能核实目标窗口处于前台"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(super) fn foreground(&self) -> Result<Window> {
        unsafe {
            let hwnd = GetForegroundWindow();
            let mut pid = 0;
            let tid = GetWindowThreadProcessId(hwnd, &mut pid);
            ensure!(!hwnd.is_null() && tid != 0, "无法识别前台窗口");
            let (name, process_started) = process_info(pid).context("无法读取前台进程名")?;
            ensure!(
                self.executable.eq_ignore_ascii_case(&name),
                "当前前台进程：{name}"
            );
            if let Some(target) = self.target.get() {
                ensure!(
                    target.root == hwnd as usize && target.pid == pid && target.process_started == process_started,
                    "当前 Arco 窗口与已确认的窗口不同"
                );
            }
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let mut rect = RECT::default();
            ensure!(
                GetGUIThreadInfo(tid, &mut gui) != 0
                    && gui.hwndActive == hwnd
                    && GetWindowRect(hwnd, &mut rect) != 0
                    && GetForegroundWindow() == hwnd,
                "前台窗口已变化"
            );
            Ok(Window {
                root: hwnd as usize,
                pid,
                process_started,
                focus: gui.hwndFocus as usize,
                rect: [rect.left, rect.top, rect.right, rect.bottom],
            })
        }
    }

    pub(super) fn input(&self, args: Value) -> Result<()> {
        let mut observations = self.observations.lock().unwrap();
        let requested = args["screenshot_id"].as_str().and_then(|s| uuid::Uuid::parse_str(s).ok());
        let Some(shot) = observations.iter().find(|shot| shot.id.is_some() && shot.id == requested) else {
            let reason = if observations.iter().any(|shot| shot.id.is_some()) {
                "截图标识无效：只能使用上一次输入之后截取、并用 portal_file_read 查看过的截图"
            } else {
                "当前没有可用的截图：上一次输入之后还没有截取并用 portal_file_read 查看过截图"
            };
            return Err(InputNotSent { screenshot: true, reason: reason.into() }.into());
        };
        let result = self.deliver(shot, args);
        // A refusal before any message keeps these observations valid for a corrected call.
        if !result.as_ref().err().is_some_and(|error| error.is::<InputNotSent>()) {
            observations.clear();
        }
        result
    }

    fn deliver(&self, shot: &Observation, args: Value) -> Result<()> {
        let action: Action = serde_json::from_value(args).map_err(|error| not_sent(format!("输入参数不能确认：{error}")))?;
        ensure!(
            self.foreground()? == shot.window,
            "截图后目标窗口、位置或键盘焦点已变化"
        );
        match action {
            Action::Text { x, y, text } => {
                shot.confirm_focus(x, y)?;
                if text.is_empty() || text.encode_utf16().count() > 4096 {
                    return Err(not_sent("无效的文本长度"));
                }
                for unit in text
                    .replace("\r\n", "\n")
                    .replace('\n', "\r")
                    .encode_utf16()
                {
                    shot.window.keyboard(WM_CHAR, unit as usize, 1)?;
                }
            }
            Action::Key { x, y, key } => {
                shot.confirm_focus(x, y)?;
                let code = match key.as_str() {
                    "Backspace" => 8,
                    "Tab" => 9,
                    "Enter" => 13,
                    "Escape" => 27,
                    "End" => 35,
                    "Home" => 36,
                    "Left" => 37,
                    "Up" => 38,
                    "Right" => 39,
                    "Down" => 40,
                    "Delete" => 46,
                    _ => return Err(not_sent(format!("无法确认按键 {key}"))),
                };
                shot.window.keyboard(WM_KEYDOWN, code, 1)?;
                // Direct HWND messages do not pass through TranslateMessage.
                if matches!(code, 8 | 13) {
                    shot.window.keyboard(WM_CHAR, code, 1)?;
                }
                shot.window
                    .keyboard(WM_KEYUP, code, 0xc0000001u32 as isize)?;
            }
            Action::Click { x, y } | Action::DoubleClick { x, y } => {
                let (hwnd, point) = shot.hit(x, y)?;
                send(hwnd, WM_LBUTTONDOWN, 1, point)?;
                shot.release(hwnd, x, y, point)?;
                if matches!(action, Action::DoubleClick { .. }) {
                    ensure!(shot.hit(x, y).ok() == Some((hwnd, point)), "双击期间目标发生了变化");
                    send(hwnd, WM_LBUTTONDBLCLK, 1, point)?;
                    shot.release(hwnd, x, y, point)?;
                }
            }
            Action::Drag { x, y, to_x, to_y } => {
                let (hwnd, start) = shot.hit(x, y)?;
                shot.hit(to_x, to_y)?;
                // Preflight every position we will send, before pressing the button.
                let dx = i64::from(to_x) - i64::from(x);
                let dy = i64::from(to_y) - i64::from(y);
                let steps = dx.abs().max(dy.abs()).clamp(1, 32);
                let points: Vec<_> = (1..=steps)
                    .map(|i| {
                        (
                            (i64::from(x) + dx * i / steps) as i32,
                            (i64::from(y) + dy * i / steps) as i32,
                        )
                    })
                    .collect();
                for &(px, py) in &points {
                    if shot.hit(px, py)?.0 != hwnd {
                        return Err(not_sent("拖动路径离开目标控件"));
                    }
                }
                send(hwnd, WM_LBUTTONDOWN, 1, start)?;
                let drag = || -> Result<()> {
                    let mut last = start;
                    for (px, py) in points {
                        // The button is already down: any failure from here is a state change.
                        let (hit, point) = shot.hit(px, py).map_err(|error| anyhow!("拖动期间目标控件发生了变化：{error}"))?;
                        ensure!(hit == hwnd, "拖动期间目标控件发生了变化");
                        send(hwnd, WM_MOUSEMOVE, 1, point)?;
                        last = point;
                    }
                    shot.release(hwnd, to_x, to_y, last)
                };
                if let Err(error) = drag() {
                    let _ = send(hwnd, WM_CANCELMODE, 0, 0);
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

impl Window {
    pub(super) fn monitor_bounds(&self) -> Result<RECT> {
        unsafe {
            let prior = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            ensure!(!prior.is_null(), "无法确定目标显示器的物理坐标");
            let monitor = MonitorFromWindow(self.root as HWND, MONITOR_DEFAULTTONULL);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let ok = !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0;
            SetThreadDpiAwarenessContext(prior);
            ensure!(ok, "无法确定目标窗口所在的显示器");
            Ok(info.rcMonitor)
        }
    }

    fn owns(&self, hwnd: HWND) -> bool {
        unsafe {
            let mut pid = 0;
            !hwnd.is_null()
                && GetForegroundWindow() as usize == self.root
                && GetAncestor(hwnd, GA_ROOT) as usize == self.root
                && GetWindowThreadProcessId(hwnd, &mut pid) != 0
                && pid == self.pid
        }
    }

    fn keyboard(&self, msg: u32, key: usize, flags: isize) -> Result<()> {
        let hwnd = self.focus as HWND;
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            unsafe { GetGUIThreadInfo(0, &mut info) } != 0
                && info.hwndFocus == hwnd
                && self.owns(hwnd),
            "键盘焦点不属于截图中的目标控件"
        );
        send(hwnd, msg, key, flags)
    }
}

impl Observation {
    fn confirm_focus(&self, x: i32, y: i32) -> Result<()> {
        let hit = self.hit(x, y)?.0;
        let focus = self.window.focus as HWND;
        // Chromium keeps keyboard focus on the top-level HWND while its
        // transparent Chrome_RenderWidgetHostHWND child receives hit tests.
        // Focus already matched the screenshot, so a mismatch is the caller's point.
        if hit != focus && unsafe { IsChild(focus, hit) } == 0 {
            return Err(not_sent("截图中的位置不是当前键盘焦点控件"));
        }
        Ok(())
    }

    fn release(&self, hwnd: HWND, x: i32, y: i32, point: isize) -> Result<()> {
        if self.hit(x, y).ok() != Some((hwnd, point)) {
            if self.window.owns(hwnd) {
                let _ = send(hwnd, WM_CANCELMODE, 0, 0);
            }
            anyhow::bail!("松开鼠标前目标控件已变化");
        }
        send(hwnd, WM_LBUTTONUP, 0, point)
    }

    /// Coordinate mistakes are `InputNotSent`; a foreign window under the point
    /// or an unreadable DPI describes the desktop and stays a plain error.
    fn hit(&self, x: i32, y: i32) -> Result<(HWND, isize)> {
        if x < 0 || y < 0 || (x as u32) >= self.size.0 || (y as u32) >= self.size.1 {
            return Err(not_sent(format!("落点 ({x}, {y}) 不在截图内（截图尺寸 {}×{}）", self.size.0, self.size.1)));
        }
        let mut point = POINT {
            x: self.origin.0.checked_add(x).ok_or_else(|| not_sent("落点超出屏幕"))?,
            y: self.origin.1.checked_add(y).ok_or_else(|| not_sent("落点超出屏幕"))?,
        };
        unsafe {
            let hwnd = WindowFromPhysicalPoint(point);
            ensure!(
                self.window.owns(hwnd),
                "落点 ({}, {}) 不属于截图中的目标窗口",
                point.x,
                point.y
            );
            // WM_MOUSE* coordinates use the receiver's logical client pixels.
            let old = SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd));
            ensure!(!old.is_null(), "无法确认目标窗口的 DPI");
            let mut client = RECT::default();
            let ok = PhysicalToLogicalPointForPerMonitorDPI(hwnd, &mut point) != 0
                && ScreenToClient(hwnd, &mut point) != 0
                && GetClientRect(hwnd, &mut client) != 0;
            SetThreadDpiAwarenessContext(old);
            ensure!(ok, "无法换算落点在目标控件中的坐标");
            if point.x < 0 || point.y < 0 || point.x >= client.right || point.y >= client.bottom {
                return Err(not_sent("落点不在目标控件客户区（例如标题栏或边框）"));
            }
            let x = i16::try_from(point.x).map_err(|_| not_sent("落点超出窗口消息范围"))?;
            let y = i16::try_from(point.y).map_err(|_| not_sent("落点超出窗口消息范围"))?;
            Ok((hwnd, isize::from(x) | (isize::from(y) << 16)))
        }
    }
}

fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<()> {
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            500,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(anyhow!(
            "无法确认目标控件收到输入：{}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}
