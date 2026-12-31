//! The lowest layer: single mouse and keyboard events. `RealInput` is the only place in the program that calls SendInput.
use crate::action::Action;
use crate::keys::{ALT, CTRL, SHIFT, WIN, extended};
use crate::sim::Sim;
use crate::start_menu::{self, App};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GA_ROOTOWNER, GWL_EXSTYLE, GW_OWNER, EnumWindows, GetAncestor, GetClipCursor, GetCursorPos, GetForegroundWindow, GetShellWindow,
    GetSystemMetrics, GetWindow, GetWindowLongW, GetWindowTextW, GetWindowTextLengthW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, SetForegroundWindow, ShowWindowAsync, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_RESTORE, SW_SHOWNORMAL, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WindowFromPoint,
};
use windows::Win32::UI::Shell::{ASSOCF_IS_PROTOCOL, ASSOCSTR_EXECUTABLE, AssocQueryStringW, ShellExecuteW};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::core::{BOOL, HSTRING, PWSTR, w};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppTarget {
    Window(u64),
    Registered(App),
    DefaultBrowser(String),
    Unknown,
    /// Only the simulator and record-only input use the old Start-menu keystrokes.
    Simulated,
}

/// The pointer here is the user's own one. Every call returns false when Windows refused the event (for example the target window runs as administrator).
pub trait InputSink: Send {
    fn cursor(&self) -> (i32, i32);
    fn cursor_locked(&self) -> bool { false }
    fn move_to(&mut self, x: i32, y: i32) -> bool;
    fn button(&mut self, b: Button, down: bool) -> bool;
    fn key(&mut self, vk: u16, down: bool) -> bool;
    fn unicode(&mut self, unit: u16) -> bool;
    fn wheel(&mut self, delta: i32) -> bool;
    /// Identity of the window that would receive keys now.
    fn foreground(&self) -> u64;
    /// Let go of everything still held down, except these.
    fn release_but(&mut self, keys: &[u16], button: Option<Button>);
    /// The window in front runs as administrator and we do not: Windows would drop our input without any error.
    fn out_of_reach(&self) -> bool {
        false
    }
    /// The same for the window under a point: a click goes there, whichever window is in front.
    fn out_of_reach_at(&self, _x: i32, _y: i32) -> bool {
        self.out_of_reach()
    }
    /// The user physically holds ctrl, alt, shift or win. What we hold down ourselves does not count.
    fn modifiers_held(&self) -> bool {
        false
    }
    /// The user is pressing a mouse button, for example dragging something.
    fn buttons_held(&self) -> bool {
        false
    }
    /// Called after a whole action went through.
    fn finished(&mut self, _a: &Action) {}
    /// The start menu or its search is open and has the keyboard.
    fn start_menu_open(&self) -> bool {
        false
    }
    fn app_target(&self, _name: &str) -> AppTarget { AppTarget::Simulated }
    fn open_target(&mut self, _target: &AppTarget) -> bool { false }
    fn target_in_front(&self, _target: &AppTarget) -> bool { false }
}

/// Lower-case path of the program that owns a window, or "".
fn program_of(w: HWND) -> String {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(w, Some(&mut pid));
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let (mut buf, mut n) = ([0u16; 260], 260u32);
        let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(p);
        if ok { String::from_utf16_lossy(&buf[..n as usize]).to_lowercase() } else { String::new() }
    }
}

fn generic_browser(value: &str) -> bool {
    matches!(
        start_menu::normalized(value).as_str(),
        "browser" | "defaultbrowser" | "webbrowser" | "浏览器" | "默认浏览器" | "网页浏览器"
    )
}

unsafe extern "system" fn collect_visible_window(hwnd: HWND, data: LPARAM) -> BOOL {
    unsafe {
        if hwnd == GetShellWindow() || !IsWindowVisible(hwnd).as_bool() || GetWindowTextLengthW(hwnd) == 0 {
            return BOOL(1);
        }
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if style & WS_EX_APPWINDOW.0 == 0 && (style & WS_EX_TOOLWINDOW.0 != 0 || GetWindow(hwnd, GW_OWNER).is_ok_and(|w| !w.0.is_null())) {
            return BOOL(1);
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
        if cloaked == 0 {
            (&mut *(data.0 as *mut Vec<HWND>)).push(hwnd);
        }
    }
    BOOL(1)
}

fn visible_windows() -> Vec<HWND> {
    let mut windows = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect_visible_window), LPARAM(&mut windows as *mut _ as isize));
    }
    windows
}

fn default_browser() -> Option<String> {
    let mut path = [0u16; 1024];
    let mut n = path.len() as u32;
    unsafe { AssocQueryStringW(ASSOCF_IS_PROTOCOL, ASSOCSTR_EXECUTABLE, w!("https"), None, Some(PWSTR(path.as_mut_ptr())), &mut n) }.ok().ok()?;
    let path = String::from_utf16_lossy(path.get(..n as usize)?).trim_end_matches('\0').to_string();
    Path::new(&path).is_absolute().then_some(path)
}

fn window_app_id(hwnd: HWND) -> Option<String> {
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let id = (|| {
            let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
            let mut value = store.GetValue(&PKEY_AppUserModel_ID).ok()?;
            let id = PropVariantToStringAlloc(&value).map(|p| start_menu::take_string(p)).ok();
            let _ = PropVariantClear(&mut value);
            id.filter(|id| !id.is_empty())
        })();
        if com.is_ok() { CoUninitialize(); }
        id
    }
}

fn registered_rank(app: &App, id: Option<&str>, executable: &str) -> Option<u8> {
    if id.is_some_and(|id| app.id.eq_ignore_ascii_case(id)) { Some(0) }
    else if !executable.is_empty() && app.executable.eq_ignore_ascii_case(executable) { Some(1) }
    else { None }
}

fn window_rank(app: &App, hwnd: HWND) -> Option<u8> {
    registered_rank(app, window_app_id(hwnd).as_deref(), &program_of(hwnd))
}

fn unregistered_window(windows: Vec<HWND>, name: &str) -> Option<HWND> {
    let name = start_menu::normalized(name);
    let name = start_menu::app_name(&name);
    if name.is_empty() { return None; }
    let mut found = None;
    for hwnd in windows {
        let executable = program_of(hwnd);
        let stem = Path::new(&executable).file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if start_menu::normalized(stem) != name { continue; }
        if let Some((_, path)) = &found {
            if *path != executable { return None; }
        } else {
            found = Some((hwnd, executable));
        }
    }
    found.map(|(hwnd, _)| hwnd)
}

/// Start and its search belong to these programs in Windows 10 and 11.
pub fn real_start_menu_open() -> bool {
    let path = program_of(unsafe { GetForegroundWindow() });
    ["\\searchhost.exe", "\\startmenuexperiencehost.exe", "\\searchapp.exe"].iter().any(|e| path.ends_with(e))
}

/// The window in front runs as administrator and we do not.
pub fn real_admin_in_front() -> bool {
    !we_are_elevated() && window_elevated(unsafe { GetForegroundWindow() })
}

/// File name of the program in front, for messages to the user.
pub fn real_front_title() -> String {
    let mut t = [0u16; 256];
    let n = unsafe { GetWindowTextW(GetForegroundWindow(), &mut t) };
    String::from_utf16_lossy(&t[..n.max(0) as usize])
}

fn window_elevated(w: HWND) -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(w, Some(&mut pid)) };
    pid != 0 && process_elevated(pid)
}

/// Where the user's mouse pointer is, and which mouse buttons and modifier keys are down.
pub fn real_pointer() -> ((i32, i32), Vec<&'static str>) {
    let mut p = POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    let keys = [
        (VK_LBUTTON.0, "the left mouse button"),
        (VK_RBUTTON.0, "the right mouse button"),
        (VK_MBUTTON.0, "the middle mouse button"),
        (CTRL, "ctrl"),
        (ALT, "alt"),
        (SHIFT, "shift"),
        (WIN, "win"),
    ];
    ((p.x, p.y), keys.iter().filter(|k| unsafe { GetAsyncKeyState(k.0 as i32) } < 0).map(|k| k.1).collect())
}

/// How long neither mouse nor keyboard has been touched.
pub fn real_untouched() -> Duration {
    let mut i = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    match unsafe { GetLastInputInfo(&mut i) }.as_bool() {
        true => Duration::from_millis(unsafe { GetTickCount() }.wrapping_sub(i.dwTime).into()),
        // not known, so nobody is taken to be away
        false => Duration::ZERO,
    }
}

pub fn real_foreground() -> u64 {
    unsafe { GetForegroundWindow().0 as u64 }
}

fn token_elevated(process: HANDLE) -> windows::core::Result<bool> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let (mut e, mut n) = (TOKEN_ELEVATION::default(), 0);
        let r = GetTokenInformation(token, TokenElevation, Some((&raw mut e).cast()), size_of::<TOKEN_ELEVATION>() as u32, &mut n);
        let _ = CloseHandle(token);
        r.map(|_| e.TokenIsElevated != 0)
    }
}

pub fn we_are_elevated() -> bool {
    token_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false)
}

/// Being refused the answer is an answer too: only a more privileged process can refuse.
fn process_elevated(pid: u32) -> bool {
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return true };
        let r = token_elevated(p).unwrap_or(true);
        let _ = CloseHandle(p);
        r
    }
}

#[derive(Default)]
pub struct RealInput {
    held: Vec<u16>,
    buttons: Vec<Button>,
}

fn send(inputs: &[INPUT]) -> bool {
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) == inputs.len() as u32 }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> bool {
    let mi = MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 };
    send(&[INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } }])
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS, mark: usize) -> INPUT {
    let ki = KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: mark };
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }
}

fn pressed(vk: u16, down: bool, mark: usize) -> INPUT {
    let mut f = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    if extended(vk) {
        f |= KEYEVENTF_EXTENDEDKEY;
    }
    keyboard(vk, unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16, f, mark)
}

/// By this our own hook knows a key that was sent in the user's name and not by the executor.
pub const USERS: usize = 0x5341_5948;

/// Tell the program in front of keys that the user really pressed or let go, see `chord`.
pub fn tell(keys: &[(u16, bool)]) -> bool {
    send(&keys.iter().map(|&(vk, down)| pressed(vk, down, USERS)).collect::<Vec<_>>())
}

/// Absolute coordinates run from 0 to 65535 over the whole virtual desktop.
fn normalized(v: i32, origin: i32, size: i32) -> i32 {
    (((v - origin) as f64 + 0.5) * 65536.0 / size.max(1) as f64) as i32
}

impl InputSink for RealInput {
    fn cursor_locked(&self) -> bool {
        // A hidden cursor alone does not imply pointer lock.
        let mut clip = windows::Win32::Foundation::RECT::default();
        unsafe { GetClipCursor(&mut clip) }.is_ok() && clip.right <= clip.left + 1 && clip.bottom <= clip.top + 1
    }

    fn cursor(&self) -> (i32, i32) {
        let mut p = POINT::default();
        let _ = unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }

    fn move_to(&mut self, x: i32, y: i32) -> bool {
        let m = |i| unsafe { GetSystemMetrics(i) };
        let nx = normalized(x, m(SM_XVIRTUALSCREEN), m(SM_CXVIRTUALSCREEN));
        let ny = normalized(y, m(SM_YVIRTUALSCREEN), m(SM_CYVIRTUALSCREEN));
        if !mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, nx, ny, 0) {
            return false;
        }
        // the event travels through the input queue; never press a button before the pointer has really arrived
        let t = Instant::now();
        while self.cursor() != (x, y) {
            if t.elapsed() > Duration::from_millis(20) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    fn button(&mut self, b: Button, down: bool) -> bool {
        self.buttons.retain(|&h| h != b);
        if down {
            self.buttons.push(b);
        }
        let f = match (b, down) {
            (Button::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (Button::Left, false) => MOUSEEVENTF_LEFTUP,
            (Button::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (Button::Right, false) => MOUSEEVENTF_RIGHTUP,
            (Button::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (Button::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        };
        mouse(f, 0, 0, 0)
    }

    fn key(&mut self, vk: u16, down: bool) -> bool {
        self.held.retain(|&h| h != vk);
        if down {
            self.held.push(vk);
        }
        send(&[pressed(vk, down, 0)])
    }

    fn unicode(&mut self, unit: u16) -> bool {
        send(&[keyboard(0, unit, KEYEVENTF_UNICODE, 0), keyboard(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP, 0)])
    }

    fn wheel(&mut self, delta: i32) -> bool {
        mouse(MOUSEEVENTF_WHEEL, 0, 0, delta)
    }

    fn foreground(&self) -> u64 {
        real_foreground()
    }

    fn out_of_reach(&self) -> bool {
        real_admin_in_front()
    }

    fn out_of_reach_at(&self, x: i32, y: i32) -> bool {
        let w = unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
        !we_are_elevated() && window_elevated(w)
    }

    fn modifiers_held(&self) -> bool {
        [CTRL, ALT, SHIFT, WIN].iter().any(|k| !self.held.contains(k) && unsafe { GetAsyncKeyState(*k as i32) } < 0)
    }

    fn start_menu_open(&self) -> bool {
        real_start_menu_open()
    }

    fn app_target(&self, name: &str) -> AppTarget {
        let windows = visible_windows();
        if generic_browser(name) {
            let Some(browser) = default_browser() else { return AppTarget::Unknown };
            return windows.into_iter().find(|&hwnd| browser.eq_ignore_ascii_case(&program_of(hwnd)))
                .map_or(AppTarget::DefaultBrowser(browser), |hwnd| AppTarget::Window(hwnd.0 as u64));
        }
        if let Ok(Some(app)) = start_menu::registered_app(name) {
            return windows.into_iter().filter_map(|hwnd| window_rank(&app, hwnd).map(|rank| (rank, hwnd))).min_by_key(|(rank, _)| *rank)
                .map_or_else(|| AppTarget::Registered(app), |(_, hwnd)| AppTarget::Window(hwnd.0 as u64));
        }
        unregistered_window(windows, name).map_or(AppTarget::Unknown, |hwnd| AppTarget::Window(hwnd.0 as u64))
    }

    fn open_target(&mut self, target: &AppTarget) -> bool {
        let target = match target {
            AppTarget::Window(id) => {
                let hwnd = HWND(*id as _);
                unsafe {
                    let restoring = IsIconic(hwnd).as_bool() && ShowWindowAsync(hwnd, SW_RESTORE).as_bool();
                    return SetForegroundWindow(hwnd).as_bool() || restoring || self.target_in_front(target);
                }
            }
            AppTarget::Registered(app) => HSTRING::from(format!(r"shell:AppsFolder\{}", app.id)),
            AppTarget::DefaultBrowser(path) => HSTRING::from(path),
            AppTarget::Unknown | AppTarget::Simulated => return false,
        };
        unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let opened = ShellExecuteW(None, w!("open"), &target, None, None, SW_SHOWNORMAL).0 as isize > 32;
            if com.is_ok() { CoUninitialize(); }
            opened
        }
    }

    fn target_in_front(&self, target: &AppTarget) -> bool {
        let front = unsafe { GetForegroundWindow() };
        let owner = unsafe { GetAncestor(front, GA_ROOTOWNER) };
        match target {
            AppTarget::Window(id) => (front.0 as u64 == *id || owner.0 as u64 == *id) && !unsafe { IsIconic(HWND(*id as _)) }.as_bool(),
            AppTarget::Registered(app) => window_rank(app, front).is_some() || owner != front && window_rank(app, owner).is_some(),
            AppTarget::DefaultBrowser(path) => path.eq_ignore_ascii_case(&program_of(front)),
            AppTarget::Unknown | AppTarget::Simulated => false,
        }
    }

    fn buttons_held(&self) -> bool {
        let all = [(Button::Left, VK_LBUTTON), (Button::Right, VK_RBUTTON), (Button::Middle, VK_MBUTTON)];
        all.iter().any(|(b, k)| !self.buttons.contains(b) && unsafe { GetAsyncKeyState(k.0 as i32) } < 0)
    }

    fn release_but(&mut self, keys: &[u16], button: Option<Button>) {
        for k in self.held.clone().into_iter().rev().filter(|k| !keys.contains(k)) {
            self.key(k, false);
        }
        for b in self.buttons.clone().into_iter().filter(|b| button != Some(*b)) {
            self.button(b, false);
        }
    }
}

impl Drop for RealInput {
    fn drop(&mut self) {
        self.release_but(&[], None);
    }
}

/// Record-only body: same timing and checks, but no event reaches Windows. With a simulator, the fake desktop reacts.
pub struct DryInput {
    pub sim: Option<Arc<Sim>>,
}

impl InputSink for DryInput {
    fn cursor(&self) -> (i32, i32) {
        if self.sim.is_some() { (960, 540) } else { RealInput::default().cursor() }
    }
    fn move_to(&mut self, _: i32, _: i32) -> bool {
        true
    }
    fn button(&mut self, _: Button, _: bool) -> bool {
        true
    }
    fn key(&mut self, _: u16, _: bool) -> bool {
        true
    }
    fn unicode(&mut self, _: u16) -> bool {
        true
    }
    fn wheel(&mut self, _: i32) -> bool {
        true
    }
    fn foreground(&self) -> u64 {
        self.sim.as_ref().map_or_else(real_foreground, |s| s.foreground())
    }
    fn release_but(&mut self, _: &[u16], _: Option<Button>) {}
    fn start_menu_open(&self) -> bool {
        self.sim.as_ref().map_or_else(real_start_menu_open, |s| s.start_menu_open())
    }
    // record-only on the real screen never reaches any window, so only the pretend desktop has administrator windows
    fn out_of_reach(&self) -> bool {
        self.sim.as_ref().is_some_and(|s| s.admin())
    }
    fn out_of_reach_at(&self, x: i32, y: i32) -> bool {
        self.sim.as_ref().is_some_and(|s| s.admin_at(x, y))
    }
    fn finished(&mut self, a: &Action) {
        if let Some(s) = &self.sim {
            s.apply(a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_match_registered_identity_or_full_executable_not_just_a_filename() {
        let app = App { name: "Example Editor".into(), id: "Example.Vendor.Editor".into(), executable: r"C:\Example\editor.exe".into() };
        assert_eq!(registered_rank(&app, Some("example.vendor.editor"), ""), Some(0));
        assert_eq!(registered_rank(&app, None, r"C:\example\EDITOR.EXE"), Some(1));
        assert_eq!(registered_rank(&app, None, r"C:\Other\editor.exe"), None);
        assert_eq!(registered_rank(&app, Some("Example.Vendor.Reader"), ""), None);
    }

    #[test]
    #[ignore = "needs the requested application already open on this Windows desktop"]
    fn taskbar_lookup_reuses_a_real_running_app() {
        let name = std::env::var("THINKDIVE_TEST_APP").expect("a local application name");
        assert!(matches!(RealInput::default().app_target(&name), AppTarget::Window(_)), "expected a running window for {name}");
    }

    #[test]
    fn browser_is_a_generic_intent_not_a_brand_alias() {
        assert!(generic_browser("默认浏览器"));
        assert!(generic_browser("web browser"));
        assert!(!generic_browser("Microsoft Edge"));
        assert!(!generic_browser("Google Chrome"));
        assert!(!generic_browser("一级欧浏览器"));
    }

    #[test]
    fn elevation_of_known_processes() {
        assert_eq!(process_elevated(std::process::id()), we_are_elevated());
        // pid 4 is the Windows kernel, always out of reach for a normal program
        assert!(process_elevated(4) || we_are_elevated());
    }

    #[test]
    fn absolute_coordinates_hit_the_same_pixel() {
        // Windows maps back with v * size / 65536
        for (origin, size) in [(0, 1920), (0, 3840), (-1920, 4480), (0, 1080)] {
            for v in [origin, origin + 1, origin + size / 3, origin + size - 1] {
                let back = origin + (normalized(v, origin, size) as i64 * size as i64 / 65536) as i32;
                assert_eq!(back, v, "origin {origin} size {size}");
            }
        }
    }
}
