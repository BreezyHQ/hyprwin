//! Shared Direct2D / DirectWrite / WIC plumbing for hyprwin's own windows
//! (the bar and the launcher).
//!
//! Both are per-pixel-alpha layered windows: a frame is drawn with Direct2D
//! into a 32-bit DIB ([`Surface`]) through a DC render target, then pushed to
//! the screen with `UpdateLayeredWindow` ([`present`]).

use crate::layout::Rect;
use crate::win::wide;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::PCWSTR;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory, ID2D1RenderTarget, ID2D1SolidColorBrush,
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapDecoder, IWICBitmapSource,
    IWICImagingFactory, WICBitmapCacheOnLoad, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeMedianCut, WICBitmapUsePremultipliedAlpha, WICRect,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindowIndirect, ULW_ALPHA, UPDATELAYEREDWINDOWINFO};

/// Process-wide graphics factories (created once, on the main thread).
pub struct Factories {
    pub d2d: ID2D1Factory,
    pub dwrite: IDWriteFactory,
    pub wic: IWICImagingFactory,
}

thread_local! {
    static FACTORIES: RefCell<Option<Factories>> = const { RefCell::new(None) };
}

/// Initialises COM and the graphics factories for the current thread.
pub fn init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let d2d: windows::core::Result<ID2D1Factory> = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None);
        let dwrite: windows::core::Result<IDWriteFactory> = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED);
        let wic: windows::core::Result<IWICImagingFactory> =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER);
        match (d2d, dwrite, wic) {
            (Ok(d2d), Ok(dwrite), Ok(wic)) => {
                FACTORIES.with(|f| *f.borrow_mut() = Some(Factories { d2d, dwrite, wic }));
            }
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                error!("could not initialise Direct2D/DirectWrite/WIC: {e}");
            }
        }
    }
}

/// Releases the factories. Call last, after everything drawn with them is
/// gone: left to the thread-local destructor, they would be released during
/// process teardown, after the DLLs behind them have been unloaded.
pub fn shutdown() {
    BUILTIN.with(|b| b.borrow_mut().take());
    FACTORIES.with(|f| f.borrow_mut().take());
}

/// Runs `f` with the factories, if they were initialised.
pub fn with_factories<R>(f: impl FnOnce(&Factories) -> R) -> Option<R> {
    FACTORIES.with(|cell| cell.borrow().as_ref().map(f))
}

/// A 32-bit top-down DIB selected into a memory DC, the target of drawing.
pub struct Surface {
    pub dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
}

impl Surface {
    pub fn new(w: i32, h: i32) -> Option<Surface> {
        unsafe {
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            ReleaseDC(null_mut(), screen);
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            };
            let mut bits: *mut c_void = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap as HGDIOBJ);
            Some(Surface { dc, bitmap, old, bits: bits.cast() })
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap as HGDIOBJ);
            DeleteDC(self.dc);
        }
    }
}

/// How hyprwin draws: in software, with pixels as units.
///
/// The surfaces are small and have to end up in system memory either way, so
/// a hardware target would only add a copy back from the GPU to every frame,
/// and load the GPU driver (tens of megabytes) into hyprwin.
const SOFTWARE: D2D1_RENDER_TARGET_PROPERTIES = D2D1_RENDER_TARGET_PROPERTIES {
    r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
    dpiX: 96.0,
    dpiY: 96.0,
    usage: D2D1_RENDER_TARGET_USAGE_NONE,
    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
};

unsafe fn set_quality(f: &Factories, target: &ID2D1RenderTarget) {
    target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
    target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    // Crisper text: natural, symmetric rendering with full contrast.
    if let Ok(defaults) = f.dwrite.CreateRenderingParams() {
        if let Ok(params) = f.dwrite.CreateCustomRenderingParams(
            defaults.GetGamma(),
            1.0,
            0.0,
            windows::Win32::Graphics::DirectWrite::DWRITE_PIXEL_GEOMETRY_FLAT,
            windows::Win32::Graphics::DirectWrite::DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
        ) {
            target.SetTextRenderingParams(&params);
        }
    }
}

/// A DC render target and a reusable solid brush.
pub unsafe fn render_target(f: &Factories) -> windows::core::Result<(ID2D1DCRenderTarget, ID2D1SolidColorBrush)> {
    let target = f.d2d.CreateDCRenderTarget(&SOFTWARE)?;
    set_quality(f, &target);
    let brush = target.CreateSolidColorBrush(&rgba(0, 1.0), None)?;
    Ok((target, brush))
}

/// A fixed-size drawing that keeps its pixels between frames, so that a frame
/// can repaint and [`present`](Canvas::present) just a few columns.
///
/// Direct2D draws into a WIC bitmap, from which the changed columns are
/// copied to a [`Surface`]. That takes microseconds; a DC render target
/// instead costs a fifth of a millisecond per frame before drawing anything.
pub struct Canvas {
    target: ID2D1RenderTarget,
    bitmap: IWICBitmap,
    surface: Surface,
    size: (i32, i32),
}

impl Canvas {
    pub unsafe fn new(f: &Factories, w: i32, h: i32) -> windows::core::Result<Canvas> {
        let bitmap = f.wic.CreateBitmap(w as u32, h as u32, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let target = f.d2d.CreateWicBitmapRenderTarget(&bitmap, &SOFTWARE)?;
        set_quality(f, &target);
        let surface = Surface::new(w, h).ok_or_else(windows::core::Error::from_thread)?;
        Ok(Canvas { target, bitmap, surface, size: (w, h) })
    }

    /// The pixels last drawn (32-bit premultiplied BGRA).
    #[cfg(test)]
    pub fn pixels(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.surface.bits, (self.size.0 * self.size.1 * 4) as usize) }
    }

    pub fn target(&self) -> &ID2D1RenderTarget {
        &self.target
    }

    /// Starts a frame that repaints the columns from `l` to `r` (exclusive),
    /// and clears them.
    pub unsafe fn begin(&self, l: i32, r: i32) {
        self.target.BeginDraw();
        let clip = D2D_RECT_F { left: l as f32, top: 0.0, right: r as f32, bottom: self.size.1 as f32 };
        self.target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
        self.target.Clear(Some(&rgba(0, 0.0)));
    }

    /// Ends the frame started with the same columns.
    pub unsafe fn end(&self, l: i32, r: i32) -> windows::core::Result<()> {
        self.target.PopAxisAlignedClip();
        self.target.EndDraw(None, None)?;
        let (w, h) = self.size;
        assert!(0 <= l && l < r && r <= w, "columns {l}..{r} of {w}");
        let (stride, offset) = (w as usize * 4, l as usize * 4);
        // The surface's pixels, from the first changed one to its end.
        let pixels = std::slice::from_raw_parts_mut(self.surface.bits.add(offset), stride * h as usize - offset);
        self.bitmap.CopyPixels(&WICRect { X: l, Y: 0, Width: r - l, Height: h }, stride as u32, pixels)
    }

    /// Shows the canvas in the layered window `hwnd` at `rect`, of which only
    /// the columns from `l` to `r` (exclusive) changed. Returns whether
    /// Windows took it.
    pub unsafe fn present(&self, hwnd: isize, rect: Rect, (l, r): (i32, i32)) -> bool {
        let dirty = RECT { left: l, top: 0, right: r, bottom: rect.h };
        update_window(hwnd, &self.surface, rect, 255, Some(&dirty))
    }
}

/// Points `target` at the first `w`×`h` pixels of `surface`.
pub unsafe fn bind(target: &ID2D1DCRenderTarget, surface: &Surface, w: i32, h: i32) -> windows::core::Result<()> {
    let bounds = RECT { left: 0, top: 0, right: w, bottom: h };
    target.BindDC(windows::Win32::Graphics::Gdi::HDC(surface.dc as _), &bounds as *const RECT as *const _)
}

/// Pushes the top-left `rect.w`×`rect.h` pixels of `surface` to the layered
/// window `hwnd`, placing it at `rect.x`, `rect.y`, with an overall opacity of
/// `alpha` (255 = as drawn), used for fade animations.
pub unsafe fn present(hwnd: isize, surface: &Surface, rect: Rect, alpha: u8) {
    update_window(hwnd, surface, rect, alpha, None);
}

/// [`present`], optionally of just the part that changed.
unsafe fn update_window(hwnd: isize, surface: &Surface, rect: Rect, alpha: u8, dirty: Option<&RECT>) -> bool {
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let (position, size, origin) =
        (POINT { x: rect.x, y: rect.y }, SIZE { cx: rect.w, cy: rect.h }, POINT { x: 0, y: 0 });
    let info = UPDATELAYEREDWINDOWINFO {
        cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
        hdcDst: null_mut(), // the screen
        pptDst: &position,
        psize: &size,
        hdcSrc: surface.dc,
        pptSrc: &origin,
        crKey: 0,
        pblend: &blend,
        dwFlags: ULW_ALPHA,
        prcDirty: dirty.map_or(null(), |r| r),
    };
    UpdateLayeredWindowIndirect(hwnd as HWND, &info) != 0
}

/// `COLORREF` plus alpha to a Direct2D colour.
pub fn rgba(c: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: (c & 0xFF) as f32 / 255.0,
        g: ((c >> 8) & 0xFF) as f32 / 255.0,
        b: ((c >> 16) & 0xFF) as f32 / 255.0,
        a,
    }
}

/// Square corners, snapped to whole pixels (`corner_radius = 0`), or rounded
/// ones (the default).
static SHARP: AtomicBool = AtomicBool::new(false);

/// Turns sharp corners on or off for every surface hyprwin draws.
pub fn set_sharp(sharp: bool) {
    SHARP.store(sharp, Ordering::Relaxed);
}

pub fn sharp() -> bool {
    SHARP.load(Ordering::Relaxed)
}

/// A surface: square and snapped to whole pixels when corners are sharp,
/// otherwise rounded with `radius`.
pub fn rounded(l: f32, t: f32, r: f32, b: f32, radius: f32) -> D2D1_ROUNDED_RECT {
    if sharp() {
        return D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F { left: l.round(), top: t.round(), right: r.round(), bottom: b.round() },
            radiusX: 0.0,
            radiusY: 0.0,
        };
    }
    shape(l, t, r, b, radius)
}

/// A rounded rectangle that stays rounded (parts of icons).
pub fn shape(l: f32, t: f32, r: f32, b: f32, radius: f32) -> D2D1_ROUNDED_RECT {
    let radius = radius.min((b - t) / 2.0).min((r - l) / 2.0);
    D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: l, top: t, right: r, bottom: b }, radiusX: radius, radiusY: radius }
}

/// A 1 px border just inside `(l, t, r, b)`: exact pixel lines when corners
/// are sharp, a rounded outline otherwise.
pub unsafe fn border(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    (l, t, r, b): (f32, f32, f32, f32),
    radius: f32,
    color: D2D1_COLOR_F,
) {
    brush.SetColor(&color);
    if sharp() {
        let (l, t, r, b) = (l.round(), t.round(), r.round(), b.round());
        for (x0, y0, x1, y1) in
            [(l, t, r, t + 1.0), (l, b - 1.0, r, b), (l, t + 1.0, l + 1.0, b - 1.0), (r - 1.0, t + 1.0, r, b - 1.0)]
        {
            target.FillRectangle(&D2D_RECT_F { left: x0, top: y0, right: x1, bottom: y1 }, brush);
        }
    } else {
        target.DrawRoundedRectangle(&shape(l + 0.5, t + 0.5, r - 0.5, b - 0.5, radius), brush, 1.0, None);
    }
}

/// A single-line, vertically centred text format that trims with "…".
pub unsafe fn text_format(f: &Factories, font: &str, weight: i32, px: f32) -> windows::core::Result<IDWriteTextFormat> {
    let name = wide(font);
    let format = f.dwrite.CreateTextFormat(
        PCWSTR(name.as_ptr()),
        None,
        DWRITE_FONT_WEIGHT(weight),
        DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL,
        px,
        windows::core::w!("en-us"),
    )?;
    format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
    let ellipsis = f.dwrite.CreateEllipsisTrimmingSign(&format)?;
    let trimming =
        DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
    format.SetTrimming(&trimming, &ellipsis)?;
    Ok(format)
}

/// A measured, single-line piece of text. Cloning only adds references.
#[derive(Clone, PartialEq)]
pub struct Label {
    pub layout: IDWriteTextLayout,
    pub width: f32,
}

pub unsafe fn label(f: &Factories, format: &IDWriteTextFormat, text: &str, max_w: f32, h: f32) -> Option<Label> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let layout = f.dwrite.CreateTextLayout(&utf16, format, max_w.max(1.0), h).ok()?;
    let mut metrics = DWRITE_TEXT_METRICS::default();
    layout.GetMetrics(&mut metrics).ok()?;
    Some(Label { layout, width: metrics.widthIncludingTrailingWhitespace.min(max_w).ceil() })
}

struct CachedLabel {
    /// Keeps the format alive, so that its address stays a valid key.
    format: IDWriteTextFormat,
    max_w: f32,
    h: f32,
    text: String,
    label: Label,
    /// The frame that last used it.
    frame: u32,
}

/// Text layouts kept from one frame to the next: shaping text costs far more
/// than drawing it, and most text on a frame was on the previous one too.
///
/// The layouts are shared between frames, so they must not be modified.
#[derive(Default)]
pub struct Labels {
    cached: RefCell<Vec<CachedLabel>>,
    frame: Cell<u32>,
}

impl Labels {
    /// Like [`label`], reusing the layout of an earlier frame if it has one.
    pub unsafe fn get(
        &self,
        f: &Factories,
        format: &IDWriteTextFormat,
        text: &str,
        max_w: f32,
        h: f32,
    ) -> Option<Label> {
        let mut cached = self.cached.borrow_mut();
        let frame = self.frame.get();
        if let Some(c) =
            cached.iter_mut().find(|c| c.text == text && c.max_w == max_w && c.h == h && c.format == *format)
        {
            c.frame = frame;
            return Some(c.label.clone());
        }
        let label = label(f, format, text, max_w, h)?;
        cached.push(CachedLabel { format: format.clone(), max_w, h, text: text.into(), label: label.clone(), frame });
        Some(label)
    }

    /// Ends a frame: forgets the layouts it did not use.
    pub fn end_frame(&self) {
        let frame = self.frame.get();
        self.cached.borrow_mut().retain(|c| c.frame == frame);
        self.frame.set(frame.wrapping_add(1));
    }
}

/// Converts a WIC image into a premultiplied Direct2D bitmap.
unsafe fn d2d_bitmap(
    wic: &IWICImagingFactory,
    target: &ID2D1RenderTarget,
    source: &IWICBitmapSource,
) -> Option<ID2D1Bitmap> {
    let converter = wic.CreateFormatConverter().ok()?;
    converter
        .Initialize(
            source,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )
        .ok()?;
    target.CreateBitmapFromWicBitmap(&converter, None).ok()
}

/// Converts an `HICON` (with its alpha channel) into a Direct2D bitmap.
pub unsafe fn icon_bitmap(f: &Factories, target: &ID2D1RenderTarget, hicon: isize) -> Option<ID2D1Bitmap> {
    let wic = &f.wic;
    let source = wic.CreateBitmapFromHICON(windows::Win32::UI::WindowsAndMessaging::HICON(hicon as _)).ok()?;
    d2d_bitmap(wic, target, &source.into())
}

/// Converts a 32-bit `HBITMAP` with premultiplied alpha (as returned by the
/// shell's image factory) into a Direct2D bitmap.
pub unsafe fn hbitmap_bitmap(f: &Factories, target: &ID2D1RenderTarget, hbitmap: isize) -> Option<ID2D1Bitmap> {
    let wic = &f.wic;
    let source = wic
        .CreateBitmapFromHBITMAP(
            windows::Win32::Graphics::Gdi::HBITMAP(hbitmap as _),
            windows::Win32::Graphics::Gdi::HPALETTE::default(),
            WICBitmapUsePremultipliedAlpha,
        )
        .ok()?;
    d2d_bitmap(wic, target, &source.into())
}

/// Like [`text_format`], but for a font loaded from a `.ttf`/`.otf` file
/// rather than an installed family (needs Windows 10 1703+).
pub unsafe fn text_format_from_file(
    f: &Factories,
    path: &std::path::Path,
    weight: i32,
    px: f32,
) -> windows::core::Result<IDWriteTextFormat> {
    use windows::core::Interface;
    use windows::Win32::Graphics::DirectWrite::IDWriteFactory5;
    let factory: IDWriteFactory5 = f.dwrite.cast()?;
    let builder = factory.CreateFontSetBuilder()?;
    let file_path = wide(&path.to_string_lossy());
    builder.AddFontFile(&f.dwrite.CreateFontFileReference(PCWSTR(file_path.as_ptr()), None)?)?;
    let collection = factory.CreateFontCollectionFromFontSet(&builder.CreateFontSet()?)?;
    let names = collection.GetFontFamily(0)?.GetFamilyNames()?;
    let mut family = vec![0u16; names.GetStringLength(0)? as usize + 1];
    names.GetString(0, &mut family)?;
    let format = f.dwrite.CreateTextFormat(
        PCWSTR(family.as_ptr()),
        &collection,
        DWRITE_FONT_WEIGHT(weight),
        DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL,
        px,
        windows::core::w!("en-us"),
    )?;
    format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
    let ellipsis = f.dwrite.CreateEllipsisTrimmingSign(&format)?;
    let trimming =
        DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
    format.SetTrimming(&trimming, &ellipsis)?;
    Ok(format)
}

/// Decodes an image file (PNG, JPEG, …) into a Direct2D bitmap, see
/// [`thumbnail`].
pub unsafe fn file_bitmap(
    f: &Factories,
    target: &ID2D1RenderTarget,
    path: &std::path::Path,
    px: u32,
) -> Option<ID2D1Bitmap> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::WICDecodeMetadataCacheOnDemand;
    let name = wide(&path.to_string_lossy());
    let decoder = f
        .wic
        .CreateDecoderFromFilename(PCWSTR(name.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
        .ok()?;
    thumbnail(f, target, &decoder, px)
}

/// Like [`file_bitmap`], for an image file that is in memory.
pub unsafe fn memory_bitmap(f: &Factories, target: &ID2D1RenderTarget, image: &[u8], px: u32) -> Option<ID2D1Bitmap> {
    use windows::Win32::Graphics::Imaging::WICDecodeMetadataCacheOnDemand;
    let stream = f.wic.CreateStream().ok()?;
    stream.InitializeFromMemory(image).ok()?;
    let decoder = f.wic.CreateDecoderFromStream(&stream, null(), WICDecodeMetadataCacheOnDemand).ok()?;
    thumbnail(f, target, &decoder, px)
}

/// The middle of an image's first frame, as a square of `px`×`px` pixels.
/// Only that stays in memory, not the whole image.
unsafe fn thumbnail(
    f: &Factories,
    target: &ID2D1RenderTarget,
    decoder: &IWICBitmapDecoder,
    px: u32,
) -> Option<ID2D1Bitmap> {
    let frame = decoder.GetFrame(0).ok()?;
    let (mut w, mut h) = (0, 0);
    frame.GetSize(&mut w, &mut h).ok()?;
    let side = w.min(h).max(1) as f32;
    let scaled = |length: u32| ((length as f32 * px as f32 / side).round() as u32).max(px);
    let (w, h) = (scaled(w), scaled(h));
    let scaler = f.wic.CreateBitmapScaler().ok()?;
    scaler.Initialize(&frame, w, h, WICBitmapInterpolationModeFant).ok()?;
    let clipper = f.wic.CreateBitmapClipper().ok()?;
    let middle = WICRect { X: (w - px) as i32 / 2, Y: (h - px) as i32 / 2, Width: px as i32, Height: px as i32 };
    clipper.Initialize(&scaler, &middle).ok()?;
    d2d_bitmap(&f.wic, target, &clipper.into())
}

/// Goeist and Goeist Mono, built into hyprwin (SIL Open Font License, see
/// `assets/fonts/OFL.txt`), so the default look needs no installed fonts.
static BUILTIN_FONTS: [(&str, &[u8]); 2] = [
    ("goeist", include_bytes!("../assets/fonts/Goeist-Variable.ttf")),
    ("goeist mono", include_bytes!("../assets/fonts/GoeistMono-Variable.ttf")),
];

/// (lower-case name, collection, family name as UTF-16).
type BuiltinFont = (String, windows::Win32::Graphics::DirectWrite::IDWriteFontCollection1, Vec<u16>);

thread_local! {
    /// The built-in fonts as font collections, by lower-case family name.
    static BUILTIN: RefCell<Option<Vec<BuiltinFont>>> =
        const { RefCell::new(None) };
}

/// Loads the built-in fonts from memory (needs Windows 10 1703+).
unsafe fn builtin_collections(f: &Factories) -> windows::core::Result<Vec<BuiltinFont>> {
    use windows::core::Interface;
    use windows::Win32::Graphics::DirectWrite::IDWriteFactory5;
    let factory: IDWriteFactory5 = f.dwrite.cast()?;
    let loader = factory.CreateInMemoryFontFileLoader()?;
    factory.RegisterFontFileLoader(&loader)?;
    let mut out = Vec::new();
    for (name, data) in BUILTIN_FONTS {
        let file = loader.CreateInMemoryFontFileReference(&factory, data.as_ptr().cast(), data.len() as u32, None)?;
        let builder = factory.CreateFontSetBuilder()?;
        builder.AddFontFile(&file)?;
        let collection = factory.CreateFontCollectionFromFontSet(&builder.CreateFontSet()?)?;
        let names = collection.GetFontFamily(0)?.GetFamilyNames()?;
        let mut family = vec![0u16; names.GetStringLength(0)? as usize + 1];
        names.GetString(0, &mut family)?;
        out.push((name.to_string(), collection, family));
    }
    Ok(out)
}

/// A text format for a built-in font, if `family` names one.
unsafe fn builtin_format(f: &Factories, family: &str, weight: i32, px: f32) -> Option<IDWriteTextFormat> {
    let wanted = family.trim().to_lowercase();
    if !BUILTIN_FONTS.iter().any(|(name, _)| *name == wanted) {
        return None;
    }
    BUILTIN.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            match builtin_collections(f) {
                Ok(fonts) => *cell = Some(fonts),
                Err(e) => {
                    warn!("could not load the built-in fonts: {e}");
                    *cell = Some(Vec::new());
                }
            }
        }
        let (_, collection, family) = cell.as_ref()?.iter().find(|(name, _, _)| *name == wanted)?;
        let format = f
            .dwrite
            .CreateTextFormat(
                PCWSTR(family.as_ptr()),
                collection,
                DWRITE_FONT_WEIGHT(weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                px,
                windows::core::w!("en-us"),
            )
            .ok()?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER).ok()?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).ok()?;
        let ellipsis = f.dwrite.CreateEllipsisTrimmingSign(&format).ok()?;
        let trimming =
            DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        format.SetTrimming(&trimming, &ellipsis).ok()?;
        Some(format)
    })
}

/// A text format for a font setting: a built-in font (Goeist, Goeist Mono),
/// an installed family, or a font file (falling back to Segoe UI if the file
/// cannot be loaded).
pub unsafe fn font_format(
    f: &Factories,
    font: &crate::config::FontSource,
    weight: i32,
    px: f32,
) -> windows::core::Result<IDWriteTextFormat> {
    match font {
        crate::config::FontSource::Family(family) => match builtin_format(f, family, weight, px) {
            Some(format) => Ok(format),
            None => text_format(f, family, weight, px),
        },
        crate::config::FontSource::File(path) => text_format_from_file(f, path, weight, px).or_else(|e| {
            warn!("could not load font {}: {e}", path.display());
            text_format(f, "Segoe UI Variable Text", weight, px)
        }),
    }
}
