//! Shared helpers: HRESULT constants, HGLOBAL mediums, clipboard-format names
//! and CF_HDROP parsing. Nothing in this crate ever logs file contents
//! (safety invariant I6); file *names* are logged where the task requires.

use std::mem::ManuallyDrop;
use std::time::Instant;

use windows::Win32::Foundation::{GlobalFree, FILETIME, HGLOBAL};
use windows::Win32::System::Com::{STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL};
use windows::Win32::System::DataExchange::GetClipboardFormatNameW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_core::{Error, Result, HRESULT};

// ---------------------------------------------------------------------------
// HRESULT constants (stable OLE/STATUS codes; defined locally so the spike is
// not sensitive to which module a given windows-rs release groups them in).

pub const S_OK: HRESULT = HRESULT(0);
pub const DRAGDROP_S_DROP: HRESULT = HRESULT(0x0004_0100);
pub const DRAGDROP_S_CANCEL: HRESULT = HRESULT(0x0004_0101);
pub const DRAGDROP_S_USEDEFAULTCURSORS: HRESULT = HRESULT(0x0004_0102);
pub const DATA_S_SAMEFORMATETC: HRESULT = HRESULT(0x0004_0130);
pub const DV_E_FORMATETC: HRESULT = HRESULT(-2147221404); // 0x80040064
pub const DV_E_LINDEX: HRESULT = HRESULT(-2147221400); // 0x80040068
pub const DV_E_TYMED: HRESULT = HRESULT(-2147221399); // 0x80040069
pub const OLE_E_ADVISENOTSUPPORTED: HRESULT = HRESULT(-2147221499); // 0x80040003
pub const STG_E_INVALIDFUNCTION: HRESULT = HRESULT(-2147287039); // 0x80030001
pub const STG_E_INVALIDPOINTER: HRESULT = HRESULT(-2147287031); // 0x80030009
pub const E_NOTIMPL: HRESULT = HRESULT(-2147467263); // 0x80004001
pub const E_INVALIDARG: HRESULT = HRESULT(-2147024809); // 0x80070057
pub const E_FAIL: HRESULT = HRESULT(-2147467259); // 0x80004005

/// IDataObject::EnumFormatEtc direction "get".
pub const DATADIR_GET: u32 = 1;

/// Convert an HRESULT error into a `windows_core::Error`.
pub fn com_err(hr: HRESULT) -> Error {
    match hr.ok() {
        Err(e) => e,
        // Should not happen (callers pass error codes); keep a real Error anyway.
        Ok(()) => Error::from_thread(),
    }
}

/// Build an `STGMEDIUM` that owns a freshly allocated moveable HGLOBAL
/// containing `bytes`. Ownership transfers to the caller (OLE frees it via
/// `ReleaseStgMedium`).
pub fn hglobal_medium(bytes: &[u8]) -> Result<STGMEDIUM> {
    // SAFETY: GlobalAlloc with GMEM_MOVEABLE returns a handle to a block of at
    // least `bytes.len()` bytes, or an error.
    let h = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }?;
    // SAFETY: `h` was just allocated and is valid; the lock copy stays within
    // the allocated size.
    unsafe {
        let dst = GlobalLock(h);
        if dst.is_null() {
            let _ = GlobalFree(Some(h));
            return Err(com_err(E_FAIL));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, bytes.len());
        let _ = GlobalUnlock(h);
    }
    Ok(STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: h },
        pUnkForRelease: ManuallyDrop::new(None),
    })
}

/// Copy `bytes` into an already-allocated HGLOBAL (GetDataHere contract).
/// Returns DV_E_TYMED-compatible errors via `com_err`.
pub fn copy_into_hglobal(h: HGLOBAL, bytes: &[u8]) -> Result<()> {
    // SAFETY: `h` is caller-allocated; we check its size before writing and
    // stay within bounds.
    unsafe {
        if GlobalSize(h) < bytes.len() {
            return Err(com_err(DV_E_TYMED));
        }
        let dst = GlobalLock(h);
        if dst.is_null() {
            return Err(com_err(STG_E_INVALIDPOINTER));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, bytes.len());
        let _ = GlobalUnlock(h);
    }
    Ok(())
}

/// Human-readable name for a clipboard format id.
pub fn cf_name(cf: u16) -> String {
    if let Some(name) = well_known_format(cf) {
        return name.to_string();
    }
    let mut buf = [0u16; 256];
    // SAFETY: `buf` is a valid writable buffer; the slice form of
    // GetClipboardFormatNameW writes at most buf.len() chars.
    let n = unsafe { GetClipboardFormatNameW(cf as u32, &mut buf) };
    if n > 0 {
        return String::from_utf16_lossy(&buf[..n as usize]);
    }
    format!("0x{cf:04X}")
}

fn well_known_format(cf: u16) -> Option<&'static str> {
    Some(match cf {
        1 => "CF_TEXT",
        2 => "CF_BITMAP",
        3 => "CF_METAFILEPICT",
        4 => "CF_SYLK",
        5 => "CF_DIF",
        6 => "CF_TIFF",
        7 => "CF_OEMTEXT",
        8 => "CF_DIB",
        9 => "CF_PALETTE",
        10 => "CF_PENDATA",
        11 => "CF_RIFF",
        12 => "CF_WAVE",
        13 => "CF_UNICODETEXT",
        14 => "CF_ENHMETAFILE",
        15 => "CF_HDROP",
        16 => "CF_LOCALE",
        17 => "CF_DIBV5",
        _ => return None,
    })
}

/// Parse a CF_HDROP payload (DROPFILES header + double-NUL-terminated UTF-16
/// name list) into file names. Never reads file contents.
pub fn hdrop_names(h: HGLOBAL) -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: `h` is a valid HGLOBAL owned by the caller for the duration of
    // this call; every read is bounds-checked against GlobalSize.
    unsafe {
        let size = GlobalSize(h);
        let base = GlobalLock(h) as *const u8;
        if base.is_null() || size < 20 {
            if !base.is_null() {
                let _ = GlobalUnlock(h);
            }
            return names;
        }
        // DROPFILES { DWORD pFiles; POINT pt; BOOL fNC; BOOL fWide; }
        let pfiles = std::ptr::read_unaligned(base as *const u32) as usize;
        let fwide = std::ptr::read_unaligned(base.add(16) as *const i32);
        if fwide == 0 || pfiles >= size {
            let _ = GlobalUnlock(h);
            return names;
        }
        let mut p = base.add(pfiles) as *const u16;
        let end = base.add(size) as *const u16;
        while p < end {
            let mut len = 0usize;
            while p.add(len) < end && *p.add(len) != 0 {
                len += 1;
            }
            if len == 0 {
                break;
            }
            names.push(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)));
            p = p.add(len + 1);
        }
        let _ = GlobalUnlock(h);
    }
    names
}

/// Current thread id, for logging which thread OLE calls us on.
pub fn tid() -> u32 {
    // SAFETY: GetCurrentThreadId has no preconditions.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Unix-epoch seconds -> Windows FILETIME (100ns ticks since 1601-01-01).
pub fn filetime_from_unix(unix_secs: u64) -> FILETIME {
    let ticks = (unix_secs + 11_644_473_600) * 10_000_000;
    FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    }
}

/// Millisecond timestamp relative to `t0`, for compact log lines.
pub fn ms(t0: Instant) -> u128 {
    t0.elapsed().as_millis()
}
