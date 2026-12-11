//! The device-switch notification: a small semi-transparent rounded panel in
//! the top-left corner of the primary display that fades out on its own.
//!
//! A layered, click-through, never-activated topmost window drawn with
//! per-pixel alpha (`UpdateLayeredWindow`). GDI renders the text as coverage
//! masks (glyphs in the red channel, text in the blue, grayscale antialiased
//! on black); we then compose the premultiplied panel ourselves, so the
//! background is translucent while the text stays crisp and opaque.
//!
//! Lives on the thread that calls `show` (the hotkey thread), which pumps its
//! timers.

use std::cell::RefCell;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

pub struct Line {
    /// A Segoe Fluent Icons glyph.
    pub icon: char,
    pub text: String,
}

const HOLD_TIMER: usize = 1;
const FADE_TIMER: usize = 2;
const HOLD_MS: u32 = 1800;
const FADE_STEP_MS: u32 = 16;
const FADE_STEPS: u32 = 14;
/// Panel opacity: dark and see-through, like the system flyouts.
const PANEL_ALPHA: f32 = 0.78;
const PANEL_RGB: [f32; 3] = [28.0, 28.0, 28.0];
const TEXT_RGB: [f32; 3] = [255.0, 255.0, 255.0];
/// The brand orange (#F7630C).
const ICON_RGB: [f32; 3] = [247.0, 99.0, 12.0];

struct Osd {
    hwnd: HWND,
    fade: u32,
}

thread_local! {
    static OSD: RefCell<Option<Osd>> = const { RefCell::new(None) };
}

/// Shows (or replaces) the notification. Call from a thread with a message loop.
pub fn show(lines: Vec<Line>) {
    let Some(hwnd) = ensure_window() else { return };
    if render(hwnd, &lines).is_none() {
        return;
    }
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = KillTimer(Some(hwnd), FADE_TIMER);
        SetTimer(Some(hwnd), HOLD_TIMER, HOLD_MS, None);
    }
    OSD.with(|o| {
        if let Some(o) = o.borrow_mut().as_mut() {
            o.fade = 0;
        }
    });
}

fn ensure_window() -> Option<HWND> {
    if let Some(hwnd) = OSD.with(|o| o.borrow().as_ref().map(|o| o.hwnd)) {
        return Some(hwnd);
    }
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let class = w!("WutilsOsd");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            class,
            w!("Wutils"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        OSD.with(|o| *o.borrow_mut() = Some(Osd { hwnd, fade: 0 }));
        Some(hwnd)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wparam.0 == HOLD_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), HOLD_TIMER);
                SetTimer(Some(hwnd), FADE_TIMER, FADE_STEP_MS, None);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == FADE_TIMER => {
            let step = OSD.with(|o| {
                let mut o = o.borrow_mut();
                let o = o.as_mut()?;
                o.fade += 1;
                Some(o.fade)
            });
            let step = step.unwrap_or(FADE_STEPS);
            unsafe {
                if step >= FADE_STEPS {
                    let _ = KillTimer(Some(hwnd), FADE_TIMER);
                    let _ = ShowWindow(hwnd, SW_HIDE);
                } else {
                    let alpha = 255 - (255 * step / FADE_STEPS) as u8;
                    set_alpha(hwnd, alpha);
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn blend(alpha: u8) -> BLENDFUNCTION {
    BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 }
}

/// Changes only the overall opacity (the content stays).
fn set_alpha(hwnd: HWND, alpha: u8) {
    let b = blend(alpha);
    unsafe {
        let _ = UpdateLayeredWindow(hwnd, None, None, None, None, None, COLORREF(0), Some(&b), ULW_ALPHA);
    }
}

fn font(face: PCWSTR, px: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY, // grayscale: coverage lands equally in each channel
            0,
            face,
        )
    }
}

/// Draws `lines` into the window and places it. `None` if GDI failed.
fn render(hwnd: HWND, lines: &[Line]) -> Option<()> {
    unsafe {
        // Primary display's work area and scale.
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = dpi_x as f32 / 96.0;
        let px = |v: f32| (v * scale).round() as i32;

        let pad_x = px(16.0);
        let pad_y = px(12.0);
        let line_h = px(30.0);
        let icon_w = px(28.0);
        let max_text_w = px(460.0);

        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let icon_font = font(w!("Segoe Fluent Icons"), px(18.0), FW_NORMAL.0 as i32);
        let text_font = font(w!("Segoe UI Variable Text"), px(15.0), FW_SEMIBOLD.0 as i32);

        // Measure.
        let old_font = SelectObject(mem, text_font.into());
        let mut text_w = 0;
        let texts: Vec<Vec<u16>> = lines.iter().map(|l| l.text.encode_utf16().collect()).collect();
        for t in &texts {
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(mem, t, &mut size);
            text_w = text_w.max(size.cx);
        }
        let text_w = text_w.min(max_text_w);
        let width = pad_x * 2 + icon_w + text_w;
        let height = pad_y * 2 + line_h * lines.len() as i32;

        // 32-bit top-down DIB.
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            SelectObject(mem, old_font);
            let _ = DeleteObject(icon_font.into());
            let _ = DeleteObject(text_font.into());
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            return None;
        };
        let old_bmp = SelectObject(mem, dib.into());
        SetBkMode(mem, TRANSPARENT);

        // Coverage masks: icons in red, text in blue (they never overlap).
        for (i, (line, text)) in lines.iter().zip(&texts).enumerate() {
            let top = pad_y + line_h * i as i32;
            SelectObject(mem, icon_font.into());
            SetTextColor(mem, COLORREF(0x0000FF));
            let mut glyph: Vec<u16> = line.icon.to_string().encode_utf16().collect();
            let mut r = RECT { left: pad_x, top, right: pad_x + icon_w, bottom: top + line_h };
            DrawTextW(mem, &mut glyph, &mut r, DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX);

            SelectObject(mem, text_font.into());
            SetTextColor(mem, COLORREF(0xFF0000));
            let mut t = text.clone();
            let mut r = RECT { left: pad_x + icon_w, top, right: pad_x + icon_w + text_w, bottom: top + line_h };
            DrawTextW(mem, &mut t, &mut r, DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX | DT_END_ELLIPSIS);
        }
        let _ = GdiFlush();

        // Compose the premultiplied panel.
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, (width * height * 4) as usize);
        let radius = 8.0 * scale;
        let (w, h) = (width as f32, height as f32);
        for y in 0..height {
            for x in 0..width {
                let i = ((y * width + x) * 4) as usize;
                let icon = f32::from(pixels[i + 2]) / 255.0;
                let text = f32::from(pixels[i]) / 255.0;
                let shape = rounded_rect_coverage(x as f32 + 0.5, y as f32 + 0.5, w, h, radius);
                let bg_a = PANEL_ALPHA * shape;
                let fg_a = (icon + text).min(1.0) * shape;
                let out_a = fg_a + bg_a * (1.0 - fg_a);
                for c in 0..3 {
                    // BGRA byte order.
                    let fg = TEXT_RGB[c] * text + ICON_RGB[c] * icon;
                    let v = fg * shape + PANEL_RGB[c] * bg_a * (1.0 - fg_a);
                    pixels[i + 2 - c] = v.round().clamp(0.0, 255.0) as u8;
                }
                pixels[i + 3] = (out_a * 255.0).round() as u8;
            }
        }

        let pos = POINT { x: info.rcWork.left + px(24.0), y: info.rcWork.top + px(24.0) };
        let size = SIZE { cx: width, cy: height };
        let src = POINT::default();
        let b = blend(255);
        let _ = UpdateLayeredWindow(hwnd, Some(screen), Some(&pos), Some(&size), Some(mem), Some(&src), COLORREF(0), Some(&b), ULW_ALPHA);

        SelectObject(mem, old_bmp);
        SelectObject(mem, old_font);
        let _ = DeleteObject(dib.into());
        let _ = DeleteObject(icon_font.into());
        let _ = DeleteObject(text_font.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        Some(())
    }
}

/// Antialiased coverage (0..1) of pixel center (`x`, `y`) in a `w`×`h` rect
/// with corner radius `r`.
fn rounded_rect_coverage(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let qx = ((x - w / 2.0).abs() - (w / 2.0 - r)).max(0.0);
    let qy = ((y - h / 2.0).abs() - (h / 2.0 - r)).max(0.0);
    let dist = (qx * qx + qy * qy).sqrt() - r;
    (0.5 - dist).clamp(0.0, 1.0)
}
