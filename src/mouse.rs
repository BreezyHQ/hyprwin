//! A low-level mouse hook: reports pointer movement (for focus follows mouse)
//! and handles mouse-wheel bindings such as `mod+wheeldown`.
//!
//! The hook runs on its own thread so it can never slow down the pointer.
//! It does no work beyond noting that the mouse moved. A gaming mouse moves
//! up to 8000 times a second, so the window manager hears about it once per
//! [`REPORT_EVERY`] at most (`WM_APP_MOUSE`), always including the last
//! movement, and reads the current pointer position then.

use crate::config::{MOD_ALT, MOD_WIN, VK_WHEEL_DOWN, VK_WHEEL_UP};
use std::cell::Cell;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KillTimer, PostThreadMessageW, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx,
    HC_ACTION, MSG, MSLLHOOKSTRUCT, WHEEL_DELTA, WH_MOUSE_LL, WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER,
};

static ENABLED: AtomicBool = AtomicBool::new(false);
/// A `WM_APP_MOUSE` is queued and not yet handled.
static PENDING: AtomicBool = AtomicBool::new(false);
static THREAD_ID: AtomicU32 = AtomicU32::new(0);
/// Pointer position from the latest mouse-move event.
static LAST_X: AtomicI32 = AtomicI32::new(0);
static LAST_Y: AtomicI32 = AtomicI32::new(0);

/// The pointer position reported by the most recent mouse-move event.
pub fn last_pos() -> (i32, i32) {
    (LAST_X.load(Ordering::Relaxed), LAST_Y.load(Ordering::Relaxed))
}

/// A wheel binding: modifiers, `VK_WHEEL_UP` or `VK_WHEEL_DOWN`, and the id
/// posted with `WM_APP_HOTKEY`.
#[derive(Clone, Copy, Debug)]
pub struct WheelBind {
    pub mods: u32,
    pub vk: u32,
    pub id: i32,
}

static WHEEL_BINDS: Mutex<Vec<WheelBind>> = Mutex::new(Vec::new());
/// Wheel movement not yet turned into a notch (precision touchpads send
/// many small deltas).
static WHEEL_ACCUMULATED: AtomicI32 = AtomicI32::new(0);
/// When the last wheel event arrived (GetTickCount64), to reset leftovers.
static WHEEL_LAST: AtomicU64 = AtomicU64::new(0);
/// Asks the hook thread to send the menu-mask key.
const WM_MASK: u32 = WM_APP + 51;

/// Replaces the wheel bindings.
pub fn set_wheel_binds(binds: Vec<WheelBind>) {
    *WHEEL_BINDS.lock().unwrap_or_else(|e| e.into_inner()) = binds;
}

/// How often the window manager hears about movement: about once per frame.
const REPORT_EVERY: Duration = Duration::from_millis(16);

thread_local! {
    /// When the hook thread last reported a movement.
    static REPORTED: Cell<Option<Instant>> = const { Cell::new(None) };
    /// The hook thread's timer for movement not reported yet (0 = none).
    static REPORT_TIMER: Cell<usize> = const { Cell::new(0) };
}

/// Reports a movement now, or shortly if the last report was just now.
unsafe fn moved() {
    if REPORT_TIMER.get() != 0 {
        return;
    }
    let since = REPORTED.get().map_or(REPORT_EVERY, |at| at.elapsed());
    if let Some(wait) = REPORT_EVERY.checked_sub(since).filter(|wait| !wait.is_zero()) {
        REPORT_TIMER.set(SetTimer(null_mut(), 0, wait.as_millis() as u32 + 1, None));
        if REPORT_TIMER.get() != 0 {
            return;
        }
    }
    report();
}

fn report() {
    REPORTED.set(Some(Instant::now()));
    if !PENDING.swap(true, Ordering::Relaxed) {
        crate::post_to_ctrl(crate::WM_APP_MOUSE, 0, 0);
    }
}

/// Handles a message of the hook thread.
unsafe fn on_thread_message(msg: &MSG) {
    match msg.message {
        WM_MASK => crate::win::mask_menu_key(),
        WM_TIMER if msg.wParam == REPORT_TIMER.get() => {
            KillTimer(null_mut(), REPORT_TIMER.replace(0));
            report();
        }
        _ => {}
    }
}

/// Turns movement reporting on or off (follows `focus_follows_mouse`).
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// Called by the window manager when it starts handling a movement, so the
/// next movement queues a new message.
pub fn handled() {
    PENDING.store(false, Ordering::Relaxed);
}

/// Installs the hook on a dedicated thread.
pub fn start() {
    let spawned = std::thread::Builder::new().name("mouse-hook".into()).spawn(|| unsafe {
        THREAD_ID.store(GetCurrentThreadId(), Ordering::Relaxed);
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(hook_proc), GetModuleHandleW(null()), 0);
        if hook.is_null() {
            error!("could not install the mouse hook; focus follows mouse will not work");
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            on_thread_message(&msg);
        }
        UnhookWindowsHookEx(hook);
    });
    if let Err(e) = spawned {
        error!("could not start the mouse hook thread: {e}");
    }
}

/// Removes the hook and ends its thread.
pub fn stop() {
    let id = THREAD_ID.load(Ordering::Relaxed);
    if id != 0 {
        unsafe { PostThreadMessageW(id, WM_QUIT, 0, 0) };
    }
}

unsafe extern "system" fn hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wp as u32 == WM_MOUSEWHEEL && handle_wheel(lp) {
        return 1;
    }
    if code == HC_ACTION as i32 && handle_drag(wp as u32, lp) {
        return 1;
    }
    if code == HC_ACTION as i32 && wp as u32 == WM_MOUSEMOVE {
        let info = &*(lp as *const MSLLHOOKSTRUCT);
        LAST_X.store(info.pt.x, Ordering::Relaxed);
        LAST_Y.store(info.pt.y, Ordering::Relaxed);
        if DRAG.load(Ordering::Relaxed) != DRAG_NONE && !DRAG_PENDING.swap(true, Ordering::Relaxed) {
            crate::post_to_ctrl(crate::WM_APP_DRAG, DRAG_PHASE_MOVE, 0);
        }
    }
    if code == HC_ACTION as i32 && wp as u32 == WM_MOUSEMOVE && ENABLED.load(Ordering::Relaxed) {
        moved();
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

/// Runs a wheel binding if one matches the held modifiers. Returns whether
/// the wheel event should be swallowed.
unsafe fn handle_wheel(lp: LPARAM) -> bool {
    let mods = crate::keyboard::current_mods();
    if mods == 0 {
        return false;
    }
    let binds: Vec<WheelBind> =
        WHEEL_BINDS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|b| b.mods == mods).copied().collect();
    if binds.is_empty() {
        return false;
    }
    let info = &*(lp as *const MSLLHOOKSTRUCT);
    let delta = (info.mouseData >> 16) as u16 as i16 as i32;
    // Only swallow wheel events in a direction that is actually bound.
    let vk = if delta > 0 { VK_WHEEL_UP } else { VK_WHEEL_DOWN };
    if !binds.iter().any(|b| b.vk == vk) {
        return false;
    }
    crate::keyboard::note_win_combo();
    // Start over after a pause or a change of direction, so leftovers from
    // an earlier gesture never eat a notch.
    let now = windows_sys::Win32::System::SystemInformation::GetTickCount64();
    let last = WHEEL_LAST.swap(now, Ordering::Relaxed);
    let previous = WHEEL_ACCUMULATED.load(Ordering::Relaxed);
    if now.saturating_sub(last) > 300 || previous.signum() * delta.signum() < 0 {
        WHEEL_ACCUMULATED.store(0, Ordering::Relaxed);
    }
    let mut total = WHEEL_ACCUMULATED.fetch_add(delta, Ordering::Relaxed) + delta;
    let notch = WHEEL_DELTA as i32;
    while total.abs() >= notch {
        let vk = if total > 0 { VK_WHEEL_UP } else { VK_WHEEL_DOWN };
        if let Some(bind) = binds.iter().find(|b| b.vk == vk) {
            crate::post_to_ctrl(crate::WM_APP_HOTKEY, bind.id as usize, 0);
        }
        let step = notch * total.signum();
        total -= step;
        WHEEL_ACCUMULATED.fetch_sub(step, Ordering::Relaxed);
    }
    if mods & (MOD_WIN | MOD_ALT) != 0 {
        // Releasing Win/Alt after scrolling must not open Start or a menu bar.
        PostThreadMessageW(THREAD_ID.load(Ordering::Relaxed), WM_MASK, 0, 0);
    }
    true
}

// ----- mod+drag --------------------------------------------------------------

pub const DRAG_NONE: u8 = 0;
/// Left button: move the window.
pub const DRAG_MOVE: u8 = 1;
/// Right button: resize the window.
pub const DRAG_RESIZE: u8 = 2;

/// `wparam` of `WM_APP_DRAG`.
pub const DRAG_PHASE_START: usize = 0;
pub const DRAG_PHASE_MOVE: usize = 1;
pub const DRAG_PHASE_END: usize = 2;

/// The drag in progress (`DRAG_*`).
static DRAG: AtomicU8 = AtomicU8::new(DRAG_NONE);
/// A drag-move message is queued and not yet handled.
static DRAG_PENDING: AtomicBool = AtomicBool::new(false);
/// Modifiers that turn a click into a drag (0 = dragging disabled).
static DRAG_MODS: AtomicU32 = AtomicU32::new(0);

/// Enables mod+drag with these modifiers (0 disables it).
pub fn set_drag_modifiers(mods: u32) {
    DRAG_MODS.store(mods, Ordering::Relaxed);
}

/// The kind of drag in progress (`DRAG_*`).
pub fn drag_kind() -> u8 {
    DRAG.load(Ordering::Relaxed)
}

/// Called by the window manager when it handles a drag-move message.
pub fn drag_handled() {
    DRAG_PENDING.store(false, Ordering::Relaxed);
}

/// Starts, ends or swallows clicks for mod+drag. Returns whether the event
/// should be swallowed.
unsafe fn handle_drag(msg: u32, lp: LPARAM) -> bool {
    let kind = match msg {
        WM_LBUTTONDOWN | WM_LBUTTONUP => DRAG_MOVE,
        WM_RBUTTONDOWN | WM_RBUTTONUP => DRAG_RESIZE,
        _ => return false,
    };
    let down = msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN;
    if down {
        let mods = DRAG_MODS.load(Ordering::Relaxed);
        if mods == 0 || crate::keyboard::current_mods() != mods || DRAG.load(Ordering::Relaxed) != DRAG_NONE {
            return false;
        }
        let info = &*(lp as *const MSLLHOOKSTRUCT);
        LAST_X.store(info.pt.x, Ordering::Relaxed);
        LAST_Y.store(info.pt.y, Ordering::Relaxed);
        DRAG.store(kind, Ordering::Relaxed);
        crate::keyboard::note_win_combo();
        crate::post_to_ctrl(crate::WM_APP_DRAG, DRAG_PHASE_START, kind as isize);
        true
    } else if DRAG.load(Ordering::Relaxed) == kind {
        DRAG.store(DRAG_NONE, Ordering::Relaxed);
        crate::post_to_ctrl(crate::WM_APP_DRAG, DRAG_PHASE_END, kind as isize);
        if DRAG_MODS.load(Ordering::Relaxed) & (MOD_WIN | MOD_ALT) != 0 {
            PostThreadMessageW(THREAD_ID.load(Ordering::Relaxed), WM_MASK, 0, 0);
        }
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ctrl_window;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, PeekMessageW, PM_REMOVE};

    /// Handles what is queued on this thread, which plays both the hook
    /// thread and the window manager. Returns the positions seen.
    unsafe fn drain(seen: &mut Vec<(i32, i32)>) {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == crate::WM_APP_MOUSE {
                handled();
                seen.push(last_pos());
            } else {
                on_thread_message(&msg);
            }
        }
    }

    #[test]
    fn reports_movement_once_per_frame_and_never_loses_the_last() {
        unsafe {
            let ctrl = test_ctrl_window();
            set_enabled(true);
            let mut seen = Vec::new();
            let start = Instant::now();
            let mut x = 0;
            while start.elapsed() < Duration::from_millis(200) {
                x += 1;
                let info = MSLLHOOKSTRUCT { pt: POINT { x, y: 7 }, ..std::mem::zeroed() };
                hook_proc(HC_ACTION as i32, WM_MOUSEMOVE as usize, &info as *const _ as LPARAM);
                drain(&mut seen);
                std::thread::sleep(Duration::from_micros(200));
            }
            let most = start.elapsed().as_millis() as usize / 16 + 2;
            // The first movement is reported at once.
            assert_eq!(seen.first(), Some(&(1, 7)));
            assert!(seen.len() <= most, "{} reports, expected at most {most}", seen.len());
            // Once the mouse stops, its final position still arrives.
            std::thread::sleep(Duration::from_millis(60));
            drain(&mut seen);
            assert_eq!(seen.last(), Some(&(x, 7)));
            set_enabled(false);
            DestroyWindow(ctrl);
        }
    }
}
