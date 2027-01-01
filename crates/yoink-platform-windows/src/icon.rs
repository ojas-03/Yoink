//! What a program shows for itself in a small picture.
//!
//! A window is asked first; many say nothing, and the windows of the store never
//! do. Then the program's own file is asked for what it carries, and inside a
//! package the picture that its manifest names — that is how Windows itself
//! finds them for the taskbar. Only when nothing answers is it the plain
//! application picture of Windows.
//!
//! What [`of_window`] gives back is a copy that belongs to the caller: it stays
//! valid when its window or its program has gone, and it is freed with
//! `DestroyIcon` when it is not needed anymore.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{GENERIC_READ, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::{
    CopyIcon, CreateIconIndirect, GCLP_HICON, GetClassLongPtrW, GetWindowThreadProcessId, HICON,
    ICON_BIG, ICON_SMALL2, ICONINFO, IDI_APPLICATION, LoadIconW, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, WM_GETICON,
};
use windows::core::{HSTRING, PCWSTR};

/// How long a program may take to say which icon it has.
const ASK_MS: u32 = 100;

/// The icon a window shows for itself, or the best that stands for its program.
/// It belongs to the caller.
pub fn of_window(hwnd: HWND) -> HICON {
    // SAFETY: as each call is documented; what is created here is given to the
    // caller, and nothing is kept.
    unsafe {
        if let Some(icon) = asked(hwnd) {
            return CopyIcon(icon).unwrap_or(icon);
        }
        if let Some(icon) = of_process(hwnd) {
            return icon;
        }
        match GetClassLongPtrW(hwnd, GCLP_HICON) {
            0 => CopyIcon(stock()).unwrap_or_else(|_| stock()),
            icon => CopyIcon(HICON(icon as _)).unwrap_or_else(|_| stock_owned()),
        }
    }
}

/// What the window itself answers, if anything.
fn asked(hwnd: HWND) -> Option<HICON> {
    for kind in [ICON_BIG, ICON_SMALL2] {
        let mut icon = 0usize;
        let kind = WPARAM(kind as usize);
        // SAFETY: a live variable. A program that hangs is not waited for.
        unsafe {
            let how = SMTO_ABORTIFHUNG;
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                kind,
                LPARAM(0),
                how,
                ASK_MS,
                Some(&raw mut icon),
            );
        }
        if icon != 0 {
            return Some(HICON(icon as _));
        }
    }
    None
}

/// The plain application picture of Windows.
fn stock() -> HICON {
    // SAFETY: a stock object of Windows.
    unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() }
}

/// The same, owned by the caller.
fn stock_owned() -> HICON {
    // SAFETY: copying a stock icon.
    unsafe { CopyIcon(stock()).unwrap_or_else(|_| stock()) }
}

/// What the program's file or package carries, if anything. Owned by the caller.
fn of_process(hwnd: HWND) -> Option<HICON> {
    let mut pid = 0u32;
    // SAFETY: a live variable.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid == 0 {
        return None;
    }
    // SAFETY: the handle is closed at the end.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let path = process_path(process);
    let packaged = is_packaged(process);
    // SAFETY: plain close.
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(process);
    }
    let path = path?;
    if packaged && let Some(icon) = of_package(&path) {
        return Some(icon);
    }
    of_exe(&path)
}

/// The file the process runs, in letters.
fn process_path(process: windows::Win32::Foundation::HANDLE) -> Option<PathBuf> {
    let mut text = vec![0u16; 1024];
    let mut len = text.len() as u32;
    // SAFETY: a live buffer of the size that is said.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            process,
            windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(text.as_mut_ptr()),
            &raw mut len,
        )
    };
    if ok.is_err() {
        return None;
    }
    text.truncate(len as usize);
    Some(PathBuf::from(String::from_utf16_lossy(&text)))
}

/// Whether the process is a package of the store.
fn is_packaged(process: windows::Win32::Foundation::HANDLE) -> bool {
    let mut len = 0u32;
    // SAFETY: only the length is asked for; unpackaged processes answer an error.
    let error = unsafe { GetApplicationUserModelId(process, &raw mut len, None) };
    // ERROR_INSUFFICIENT_BUFFER means there is an id: it is packaged. Success cannot
    // happen without a buffer, and every other error means none.
    error.0 == 122
}

/// The first icon the file itself carries, if any. Owned by the caller.
fn of_exe(path: &Path) -> Option<HICON> {
    let wide = HSTRING::from(path.as_os_str());
    let mut big = [HICON::default()];
    // SAFETY: a live array of one.
    let found =
        unsafe { ExtractIconExW(PCWSTR(wide.as_ptr()), 0, Some(big.as_mut_ptr()), None, 1) };
    if found == u32::MAX || found == 0 || big[0].is_invalid() {
        return None;
    }
    Some(big[0])
}

/// Inside a package: the small picture the manifest names, as a square of at
/// least the size a taskbar wants. Owned by the caller.
fn of_package(exe: &Path) -> Option<HICON> {
    let folder = exe.parent()?;
    let manifest = std::fs::read_to_string(folder.join("AppxManifest.xml")).ok()?;
    let logo = named_in(&manifest, "Square44x44Logo").or_else(|| named_in(&manifest, "Logo"))?;
    let picture = best_variant(&folder.join(&logo))?;
    png_to_hicon(&picture)
}

/// The value of `name="…"` in the text, with the slashes as Windows wants them.
fn named_in(text: &str, name: &str) -> Option<PathBuf> {
    let at = text.find(&format!("{name}=\""))? + name.len() + 2;
    let rest = &text[at..];
    let end = rest.find('"')?;
    Some(PathBuf::from(rest[..end].replace('/', "\\")))
}

/// The asset's own file, or its sharpest scale variant when there are several
/// (`logo.scale-200.png` and its sisters).
fn best_variant(path: &Path) -> Option<PathBuf> {
    let (stem, ext) = (
        path.file_stem()?.to_str()?,
        path.extension()?.to_str()?.to_lowercase(),
    );
    let folder = path.parent()?;
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in std::fs::read_dir(folder).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let lower = name.to_lowercase();
        let Some(rest) = lower.strip_prefix(&format!("{}.", stem.to_lowercase())) else {
            continue;
        };
        if !lower.ends_with(&format!(".{ext}")) {
            continue;
        }
        // Contrast variants are for other themes; the plated one is the picture.
        if rest.contains("contrast") {
            continue;
        }
        let score = if let Some(scale) = rest.strip_prefix("scale-") {
            scale.split(['.', '_']).next()?.parse::<u32>().unwrap_or(0)
        } else if let Some(size) = rest.strip_prefix("targetsize-") {
            size.split(['.', '_']).next()?.parse::<u32>().unwrap_or(0) * 2
        } else {
            continue;
        };
        if score > 0 && best.as_ref().is_none_or(|(have, _)| score > *have) {
            best = Some((score, entry.path()));
        }
    }
    best.map(|(_, path)| path)
        .or_else(|| path.exists().then(|| path.to_path_buf()))
}

/// A PNG as an icon, through the imaging component of Windows. Owned by the caller.
fn png_to_hicon(path: &Path) -> Option<HICON> {
    // SAFETY: COM is already up on this thread or starts here; every object is
    // dropped before the end, and the bitmaps are deleted once the icon is made.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wide = HSTRING::from(path.as_os_str());
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnLoad,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let (mut wide_px, mut high) = (0u32, 0u32);
        converter.GetSize(&raw mut wide_px, &raw mut high).ok()?;
        if wide_px == 0 || high == 0 || wide_px > 1024 || high > 1024 {
            return None;
        }
        let stride = wide_px as usize * 4;
        let dc = CreateCompatibleDC(None);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: wide_px as i32,
                biHeight: -(high as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(
            Some(dc),
            &raw const info,
            DIB_RGB_COLORS,
            &raw mut bits,
            None,
            0,
        )
        .ok()?;
        if color.is_invalid() || bits.is_null() {
            let _ = DeleteDC(dc);
            return None;
        }
        let len = stride * high as usize;
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, len);
        let read = converter.CopyPixels(std::ptr::null(), stride as u32, pixels);
        // The mask says nothing is transparent; the alpha of the picture itself
        // says the rest.
        let mask_len = (wide_px as usize).div_ceil(8) * high as usize;
        let zeros = vec![0u8; mask_len];
        let mask = CreateBitmap(
            wide_px as i32,
            high as i32,
            1,
            1,
            Some(zeros.as_ptr().cast()),
        );
        let icon = if read.is_ok() && !mask.is_invalid() {
            let mut about = ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask,
                hbmColor: color,
            };
            CreateIconIndirect(&raw mut about).ok()
        } else {
            None
        };
        let _ = DeleteObject(color.into());
        if !mask.is_invalid() {
            let _ = DeleteObject(mask.into());
        }
        let _ = DeleteDC(dc);
        icon
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// The manifest says where the picture is, with slashes of either kind.
    #[test]
    fn the_name_is_found_in_a_manifest() {
        let text = r#"<VisualElements Square150x150Logo="Assets\Med.png" Square44x44Logo="Assets/AppList.png"/>"#;
        assert_eq!(
            named_in(text, "Square44x44Logo"),
            Some(PathBuf::from("Assets\\AppList.png"))
        );
        assert_eq!(named_in(text, "Missing"), None);
    }

    /// A PNG becomes an icon of its own size, through the whole chain.
    #[test]
    fn a_png_becomes_an_icon() {
        // A 4 × 4 red square, as small as a PNG can be said.
        const PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 4,
            8, 6, 0, 0, 0, 169, 241, 158, 126, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 25, 51, 144, 46, 0, 0, 60, 64, 31, 225, 224, 129, 119, 180, 0, 0, 0, 0,
            73, 69, 78, 68, 174, 66, 96, 130,
        ];
        let path = std::env::temp_dir().join(format!("yoink-png-{}.png", std::process::id()));
        std::fs::write(&path, PNG).unwrap();
        let icon = png_to_hicon(&path);
        let _ = std::fs::remove_file(&path);
        let icon = icon.expect("the PNG becomes an icon");
        assert!(!icon.is_invalid());
        // SAFETY: the icon is ours and is destroyed here.
        unsafe {
            let mut about = ICONINFO::default();
            windows::Win32::UI::WindowsAndMessaging::GetIconInfo(icon, &raw mut about).unwrap();
            let mut bmp = windows::Win32::Graphics::Gdi::BITMAP::default();
            windows::Win32::Graphics::Gdi::GetObjectW(
                about.hbmColor.into(),
                size_of::<windows::Win32::Graphics::Gdi::BITMAP>() as i32,
                Some((&raw mut bmp).cast()),
            );
            assert_eq!((bmp.bmWidth, bmp.bmHeight), (4, 4));
            windows::Win32::UI::WindowsAndMessaging::DestroyIcon(icon).unwrap();
        }
    }

    /// Of several sizes the sharpest counts; contrast variants do not.
    #[test]
    fn the_sharpest_variant_wins() {
        let folder = std::env::temp_dir().join(format!("yoink-icon-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        for name in [
            "AppList.png",
            "AppList.scale-100.png",
            "AppList.scale-200.png",
            "AppList.scale-200_contrast-white.png",
            "Other.scale-400.png",
        ] {
            std::fs::write(folder.join(name), b"x").unwrap();
        }
        let best = best_variant(&folder.join("AppList.png"));
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(
            best.and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())),
            Some("AppList.scale-200.png".to_owned())
        );
    }
}
