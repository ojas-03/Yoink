//! Small pictures of windows, for the one who picks one to send away.
//!
//! Windows itself draws them ([`thumbnail`]): a window is asked to paint itself
//! into memory, which every ordinary window can. What some of them answer is a
//! black nothing — those of the store, and some drawn by the graphics card —
//! and then nothing is given back, so that the caller can show the program's
//! icon instead.

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, HALFTONE, HBITMAP, SRCCOPY, SelectObject, SetStretchBltMode,
    StretchBlt,
};
use windows::Win32::Storage::Xps::PrintWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    DI_NORMAL, DrawIconEx, GetWindowRect, IsIconic, IsWindow, PW_RENDERFULLCONTENT,
};
use yoink_platform::WindowId;

/// A little picture of a window: its width, its height and its pixels, blue,
/// green, red and alpha one after the other for each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// Pixels across.
    pub wide: u32,
    /// Pixels down.
    pub high: u32,
    /// BGRA, row by row.
    pub pixels: Vec<u8>,
}

/// The window as large as fits into `max`, keeping its shape. `None` when it is
/// gone or minimised, or when what it paints is only darkness.
pub fn thumbnail(id: WindowId, max: (u32, u32)) -> Option<Preview> {
    let hwnd = HWND(id.0 as *mut core::ffi::c_void);
    // SAFETY: plain queries, also about a window that just went.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
    }
    let mut rect = windows::Win32::Foundation::RECT::default();
    // SAFETY: a live variable.
    unsafe {
        let _ = GetWindowRect(hwnd, &raw mut rect);
    }
    let (wide, high) = (
        (rect.right - rect.left).max(0) as u32,
        (rect.bottom - rect.top).max(0) as u32,
    );
    if wide < 8 || high < 8 {
        return None;
    }
    let painted = paint(hwnd, wide, high)?;
    // Around the frame that one sees there is one to take hold of, which is
    // painted black.
    let seen = super::frame(hwnd).map(|seen| {
        let across = |x: i32| (x - rect.left).clamp(0, wide as i32) as u32;
        let down = |y: i32| (y - rect.top).clamp(0, high as i32) as u32;
        let (left, top) = (across(seen.left), down(seen.top));
        (left, top, across(seen.right), down(seen.bottom))
    });
    let seen = seen.filter(|(left, top, right, bottom)| left < right && top < bottom);
    let (left, top, right, bottom) = seen.unwrap_or((0, 0, wide, high));
    let painted = cut(&painted, wide, (left, top, right, bottom));
    let (wide, high) = (right - left, bottom - top);
    let (small_w, small_h) = scaled_down((wide, high), max);
    let mut out = vec![0u8; (small_w * small_h * 4) as usize];
    shrink(&painted, wide, high, &mut out, small_w, small_h)?;
    if is_dark(&out) {
        return None;
    }
    Some(Preview {
        wide: small_w,
        high: small_h,
        pixels: out,
    })
}

/// The program's own picture as large as `side` pixels, for a window that has
/// no picture of itself. Every window stands for a program, and Windows itself
/// has one for the rest.
pub fn icon_preview(id: WindowId, side: u32) -> Option<Preview> {
    let hwnd = HWND(id.0 as *mut core::ffi::c_void);
    let icon = crate::icon::of_window(hwnd);
    if icon.is_invalid() {
        return None;
    }
    // SAFETY: the device context and the bitmap are ours and are freed at the
    // end; the icon is destroyed here, being ours.
    unsafe {
        let dc = CreateCompatibleDC(None);
        let made = dib(dc, side, side);
        let out = made.and_then(|(bitmap, bits)| {
            let old = SelectObject(dc, bitmap.into());
            let drawn = DrawIconEx(dc, 0, 0, icon, side as i32, side as i32, 0, None, DI_NORMAL);
            SelectObject(dc, old);
            let len = (side * side * 4) as usize;
            let pixels = if drawn.is_ok() && !bits.is_null() {
                Some(std::slice::from_raw_parts(bits as *const u8, len).to_vec())
            } else {
                None
            };
            let _ = DeleteObject(bitmap.into());
            pixels
        });
        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(icon);
        let _ = DeleteDC(dc);
        out.map(|pixels| Preview {
            wide: side,
            high: side,
            pixels,
        })
    }
}

/// The part of a picture from `left`, `top` up to `right`, `bottom`.
fn cut(pixels: &[u8], wide: u32, (left, top, right, bottom): (u32, u32, u32, u32)) -> Vec<u8> {
    let rows = pixels.chunks_exact(wide as usize * 4);
    let rows = rows.take(bottom as usize).skip(top as usize);
    rows.flat_map(|row| &row[left as usize * 4..right as usize * 4])
        .copied()
        .collect()
}

/// How large `size` is inside `max`, its shape kept.
fn scaled_down((w, h): (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let down = f32::min(max.0 as f32 / w as f32, max.1 as f32 / h as f32).min(1.0);
    (
        (w as f32 * down).round().max(1.0) as u32,
        (h as f32 * down).round().max(1.0) as u32,
    )
}

/// The window painted into memory at its own size, BGRA row by row. `None` when
/// it will not.
fn paint(hwnd: HWND, wide: u32, high: u32) -> Option<Vec<u8>> {
    // SAFETY: the device contexts and the bitmap are ours and are freed at the
    // end, whatever happens.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let (bitmap, bits) = dib(dc, wide, high)?;
        let old = SelectObject(dc, bitmap.into());
        let ok = PrintWindow(
            hwnd,
            dc,
            windows::Win32::Storage::Xps::PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT),
        );
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        let len = (wide * high * 4) as usize;
        let pixels = if ok.as_bool() && !bits.is_null() {
            Some(std::slice::from_raw_parts(bits as *const u8, len).to_vec())
        } else {
            None
        };
        let _ = DeleteObject(bitmap.into());
        pixels
    }
}

/// A bitmap in memory and where its pixels are, BGRA, from the top row down.
fn dib(
    dc: windows::Win32::Graphics::Gdi::HDC,
    wide: u32,
    high: u32,
) -> Option<(HBITMAP, *mut core::ffi::c_void)> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: wide as i32,
            biHeight: -(high as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: a live description; the bitmap is the caller's to free.
    let bitmap = unsafe {
        CreateDIBSection(
            Some(dc),
            &raw const info,
            DIB_RGB_COLORS,
            &raw mut bits,
            None,
            0,
        )
    }
    .ok()?;
    if bitmap.is_invalid() || bits.is_null() {
        return None;
    }
    Some((bitmap, bits))
}

/// `pixels` scaled down into `out` through the graphics card's own smooth scaler.
fn shrink(
    pixels: &[u8],
    wide: u32,
    high: u32,
    out: &mut [u8],
    small_w: u32,
    small_h: u32,
) -> Option<()> {
    if (wide, high) == (small_w, small_h) {
        out.copy_from_slice(pixels);
        make_solid(out);
        return Some(());
    }
    // SAFETY: everything is ours and freed at the end.
    unsafe {
        let from_dc = CreateCompatibleDC(None);
        let to_dc = CreateCompatibleDC(None);
        let (from_map, from_bits) = dib(from_dc, wide, high)?;
        let (to_map, to_bits) = dib(to_dc, small_w, small_h)?;
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), from_bits as *mut u8, pixels.len());
        let old_from = SelectObject(from_dc, from_map.into());
        let old_to = SelectObject(to_dc, to_map.into());
        SetStretchBltMode(to_dc, HALFTONE);
        let done = StretchBlt(
            to_dc,
            0,
            0,
            small_w as i32,
            small_h as i32,
            Some(from_dc),
            0,
            0,
            wide as i32,
            high as i32,
            SRCCOPY,
        );
        if done.as_bool() && !to_bits.is_null() {
            // What the card has not drawn yet is not in the memory either.
            let _ = GdiFlush();
            std::ptr::copy_nonoverlapping(to_bits as *const u8, out.as_mut_ptr(), out.len());
            make_solid(out);
        }
        SelectObject(from_dc, old_from);
        SelectObject(to_dc, old_to);
        let _ = DeleteObject(from_map.into());
        let _ = DeleteObject(to_map.into());
        let _ = DeleteDC(from_dc);
        let _ = DeleteDC(to_dc);
        done.as_bool().then_some(())
    }
}

/// Nothing of it can be seen through. The smooth scaler leaves the alpha at
/// nothing everywhere, and then there would be no picture to see at all.
fn make_solid(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel[3] = u8::MAX;
    }
}

/// Whether nearly every pixel is dark: then it is no picture, but a window that
/// cannot be painted this way.
fn is_dark(pixels: &[u8]) -> bool {
    let px_count = pixels.len() / 4;
    if px_count == 0 {
        return true;
    }
    let (mut count, mut dark) = (0, 0);
    for i in (0..px_count).step_by(16) {
        count += 1;
        if pixels[i * 4..i * 4 + 3].iter().all(|&c| c < 24) {
            dark += 1;
        }
    }
    dark * 10 >= count * 9
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Scaling keeps the shape and never grows.
    #[test]
    fn scaling_keeps_the_shape() {
        assert_eq!(scaled_down((1000, 500), (240, 240)), (240, 120));
        assert_eq!(scaled_down((500, 1000), (240, 240)), (120, 240));
        assert_eq!(scaled_down((100, 100), (240, 240)), (100, 100));
    }

    /// Only the part inside is left, row by row.
    #[test]
    fn the_border_is_cut_off() {
        let picture: Vec<u8> = (0..12u8).flat_map(|n| [n; 4]).collect();
        let inside = cut(&picture, 4, (1, 0, 3, 2));
        let left: Vec<u8> = inside.chunks(4).map(|px| px[0]).collect();
        assert_eq!(left, [1, 2, 5, 6]);
        assert_eq!(cut(&picture, 4, (0, 0, 4, 3)), picture);
    }

    /// A window that fills the picture with colour still does when it is small,
    /// and nothing of it can be seen through.
    #[test]
    fn a_small_picture_has_what_the_large_one_had() {
        let large: Vec<u8> = [200u8, 120, 40, 0].repeat(560 * 380);
        let mut small = vec![0u8; 442 * 300 * 4];
        shrink(&large, 560, 380, &mut small, 442, 300).unwrap();
        let wrong = small.chunks(4).filter(|px| **px != [200, 120, 40, 255]);
        assert_eq!(wrong.count(), 0, "the first is {:?}", &small[..4]);
    }

    /// What is nearly all black counts as no picture.
    #[test]
    fn darkness_is_seen() {
        let dark = vec![10u8; 4096];
        assert!(is_dark(&dark));
        let mut half = dark.clone();
        for byte in half.iter_mut().take(2048) {
            *byte = 230;
        }
        assert!(!is_dark(&half));
    }
}
