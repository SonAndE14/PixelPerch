//! Shared OS hook thread and DWM transition muting.
//!
//! Only runs while at least one window animation is active. Dispatches raw
//! mouse, keyboard, and WinEvent notifications to the independent listeners in
//! `animations::listen`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_DOWN, VK_F4, VK_LWIN, VK_M, VK_MENU, VK_RWIN};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY,
    EVENT_OBJECT_HIDE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, GA_ROOT, GetAncestor,
    GetClassNameW, GetForegroundWindow, GetMessageW, KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT, MSG, OBJID_WINDOW, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_QUIT, WM_SYSKEYDOWN, WindowFromPoint,
};

use super::capture::Snapshot;
use super::player::{Player, notify_gone};
use crate::animations::listen::{windows_close, windows_minimize, windows_open, windows_restore};
use crate::animations::registry::Kind;
use crate::animations::state;

const WM_MOUSE_ACT: u32 = WM_APP + 1;
const WM_KEY_ACT: u32 = WM_APP + 2;

const KEY_ALT_F4: usize = 1;
const KEY_WIN_DOWN: usize = 2;
const KEY_WIN_M: usize = 3;

/// Keep pre-captured snapshots valid for up to 3 seconds before a window goes.
const PRE_KEEP: Duration = Duration::from_secs(3);

static HOOK_TID: AtomicU32 = AtomicU32::new(0);
static MUTED: Mutex<Option<HashMap<isize, Instant>>> = Mutex::new(None);
static PRE: Mutex<Vec<Pre>> = Mutex::new(Vec::new());

struct Pre {
    hwnd: isize,
    snapshot: Snapshot,
    hint: Option<Kind>,
    at: Instant,
}

/// Keeps the shared hook and player threads alive while at least one
/// window animation is configured.
pub struct HookHost {
    thread_id: u32,
    hook: Option<JoinHandle<()>>,
    player: Option<Arc<Player>>,
    stop: Arc<AtomicBool>,
}

impl HookHost {
    pub fn start() -> Result<HookHost, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let player = Arc::new(Player::start(stop.clone())?);
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop_hook = stop.clone();
        let hook = match std::thread::Builder::new().name("anim-hooks".into()).spawn(move || hook_loop(&ready_tx, stop_hook)) {
            Ok(h) => h,
            Err(e) => {
                drop(player);
                return Err(format!("animation hook thread: {e}"));
            }
        };
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(HookHost { thread_id, hook: Some(hook), player: Some(player), stop }),
            Ok(Err(e)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = hook.join();
                drop(player);
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = hook.join();
                drop(player);
                Err("animation hook thread ended early".into())
            }
        }
    }

    pub fn player(&self) -> Option<Arc<Player>> {
        self.player.clone()
    }
}

impl Drop for HookHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.hook.take() {
            let _ = h.join();
        }
        self.player.take();
        give_back_all();
        PRE.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Remembers a snapshot taken just before a window is expected to close or minimize.
pub fn remember_pre(hwnd: isize, snapshot: Snapshot, hint: Option<Kind>) {
    let mut pre = PRE.lock().unwrap_or_else(|e| e.into_inner());
    pre.retain(|p| p.at.elapsed() < PRE_KEEP && p.hwnd != hwnd);
    pre.push(Pre { hwnd, snapshot, hint, at: Instant::now() });
    if pre.len() > 8 {
        pre.remove(0);
    }
}

/// Takes a pre-captured snapshot for `hwnd`, if one is fresh.
pub fn take_pre(hwnd: isize) -> Option<(Snapshot, Option<Kind>)> {
    let mut pre = PRE.lock().unwrap_or_else(|e| e.into_inner());
    let i = pre.iter().position(|p| p.hwnd == hwnd && p.at.elapsed() < PRE_KEEP)?;
    let p = pre.remove(i);
    Some((p.snapshot, p.hint))
}

/// Disables or re-enables Windows' native DWM transition animation on `h`.
pub fn set_transitions(h: isize, disabled: bool) {
    let hwnd = HWND(h as *mut _);
    if hwnd.is_invalid() {
        return;
    }
    let value: i32 = i32::from(disabled);
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, (&raw const value).cast(), size_of::<i32>() as u32);
    }
}

pub fn mute(h: isize) {
    if h == 0 {
        return;
    }
    set_transitions(h, true);
    let mut map = MUTED.lock().unwrap_or_else(|e| e.into_inner());
    map.get_or_insert_with(HashMap::new).insert(h, Instant::now());
}

pub fn give_back(h: isize) {
    if h == 0 {
        return;
    }
    {
        let mut map = MUTED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = map.as_mut() {
            m.remove(&h);
        }
    }
    set_transitions(h, false);
}

pub fn give_back_stale() {
    let expired: Vec<isize> = {
        let mut map = MUTED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = map.as_mut() else { return };
        let old: Vec<isize> = m
            .iter()
            .filter(|(_, at)| at.elapsed() > Duration::from_millis(1500))
            .map(|(h, _)| *h)
            .collect();
        for h in &old {
            m.remove(h);
        }
        old
    };
    for h in expired {
        set_transitions(h, false);
    }
}

fn give_back_all() {
    let all: Vec<isize> = {
        let mut map = MUTED.lock().unwrap_or_else(|e| e.into_inner());
        map.take().map(|m| m.into_keys().collect()).unwrap_or_default()
    };
    for h in all {
        set_transitions(h, false);
    }
}

pub fn over_taskbar(x: i32, y: i32) -> bool {
    unsafe {
        let under = WindowFromPoint(POINT { x, y });
        if under.is_invalid() {
            return false;
        }
        let root = GetAncestor(under, GA_ROOT);
        if root.is_invalid() {
            return false;
        }
        let mut name = [0u16; 64];
        let n = GetClassNameW(root, &mut name).max(0) as usize;
        let class = String::from_utf16_lossy(&name[..n]);
        matches!(class.as_str(), "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "PixelPerchBar")
    }
}

fn hook_loop(ready: &mpsc::Sender<Result<u32, String>>, stop: Arc<AtomicBool>) {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut msg = MSG::default();
    let id = unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    let module = match unsafe { GetModuleHandleW(None) } {
        Ok(m) => m,
        Err(e) => {
            let _ = ready.send(Err(format!("animation hooks: {e}")));
            return;
        }
    };
    let mouse = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), Some(module.into()), 0) } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(format!("animation mouse hook: {e}")));
            return;
        }
    };
    let key = match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), Some(module.into()), 0) } {
        Ok(h) => h,
        Err(e) => {
            unsafe {
                let _ = UnhookWindowsHookEx(mouse);
            }
            let _ = ready.send(Err(format!("animation key hook: {e}")));
            return;
        }
    };

    let ranges = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ];
    let mut win_events = Vec::with_capacity(ranges.len());
    for (first, last) in ranges {
        win_events.push(unsafe {
            SetWinEventHook(first, last, None, Some(on_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS)
        });
    }
    state::sync_existing();
    let front = unsafe { GetForegroundWindow() };
    if !front.is_invalid() {
        state::observe_open(front.0 as isize, true);
    }
    HOOK_TID.store(id, Ordering::Relaxed);
    let _ = ready.send(Ok(id));

    let mut pending: Option<(isize, Snapshot, Kind)> = None;
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        windows_open::sweep_stale();
        match msg.message {
            WM_MOUSE_ACT => {
                let event = msg.wParam.0 as u32;
                let packed = msg.lParam.0 as u32;
                let x = (packed & 0xFFFF) as u16 as i16 as i32;
                let y = ((packed >> 16) & 0xFFFF) as u16 as i16 as i32;
                if event == WM_LBUTTONDOWN {
                    pending = None;
                    give_back_stale();
                    handle_mouse_down(x, y, &mut pending);
                } else if event == WM_LBUTTONUP
                    && let Some((h, snapshot, kind)) = pending.take()
                {
                    handle_mouse_up(x, y, h, snapshot, kind, &stop);
                }
            }
            WM_KEY_ACT => match msg.wParam.0 {
                KEY_ALT_F4 => windows_close::on_alt_f4(),
                KEY_WIN_DOWN => windows_minimize::on_win_down(),
                KEY_WIN_M => windows_minimize::on_win_m(),
                _ => {}
            },
            _ => unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            },
        }
    }

    HOOK_TID.store(0, Ordering::Relaxed);
    unsafe {
        for hook in win_events {
            if !hook.0.is_null() {
                let _ = UnhookWinEvent(hook);
            }
        }
        let _ = UnhookWindowsHookEx(mouse);
        let _ = UnhookWindowsHookEx(key);
    }
}

fn handle_mouse_down(x: i32, y: i32, pending: &mut Option<(isize, Snapshot, Kind)>) {
    let want_close = windows_close::is_active();
    let want_min = windows_minimize::is_active();
    if !want_close && !want_min {
        return;
    }

    if let Some((hwnd, kind)) = super::capture::button_target_at(x, y) {
        let wanted = match kind {
            Kind::Close => want_close,
            Kind::Minimize => want_min,
            _ => false,
        };
        if wanted && let Some(snapshot) = super::capture::capture_window(hwnd) {
            let h = hwnd.0 as isize;
            mute(h);
            *pending = Some((h, snapshot, kind));
        }
        return;
    }

    if over_taskbar(x, y) {
        if want_min {
            windows_minimize::on_taskbar_press();
        }
        return;
    }

    if let Some((hwnd, kind)) = super::capture::title_button_at(x, y) {
        let wanted = match kind {
            Kind::Close => want_close,
            Kind::Minimize => want_min,
            _ => want_close || want_min,
        };
        if wanted && let Some(snapshot) = super::capture::capture_window(hwnd) {
            let h = hwnd.0 as isize;
            mute(h);
            remember_pre(h, snapshot, Some(kind));
        }
        return;
    }

    // Keep the clicked app's live snapshot & rect fresh in `state` so
    // in-app close actions (File -> Exit, custom buttons) also animate cleanly.
    if want_close {
        let front = unsafe { GetForegroundWindow() };
        if !front.is_invalid() {
            state::refresh_live_snapshot(front.0 as isize);
        }
    }
}

fn handle_mouse_up(x: i32, y: i32, h: isize, snapshot: Snapshot, kind: Kind, stop: &AtomicBool) {
    let on_button = super::capture::button_target_at(x, y).is_some_and(|(w, k)| w.0 as isize == h && k == kind);
    let gone = super::player::window_gone(h);
    if (on_button || gone) && !stop.load(Ordering::Relaxed) {
        match kind {
            Kind::Close => windows_close::trigger_with_snapshot(h, snapshot),
            Kind::Minimize => windows_minimize::trigger_with_snapshot(h, snapshot),
            _ => give_back(h),
        }
    } else {
        give_back(h);
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let event = wp.0 as u32;
        if event == WM_LBUTTONDOWN || event == WM_LBUTTONUP {
            let m = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
            let packed = ((m.pt.x as i16 as u16 as u32) | ((m.pt.y as i16 as u16 as u32) << 16)) as isize;
            let tid = HOOK_TID.load(Ordering::Relaxed);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_MOUSE_ACT, WPARAM(event as usize), LPARAM(packed));
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let event = wp.0 as u32;
        if event == WM_KEYDOWN || event == WM_SYSKEYDOWN {
            let k = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
            let tid = HOOK_TID.load(Ordering::Relaxed);
            if tid != 0 {
                let alt = unsafe { GetAsyncKeyState(VK_MENU.0 as i32) } < 0;
                let win = unsafe { GetAsyncKeyState(VK_LWIN.0 as i32) } < 0
                    || unsafe { GetAsyncKeyState(VK_RWIN.0 as i32) } < 0;
                let msg = if k.vkCode == u32::from(VK_F4.0) && alt && windows_close::is_active() {
                    Some(KEY_ALT_F4)
                } else if k.vkCode == u32::from(VK_DOWN.0) && win && windows_minimize::is_active() {
                    Some(KEY_WIN_DOWN)
                } else if k.vkCode == u32::from(VK_M.0) && win && windows_minimize::is_active() {
                    Some(KEY_WIN_M)
                } else {
                    None
                };
                if let Some(code_id) = msg {
                    unsafe {
                        let _ = PostThreadMessageW(tid, WM_KEY_ACT, WPARAM(code_id), LPARAM(0));
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.is_invalid() || object != OBJID_WINDOW.0 || child != 0 {
        return;
    }
    let h = hwnd.0 as isize;
        match event {
        EVENT_OBJECT_CREATE => windows_open::on_create(h),
        EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED => windows_open::on_show(h),
        EVENT_SYSTEM_FOREGROUND => {
            super::spots::request_refresh();
            state::observe_open(h, true);
        }
        EVENT_SYSTEM_MOVESIZEEND => {
            state::observe_geometry(h);
        }
        EVENT_SYSTEM_MINIMIZESTART => {
            notify_gone(h);
            windows_open::mark_known(h);
            windows_minimize::on_event_minimize(h);
        }
        EVENT_SYSTEM_MINIMIZEEND => {
            windows_open::mark_known(h);
            windows_restore::on_event_restore(h);
        }
        EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED => {
            notify_gone(h);
            windows_close::on_event_hide_or_destroy(h);
            if event == EVENT_OBJECT_HIDE {
                windows_open::on_hide(h);
            }
            if event == EVENT_OBJECT_DESTROY {
                windows_open::on_destroy(h);
                windows_restore::forget_cached(h);
            }
            if event == EVENT_OBJECT_DESTROY || event == EVENT_OBJECT_HIDE {
                super::spots::request_refresh();
            }
        }
        _ => {}
    }
}
