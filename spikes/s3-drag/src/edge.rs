//! `edge-strip` subcommand: a thin top-most drop-target window pinned to a
//! screen edge. Records whether it receives an Explorer drag's data object,
//! which clipboard formats the object carries, and (names only, never
//! contents) the dragged file list.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::GlobalFree;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINTL, WPARAM};
use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, RegisterDragDrop, RevokeDragDrop, CF_HDROP, DROPEFFECT,
    DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
    LoadCursorW, PeekMessageW, PostQuitMessage, RegisterClassExW, SetLayeredWindowAttributes,
    ShowWindow, TranslateMessage, IDC_ARROW, LWA_ALPHA, MSG, PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN,
    SW_SHOW, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_core::{implement, w, Error, Ref, Result, PCWSTR};

use crate::common::{cf_name, hdrop_names, tid, DATADIR_GET};

const CLASS_NAME: PCWSTR = w!("YoinkS3EdgeStrip");
const TITLE: PCWSTR = w!("s3 edge strip");

// ---------------------------------------------------------------------------

#[implement(IDropTarget)]
struct EdgeDropTarget {
    t0: Instant,
    enter_count: AtomicU64,
    over_count: AtomicU64,
}

impl EdgeDropTarget {
    fn new() -> Self {
        Self {
            t0: Instant::now(),
            enter_count: AtomicU64::new(0),
            over_count: AtomicU64::new(0),
        }
    }

    fn describe(&self, obj: &IDataObject, event: &str) {
        let t0 = self.t0;
        println!(
            "[{event} +{}ms tid={}] formats offered:",
            crate::common::ms(t0),
            tid()
        );
        // SAFETY: `obj` is a valid IDataObject proxy for the duration of the
        // call; EnumFormatEtc is a read-only query.
        match unsafe { obj.EnumFormatEtc(DATADIR_GET) } {
            Ok(enumerator) => {
                let mut buf: [FORMATETC; 16] = std::array::from_fn(|_| FORMATETC::default());
                loop {
                    let mut fetched = 0u32;
                    // SAFETY: `buf` is writable for up to buf.len() entries and
                    // `fetched` is a valid out-pointer.
                    let hr = unsafe { enumerator.Next(&mut buf, Some(&mut fetched as *mut u32)) };
                    if fetched == 0 || !hr.is_ok() {
                        break;
                    }
                    for f in &buf[..fetched as usize] {
                        println!(
                            "    cf=0x{:04X} {:<32} tymed=0x{:02X} lindex={} aspect={}",
                            f.cfFormat,
                            cf_name(f.cfFormat),
                            f.tymed,
                            f.lindex,
                            f.dwAspect
                        );
                    }
                    if (fetched as usize) < buf.len() {
                        break;
                    }
                }
            }
            Err(e) => println!("    EnumFormatEtc failed: {e}"),
        }
        // If the drag carries a real file list, log names only (never contents).
        let hdrop_fmt = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: `hdrop_fmt` is a valid FORMATETC; the returned STGMEDIUM is
        // released manually (equivalent of ReleaseStgMedium for an HGLOBAL
        // medium plus its pUnkForRelease, which is normally None).
        unsafe {
            if obj.QueryGetData(&hdrop_fmt).is_ok() {
                match obj.GetData(&hdrop_fmt) {
                    Ok(mut medium) => {
                        let names = hdrop_names(medium.u.hGlobal);
                        println!("    CF_HDROP names ({}):", names.len());
                        for n in &names {
                            println!("      {n}");
                        }
                        if medium.tymed == TYMED_HGLOBAL.0 as u32 {
                            let _ = GlobalFree(Some(medium.u.hGlobal));
                        }
                        std::mem::ManuallyDrop::drop(&mut medium.pUnkForRelease);
                    }
                    Err(e) => println!("    CF_HDROP GetData failed: {e}"),
                }
            }
        }
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for EdgeDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: Ref<'_, IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.enter_count.fetch_add(1, Ordering::SeqCst);
        println!(
            "[DragEnter +{}ms] at ({}, {})",
            crate::common::ms(self.t0),
            pt.x,
            pt.y
        );
        if let Ok(obj) = pdataobj.ok() {
            self.describe(obj, "DragEnter");
        }
        // SAFETY: OLE passes a valid, non-null pointer for pdweffect.
        unsafe {
            if !pdweffect.is_null() {
                // Never advertise a drop here: the strip observes only, so a
                // stray release at the screen edge can never "land" in it.
                *pdweffect = DROPEFFECT_NONE;
            }
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.over_count.fetch_add(1, Ordering::SeqCst);
        // SAFETY: see DragEnter.
        unsafe {
            if !pdweffect.is_null() {
                *pdweffect = DROPEFFECT_NONE;
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        println!(
            "[DragLeave +{}ms] overs={}",
            crate::common::ms(self.t0),
            self.over_count.load(Ordering::SeqCst)
        );
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Ref<'_, IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        println!(
            "[Drop +{}ms] at ({}, {}) — UNEXPECTED: strip answered NONE",
            crate::common::ms(self.t0),
            pt.x,
            pt.y
        );
        if let Ok(obj) = pdataobj.ok() {
            self.describe(obj, "Drop");
        }
        // SAFETY: see DragEnter.
        unsafe {
            if !pdweffect.is_null() {
                *pdweffect = DROPEFFECT_NONE;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------

unsafe extern "system" fn strip_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE => {
            // SAFETY: `hwnd` is our own live window.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: PostQuitMessage is a plain Win32 call, no preconditions.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn run(width: i32, left: bool, transparent: bool, seconds: Option<u64>) -> Result<()> {
    // SAFETY: module handle of the current exe; always valid.
    let hinst = HINSTANCE::from(unsafe { GetModuleHandleW(PCWSTR::null())? });

    let mut wc = WNDCLASSEXW::default();
    wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(strip_wndproc);
    wc.hInstance = hinst;
    // SAFETY: system cursor, no instance handle needed.
    wc.hCursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
    wc.lpszClassName = CLASS_NAME;
    // SAFETY: `wc` is fully initialised above.
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(Error::from_thread());
    }

    // SAFETY: these metrics queries have no preconditions.
    let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let x = if left { 0 } else { cx - width };

    let mut ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
    if transparent {
        // Hit-test transparent: clicks pass straight through to whatever is
        // beneath the strip. Whether OLE still delivers drags to a
        // WS_EX_TRANSPARENT window is one of the questions this spike answers.
        ex_style |= WS_EX_TRANSPARENT;
    }

    // SAFETY: all parameters valid; class registered above.
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            CLASS_NAME,
            TITLE,
            WS_POPUP,
            x,
            0,
            width,
            cy,
            None,
            None,
            Some(hinst),
            None,
        )?
    };
    // SAFETY: `hwnd` was just created and is layered (WS_EX_LAYERED set).
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 60, LWA_ALPHA) };
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };

    let target: IDropTarget = EdgeDropTarget::new().into();
    // SAFETY: `hwnd` is a live window on this thread and `target` outlives the
    // registration (revoked below before exit).
    unsafe { RegisterDragDrop(hwnd, &target) }?;

    println!(
        "edge-strip live: edge={} width={}px transparent={} hwnd=0x{:x}",
        if left { "left" } else { "right" },
        width,
        transparent,
        hwnd.0 as isize
    );
    println!("Drag a file from Explorer across this edge. Ctrl+C to stop.");

    let deadline = seconds.map(|s| Instant::now() + Duration::from_secs(s));
    let mut msg = MSG::default();
    'outer: loop {
        // SAFETY: `msg` is a valid MSG; None = any message on this thread.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            if msg.message == WM_QUIT {
                break 'outer;
            }
            // SAFETY: `msg` was filled by PeekMessageW.
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
        if let Some(d) = deadline {
            if Instant::now() >= d {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    // SAFETY: revoking our own registration and destroying our own window.
    unsafe {
        let _ = RevokeDragDrop(hwnd);
        let _ = DestroyWindow(hwnd);
    }
    println!("edge-strip done");
    Ok(())
}
