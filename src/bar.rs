//! The status bar: widgets ("modules", as in waybar) in three groups per
//! monitor, drawn as floating glass islands or one full-width strip.
//!
//! ```text
//!  ╭──────────────╮      ╭────────────────────╮      ╭────────────────────────────────────────────╮
//!  │ ( 1 )  2  4  │      │ ▣  Window title    │      │ ♫ Song  ◔ 12%  ◑ 48%  🔈 40%  ᯤ ᛒ  Sun 22 · 21:46 │
//!  ╰──────────────╯      ╰────────────────────╯      ╰────────────────────────────────────────────╯
//!     modules_left           modules_center                       modules_right
//! ```
//!
//! Which widgets appear where comes from `modules_left`, `modules_center`
//! and `modules_right` in the config ([`config::Module`]). The space between
//! islands is fully transparent and click-through.
//!
//! The bar is a per-pixel-alpha layered window, drawn with
//! Direct2D/DirectWrite on a [`Canvas`]; there is no `WM_PAINT`. Only the
//! part that changed is painted and pushed to the screen. The window manager pushes
//! a fresh [`BarState`] whenever something changes, and drawing only reads
//! that state, so the bar never touches window-manager internals. Live data
//! (clock, network, CPU, volume, custom widgets) is gathered on a
//! one-second timer and redraws the bar only when it changed. A hidden bar
//! (behind a fullscreen window) does nothing at all.

use crate::config::{self, CustomModule, Module};
use crate::gfx::{icon_bitmap, rgba, rounded, Canvas, Factories, Label, Labels};
use crate::icons::Icon;
use crate::layout::Rect;
use crate::status::{self, Status};
use crate::theme::Palette;
use crate::win::{self, wide};
use crate::{audio, custom, sys};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_CAP_STYLE_ROUND,
    D2D1_DASH_STYLE_SOLID, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_LINE_JOIN_ROUND, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES,
};
use windows::Win32::Graphics::DirectWrite::IDWriteTextFormat;
use windows_numerics::Vector2;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, SYSTEMTIME, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "hyprwin_bar";
const CLOCK_TIMER: usize = 1;
/// How often the live data is gathered.
const CLOCK_MS: u32 = 1000;
/// How late Windows may run that timer, to wake up for several at once.
const CLOCK_TOLERANCE_MS: u32 = 100;
const WM_MOUSELEAVE: u32 = 0x02A3;
const NOTICE_DURATION: Duration = Duration::from_secs(5);
/// Redraw timer while the workspace indicator slides.
const SLIDE_TIMER: usize = 2;
/// How long the workspace indicator takes to slide to a new pill.
const SLIDE_DURATION: Duration = Duration::from_millis(220);
/// Volume change per wheel notch over the volume widget.
const VOLUME_STEP: f32 = 0.02;

/// The sliding highlight behind the active workspace pill: (x, width).
#[derive(Clone, Copy, Debug)]
struct Indicator {
    from: (f32, f32),
    to: (f32, f32),
    start: Instant,
}

impl Indicator {
    fn progress(&self) -> f32 {
        (self.start.elapsed().as_secs_f32() / SLIDE_DURATION.as_secs_f32()).clamp(0.0, 1.0)
    }

    fn done(&self) -> bool {
        self.progress() >= 1.0
    }

    /// Position and width now, with an ease-out-quint curve.
    fn current(&self) -> (f32, f32) {
        let t = 1.0 - (1.0 - self.progress()).powi(5);
        (self.from.0 + (self.to.0 - self.from.0) * t, self.from.1 + (self.to.1 - self.from.1) * t)
    }
}

/// What the bar shows for one workspace.
#[derive(Clone, Debug, PartialEq)]
pub struct WsItem {
    /// 0-based workspace index.
    pub index: usize,
    /// Shown on this monitor.
    pub active: bool,
    /// Has at least one window.
    pub occupied: bool,
    /// Claimed by an AI agent (see `hyprwin mcp`).
    pub agent: bool,
}

/// Everything the bar shows, pushed by the window manager.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BarState {
    pub workspaces: Vec<WsItem>,
    pub title: String,
    /// `HICON` of the focused window (0 for none). Owned by that window.
    pub icon: isize,
    /// This monitor holds the keyboard focus.
    pub focused_monitor: bool,
}

/// Colours (`COLORREF`), metrics and options derived from the config,
/// already scaled for one monitor.
#[derive(Clone, Debug)]
pub struct Style {
    pub background: u32,
    pub foreground: u32,
    pub accent: u32,
    pub muted: u32,
    pub opacity: f32,
    pub radius: f32,
    /// One full-width strip instead of floating islands.
    pub full: bool,
    /// Blur what is behind the bar (full style).
    pub blur: bool,
    pub font: crate::config::FontSource,
    /// For numbers: workspace numbers, the time, percentages.
    pub font_mono: crate::config::FontSource,
    pub font_px: f32,
    pub scale: f32,
    pub clock_24h: bool,
    /// Left, centre and right widgets.
    pub modules: [Vec<Module>; 3],
    pub custom: BTreeMap<String, CustomModule>,
}

impl Style {
    /// Layout options from the config, colours from the active palette.
    pub fn new(cfg: &config::Bar, palette: &Palette, scale: f32) -> Self {
        custom::configure(&cfg.custom);
        crate::gfx::set_sharp(cfg.corner_radius <= 0);
        Style {
            background: palette.background,
            foreground: palette.foreground,
            accent: palette.accent,
            muted: palette.muted,
            opacity: cfg.opacity.clamp(0.0, 1.0),
            full: cfg.style == config::BarStyle::Full,
            blur: cfg.blur && cfg.style == config::BarStyle::Full,
            radius: cfg.corner_radius.max(0) as f32 * scale,
            font: cfg.font_source(),
            font_mono: cfg.mono_source(),
            font_px: cfg.font_size as f32 * scale,
            scale,
            clock_24h: cfg.clock_24h,
            modules: cfg.modules(),
            custom: cfg.custom.clone(),
        }
    }

    fn uses(&self, module: &Module) -> bool {
        self.modules.iter().any(|side| side.contains(module))
    }

    /// Network and Bluetooth come from the status thread.
    fn needs_status_thread(&self) -> bool {
        [Module::Network, Module::Bluetooth].iter().any(|m| self.uses(m))
    }
}

/// Something clickable on the bar that highlights under the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Hit {
    /// A workspace pill (0-based index on this monitor).
    Workspace(usize),
    Date,
    Time,
    Module(Module),
}

/// The live data a frame shows. The bar redraws when it changes.
#[derive(Clone, Debug, Default, PartialEq)]
struct Live {
    time: String,
    date: String,
    status: Option<Status>,
    cpu: u32,
    memory: u32,
    /// Percent and muted.
    volume: Option<(u32, bool)>,
    custom: Vec<(String, String)>,
}

impl Live {
    fn gather(style: &Style) -> Live {
        let mut live = Live::default();
        if style.uses(&Module::Clock) {
            let now = win::local_time();
            live.time = clock_text(&now, style.clock_24h);
            live.date = date_text(&now);
        }
        if style.uses(&Module::Network) || style.uses(&Module::Bluetooth) {
            live.status = status::current();
        }
        if style.uses(&Module::Cpu) || style.uses(&Module::Memory) {
            let usage = sys::usage();
            live.cpu = (usage.cpu * 100.0).round() as u32;
            live.memory = (usage.memory * 100.0).round() as u32;
        }
        if style.uses(&Module::Volume) {
            live.volume = audio::get().map(|v| ((v.level * 100.0).round() as u32, v.muted));
        }
        for side in &style.modules {
            for module in side {
                if let Module::Custom(name) = module {
                    live.custom.push((name.clone(), custom::output(name)));
                }
            }
        }
        live
    }

    fn custom(&self, name: &str) -> &str {
        self.custom.iter().find(|(n, _)| n == name).map_or("", |(_, text)| text.as_str())
    }
}

/// Device-dependent resources, recreated if Direct2D loses the device.
struct Gfx {
    canvas: Canvas,
    brush: ID2D1SolidColorBrush,
    regular: IDWriteTextFormat,
    strong: IDWriteTextFormat,
    mono: IDWriteTextFormat,
    mono_strong: IDWriteTextFormat,
    /// Round caps and joins, for the icons.
    round: ID2D1StrokeStyle,
    /// The icon bitmap and the `HICON` it was made from.
    icon: Option<(isize, ID2D1Bitmap)>,
    /// Text layouts of the previous frame.
    labels: Labels,
    /// What is on the canvas now.
    painted: Option<[Group; 3]>,
}

struct Model {
    rect: Rect,
    style: Style,
    state: BarState,
    gfx: Option<Gfx>,
    notice: Option<(String, Instant)>,
    hover: Option<Hit>,
    tracking_mouse: bool,
    /// Clickable x-ranges.
    hits: Vec<(f32, f32, Hit)>,
    /// The live data shown, as of the last tick.
    live: Live,
    /// Behind a fullscreen window: nothing is gathered or drawn.
    hidden: bool,
    /// The sliding active-workspace highlight.
    indicator: Option<Indicator>,
    /// An animation is running and needs more frames.
    animating: bool,
}

impl Model {
    fn new(rect: Rect, style: Style) -> Model {
        Model {
            rect,
            live: Live::gather(&style),
            hidden: false,
            style,
            state: BarState::default(),
            gfx: None,
            notice: None,
            hover: None,
            tracking_mouse: false,
            hits: Vec::new(),
            indicator: None,
            animating: false,
        }
    }
}

thread_local! {
    static MODELS: RefCell<HashMap<isize, Model>> = RefCell::new(HashMap::new());
}

/// Releases every bar's drawing state (see [`crate::gfx::shutdown`]).
pub fn shutdown() {
    MODELS.with(|m| m.borrow_mut().clear());
}

/// One-time setup: registers the window class. Call after [`crate::gfx::init`].
pub fn init() {
    unsafe {
        let class = wide(CLASS);
        let mut wc: WNDCLASSW = zeroed();
        wc.lpfnWndProc = Some(bar_proc);
        wc.hInstance = GetModuleHandleW(null());
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
    }
}

/// Brings every bar up to date now (e.g. after the volume changed from a
/// panel).
pub fn refresh_all() {
    let keys: Vec<isize> = MODELS.with(|m| m.borrow().keys().copied().collect());
    for key in keys {
        tick(key);
    }
}

/// Gathers the live data and redraws the bar if anything on it changed.
fn tick(hwnd: isize) {
    let stale = with_model(hwnd, |m| {
        if m.hidden {
            return false;
        }
        let expired = m.notice.as_ref().is_some_and(|(_, until)| Instant::now() >= *until);
        let live = Live::gather(&m.style);
        let changed = live != m.live;
        m.live = live;
        expired || changed
    });
    if stale == Some(true) {
        render(hwnd);
    }
}

fn start_clock(hwnd: HWND) {
    unsafe { SetCoalescableTimer(hwnd, CLOCK_TIMER, CLOCK_MS, None, CLOCK_TOLERANCE_MS) };
}

/// A bar window on one monitor.
pub struct Bar {
    hwnd: isize,
}

impl Bar {
    pub fn new(rect: Rect, style: Style) -> Option<Bar> {
        let class = wide(CLASS);
        let title = wide("hyprwin bar");
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        if style.blur {
            // The blur sits under our own (translucent) drawing; no extra tint.
            win::set_acrylic(hwnd as isize, style.background, 0);
        }
        if style.needs_status_thread() {
            status::start();
        }
        let model = Model::new(rect, style);
        MODELS.with(|m| m.borrow_mut().insert(hwnd as isize, model));
        render(hwnd as isize);
        start_clock(hwnd);
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        Some(Bar { hwnd: hwnd as isize })
    }

    /// Replaces what the bar shows; redraws only when something changed.
    pub fn set_state(&self, state: BarState) {
        let changed = with_model(self.hwnd, |model| {
            let changed = model.state != state;
            model.state = state;
            changed
        });
        if changed == Some(true) {
            render(self.hwnd);
        }
    }

    /// The workspace pill (0-based number on this monitor) at a screen point.
    pub fn workspace_at(&self, x: i32, y: i32) -> Option<usize> {
        with_model(self.hwnd, |m| {
            if !m.rect.contains(x, y) {
                return None;
            }
            match hit(&m.hits, (x - m.rect.x) as f32) {
                Some(Hit::Workspace(index)) => Some(index),
                _ => None,
            }
        })
        .flatten()
    }

    /// Shows a transient message (e.g. a config error) in place of the title.
    pub fn notify(&self, text: &str) {
        with_model(self.hwnd, |model| model.notice = Some((text.to_string(), Instant::now() + NOTICE_DURATION)));
        render(self.hwnd);
    }

    /// Applies new colours or options (e.g. after the wallpaper changed).
    pub fn set_style(&self, style: Style) {
        if style.needs_status_thread() {
            status::start();
        }
        with_model(self.hwnd, |model| {
            model.live = Live::gather(&style);
            model.style = style;
            model.gfx = None;
        });
        render(self.hwnd);
    }

    pub fn set_visible(&self, visible: bool) {
        let was_hidden = with_model(self.hwnd, |model| std::mem::replace(&mut model.hidden, !visible));
        match (was_hidden, visible) {
            // Up to date before it shows.
            (Some(true), true) => {
                with_model(self.hwnd, |model| model.live = Live::gather(&model.style));
                render(self.hwnd);
                start_clock(self.hwnd as HWND);
            }
            (Some(false), false) => unsafe {
                KillTimer(self.hwnd as HWND, CLOCK_TIMER);
                KillTimer(self.hwnd as HWND, SLIDE_TIMER);
            },
            _ => {}
        }
        unsafe {
            ShowWindow(self.hwnd as HWND, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.hwnd as HWND) };
        MODELS.with(|m| m.borrow_mut().remove(&self.hwnd));
    }
}

fn with_model<R>(hwnd: isize, f: impl FnOnce(&mut Model) -> R) -> Option<R> {
    MODELS.with(|m| m.borrow_mut().get_mut(&hwnd).map(f))
}

/// What a click on the bar does, worked out while the model is borrowed
/// and carried out after.
enum Click {
    /// Post a `BAR_*` message to the window manager.
    Post(usize, isize),
    Run(String),
    Volume(f32),
    ToggleMute,
}

fn run_command(command: &str) {
    if !command.trim().is_empty() {
        if let Err(e) = win::run_command(command) {
            warn!("bar: running {command}: {e}");
        }
    }
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let key = hwnd as isize;
    match msg {
        WM_TIMER if wp == SLIDE_TIMER => {
            render(key);
            0
        }
        WM_TIMER => {
            tick(key);
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_MOUSEMOVE => {
            let x = (lp & 0xFFFF) as i16 as f32;
            let changed = with_model(key, |m| {
                if !m.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut tme);
                    m.tracking_mouse = true;
                }
                let hover = hit(&m.hits, x);
                std::mem::replace(&mut m.hover, hover.clone()) != hover
            });
            if changed == Some(true) {
                render(key);
            }
            0
        }
        WM_MOUSELEAVE => {
            let changed = with_model(key, |m| {
                m.tracking_mouse = false;
                m.hover.take().is_some()
            });
            if changed == Some(true) {
                render(key);
            }
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONUP => {
            let x = (lp & 0xFFFF) as i16 as f32;
            let click = with_model(key, |m| {
                let (l, r, target) = m.hits.iter().find(|(l, r, _)| x >= *l && x < *r).cloned()?;
                // Popups hang below the widget, centred on it (screen pixels).
                let anchor = {
                    let (ax, ay) = (m.rect.x + ((l + r) / 2.0) as i32, m.rect.bottom());
                    ((ay as isize) << 32) | (ax as u32 as isize)
                };
                let module_cmd = |pick: fn(&CustomModule) -> &String, name: &str| {
                    m.style.custom.get(name).map(|c| Click::Run(pick(c).clone()))
                };
                match (msg, target) {
                    (WM_LBUTTONDOWN, Hit::Workspace(i)) => Some(Click::Post(crate::BAR_WORKSPACE, i as isize)),
                    (WM_LBUTTONDOWN, Hit::Date) => Some(Click::Post(crate::BAR_CALENDAR, anchor)),
                    (WM_LBUTTONDOWN, Hit::Time) => Some(Click::Post(crate::BAR_CLOCK, anchor)),
                    (WM_LBUTTONDOWN, Hit::Module(module)) => match module {
                        Module::Network => Some(Click::Post(crate::BAR_NETWORK, anchor)),
                        Module::Bluetooth => Some(Click::Post(crate::BAR_BLUETOOTH, anchor)),
                        Module::Cpu | Module::Memory => Some(Click::Post(crate::BAR_SYSTEM, anchor)),
                        Module::Volume => Some(Click::Post(crate::BAR_VOLUME, anchor)),
                        Module::Custom(name) => module_cmd(|c| &c.on_click, &name),
                        _ => None,
                    },
                    (WM_RBUTTONUP, Hit::Module(Module::Volume)) => Some(Click::ToggleMute),
                    (WM_RBUTTONUP, Hit::Module(Module::Custom(name))) => module_cmd(|c| &c.on_right_click, &name),
                    _ => None,
                }
            })
            .flatten();
            match click {
                Some(Click::Post(kind, value)) => crate::post_to_ctrl(crate::WM_APP_BAR, kind, value),
                Some(Click::Run(command)) => run_command(&command),
                Some(Click::ToggleMute) => {
                    audio::toggle_mute();
                    refresh_all();
                }
                Some(Click::Volume(_)) | None => {}
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as u16 as i16;
            let up = delta > 0;
            // Wheel messages carry screen coordinates.
            let screen_x = (lp & 0xFFFF) as i16 as i32;
            let click = with_model(key, |m| {
                let x = (screen_x - m.rect.x) as f32;
                match hit(&m.hits, x) {
                    Some(Hit::Module(Module::Volume)) => {
                        Some(Click::Volume(if up { VOLUME_STEP } else { -VOLUME_STEP }))
                    }
                    Some(Hit::Module(Module::Custom(name))) => m.style.custom.get(&name).and_then(|c| {
                        let command = if up { &c.on_scroll_up } else { &c.on_scroll_down };
                        (!command.is_empty()).then(|| Click::Run(command.clone()))
                    }),
                    _ => None,
                }
            })
            .flatten();
            match click {
                Some(Click::Volume(delta)) => {
                    audio::change(delta);
                    refresh_all();
                }
                Some(Click::Run(command)) => run_command(&command),
                _ => crate::post_to_ctrl(crate::WM_APP_BAR, crate::BAR_SCROLL, if up { -1 } else { 1 }),
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn hit(hits: &[(f32, f32, Hit)], x: f32) -> Option<Hit> {
    hits.iter().find(|(l, r, _)| x >= *l && x < *r).map(|h| h.2.clone())
}

fn clock_text(t: &SYSTEMTIME, twenty_four_hour: bool) -> String {
    if twenty_four_hour {
        format!("{:02}:{:02}", t.wHour, t.wMinute)
    } else {
        let h = match t.wHour % 12 {
            0 => 12,
            h => h,
        };
        format!("{h}:{:02} {}", t.wMinute, if t.wHour < 12 { "AM" } else { "PM" })
    }
}

fn date_text(t: &SYSTEMTIME) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{} {} {}", DAYS[t.wDayOfWeek as usize % 7], t.wDay, MONTHS[(t.wMonth as usize + 11) % 12])
}

/// Draws the bar for `hwnd` and pushes it to the screen.
fn render(hwnd: isize) {
    crate::gfx::with_factories(|factories| {
        with_model(hwnd, |model| unsafe {
            if model.hidden {
                return; // drawn when it shows again
            }
            match draw(factories, model) {
                Ok(Some(columns)) => {
                    if let Some(gfx) = &mut model.gfx {
                        if !gfx.canvas.present(hwnd, model.rect, columns) {
                            gfx.painted = None; // push everything next time
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    // Rebuild the drawing resources next time.
                    warn!("bar: draw failed: {e}");
                    model.gfx = None;
                    return;
                }
            }
            // Keep drawing frames while the indicator slides (~120 fps timer;
            // Windows rounds it to the system timer resolution).
            if model.animating {
                SetTimer(hwnd as HWND, SLIDE_TIMER, 8, None);
            } else {
                KillTimer(hwnd as HWND, SLIDE_TIMER);
            }
        });
    });
}

// ----- layout -----------------------------------------------------------------

/// The small glyph in front of a widget's text.
#[derive(Clone, Copy, PartialEq)]
enum Glyph {
    Network(Status),
    Bluetooth(Status),
    Ring(f32),
    Speaker(f32, bool),
}

/// A workspace number, placed relative to the left edge of its widget.
#[derive(PartialEq)]
struct Pill {
    item: WsItem,
    number: Label,
    x: f32,
    width: f32,
}

/// One measured widget, ready to paint. Pieces that compare equal look the
/// same (hovering aside), which is how [`paint`] finds what changed.
#[derive(PartialEq)]
enum Piece {
    Workspaces {
        pills: Vec<Pill>,
        width: f32,
        focused: bool,
    },
    Window {
        title: Label,
        color: D2D1_COLOR_F,
        /// The window's icon (0 for none) and the room it takes.
        icon: isize,
        icon_w: f32,
    },
    Clock {
        date: Label,
        time: Label,
    },
    /// A glyph and/or text; `caption` is a muted prefix ("CPU").
    Chip {
        module: Module,
        glyph: Option<Glyph>,
        caption: Option<Label>,
        text: Option<Label>,
        color: D2D1_COLOR_F,
    },
}

/// Metrics shared by layout and painting.
struct Metrics {
    s: f32,
    h: f32,
    /// Island padding at its ends.
    inner: f32,
    /// Space between widgets in a group.
    gap: f32,
    /// Workspace pills.
    pad: f32,
    pill_h: f32,
    glyph: f32,
    glyph_gap: f32,
    /// How far a widget's hover highlight reaches past its content.
    hover_pad: f32,
    /// Space between a hover highlight and the top and bottom of the bar.
    hover_inset: f32,
}

impl Metrics {
    fn new(style: &Style, h: f32) -> Metrics {
        let s = style.scale;
        let pad = (5.0 * s).round();
        Metrics {
            s,
            h,
            inner: (20.0 * s).round(),
            gap: (24.0 * s).round(),
            pad,
            pill_h: h - 2.0 * pad,
            glyph: (15.0 * s).round(),
            glyph_gap: (8.0 * s).round(),
            hover_pad: (10.0 * s).round(),
            hover_inset: (3.0 * s).round(),
        }
    }
}

/// The workspace pills, side by side.
unsafe fn workspaces(f: &Factories, gfx: &Gfx, state: &BarState, m: &Metrics, w: f32) -> Piece {
    let mut pills = Vec::with_capacity(state.workspaces.len());
    let mut x = 0.0;
    for item in &state.workspaces {
        let format = if item.active { &gfx.mono_strong } else { &gfx.mono };
        let Some(number) = gfx.labels.get(f, format, &(item.index + 1).to_string(), w, m.h) else { continue };
        let width = m.pill_h.max(number.width + m.pad);
        pills.push(Pill { item: item.clone(), number, x, width });
        x += width + 3.0 * m.s;
    }
    Piece::Workspaces { pills, width: (x - 3.0 * m.s).max(0.0), focused: state.focused_monitor }
}

impl Piece {
    fn width(&self, m: &Metrics) -> f32 {
        match self {
            Piece::Workspaces { width, .. } => *width,
            Piece::Window { title, icon_w, .. } => icon_w + title.width,
            Piece::Clock { date, time } => date.width + 2.0 * (9.0 * m.s).round() + (3.0 * m.s).max(2.0) + time.width,
            Piece::Chip { glyph, caption, text, .. } => {
                let mut w = 0.0;
                if glyph.is_some() {
                    w += m.glyph;
                }
                for l in [caption, text].into_iter().flatten() {
                    if w > 0.0 {
                        w += m.glyph_gap;
                    }
                    w += l.width;
                }
                w
            }
        }
    }

    /// Workspace pills reach the island's edge more closely than text.
    fn edge(&self, m: &Metrics) -> f32 {
        match self {
            Piece::Workspaces { .. } => m.pad,
            _ => m.inner,
        }
    }

    /// Whether this is the widget `hit` points at.
    fn owns(&self, hit: &Hit) -> bool {
        match (self, hit) {
            (Piece::Workspaces { .. }, Hit::Workspace(_)) | (Piece::Clock { .. }, Hit::Date | Hit::Time) => true,
            (Piece::Chip { module, .. }, Hit::Module(hovered)) => module == hovered,
            _ => false,
        }
    }
}

/// Measures one widget; `None` hides it (nothing to show).
unsafe fn piece(
    f: &Factories,
    gfx: &Gfx,
    model: &Model,
    module: &Module,
    m: &Metrics,
    title_max: f32,
) -> Option<Piece> {
    let (style, live) = (&model.style, &model.live);
    let (w, h) = (model.rect.w as f32, model.rect.h as f32);
    let fg = style.foreground;
    let label = |format, text: &str, max_w| gfx.labels.get(f, format, text, max_w, h);
    let chip = |glyph: Option<Glyph>, caption: Option<&str>, text: Option<&str>, strong: bool, max: f32, color| {
        let caption = caption.and_then(|c| label(&gfx.regular, c, w));
        let text = text.and_then(|t| label(if strong { &gfx.mono_strong } else { &gfx.regular }, t, max));
        Some(Piece::Chip { module: module.clone(), glyph, caption, text, color })
    };
    match module {
        Module::Workspaces => Some(workspaces(f, gfx, &model.state, m, w)),
        Module::Window => {
            if let Some((msg, _)) = &model.notice {
                let title = label(&gfx.strong, msg, title_max)?;
                return Some(Piece::Window { title, color: rgba(style.accent, 1.0), icon: 0, icon_w: 0.0 });
            }
            if model.state.title.is_empty() || title_max <= 0.0 {
                return None;
            }
            let title = label(&gfx.regular, &model.state.title, title_max)?;
            let icon = gfx.icon.as_ref().map_or(0, |(handle, _)| *handle);
            Some(Piece::Window { title, color: rgba(fg, 0.92), icon, icon_w: icon_width(gfx, model, m) })
        }
        Module::Clock => Some(Piece::Clock {
            date: label(&gfx.regular, &live.date, w)?,
            time: label(&gfx.mono_strong, &live.time, w)?,
        }),
        Module::Network => chip(Some(Glyph::Network(live.status?)), None, None, false, 0.0, rgba(fg, 1.0)),
        Module::Bluetooth => {
            let st = live.status?;
            st.bluetooth?;
            chip(Some(Glyph::Bluetooth(st)), None, None, false, 0.0, rgba(fg, 1.0))
        }
        Module::Cpu => chip(
            Some(Glyph::Ring(live.cpu as f32 / 100.0)),
            Some("CPU"),
            Some(&format!("{}%", live.cpu)),
            true,
            w,
            rgba(fg, 0.95),
        ),
        Module::Memory => chip(
            Some(Glyph::Ring(live.memory as f32 / 100.0)),
            Some("RAM"),
            Some(&format!("{}%", live.memory)),
            true,
            w,
            rgba(fg, 0.95),
        ),
        Module::Volume => {
            let (percent, muted) = live.volume?;
            let text = if muted { "Muted".to_string() } else { format!("{percent}%") };
            let color = rgba(fg, if muted { 0.5 } else { 0.95 });
            chip(Some(Glyph::Speaker(percent as f32 / 100.0, muted)), None, Some(&text), !muted, w, color)
        }
        Module::Custom(name) => {
            let text = live.custom(name);
            if text.is_empty() {
                return None;
            }
            chip(None, None, Some(text), false, (320.0 * style.scale).round(), rgba(fg, 0.92))
        }
    }
}

/// The room the window icon takes in front of the title.
fn icon_width(gfx: &Gfx, model: &Model, m: &Metrics) -> f32 {
    if gfx.icon.is_some() && model.notice.is_none() {
        (16.0 * m.s).round() + (9.0 * m.s).round()
    } else {
        0.0
    }
}

/// The widgets of one side of the bar, where they go, and what was hovered.
#[derive(Default)]
struct Group {
    pieces: Vec<Piece>,
    start: f32,
    width: f32,
    hover: Option<Hit>,
    /// Clickable x-ranges, known once it was painted.
    hits: Vec<(f32, f32, Hit)>,
}

impl Group {
    fn new(pieces: Vec<Piece>, m: &Metrics, hover: Option<&Hit>) -> Group {
        let width = match (pieces.first(), pieces.last()) {
            (Some(first), Some(last)) => {
                let content: f32 = pieces.iter().map(|p| p.width(m)).sum();
                content + m.gap * (pieces.len() - 1) as f32 + first.edge(m) + last.edge(m)
            }
            _ => 0.0,
        };
        let hover = hover.filter(|hit| pieces.iter().any(|p| p.owns(hit))).cloned();
        Group { pieces, start: 0.0, width, hover, hits: Vec::new() }
    }

    fn looks_like(&self, other: &Group) -> bool {
        self.start == other.start
            && self.width == other.width
            && self.hover == other.hover
            && self.pieces == other.pieces
    }

    /// The pixel columns it covers (none if it is empty).
    fn columns(&self) -> Option<(i32, i32)> {
        (self.width > 0.0).then(|| (self.start.floor() as i32, (self.start + self.width).ceil() as i32))
    }
}

/// Measures the bar's three groups and works out where they go.
unsafe fn arrange(f: &Factories, gfx: &Gfx, model: &Model, m: &Metrics) -> [Group; 3] {
    let style = &model.style;
    let (w, s) = (model.rect.w as f32, m.s);
    // The sides first; the centre group (usually the window title) gets
    // the room left between them.
    let build = |side: &mut dyn Iterator<Item = &Module>, title_max: f32| -> Group {
        let pieces = side.filter_map(|module| piece(f, gfx, model, module, m, title_max)).collect();
        Group::new(pieces, m, model.hover.as_ref())
    };
    let [left, middle, right] = &style.modules;
    let side_title = (w * 0.25).round();
    let left = build(&mut left.iter(), side_title);
    let mut right = build(&mut right.iter(), side_title);
    right.start = w - right.width;
    let outer_gap = (10.0 * s).round();
    // Centred on the bar when possible, else in whatever room is left.
    let centred_room = w - 2.0 * left.width.max(right.width) - 2.0 * outer_gap;
    let free_room = w - left.width - right.width - 2.0 * outer_gap;
    let room = if centred_room > 200.0 * s { centred_room } else { free_room };
    // A notice replaces the title, or comes first where there is none.
    let notice = if model.notice.is_some() && !style.uses(&Module::Window) { &[Module::Window][..] } else { &[] };
    let middle = || notice.iter().chain(middle);
    let without_title = build(&mut middle().filter(|m| **m != Module::Window), 0.0).width;
    let icon_w = icon_width(gfx, model, m);
    let title_max = (room.min(w * 0.5) - without_title - 2.0 * m.inner - icon_w - m.gap).max(0.0);
    let mut center = build(&mut middle(), title_max);
    center.start =
        ((w - center.width) / 2.0).max(left.width + outer_gap).min(w - right.width - outer_gap - center.width);
    [left, center, right]
}

// ----- painting ---------------------------------------------------------------

/// Brings the bar's surface up to date. Returns the pixel columns that
/// changed, or `None` if it already looked right.
unsafe fn draw(f: &Factories, model: &mut Model) -> windows::core::Result<Option<(i32, i32)>> {
    if model.gfx.is_none() {
        model.gfx = Some(create_gfx(f, &model.style, model.rect.w, model.rect.h)?);
    }
    if model.notice.as_ref().is_some_and(|(_, until)| Instant::now() >= *until) {
        model.notice = None;
    }
    // Keep the focused window's icon bitmap current.
    if let Some(gfx) = &mut model.gfx {
        let icon = model.state.icon;
        if gfx.icon.as_ref().map_or(0, |(handle, _)| *handle) != icon {
            gfx.icon = if icon != 0 { icon_bitmap(f, gfx.canvas.target(), icon).map(|b| (icon, b)) } else { None };
        }
    }
    let gfx = model.gfx.as_ref().expect("just created");
    let m = Metrics::new(&model.style, model.rect.h as f32);
    let mut groups = arrange(f, gfx, model, &m);
    gfx.labels.end_frame();

    // Repaint from the first to the last column that changed. Between two
    // ticks that is usually one group, if anything.
    let full = (0, model.rect.w);
    let mut dirty: Option<(i32, i32)> = None;
    let mut mark = |columns: Option<(i32, i32)>| {
        if let Some((l, r)) = columns {
            let (dl, dr) = dirty.unwrap_or((l, r));
            dirty = Some((dl.min(l).max(full.0), dr.max(r).min(full.1)));
        }
    };
    match &gfx.painted {
        Some(painted) => {
            for (new, old) in groups.iter().zip(painted) {
                let slides = model.animating && new.pieces.iter().any(|p| matches!(p, Piece::Workspaces { .. }));
                if slides || !new.looks_like(old) {
                    mark(old.columns());
                    mark(new.columns());
                }
            }
        }
        None => mark(Some(full)),
    }
    let Some((l, r)) = dirty.filter(|(l, r)| l < r) else { return Ok(None) };

    let mut indicator = model.indicator;
    gfx.canvas.begin(l, r);
    if model.style.full {
        // One tinted strip (over the blur, when on) with a hairline along
        // the bottom.
        let (left, right, h) = (l as f32, r as f32, m.h);
        let (target, brush) = (gfx.canvas.target(), &gfx.brush);
        brush.SetColor(&rgba(model.style.background, model.style.opacity));
        target.FillRectangle(&D2D_RECT_F { left, top: 0.0, right, bottom: h }, brush);
        brush.SetColor(&rgba(model.style.foreground, 0.08));
        target.FillRectangle(&D2D_RECT_F { left, top: h - 1.0, right, bottom: h }, brush);
    }
    for (i, group) in groups.iter_mut().enumerate() {
        group.hits = match (&gfx.painted, group.columns()) {
            (_, Some((gl, gr))) if gl < r && gr > l => paint_group(f, gfx, model, &m, group, &mut indicator),
            (Some(painted), _) => painted[i].hits.clone(),
            _ => Vec::new(),
        };
    }
    gfx.canvas.end(l, r)?;

    model.hits = groups.iter().flat_map(|g| g.hits.iter().cloned()).collect();
    model.animating = indicator.is_some_and(|ind| !ind.done());
    model.indicator = indicator;
    if let Some(gfx) = &mut model.gfx {
        gfx.painted = Some(groups);
    }
    Ok(Some((l, r)))
}

/// Paints one group: its island and its widgets. Returns the clickable
/// ranges.
unsafe fn paint_group(
    f: &Factories,
    gfx: &Gfx,
    model: &Model,
    m: &Metrics,
    group: &Group,
    indicator: &mut Option<Indicator>,
) -> Vec<(f32, f32, Hit)> {
    let style = &model.style;
    let (h, s) = (m.h, m.s);
    let (target, brush) = (gfx.canvas.target(), &gfx.brush);
    let fill = |r: &D2D1_ROUNDED_RECT, color: D2D1_COLOR_F| {
        brush.SetColor(&color);
        target.FillRoundedRectangle(r, brush);
    };
    let text = |l: &Label, x: f32, color: D2D1_COLOR_F| {
        brush.SetColor(&color);
        target.DrawTextLayout(Vector2 { X: x, Y: 0.0 }, &l.layout, brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
    };
    let hovered = |hit: &Hit| group.hover.as_ref() == Some(hit);
    let highlight = |l: f32, r: f32| {
        fill(&rounded(l, m.hover_inset, r, h - m.hover_inset, (m.pill_h * 0.32).round()), rgba(style.foreground, 0.10));
    };
    let mut hits = Vec::new();
    if !style.full {
        // An island: a flat rounded shape with a hairline border.
        let (l, r) = (group.start, group.start + group.width);
        fill(&rounded(l, 0.0, r, h, style.radius), rgba(style.background, style.opacity));
        crate::gfx::border(target, brush, (l, 0.0, r, h), style.radius, rgba(style.foreground, 0.10));
    }
    let cy = h / 2.0;
    let mut x = group.start + group.pieces.first().map_or(0.0, |p| p.edge(m));
    for (i, piece) in group.pieces.iter().enumerate() {
        if i > 0 {
            x += m.gap;
        }
        let pw = piece.width(m);
        match piece {
            Piece::Workspaces { pills, focused, .. } => {
                let radius = (m.pill_h * 0.32).round();
                if let Some(active) = pills.iter().find(|p| p.item.active) {
                    let to = (x + active.x, active.width);
                    let ind = match *indicator {
                        Some(ind) if ind.to == to => ind,
                        Some(ind) => Indicator { from: ind.current(), to, start: Instant::now() },
                        None => Indicator { from: to, to, start: Instant::now() },
                    };
                    *indicator = Some(ind);
                    let (ix, iw) = ind.current();
                    let accent = if *focused { style.accent } else { style.muted };
                    fill(&rounded(ix, m.pad, ix + iw, m.pad + m.pill_h, radius), rgba(accent, 1.0));
                }
                for Pill { item, number, x: px, width } in pills {
                    let px = x + px;
                    let color = if item.active {
                        rgba(style.background, 1.0)
                    } else {
                        if hovered(&Hit::Workspace(item.index)) {
                            fill(
                                &rounded(px, m.pad, px + width, m.pad + m.pill_h, radius),
                                rgba(style.foreground, 0.12),
                            );
                        }
                        if item.agent {
                            rgba(style.accent, 1.0)
                        } else if item.occupied {
                            rgba(style.foreground, 0.9)
                        } else {
                            rgba(style.muted, 1.0)
                        }
                    };
                    text(number, px + (width - number.width) / 2.0, color);
                    hits.push((px, px + width, Hit::Workspace(item.index)));
                }
            }
            Piece::Window { title, color, icon, icon_w } => {
                if let (Some((_, bitmap)), true) = (&gfx.icon, *icon != 0) {
                    let size = (16.0 * s).round();
                    let top = ((h - size) / 2.0).round();
                    let dest = D2D_RECT_F { left: x, top, right: x + size, bottom: top + size };
                    target.DrawBitmap(bitmap, Some(&dest), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
                }
                text(title, x + icon_w, *color);
            }
            Piece::Clock { date, time } => {
                let dot = (3.0 * s).max(2.0);
                let sep = (9.0 * s).round();
                text(date, x, rgba(style.foreground, 0.6));
                hits.push((x - m.hover_pad, x + date.width + sep / 2.0, Hit::Date));
                let mut cx = x + date.width + sep;
                fill(&rounded(cx, cy - dot / 2.0, cx + dot, cy + dot / 2.0, dot / 2.0), rgba(style.accent, 0.9));
                cx += dot + sep;
                text(time, cx, rgba(style.foreground, 1.0));
                hits.push((cx - sep / 2.0, cx + time.width + m.hover_pad, Hit::Time));
            }
            Piece::Chip { module, glyph, caption, text: label_text, color } => {
                let hit_kind = Hit::Module(module.clone());
                let clickable = match module {
                    Module::Custom(name) => style.custom.get(name).is_some_and(|c| {
                        [&c.on_click, &c.on_right_click, &c.on_scroll_up, &c.on_scroll_down]
                            .iter()
                            .any(|cmd| !cmd.is_empty())
                    }),
                    _ => true,
                };
                let (hl, hr) = (x - m.hover_pad, x + pw + m.hover_pad);
                if clickable && hovered(&hit_kind) {
                    highlight(hl, hr);
                }
                let mut cx = x;
                if let Some(glyph) = glyph {
                    let painter = Icon { f, target, brush, round: &gfx.round, x: cx, cy, size: m.glyph };
                    match *glyph {
                        Glyph::Network(st) => painter.network(&st, style.foreground),
                        Glyph::Bluetooth(st) => painter.bluetooth(st.bluetooth, style.foreground, style.accent),
                        Glyph::Ring(v) => {
                            // Calm until busy: the ring turns to the accent colour above 80%.
                            let lit = if v > 0.8 { rgba(style.accent, 1.0) } else { rgba(style.foreground, 0.85) };
                            painter.ring(v, (2.2 * s).max(1.5), lit, rgba(style.foreground, 0.16))
                        }
                        Glyph::Speaker(level, muted) => {
                            painter.speaker(level, muted, *color, rgba(style.foreground, 0.2))
                        }
                    }
                    cx += m.glyph;
                }
                if let Some(caption) = caption {
                    cx += m.glyph_gap;
                    text(caption, cx, rgba(style.foreground, 0.45));
                    cx += caption.width;
                }
                if let Some(l) = label_text {
                    if cx > x {
                        cx += m.glyph_gap;
                    }
                    text(l, cx, *color);
                }
                if clickable {
                    hits.push((hl, hr, hit_kind));
                }
            }
        }
        x += pw;
    }
    hits
}

unsafe fn create_gfx(f: &Factories, style: &Style, w: i32, h: i32) -> windows::core::Result<Gfx> {
    let canvas = Canvas::new(f, w, h)?;
    let brush = canvas.target().CreateSolidColorBrush(&rgba(0, 1.0), None)?;
    let round = f.d2d.CreateStrokeStyle(
        &D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 1.0,
            dashStyle: D2D1_DASH_STYLE_SOLID,
            dashOffset: 0.0,
        },
        None,
    )?;
    Ok(Gfx {
        canvas,
        brush,
        regular: crate::gfx::font_format(f, &style.font, 450, style.font_px)?,
        strong: crate::gfx::font_format(f, &style.font, 650, style.font_px)?,
        mono: crate::gfx::font_format(f, &style.font_mono, 450, style.font_px)?,
        mono_strong: crate::gfx::font_format(f, &style.font_mono, 600, style.font_px)?,
        round,
        icon: None,
        labels: Labels::default(),
        painted: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(title: &str, active: usize) -> BarState {
        let workspaces =
            (0..5).map(|index| WsItem { index, active: index == active, occupied: index < 3, agent: index == 4 });
        BarState { workspaces: workspaces.collect(), title: title.into(), icon: 0, focused_monitor: true }
    }

    /// Lets the workspace indicator arrive, so that frames do not depend on
    /// the time.
    fn settle(model: &mut Model) {
        if let Some(indicator) = &mut model.indicator {
            indicator.start -= SLIDE_DURATION;
        }
    }

    /// What happens to the bar, and how.
    type Change<'a> = (&'a str, &'a dyn Fn(&mut Model));

    /// Whatever changed, repainting only that must look exactly like
    /// repainting everything.
    #[test]
    fn partial_repaints_match_full_ones() {
        crate::gfx::init();
        let palette = crate::theme::palette_from_seed([0x8a, 0xad, 0xf4], false);
        let mut cfg = config::Config::default().bar;
        for (style, scale) in [(config::BarStyle::Islands, 1.0), (config::BarStyle::Full, 1.25)] {
            cfg.style = style;
            let rect = Rect::new(0, 0, 1908, (26.0 * scale) as i32);
            let mut model = Model::new(rect, Style::new(&cfg, &palette, scale));
            model.live =
                Live { time: "21:46".into(), date: "Sun 22 Nov".into(), cpu: 7, memory: 48, ..Live::default() };
            model.state = state("A window", 0);
            let status = Status { internet: true, bluetooth: Some(status::Bluetooth::On), ..Status::default() };
            let changes: [Change; 11] = [
                ("the first frame", &|_| {}),
                ("nothing", &|_| {}),
                ("cpu", &|m| m.live.cpu = 100),
                ("a wider right side", &|m| m.live.volume = Some((40, false))),
                ("status", &|m| m.live.status = Some(status)),
                ("title", &|m| m.state = state("Another window with a much longer title", 0)),
                ("workspace and title", &|m| m.state = state("x", 3)),
                ("hover", &|m| m.hover = Some(Hit::Module(Module::Cpu))),
                ("a notice", &|m| m.notice = Some(("config reloaded".into(), Instant::now() + NOTICE_DURATION))),
                ("no notice, no hover", &|m| (m.notice, m.hover) = (None, None)),
                ("no title", &|m| m.state = state("", 3)),
            ];
            crate::gfx::with_factories(|f| unsafe {
                for (what, change) in changes {
                    change(&mut model);
                    draw(f, &mut model).unwrap();
                    settle(&mut model);
                    let columns = draw(f, &mut model).unwrap();
                    assert!(!model.animating);
                    if what == "nothing" {
                        assert_eq!(columns, None);
                    }
                    let partial = model.gfx.as_ref().unwrap().canvas.pixels().to_vec();
                    let hits = std::mem::take(&mut model.hits);
                    model.gfx.as_mut().unwrap().painted = None;
                    assert_eq!(draw(f, &mut model).unwrap(), Some((0, rect.w)));
                    assert!(partial == model.gfx.as_ref().unwrap().canvas.pixels(), "{style:?}: after {what}");
                    assert!(partial.iter().any(|&b| b != 0));
                    assert_eq!(hits, model.hits, "{style:?}: after {what}");
                }
            })
            .expect("Direct2D");
        }
        crate::gfx::shutdown();
    }
}
