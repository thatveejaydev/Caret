//! Drawing: Direct2D (software render target, so no GPU driver is loaded) + DirectWrite.
//! All coordinates are DIPs; the render target's DPI maps them to pixels.

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use windows::core::{w, Interface, BOOL, HSTRING};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows_numerics::Vector2;

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl R {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn inset(&self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy, (self.w - 2.0 * dx).max(0.0), (self.h - 2.0 * dy).max(0.0))
    }
    fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h }
    }
}

/// 0xRRGGBB + alpha.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct C(pub u32, pub f32);

impl C {
    pub const fn rgb(v: u32) -> Self {
        C(v, 1.0)
    }
    fn d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: ((self.0 >> 16) & 0xff) as f32 / 255.0,
            g: ((self.0 >> 8) & 0xff) as f32 / 255.0,
            b: (self.0 & 0xff) as f32 / 255.0,
            a: self.1,
        }
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

struct Factories {
    d2d: ID2D1Factory1,
    dw: IDWriteFactory,
    round: ID2D1StrokeStyle,
    formats: RefCell<HashMap<(String, u32, bool, u8), IDWriteTextFormat>>,
}

thread_local! {
    static F: Factories = unsafe { Factories::new() }.expect("Direct2D/DirectWrite unavailable");
}

impl Factories {
    unsafe fn new() -> windows::core::Result<Self> {
        let d2d: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let round: ID2D1StrokeStyle = d2d.cast::<ID2D1Factory>()?.CreateStrokeStyle(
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
        Ok(Self { d2d, dw, round, formats: RefCell::new(HashMap::new()) })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// A cached single-line text format, vertically centred in its layout box.
pub fn format(family: &str, size: f32, bold: bool, align: Align) -> IDWriteTextFormat {
    let key = (family.to_string(), (size * 10.0) as u32, bold, align as u8);
    F.with(|f| {
        if let Some(t) = f.formats.borrow().get(&key) {
            return t.clone();
        }
        let t = unsafe {
            let t = f
                .dw
                .CreateTextFormat(
                    &HSTRING::from(family),
                    None,
                    if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL },
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-us"),
                )
                .expect("text format");
            let _ = t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let _ = t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = t.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            let sign = f.dw.CreateEllipsisTrimmingSign(&t).ok();
            let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            let _ = t.SetTrimming(&trim, sign.as_ref());
            t
        };
        f.formats.borrow_mut().insert(key, t.clone());
        t
    })
}

pub fn ui(size: f32) -> IDWriteTextFormat {
    format("Segoe UI", size, false, Align::Left)
}

pub fn layout(text: &str, fmt: &IDWriteTextFormat, max_w: f32, max_h: f32) -> Option<IDWriteTextLayout> {
    F.with(|f| unsafe { f.dw.CreateTextLayout(&wide(text), fmt, max_w.max(0.0), max_h.max(0.0)).ok() })
}

/// Width of `text` in DIPs.
pub fn measure(text: &str, fmt: &IDWriteTextFormat) -> f32 {
    let Some(l) = layout(text, fmt, 10000.0, 100.0) else { return 0.0 };
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe {
        let _ = l.GetMetrics(&mut m);
    }
    m.widthIncludingTrailingWhitespace
}

/// Wrapped paragraph height.
pub fn wrapped_layout(text: &str, size: f32, width: f32) -> Option<(IDWriteTextLayout, f32)> {
    let fmt = F.with(|f| unsafe {
        f.dw.CreateTextFormat(
            w!("Segoe UI"),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-us"),
        )
        .ok()
    })?;
    let l = layout(text, &fmt, width, 10000.0)?;
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe {
        let _ = l.GetMetrics(&mut m);
    }
    Some((l, m.height))
}

/// Caret x offset of the `idx`-th UTF-16 position in `text`.
pub fn caret_x(text: &str, fmt: &IDWriteTextFormat, idx: usize) -> f32 {
    let Some(l) = layout(text, fmt, 10000.0, 100.0) else { return 0.0 };
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let mut m = DWRITE_HIT_TEST_METRICS::default();
    unsafe {
        let _ = l.HitTestTextPosition(idx as u32, false, &mut x, &mut y, &mut m);
    }
    x
}

/// UTF-16 position nearest to `x`.
pub fn hit_index(text: &str, fmt: &IDWriteTextFormat, x: f32) -> usize {
    let Some(l) = layout(text, fmt, 10000.0, 100.0) else { return 0 };
    let (mut trailing, mut inside) = (BOOL(0), BOOL(0));
    let mut m = DWRITE_HIT_TEST_METRICS::default();
    unsafe {
        let _ = l.HitTestPoint(x, 1.0, &mut trailing, &mut inside, &mut m);
    }
    m.textPosition as usize + if trailing.as_bool() { m.length as usize } else { 0 }
}

// ---- monospace terminal font ------------------------------------------------

pub struct Mono {
    pub faces: [IDWriteFontFace; 4], // regular, bold, italic, bold italic
    pub size: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub baseline: f32,
    pub fallback: [IDWriteTextFormat; 2],
}

impl Mono {
    /// `families`: CSS-like list, e.g. "Cascadia Mono, Consolas, monospace".
    pub fn new(families: &str, size: f32, scale: f32) -> Option<Mono> {
        F.with(|f| unsafe {
            let mut coll = None;
            f.dw.GetSystemFontCollection(&mut coll, false).ok()?;
            let coll: IDWriteFontCollection = coll?;
            let mut found = None;
            for name in families.split(',').map(|s| s.trim().trim_matches(|c| c == '"' || c == '\'')) {
                let name = if name.eq_ignore_ascii_case("monospace") { "Consolas" } else { name };
                if name.is_empty() {
                    continue;
                }
                let (mut idx, mut exists) = (0u32, BOOL(0));
                if coll.FindFamilyName(&HSTRING::from(name), &mut idx, &mut exists).is_ok() && exists.as_bool() {
                    found = Some((name.to_string(), coll.GetFontFamily(idx).ok()?));
                    break;
                }
            }
            let (family, fam) = match found {
                Some(x) => x,
                None => {
                    let (mut idx, mut exists) = (0u32, BOOL(0));
                    coll.FindFamilyName(w!("Consolas"), &mut idx, &mut exists).ok()?;
                    ("Consolas".to_string(), coll.GetFontFamily(idx).ok()?)
                }
            };
            let face = |weight, style| -> Option<IDWriteFontFace> {
                fam.GetFirstMatchingFont(weight, DWRITE_FONT_STRETCH_NORMAL, style).ok()?.CreateFontFace().ok()
            };
            let faces = [
                face(DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL)?,
                face(DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_NORMAL)?,
                face(DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_ITALIC)?,
                face(DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_ITALIC)?,
            ];
            let mut m = DWRITE_FONT_METRICS::default();
            faces[0].GetMetrics(&mut m);
            let em = size / m.designUnitsPerEm as f32;
            let cp = ['0' as u32];
            let mut gi = [0u16];
            faces[0].GetGlyphIndices(cp.as_ptr(), 1, gi.as_mut_ptr()).ok()?;
            let mut gm = [DWRITE_GLYPH_METRICS::default()];
            faces[0].GetDesignGlyphMetrics(gi.as_ptr(), 1, gm.as_mut_ptr(), false).ok()?;
            let snap = |v: f32| (v * scale).round().max(1.0) / scale;
            // Like xterm.js: fractional cell width, line height rounded to whole pixels.
            let cell_w = gm[0].advanceWidth as f32 * em;
            let ascent = m.ascent as f32 * em;
            let descent = m.descent as f32 * em;
            let cell_h = ((ascent + descent) * scale).round().max(1.0) / scale;
            let baseline = snap(ascent + (cell_h - ascent - descent) / 2.0);
            let fb = |weight| {
                let t = f
                    .dw
                    .CreateTextFormat(&HSTRING::from(family.as_str()), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))
                    .ok()?;
                let _ = t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                let _ = t.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                let _ = t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                Some(t)
            };
            Some(Mono {
                faces,
                fallback: [fb(DWRITE_FONT_WEIGHT_NORMAL)?, fb(DWRITE_FONT_WEIGHT_BOLD)?],
                size,
                cell_w,
                cell_h,
                baseline,
            })
        })
    }

    /// Glyph indices for `cps` in face `fi` (0 = missing).
    pub fn glyphs(&self, fi: usize, cps: &[u32], out: &mut Vec<u16>) {
        out.clear();
        out.resize(cps.len(), 0);
        unsafe {
            let _ = self.faces[fi].GetGlyphIndices(cps.as_ptr(), cps.len() as u32, out.as_mut_ptr());
        }
    }
}

// ---- render target ------------------------------------------------------------

pub struct Canvas {
    rt: ID2D1HwndRenderTarget,
    brush: ID2D1SolidColorBrush,
    pub scale: f32,
    /// Executable icons as bitmaps for this target, keyed by (path, pixel size).
    icons: RefCell<HashMap<(String, u32), Option<ID2D1Bitmap>>>,
}

impl Canvas {
    pub fn new(hwnd: HWND, width: u32, height: u32, dpi: u32) -> Option<Canvas> {
        // CARET_D2D_HW=1 uses the GPU (faster, but loads the graphics driver: more memory).
        let hw = std::env::var("CARET_D2D_HW").map(|v| v == "1").unwrap_or(false);
        F.with(|f| unsafe {
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: if hw { D2D1_RENDER_TARGET_TYPE_DEFAULT } else { D2D1_RENDER_TARGET_TYPE_SOFTWARE },
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: dpi as f32,
                dpiY: dpi as f32,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let hprops = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U { width: width.max(1), height: height.max(1) },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            let rt = f.d2d.CreateHwndRenderTarget(&props, &hprops).ok()?;
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
            let brush = rt.CreateSolidColorBrush(&C::rgb(0).d2d(), None).ok()?;
            Some(Canvas { rt, brush, scale: dpi as f32 / 96.0, icons: RefCell::default() })
        })
    }

    pub fn resize(&self, width: u32, height: u32) {
        unsafe {
            let _ = self.rt.Resize(&D2D_SIZE_U { width: width.max(1), height: height.max(1) });
        }
    }

    pub fn set_dpi(&mut self, dpi: u32) {
        unsafe { self.rt.SetDpi(dpi as f32, dpi as f32) };
        self.scale = dpi as f32 / 96.0;
    }

    /// Round to the device pixel grid.
    pub fn snap(&self, v: f32) -> f32 {
        (v * self.scale).round() / self.scale
    }

    pub fn begin(&self, clear: C) {
        unsafe {
            self.rt.BeginDraw();
            self.rt.Clear(Some(&clear.d2d()));
        }
    }

    /// False when the target was lost and must be recreated.
    pub fn end(&self) -> bool {
        unsafe { self.rt.EndDraw(None, None).is_ok() }
    }

    fn brush(&self, c: C) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c.d2d()) };
        &self.brush
    }

    pub fn fill(&self, r: R, c: C) {
        unsafe {
            self.rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
            self.rt.FillRectangle(&r.d2d(), self.brush(c));
            self.rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    pub fn round(&self, r: R, radius: f32, c: C) {
        let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
        unsafe { self.rt.FillRoundedRectangle(&rr, self.brush(c)) };
    }

    pub fn stroke_round(&self, r: R, radius: f32, c: C, width: f32) {
        let r = r.inset(width / 2.0, width / 2.0);
        let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
        unsafe { self.rt.DrawRoundedRectangle(&rr, self.brush(c), width, None) };
    }

    pub fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: C, width: f32, round_caps: bool) {
        let style = if round_caps { F.with(|f| Some(f.round.clone())) } else { None };
        unsafe {
            self.rt.DrawLine(Vector2 { X: x0, Y: y0 }, Vector2 { X: x1, Y: y1 }, self.brush(c), width, style.as_ref());
        }
    }

    /// Anti-aliased "play" triangle pointing right, centred in `r`, `h` tall, with softly
    /// rounded corners.
    pub fn play(&self, r: R, h: f32, c: C) {
        let w = h * 0.86;
        // The triangle's visual centre is a third of the way in from its flat side.
        let x0 = r.x + (r.w - w) / 2.0 + w * 0.08;
        let y0 = r.y + (r.h - h) / 2.0;
        let edge = 1.2; // the rounded stroke adds half of this outside
        let (x0, y0, w, h) = (x0 + edge / 2.0, y0 + edge / 2.0, w - edge, h - edge);
        F.with(|f| unsafe {
            let Ok(geo) = f.d2d.CreatePathGeometry() else { return };
            let Ok(sink) = geo.Open() else { return };
            sink.BeginFigure(Vector2 { X: x0, Y: y0 }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(Vector2 { X: x0 + w, Y: y0 + h / 2.0 });
            sink.AddLine(Vector2 { X: x0, Y: y0 + h });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_err() {
                return;
            }
            self.rt.FillGeometry(&geo, self.brush(c), None);
            self.rt.DrawGeometry(&geo, self.brush(c), edge, &f.round);
        });
    }

    pub fn text(&self, s: &str, fmt: &IDWriteTextFormat, r: R, c: C) {
        if s.is_empty() {
            return;
        }
        unsafe {
            self.rt.DrawText(
                &wide(s),
                fmt,
                &r.d2d(),
                self.brush(c),
                D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    pub fn text_layout(&self, l: &IDWriteTextLayout, x: f32, y: f32, c: C) {
        unsafe {
            self.rt.DrawTextLayout(Vector2 { X: x, Y: y }, l, self.brush(c), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
        }
    }

    /// Glyphs at fixed advances (terminal cells).
    pub fn glyphs(&self, face: &IDWriteFontFace, size: f32, glyphs: &[u16], advances: &[f32], x: f32, baseline: f32, c: C) {
        if glyphs.is_empty() {
            return;
        }
        let mut run = DWRITE_GLYPH_RUN {
            fontFace: ManuallyDrop::new(Some(face.clone())),
            fontEmSize: size,
            glyphCount: glyphs.len() as u32,
            glyphIndices: glyphs.as_ptr(),
            glyphAdvances: advances.as_ptr(),
            glyphOffsets: std::ptr::null(),
            isSideways: BOOL(0),
            bidiLevel: 0,
        };
        unsafe {
            self.rt.DrawGlyphRun(Vector2 { X: x, Y: baseline }, &run, self.brush(c), DWRITE_MEASURING_MODE_NATURAL);
            ManuallyDrop::drop(&mut run.fontFace);
        }
    }

    /// Draw an executable's icon into `r` (square, DIPs). False if it has no usable icon.
    pub fn icon(&self, path: &str, r: R) -> bool {
        let px = (r.w.min(r.h) * self.scale).round().max(1.0) as u32;
        let mut cache = self.icons.borrow_mut();
        let bmp = cache.entry((path.to_string(), px)).or_insert_with(|| {
            let pixels = exe_icon_pixels(path, px)?;
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0 * self.scale,
                dpiY: 96.0 * self.scale,
            };
            unsafe {
                self.rt
                    .CreateBitmap(D2D_SIZE_U { width: px, height: px }, Some(pixels.as_ptr() as _), px * 4, &props)
                    .ok()
            }
        });
        let Some(b) = bmp else { return false };
        let side = px as f32 / self.scale;
        let x = self.snap(r.x + (r.w - side) / 2.0);
        let y = self.snap(r.y + (r.h - side) / 2.0);
        let dst = R::new(x, y, side, side);
        unsafe {
            self.rt.DrawBitmap(&*b, Some(&dst.d2d()), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        }
        true
    }

    pub fn clip(&self, r: R) {
        unsafe { self.rt.PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_ALIASED) };
    }

    pub fn unclip(&self) {
        unsafe { self.rt.PopAxisAlignedClip() };
    }
}

/// Extract an executable's icon at `px`×`px` as premultiplied top-down BGRA.
fn exe_icon_pixels(path: &str, px: u32) -> Option<Vec<u8>> {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let mut name = [0u16; 260];
        let w = wide(path);
        let n = w.len().min(259);
        name[..n].copy_from_slice(&w[..n]);
        let mut icons = [HICON::default()];
        let got = PrivateExtractIconsW(&name, 0, px as i32, px as i32, Some(&mut icons), None, 0);
        if got == 0 || got == u32::MAX || icons[0].is_invalid() {
            return None;
        }
        let icon = icons[0];
        let out = (|| {
            let mut info = ICONINFO::default();
            GetIconInfo(icon, &mut info).ok()?;
            let dc = CreateCompatibleDC(None);
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: px as i32,
                    biHeight: -(px as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let len = (px * px * 4) as usize;
            let mut color = vec![0u8; len];
            let ok = !info.hbmColor.is_invalid()
                && GetDIBits(dc, info.hbmColor, 0, px, Some(color.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS) != 0;
            // Legacy icons without alpha: take transparency from the AND mask.
            if ok && color.chunks(4).all(|p| p[3] == 0) {
                let mut mask = vec![0u8; len];
                if GetDIBits(dc, info.hbmMask, 0, px, Some(mask.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS) != 0 {
                    for (c, m) in color.chunks_mut(4).zip(mask.chunks(4)) {
                        c[3] = if m[0] == 0 { 255 } else { 0 };
                    }
                }
            }
            let _ = DeleteDC(dc);
            if !info.hbmColor.is_invalid() {
                let _ = DeleteObject(info.hbmColor.into());
            }
            let _ = DeleteObject(info.hbmMask.into());
            if !ok {
                return None;
            }
            for p in color.chunks_mut(4) {
                let a = p[3] as u32;
                for c in &mut p[..3] {
                    *c = ((*c as u32 * a + 127) / 255) as u8;
                }
            }
            Some(color)
        })();
        let _ = DestroyIcon(icon);
        out
    }
}
