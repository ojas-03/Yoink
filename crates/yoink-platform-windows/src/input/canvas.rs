//! Smooth drawing for the small overlay windows: shapes with soft edges
//! and text on a transparent picture, which a layered window then shows
//! as it is. Plain GDI has neither soft edges nor transparency.

use std::mem::size_of;

use windows::Win32::Foundation::{COLORREF, HWND, POINT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    BLENDFUNCTION, BitBlt, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DEFAULT_CHARSET, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC,
    GetTextExtentPoint32W, HDC, HGDIOBJ, OUT_DEFAULT_PRECIS, ReleaseDC, SRCCOPY, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
};
use windows::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};
use windows::core::w;

/// Largest picture side; an overlay is far smaller.
const MAX_SIDE: i32 = 4096;

/// A picture with transparency.
#[derive(Clone)]
pub struct Canvas {
    w: i32,
    h: i32,
    /// `0xAARRGGBB`, colours already multiplied by alpha, as layered
    /// windows want them.
    px: Vec<u32>,
}

/// A text's coverage, one byte per pixel.
#[derive(Clone, Default)]
pub struct TextMask {
    pub w: i32,
    pub h: i32,
    px: Vec<u8>,
}

/// An area to paint: `x`, `y`, width, height.
pub type Area = (f32, f32, f32, f32);

impl Canvas {
    /// A fully transparent picture.
    pub fn new(w: i32, h: i32) -> Self {
        let (w, h) = (w.clamp(1, MAX_SIDE), h.clamp(1, MAX_SIDE));
        Self {
            w,
            h,
            px: vec![0; (w * h) as usize],
        }
    }

    /// Paints `rgb` with `alpha` where `shape` says: the distance in
    /// pixels to the shape's edge, negative inside. The edge is `soft`
    /// pixels wide. Only `area` is looked at.
    pub fn fill(
        &mut self,
        area: Area,
        rgb: u32,
        alpha: f32,
        soft: f32,
        shape: impl Fn(f32, f32) -> f32,
    ) {
        let (x, y, w, h) = area;
        let from = |v: f32| (v - soft).floor().max(0.0) as i32;
        for py in from(y)..((y + h + soft).ceil() as i32).min(self.h) {
            for px in from(x)..((x + w + soft).ceil() as i32).min(self.w) {
                let distance = shape(px as f32 + 0.5, py as f32 + 0.5);
                let cover = (0.5 - distance / soft.max(1.0)).clamp(0.0, 1.0);
                self.blend(px, py, rgb, alpha * cover);
            }
        }
    }

    /// Paints `mask` in `rgb` with its top-left corner at `x`, `y`.
    pub fn text(&mut self, mask: &TextMask, x: i32, y: i32, rgb: u32) {
        for row in 0..mask.h {
            for col in 0..mask.w {
                let cover = mask.px[(row * mask.w + col) as usize];
                self.blend(x + col, y + row, rgb, f32::from(cover) / 255.0);
            }
        }
    }

    fn blend(&mut self, x: i32, y: i32, rgb: u32, alpha: f32) {
        if alpha <= 0.0 || x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let under = &mut self.px[(y * self.w + x) as usize];
        let mut out = 0;
        for shift in [24, 16, 8, 0] {
            let colour = if shift == 24 {
                255
            } else {
                rgb >> shift & 0xFF
            };
            let below = (*under >> shift & 0xFF) as f32;
            let mixed = colour as f32 * alpha + below * (1.0 - alpha);
            out |= (mixed.round() as u32).min(255) << shift;
        }
        *under = out;
    }

    /// The pixel at `x`, `y` as `0xAARRGGBB`.
    #[cfg(test)]
    pub fn at(&self, x: i32, y: i32) -> u32 {
        self.px[(y * self.w + x) as usize]
    }

    #[cfg(test)]
    pub fn size(&self) -> (i32, i32) {
        (self.w, self.h)
    }

    /// Makes this the content of the layered window `hwnd`, at `x`, `y`.
    pub fn show(&self, hwnd: HWND, x: i32, y: i32) -> bool {
        self.show_faded(hwnd, x, y, 255)
    }

    /// The same, but only this much of it is to be seen.
    pub fn show_faded(&self, hwnd: HWND, x: i32, y: i32, opacity: u8) -> bool {
        let size = SIZE {
            cx: self.w,
            cy: self.h,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: opacity,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        with_bitmap(self.w, self.h, |dc, px| {
            px.copy_from_slice(&self.px);
            // SAFETY: `hwnd` is the caller's live layered window, `dc`
            // holds a bitmap of `size`, and every pointer is to a live
            // local.
            unsafe {
                UpdateLayeredWindow(
                    hwnd,
                    None,
                    Some(&POINT { x, y }),
                    Some(&size),
                    Some(dc),
                    Some(&POINT::default()),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
            }
            .is_ok()
        })
        .unwrap_or(false)
    }
}

/// Runs `f` with a device context drawing into a `w` by `h` bitmap, and
/// the bitmap's pixels. `None` when Windows has no memory for it.
fn with_bitmap<R>(w: i32, h: i32, f: impl FnOnce(HDC, &mut [u32]) -> R) -> Option<R> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            // Negative: the first row is the top one.
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: the context and the bitmap are created here and freed once
    // below, the bitmap after it was deselected. `bits` points to `w * h`
    // 32-bit pixels for as long as the bitmap lives, and `f` cannot keep
    // the slice.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let mut bits = std::ptr::null_mut();
        let out = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) if !bits.is_null() => {
                let old = SelectObject(dc, HGDIOBJ::from(bitmap));
                let px = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w * h) as usize);
                let out = f(dc, px);
                SelectObject(dc, old);
                let _ = DeleteObject(HGDIOBJ::from(bitmap));
                Some(out)
            }
            _ => None,
        };
        let _ = DeleteDC(dc);
        out
    }
}

/// What `paint` draws, as a picture with transparency: drawn on black and on white it
/// gives away how much it covers. What turns the colours below around, as the cursor for
/// text does, looks as it would at this `corner` of the screen now.
pub fn draw(w: i32, h: i32, corner: POINT, paint: impl Fn(HDC)) -> Option<Canvas> {
    if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
        return None;
    }
    let on = |ground: u32| {
        with_bitmap(w, h, |dc, px| {
            px.fill(ground);
            paint(dc);
            // SAFETY: makes GDI finish before the pixels are read.
            let _ = unsafe { GdiFlush() };
            px.to_vec()
        })
    };
    let (black, white) = (on(0)?, on(0x00FF_FFFF)?);
    let below = of_screen(corner, w, h)?;
    let mut picture = Canvas::new(w, h);
    let all = black.iter().zip(&white).zip(&below);
    for (out, ((black, white), below)) in picture.px.iter_mut().zip(all) {
        let part = |colour: &u32, shift: u32| (colour >> shift & 0xFF) as i32;
        let through = [0, 8, 16].map(|shift| part(white, shift) - part(black, shift));
        *out = match through.into_iter().max().unwrap_or(0) {
            shines @ 0..=255 => (255 - shines as u32) << 24 | black & 0x00FF_FFFF,
            _ => 0xFF << 24 | !below & 0x00FF_FFFF,
        };
    }
    Some(picture)
}

/// What programs show in this part of the screen, without the cursor.
pub fn of_screen(corner: POINT, w: i32, h: i32) -> Option<Vec<u32>> {
    with_bitmap(w, h, |dc, px| {
        // SAFETY: the screen's own context, given back at once. The flush makes GDI
        // finish before the pixels are read.
        unsafe {
            let screen = GetDC(None);
            let (x, y) = (corner.x, corner.y);
            let _ = BitBlt(dc, 0, 0, w, h, Some(screen), x, y, SRCCOPY);
            let _ = GdiFlush();
            ReleaseDC(None, screen);
        }
        px.to_vec()
    })
}

/// `text` in Segoe UI Semibold, `px` pixels high.
pub fn text_mask(text: &str, px: i32) -> TextMask {
    let units: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: the font is created here, selected only inside the
    // closures and deleted once at the end; a null font draws in the
    // default one.
    let font = unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        )
    };
    let size = with_bitmap(1, 1, |dc, _| {
        let mut size = SIZE::default();
        // SAFETY: `dc` is live for the closure; `size` is a live local.
        unsafe {
            let old = SelectObject(dc, HGDIOBJ::from(font));
            let _ = GetTextExtentPoint32W(dc, &units, &mut size);
            SelectObject(dc, old);
        }
        size
    })
    .unwrap_or_default();
    let (w, h) = (size.cx.min(MAX_SIDE), size.cy.min(MAX_SIDE));
    let mask = if w > 0 && h > 0 {
        with_bitmap(w, h, |dc, px| {
            // SAFETY: as above; the flush makes GDI finish before the
            // pixels are read.
            unsafe {
                let old = SelectObject(dc, HGDIOBJ::from(font));
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(0x00FF_FFFF));
                let _ = TextOutW(dc, 0, 0, &units);
                let _ = GdiFlush();
                SelectObject(dc, old);
            }
            // White on black: any channel is the coverage.
            px.iter().map(|p| (p >> 8 & 0xFF) as u8).collect()
        })
    } else {
        None
    };
    // SAFETY: deleted once, no longer selected anywhere.
    let _ = unsafe { DeleteObject(HGDIOBJ::from(font)) };
    mask.map_or_else(TextMask::default, |px| TextMask { w, h, px })
}

/// Distance to a rectangle whose corners are rounded by `radius`.
pub fn round_rect(area: Area, radius: f32) -> impl Fn(f32, f32) -> f32 {
    let (x, y, w, h) = area;
    let radius = radius.min(w / 2.0).min(h / 2.0);
    move |px, py| {
        let dx = (px - x - w / 2.0).abs() - w / 2.0 + radius;
        let dy = (py - y - h / 2.0).abs() - h / 2.0 + radius;
        dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius
    }
}

/// Distance to a circle.
pub fn circle(cx: f32, cy: f32, radius: f32) -> impl Fn(f32, f32) -> f32 {
    move |px, py| (px - cx).hypot(py - cy) - radius
}

/// Distance to a closed polygon.
pub fn polygon(points: &[(f32, f32)]) -> impl Fn(f32, f32) -> f32 {
    move |px, py| {
        let mut nearest = f32::MAX;
        let mut inside = false;
        let mut previous = points.last().copied().unwrap_or_default();
        for &(x, y) in points {
            let (ex, ey) = (previous.0 - x, previous.1 - y);
            let (wx, wy) = (px - x, py - y);
            let along = ((wx * ex + wy * ey) / (ex * ex + ey * ey).max(1e-6)).clamp(0.0, 1.0);
            nearest = nearest.min((wx - ex * along).hypot(wy - ey * along));
            if (y > py) != (previous.1 > py) && wx < ex * wy / ey {
                inside = !inside;
            }
            previous = (x, y);
        }
        if inside { -nearest } else { nearest }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_know_their_inside() {
        let rect = round_rect((0.0, 0.0, 20.0, 10.0), 3.0);
        assert!(rect(10.0, 5.0) < -4.0);
        assert!(rect(0.2, 0.2) > 0.0, "the corner is rounded off");
        assert!((rect(25.0, 5.0) - 5.0).abs() < 0.01);
        let triangle = [(0.0, 0.0), (0.0, 10.0), (10.0, 10.0)];
        let triangle = polygon(&triangle);
        assert!(triangle(2.0, 8.0) < 0.0);
        assert!(triangle(8.0, 2.0) > 0.0);
        assert!((circle(0.0, 0.0, 5.0)(8.0, 0.0) - 3.0).abs() < 0.01);
    }

    #[test]
    fn colours_are_mixed_and_premultiplied() {
        let mut canvas = Canvas::new(4, 4);
        let all = (0.0, 0.0, 4.0, 4.0);
        canvas.fill(all, 0xFF8000, 0.5, 1.0, |_, _| -9.0);
        assert_eq!(canvas.at(1, 1), 0x8080_4000);
        canvas.fill(
            all,
            0x0000FF,
            1.0,
            1.0,
            |x, _| if x < 2.0 { -9.0 } else { 9.0 },
        );
        assert_eq!(canvas.at(1, 1), 0xFF00_00FF);
        assert_eq!(canvas.at(3, 1), 0x8080_4000);
    }

    #[test]
    fn text_has_a_size_and_ink() {
        let short = text_mask("You", 14);
        assert!(short.w > 10 && short.h > 10);
        assert!(short.px.iter().any(|p| *p > 200));
        assert!(text_mask("You and me", 14).w > short.w);
        assert_eq!(text_mask("", 14).w, 0);
    }
}
