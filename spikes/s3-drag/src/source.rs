//! `virtual-drag` / `folder-drag` subcommands: a Yoink-owned window that
//! starts `DoDragDrop` with our own IDropSource + IDataObject exposing virtual
//! files (FileGroupDescriptorW + FileContents IStreams that produce bytes
//! slowly, simulating a network pull). Optionally also offers CF_HDROP real
//! paths (`--real`) and accepts/refuses async mode (`--async`).

use std::cell::RefCell;
use std::fs;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{FILETIME, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetSysColorBrush, COLOR_WINDOW};
use windows::Win32::System::Com::{
    IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA,
    ISequentialStream_Impl, IStream, IStream_Impl, DVASPECT_CONTENT, FORMATETC, LOCKTYPE, STATFLAG,
    STATSTG, STGC, STGM, STGMEDIUM, STGMEDIUM_0, STREAM_SEEK, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::Com::{STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    DoDragDrop, IDropSource, IDropSource_Impl, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY,
};
use windows::Win32::System::SystemServices::{
    MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_D;
use windows::Win32::UI::Shell::{
    IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, FILEDESCRIPTORW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, LoadCursorW,
    PostQuitMessage, RegisterClassExW, ShowWindow, TranslateMessage, CW_USEDEFAULT, IDC_ARROW, MSG,
    SW_SHOW, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WNDCLASSEXW, WS_CAPTION,
    WS_OVERLAPPED, WS_SYSMENU, WS_VISIBLE,
};
use windows_core::{implement, w, Ref, Result, BOOL, GUID, HRESULT, PCWSTR, PWSTR};

use crate::common::{
    com_err, copy_into_hglobal, hglobal_medium, ms, tid, DATADIR_GET, DATA_S_SAMEFORMATETC,
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, DV_E_LINDEX,
    DV_E_TYMED, E_FAIL, E_INVALIDARG, E_NOTIMPL, OLE_E_ADVISENOTSUPPORTED, STG_E_INVALIDFUNCTION,
    STG_E_INVALIDPOINTER, S_OK,
};

// FILEDESCRIPTORW.dwFlags bits (shlobj.h).
const FD_ATTRIBUTES: u32 = 0x0000_0004;
const FD_WRITESTIME: u32 = 0x0000_0020;
const FD_FILESIZE: u32 = 0x0000_0040;
const FD_PROGRESSUI: u32 = 0x0000_4000;
const FD_UNICODE: u32 = 0xFFFF_FFFF;

// WIN32 file attributes used in the descriptor.
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

const CLASS_NAME: PCWSTR = w!("YoinkS3DragSource");

// ---------------------------------------------------------------------------
// Payload description

#[derive(Clone)]
pub struct Spec {
    /// Relative path inside the drop (backslash-separated for folders).
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: FILETIME,
}

#[derive(Clone)]
pub struct Plan {
    pub specs: Vec<Spec>,
    /// Stream throttle in bytes/sec; 0 = unthrottled.
    pub bps: u64,
    /// Whether IDataObjectAsyncCapability accepts SetAsyncMode(true).
    pub allow_async: bool,
    /// Directory containing materialised real files (CF_HDROP mode).
    pub real_dir: Option<PathBuf>,
    pub label: &'static str,
}

thread_local! {
    static PLAN: RefCell<Option<Arc<Plan>>> = const { RefCell::new(None) };
}

fn plan() -> Option<Arc<Plan>> {
    PLAN.with(|p| p.borrow().as_ref().map(Arc::clone))
}

// ---------------------------------------------------------------------------
// Deterministic file content (virtual). Never derived from any real file.

fn header_bytes(index: usize, rel: &str) -> Vec<u8> {
    format!("S3-DRAG virtual file index={index} name={rel}\n").into_bytes()
}

fn byte_at(header: &[u8], index: usize, pos: u64) -> u8 {
    if (pos as usize) < header.len() {
        header[pos as usize]
    } else {
        let x = pos.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (index as u64 + 1) * 0x100_0000_01b3;
        ((x >> 29) & 0xff) as u8
    }
}

fn write_pattern(index: usize, rel: &str, size: u64, out: &mut impl Write) -> std::io::Result<()> {
    let header = header_bytes(index, rel);
    let mut pos = 0u64;
    let mut chunk = vec![0u8; 64 * 1024];
    while pos < size {
        let n = (size - pos).min(chunk.len() as u64) as usize;
        for (i, b) in chunk[..n].iter_mut().enumerate() {
            *b = byte_at(&header, index, pos + i as u64);
        }
        out.write_all(&chunk[..n])?;
        pos += n as u64;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Slow IStream: serves `size` pattern bytes, throttled to `bps` B/s to
// simulate a network fetch.

#[implement(IStream)]
struct SlowStream {
    index: usize,
    header: Vec<u8>,
    size: u64,
    bps: u64,
    mtime: FILETIME,
    pos: Mutex<u64>,
    calls: AtomicU64,
    done: AtomicBool,
    t0: Instant,
}

impl SlowStream {
    fn new(index: usize, spec: &Spec, bps: u64, t0: Instant) -> Self {
        Self {
            index,
            header: header_bytes(index, &spec.rel),
            size: spec.size,
            bps,
            mtime: spec.mtime,
            pos: Mutex::new(0),
            calls: AtomicU64::new(0),
            done: AtomicBool::new(false),
            t0,
        }
    }
}

#[allow(non_snake_case)]
impl ISequentialStream_Impl for SlowStream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if pv.is_null() && cb != 0 {
            return STG_E_INVALIDPOINTER;
        }
        // Throttle: pretend each byte costs time on the network. The sleep is
        // capped so a huge single Read does not stall the test for minutes.
        if self.bps > 0 && cb > 0 {
            let secs = cb as f64 / self.bps as f64;
            std::thread::sleep(Duration::from_secs_f64(secs.min(1.5)));
        }
        let mut pos = match self.pos.lock() {
            Ok(p) => p,
            Err(_) => return E_FAIL,
        };
        let avail = self.size.saturating_sub(*pos);
        let n = avail.min(cb as u64) as u32;
        if n > 0 {
            // SAFETY: per the COM contract the caller guarantees `pv` is
            // writable for `cb` bytes and n <= cb.
            unsafe {
                let out = pv as *mut u8;
                for i in 0..n as u64 {
                    *out.add(i as usize) = byte_at(&self.header, self.index, *pos + i);
                }
            }
            *pos += n as u64;
        }
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 1 {
            println!(
                "[stream {}] first Read cb={cb} +{}ms tid={}",
                self.index,
                ms(self.t0),
                tid()
            );
        }
        if *pos >= self.size && !self.done.swap(true, Ordering::SeqCst) {
            println!(
                "[stream {}] fully read {} bytes in {call} reads +{}ms tid={}",
                self.index,
                self.size,
                ms(self.t0),
                tid()
            );
        }
        drop(pos);
        if !pcbread.is_null() {
            // SAFETY: caller-provided out pointer, checked non-null.
            unsafe { *pcbread = n };
        }
        S_OK
    }

    fn Write(&self, _pv: *const core::ffi::c_void, _cb: u32, _pcbwritten: *mut u32) -> HRESULT {
        STG_E_INVALIDFUNCTION
    }
}

#[allow(non_snake_case)]
impl IStream_Impl for SlowStream_Impl {
    fn Seek(&self, dlibmove: i64, dworigin: STREAM_SEEK, plibnewposition: *mut u64) -> Result<()> {
        let mut pos = self.pos.lock().map_err(|_| com_err(E_FAIL))?;
        let base: i128 = if dworigin == STREAM_SEEK_SET {
            0
        } else if dworigin == STREAM_SEEK_CUR {
            *pos as i128
        } else if dworigin == STREAM_SEEK_END {
            self.size as i128
        } else {
            return Err(com_err(E_INVALIDARG));
        };
        let next = base + dlibmove as i128;
        if next < 0 {
            return Err(com_err(E_INVALIDARG));
        }
        *pos = next as u64;
        if !plibnewposition.is_null() {
            // SAFETY: caller-provided out pointer, checked non-null.
            unsafe { *plibnewposition = *pos };
        }
        Ok(())
    }

    fn SetSize(&self, _libnewsize: u64) -> Result<()> {
        Err(com_err(STG_E_INVALIDFUNCTION))
    }

    fn CopyTo(
        &self,
        pstm: Ref<'_, IStream>,
        cb: u64,
        pcbread: *mut u64,
        pcbwritten: *mut u64,
    ) -> Result<()> {
        let stm = pstm.ok()?;
        let mut buf = [0u8; 64 * 1024];
        let mut read_total = 0u64;
        let mut written_total = 0u64;
        let mut remaining = cb;
        while remaining > 0 {
            let want = remaining.min(buf.len() as u64) as u32;
            let mut got = 0u32;
            let hr = self.Read(buf.as_mut_ptr() as *mut core::ffi::c_void, want, &mut got);
            if !hr.is_ok() {
                return Err(com_err(hr));
            }
            if got == 0 {
                break;
            }
            let mut wrote = 0u32;
            // SAFETY: `stm` is a valid IStream for the duration of the call and
            // `buf` is readable for `got` bytes.
            let hr2 = unsafe {
                stm.Write(
                    buf.as_ptr() as *const core::ffi::c_void,
                    got,
                    Some(&mut wrote as *mut u32),
                )
            };
            if !hr2.is_ok() {
                return Err(com_err(hr2));
            }
            read_total += got as u64;
            written_total += wrote as u64;
            remaining -= got as u64;
            if (got as u64) < want as u64 {
                break;
            }
        }
        // SAFETY: out pointers are caller-provided and checked non-null.
        unsafe {
            if !pcbread.is_null() {
                *pcbread = read_total;
            }
            if !pcbwritten.is_null() {
                *pcbwritten = written_total;
            }
        }
        Ok(())
    }

    fn Commit(&self, _grfcommitflags: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: &LOCKTYPE) -> Result<()> {
        Err(com_err(STG_E_INVALIDFUNCTION))
    }

    fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> Result<()> {
        Err(com_err(STG_E_INVALIDFUNCTION))
    }

    fn Stat(&self, pstatstg: *mut STATSTG, _grfstatflag: &STATFLAG) -> Result<()> {
        if pstatstg.is_null() {
            return Err(com_err(STG_E_INVALIDPOINTER));
        }
        // SAFETY: caller passes a valid writable STATSTG per the COM contract.
        unsafe {
            *pstatstg = STATSTG {
                pwcsName: PWSTR::null(),
                r#type: 2, // STGTY_STREAM
                cbSize: self.size,
                mtime: self.mtime,
                ctime: self.mtime,
                atime: self.mtime,
                grfMode: STGM(0),
                grfLocksSupported: 0,
                clsid: GUID::from_u128(0),
                grfStateBits: 0,
                reserved: 0,
            };
        }
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        let pos = *self.pos.lock().map_err(|_| com_err(E_FAIL))?;
        let clone = SlowStream {
            index: self.index,
            header: self.header.clone(),
            size: self.size,
            bps: self.bps,
            mtime: self.mtime,
            pos: Mutex::new(pos),
            calls: AtomicU64::new(0),
            done: AtomicBool::new(false),
            t0: self.t0,
        };
        Ok(clone.into())
    }
}

// ---------------------------------------------------------------------------
// FileGroupDescriptorW blob.

fn descriptor_bytes(specs: &[Spec]) -> Vec<u8> {
    let fd_size = std::mem::size_of::<FILEDESCRIPTORW>();
    let mut buf = vec![0u8; 4 + specs.len() * fd_size];
    buf[..4].copy_from_slice(&(specs.len() as u32).to_le_bytes());
    for (i, s) in specs.iter().enumerate() {
        let mut name = [0u16; 260];
        let wide: Vec<u16> = s.rel.encode_utf16().collect();
        let n = wide.len().min(259);
        name[..n].copy_from_slice(&wide[..n]);
        let flags = if s.is_dir {
            FD_UNICODE | FD_ATTRIBUTES
        } else {
            FD_UNICODE | FD_ATTRIBUTES | FD_FILESIZE | FD_WRITESTIME | FD_PROGRESSUI
        };
        let fd = FILEDESCRIPTORW {
            dwFlags: flags,
            clsid: GUID::from_u128(0),
            sizel: Default::default(),
            pointl: Default::default(),
            dwFileAttributes: if s.is_dir {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            },
            ftCreationTime: FILETIME::default(),
            ftLastAccessTime: FILETIME::default(),
            ftLastWriteTime: s.mtime,
            nFileSizeHigh: (s.size >> 32) as u32,
            nFileSizeLow: s.size as u32,
            cFileName: name,
        };
        // SAFETY: `buf` has room for exactly `specs.len()` packed descriptors
        // and FILEDESCRIPTORW is packed(1), so any byte offset is aligned
        // enough. The destination is wholly inside `buf`.
        unsafe {
            std::ptr::write_unaligned(
                buf.as_mut_ptr().add(4 + i * fd_size) as *mut FILEDESCRIPTORW,
                fd,
            );
        }
    }
    buf
}

/// CF_HDROP payload (DROPFILES + double-NUL-terminated UTF-16 absolute paths).
fn hdrop_bytes(dir: &Path, specs: &[Spec]) -> Vec<u8> {
    let mut names: Vec<u16> = Vec::new();
    for s in specs {
        let full = dir.join(&s.rel);
        names.extend(full.to_string_lossy().encode_utf16());
        names.push(0);
    }
    names.push(0);
    let mut b = Vec::with_capacity(20 + names.len() * 2);
    b.extend_from_slice(&20u32.to_le_bytes()); // pFiles offset
    b.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    b.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    b.extend_from_slice(&0i32.to_le_bytes()); // fNC
    b.extend_from_slice(&1i32.to_le_bytes()); // fWide = true
    for u in names {
        b.extend_from_slice(&u.to_le_bytes());
    }
    b
}

// ---------------------------------------------------------------------------
// Virtual IDataObject (+ IDataObjectAsyncCapability for the async test).

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct VDataObj {
    formats: Vec<FORMATETC>,
    cf_fgd: u16,
    cf_fc: u16,
    cf_pde: u16,
    specs: Vec<Spec>,
    bps: u64,
    allow_async: bool,
    async_mode: AtomicBool,
    in_op: AtomicBool,
    hdrop: Option<Vec<u8>>,
    t0: Instant,
}

impl VDataObj {
    fn new(plan: &Plan) -> Self {
        // SAFETY: registering clipboard formats is a plain query.
        let (cf_fgd, cf_fc, cf_pde) = unsafe {
            (
                RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) as u16,
                RegisterClipboardFormatW(CFSTR_FILECONTENTS) as u16,
                RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16,
            )
        };
        let etc = |cf: u16, tymed: u32| FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed,
        };
        let mut formats = vec![
            etc(cf_fgd, TYMED_HGLOBAL.0 as u32),
            etc(cf_fc, TYMED_ISTREAM.0 as u32),
            etc(cf_pde, TYMED_HGLOBAL.0 as u32),
        ];
        if plan.real_dir.is_some() {
            formats.push(etc(CF_HDROP.0, TYMED_HGLOBAL.0 as u32));
        }
        Self {
            formats,
            cf_fgd,
            cf_fc,
            cf_pde,
            specs: plan.specs.clone(),
            bps: plan.bps,
            allow_async: plan.allow_async,
            async_mode: AtomicBool::new(false),
            in_op: AtomicBool::new(false),
            hdrop: plan.real_dir.as_ref().map(|d| hdrop_bytes(d, &plan.specs)),
            t0: Instant::now(),
        }
    }

    fn payload_for(&self, cf: u16) -> Option<Vec<u8>> {
        if cf == self.cf_fgd {
            Some(descriptor_bytes(&self.specs))
        } else if cf == self.cf_pde {
            Some(DROPEFFECT_COPY.0.to_le_bytes().to_vec())
        } else if cf == CF_HDROP.0 {
            self.hdrop.clone()
        } else {
            None
        }
    }
}

#[allow(non_snake_case)]
impl IDataObject_Impl for VDataObj_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> Result<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(com_err(E_INVALIDARG));
        }
        // SAFETY: per the COM contract the caller passes a valid FORMATETC.
        let fmt = unsafe { &*pformatetcin };
        if fmt.cfFormat == self.cf_fc {
            if (fmt.tymed & TYMED_ISTREAM.0 as u32) == 0 {
                return Err(com_err(DV_E_TYMED));
            }
            let idx = fmt.lindex as usize;
            let Some(spec) = self.specs.get(idx) else {
                return Err(com_err(DV_E_LINDEX));
            };
            if spec.is_dir {
                return Err(com_err(DV_E_LINDEX));
            }
            let stream: IStream = SlowStream::new(idx, spec, self.bps, self.t0).into();
            println!(
                "[dataobject] GetData FileContents[{idx}] ('{}') +{}ms tid={}",
                spec.rel,
                ms(self.t0),
                tid()
            );
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        if let Some(bytes) = self.payload_for(fmt.cfFormat) {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(com_err(DV_E_TYMED));
            }
            return hglobal_medium(&bytes);
        }
        Err(com_err(DV_E_FORMATETC))
    }

    fn GetDataHere(&self, pformatetc: *const FORMATETC, pmedium: *mut STGMEDIUM) -> Result<()> {
        if pformatetc.is_null() || pmedium.is_null() {
            return Err(com_err(E_INVALIDARG));
        }
        // SAFETY: caller-provided pointers per the COM contract.
        let (fmt, medium) = unsafe { (&*pformatetc, &mut *pmedium) };
        if medium.tymed != TYMED_HGLOBAL.0 as u32 {
            return Err(com_err(DV_E_TYMED));
        }
        let Some(bytes) = self.payload_for(fmt.cfFormat) else {
            return Err(com_err(DV_E_FORMATETC));
        };
        // SAFETY: medium.u.hGlobal is caller-allocated for a HGLOBAL medium.
        unsafe { copy_into_hglobal(medium.u.hGlobal, &bytes) }
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return DV_E_FORMATETC;
        }
        // SAFETY: caller passes a valid FORMATETC.
        let fmt = unsafe { &*pformatetc };
        let hit = self.formats.iter().any(|f| {
            f.cfFormat == fmt.cfFormat
                && (f.tymed & fmt.tymed) != 0
                && (fmt.dwAspect == DVASPECT_CONTENT.0 || fmt.dwAspect == 0)
        });
        if hit {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            // SAFETY: checked non-null; FORMATETC is a plain repr(C) struct.
            unsafe { (*pformatetcout).ptd = std::ptr::null_mut() };
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> Result<()> {
        Err(com_err(E_NOTIMPL))
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET {
            return Err(com_err(E_NOTIMPL));
        }
        // SAFETY: `self.formats` is a valid slice for the call duration.
        unsafe { SHCreateStdEnumFmtEtc(&self.formats) }
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<'_, IAdviseSink>,
    ) -> Result<u32> {
        Err(com_err(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> Result<()> {
        Err(com_err(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(com_err(OLE_E_ADVISENOTSUPPORTED))
    }
}

#[allow(non_snake_case)]
impl IDataObjectAsyncCapability_Impl for VDataObj_Impl {
    fn SetAsyncMode(&self, fdoopasync: BOOL) -> Result<()> {
        println!(
            "[async] SetAsyncMode({}) +{}ms tid={}",
            fdoopasync.as_bool(),
            ms(self.t0),
            tid()
        );
        if !self.allow_async {
            // Refusing makes the target fall back to the synchronous path —
            // that is the "--no-async" half of the experiment.
            return Err(com_err(E_FAIL));
        }
        self.async_mode
            .store(fdoopasync.as_bool(), Ordering::SeqCst);
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(BOOL(self.async_mode.load(Ordering::SeqCst) as i32))
    }

    fn StartOperation(&self, _pbcreserved: Ref<'_, IBindCtx>) -> Result<()> {
        self.in_op.store(true, Ordering::SeqCst);
        println!("[async] StartOperation +{}ms tid={}", ms(self.t0), tid());
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok(BOOL(self.in_op.load(Ordering::SeqCst) as i32))
    }

    fn EndOperation(
        &self,
        hresult: HRESULT,
        _pbcreserved: Ref<'_, IBindCtx>,
        dweffects: u32,
    ) -> Result<()> {
        self.in_op.store(false, Ordering::SeqCst);
        println!(
            "[async] EndOperation hr=0x{:08x} effects=0x{:x} +{}ms tid={}",
            hresult.0,
            dweffects,
            ms(self.t0),
            tid()
        );
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// IDropSource. Any mouse-button edge ends the drag: release drops when the
// drag began with a button held (WM_LBUTTONDOWN path); press drops when it
// began on the 'D' key with no button held ("click to drop").

#[implement(IDropSource)]
struct Src {
    last_down: AtomicBool,
}

#[allow(non_snake_case)]
impl IDropSource_Impl for Src_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        let down = (grfkeystate.0 & (MK_LBUTTON.0 | MK_RBUTTON.0 | MK_MBUTTON.0)) != 0;
        let was = self.last_down.swap(down, Ordering::SeqCst);
        if was != down {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

// ---------------------------------------------------------------------------
// Window + DoDragDrop plumbing.

fn start_drag(button_down: bool) {
    let Some(plan) = plan() else { return };
    let obj: IDataObject = VDataObj::new(&plan).into();
    let src: IDropSource = Src {
        last_down: AtomicBool::new(button_down),
    }
    .into();
    let mut effect = DROPEFFECT(0);
    println!("[drag] DoDragDrop begin tid={}", tid());
    let t = Instant::now();
    // SAFETY: both COM objects live on this STA thread for the call duration;
    // `effect` is a valid out pointer.
    let hr = unsafe { DoDragDrop(&obj, &src, DROPEFFECT_COPY, &mut effect) };
    let what = if hr == DRAGDROP_S_DROP {
        "dropped"
    } else if hr == DRAGDROP_S_CANCEL {
        "cancelled"
    } else {
        "error/other"
    };
    println!(
        "[drag] DoDragDrop -> 0x{:08x} ({what}) effect=0x{:x} after {}ms",
        hr.0,
        effect.0,
        t.elapsed().as_millis()
    );
}

unsafe extern "system" fn src_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            start_drag(true);
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_D.0 => {
            start_drag(false);
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: `hwnd` is our own live window.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: plain Win32 call, no preconditions.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Write real files matching the specs into `dir` (CF_HDROP `--real` mode).
/// Stale output from earlier runs is swept first (I10 leftovers).
fn materialise(dir: &Path, plan: &Plan) -> std::io::Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    for (i, s) in plan.specs.iter().enumerate() {
        let p = dir.join(&s.rel);
        if s.is_dir {
            fs::create_dir_all(&p)?;
        } else {
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut f = fs::File::create(&p)?;
            write_pattern(i, &s.rel, s.size, &mut f)?;
        }
    }
    Ok(())
}

pub fn run(plan: Plan) -> Result<()> {
    if let Some(dir) = &plan.real_dir {
        match materialise(dir, &plan) {
            Ok(()) => println!(
                "[real] materialised {} entries under {}",
                plan.specs.len(),
                dir.display()
            ),
            Err(e) => eprintln!("[real] materialise failed: {e} (CF_HDROP will be missing)"),
        }
    }
    PLAN.with(|p| *p.borrow_mut() = Some(Arc::new(plan.clone())));

    // SAFETY: module handle of the current exe; always valid.
    let hinst = HINSTANCE::from(unsafe { GetModuleHandleW(PCWSTR::null())? });

    let mut wc = WNDCLASSEXW::default();
    wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(src_wndproc);
    wc.hInstance = hinst;
    // SAFETY: system cursor + system colour brush, no preconditions.
    wc.hCursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
    // SAFETY: GetSysColorBrush returns a system-owned brush, never freed.
    wc.hbrBackground = unsafe { GetSysColorBrush(COLOR_WINDOW) };
    wc.lpszClassName = CLASS_NAME;
    // SAFETY: `wc` is fully initialised above.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        return Err(windows_core::Error::from_thread());
    }

    let title = format!(
        "s3 {} async={} — press D then click a target, or hold LMB in this window and drag out",
        plan.label, plan.allow_async
    );
    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: all parameters valid; class registered above; `title_w` outlives
    // the call.
    let hwnd = unsafe {
        CreateWindowExW(
            windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE(0),
            CLASS_NAME,
            PCWSTR::from_raw(title_w.as_ptr()),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            520,
            180,
            None,
            None,
            Some(hinst),
            None,
        )?
    };
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };

    println!("window up: {title}");
    println!("Targets to try: Explorer folder, Desktop, browser upload field, VS Code, chat apps, archive tool.");

    let mut msg = MSG::default();
    // SAFETY: `msg` is a valid MSG; None = any message for this thread.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        // SAFETY: `msg` was filled by GetMessageW.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
    Ok(())
}
