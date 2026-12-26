//! Files on another PC as Windows pastes them (phase-5 plan P5-T4, ADR
//! 0003): a list of names and, for every file, a stream.
//!
//! File Explorer calls all of this on threads of its own choice. `Read`
//! waits there until the contents arrive, so nothing else waits with it. A
//! folder window pastes on a thread of its own only if the data object
//! allows it; otherwise it could not be used until all is there (measured,
//! ADR 0018).

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use windows::Win32::Foundation::{
    DATA_S_SAMEFORMATETC, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_NOTIMPL, E_POINTER,
    E_UNEXPECTED, ERROR_CANCELLED, FILETIME, GlobalFree, HGLOBAL, OLE_E_ADVISENOTSUPPORTED, S_OK,
    STG_E_INVALIDFUNCTION,
};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE,
    STATFLAG, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR,
    STREAM_SEEK_END, STREAM_SEEK_SET, TYMED, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, IDataObjectAsyncCapability,
    IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
};
use windows_core::{BOOL, Error, HRESULT, Ref, Result, implement};
use yoink_platform::{VirtualFile, VirtualFiles, VirtualRead, VirtualReadError};

use super::descriptor::{list_size, write_list};

/// What File Explorer is told when a file cannot be had. While reading, it
/// takes this as "leave that file out": it removes what it has written of it
/// and goes on with the next. When it asks for a file, the whole paste ends.
/// It says nothing either way; any other code brings up a message box
/// (measured, ADR 0018).
const CANCELLED: HRESULT = HRESULT::from_win32(ERROR_CANCELLED.0);
/// The format for files on this PC.
const CF_HDROP: u32 = windows::Win32::System::Ole::CF_HDROP.0 as u32;
/// Bytes moved at once by `CopyTo`.
const COPY_BYTES: usize = 256 * 1024;

/// A data object from which `files` can be pasted. `blocks` are further
/// clipboard formats and their contents.
pub fn data_object(files: Arc<dyn VirtualFiles>, blocks: Arc<Vec<(u32, Vec<u8>)>>) -> IDataObject {
    drag_object(Some(files), blocks, Arc::default())
}

/// The same for a drag. `real` is the list of the files as they are on this
/// PC. It may come while the drag is under way, and is held for as long as a
/// program has the data object.
pub fn drag_object(
    files: Option<Arc<dyn VirtualFiles>>,
    blocks: Arc<Vec<(u32, Vec<u8>)>>,
    real: Arc<OnceLock<Vec<u8>>>,
) -> IDataObject {
    // SAFETY: static names; registering only looks their numbers up.
    let (names, contents) = unsafe {
        (
            RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW),
            RegisterClipboardFormatW(CFSTR_FILECONTENTS),
        )
    };
    PasteData {
        list: files.as_ref().map(|files| files.list()).unwrap_or_default(),
        files,
        names,
        contents,
        blocks,
        real,
        pasting: Mutex::new(0),
    }
    .into()
}

/// No panic may reach Windows (I5).
fn guard<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or_else(|_| Err(E_UNEXPECTED.into()))
}

/// A memory block of `size` bytes, written by `fill`, for Windows to free.
fn block(size: usize, fill: impl FnOnce(&mut [u8])) -> Result<HGLOBAL> {
    // SAFETY: the block is new and ours, and `fill` gets exactly its bytes,
    // all zero, while it is locked.
    unsafe {
        let block = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size)?;
        let start = GlobalLock(block).cast::<u8>();
        if start.is_null() {
            let error = Error::from_thread();
            let _ = GlobalFree(Some(block));
            return Err(error);
        }
        fill(std::slice::from_raw_parts_mut(start, size));
        let _ = GlobalUnlock(block);
        Ok(block)
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct PasteData {
    /// `None` when all there is are files on this PC.
    files: Option<Arc<dyn VirtualFiles>>,
    list: Vec<VirtualFile>,
    /// The formats for the list and for the contents.
    names: u32,
    contents: u32,
    blocks: Arc<Vec<(u32, Vec<u8>)>>,
    /// The list of files on this PC, once there is one.
    real: Arc<OnceLock<Vec<u8>>>,
    /// Pastes under way whose programs say when they are done.
    pasting: Mutex<usize>,
}

impl PasteData {
    fn pasting(&self) -> MutexGuard<'_, usize> {
        self.pasting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What there is in `format` besides the files themselves.
    fn bytes(&self, format: u32) -> Option<&Vec<u8>> {
        if format == CF_HDROP {
            return self.real.get();
        }
        let block = self.blocks.iter().find(|(id, _)| *id == format);
        block.map(|(_, bytes)| bytes)
    }

    /// What comes as a memory block in `format`.
    fn block(&self, format: u32) -> Option<Result<HGLOBAL>> {
        if format == self.names {
            let size = list_size(self.list.len());
            return Some(block(size, |out| write_list(&self.list, out)));
        }
        let bytes = self.bytes(format)?;
        Some(block(bytes.len(), |out| out.copy_from_slice(bytes)))
    }

    /// The kind of medium `format` comes on.
    fn medium(&self, format: u32) -> Option<TYMED> {
        let away = self.files.is_some();
        if format == self.contents {
            away.then_some(TYMED_ISTREAM)
        } else if format == self.names {
            away.then_some(TYMED_HGLOBAL)
        } else {
            self.bytes(format).map(|_| TYMED_HGLOBAL)
        }
    }

    /// Whether `wanted` can be had, and the kind of medium it comes on.
    fn check(&self, wanted: &FORMATETC) -> Result<TYMED> {
        let medium = self.medium(wanted.cfFormat.into()).ok_or(DV_E_FORMATETC)?;
        if wanted.tymed & medium.0 as u32 == 0 {
            return Err(DV_E_TYMED.into());
        }
        Ok(medium)
    }
}

#[allow(non_snake_case, reason = "named by COM")]
impl IDataObject_Impl for PasteData_Impl {
    fn GetData(&self, wanted: *const FORMATETC) -> Result<STGMEDIUM> {
        guard(|| {
            // SAFETY: COM callers pass a valid FORMATETC.
            let wanted = unsafe { wanted.as_ref() }.ok_or(E_POINTER)?;
            let medium = self.check(wanted)?;
            let data = if medium == TYMED_ISTREAM {
                // -1 is for the only file there is.
                let index = usize::try_from(wanted.lindex).unwrap_or(0);
                let about = self.list.get(index).filter(|file| !file.dir);
                let files = self.files.as_ref().ok_or(DV_E_FORMATETC)?;
                let stream = Contents::open(files, index, about.ok_or(DV_E_LINDEX)?, 0)?;
                STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                }
            } else {
                let block = self.block(wanted.cfFormat.into());
                STGMEDIUM_0 {
                    hGlobal: block.ok_or(DV_E_FORMATETC)??,
                }
            };
            Ok(STGMEDIUM {
                tymed: medium.0 as u32,
                u: data,
                pUnkForRelease: ManuallyDrop::new(None),
            })
        })
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, wanted: *const FORMATETC) -> HRESULT {
        // SAFETY: COM callers pass a valid FORMATETC.
        match unsafe { wanted.as_ref() } {
            Some(wanted) => self.check(wanted).map_or_else(|e| e.code(), |_| S_OK),
            None => E_POINTER,
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        // SAFETY: COM callers pass a writable FORMATETC or null.
        if let Some(out) = unsafe { out.as_mut() } {
            out.ptd = std::ptr::null_mut();
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        // The best one first: files on this PC suit every program.
        let ids = [CF_HDROP, self.names, self.contents].into_iter();
        let formats: Vec<FORMATETC> = ids
            .chain(self.blocks.iter().map(|(id, _)| *id))
            .filter_map(|id| Some((id, self.medium(id)?)))
            .map(|(id, medium)| FORMATETC {
                cfFormat: id as u16,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: medium.0 as u32,
            })
            .collect();
        // SAFETY: the formats are copied before the call returns.
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[allow(non_snake_case, reason = "named by COM")]
impl IDataObjectAsyncCapability_Impl for PasteData_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> Result<()> {
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(true.into())
    }

    fn StartOperation(&self, _: Ref<'_, IBindCtx>) -> Result<()> {
        guard(|| {
            *self.pasting() += 1;
            if let Some(files) = &self.files {
                files.set_pasting(true);
            }
            Ok(())
        })
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok((*self.pasting() > 0).into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<'_, IBindCtx>, _: u32) -> Result<()> {
        guard(|| {
            let mut pasting = self.pasting();
            *pasting = pasting.saturating_sub(1);
            if *pasting == 0
                && let Some(files) = &self.files
            {
                files.set_pasting(false);
            }
            Ok(())
        })
    }
}

/// The contents of one file.
#[implement(IStream)]
struct Contents {
    files: Arc<dyn VirtualFiles>,
    index: usize,
    size: u64,
    modified: u64,
    reading: Mutex<Reading>,
}

struct Reading {
    /// `None` once reading has failed.
    file: Option<Box<dyn VirtualRead>>,
    at: u64,
}

impl Reading {
    /// Fills `buf` unless the file ends before. What was read before a
    /// failure is still handed out; the next call fails.
    fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
        let mut read = 0;
        while read < buf.len() {
            let Some(file) = &mut self.file else {
                return if read > 0 {
                    Ok(read)
                } else {
                    Err(CANCELLED.into())
                };
            };
            match file.read(self.at, &mut buf[read..]) {
                Ok(0) => break,
                Ok(got) => {
                    read += got;
                    self.at += got as u64;
                }
                Err(_) => self.file = None,
            }
        }
        Ok(read)
    }
}

impl Contents {
    /// `about` is what the list says of the file at `index`.
    fn open(
        files: &Arc<dyn VirtualFiles>,
        index: usize,
        about: &VirtualFile,
        at: u64,
    ) -> Result<IStream> {
        let file = match files.open(index) {
            Ok(file) => Some(file),
            // Fails when it is read, so that only this file is left out.
            Err(VirtualReadError::File) => None,
            Err(VirtualReadError::Ended) => return Err(CANCELLED.into()),
        };
        let reading = Reading { file, at };
        let contents = Self {
            files: Arc::clone(files),
            index,
            size: about.size,
            modified: about.modified,
            reading: Mutex::new(reading),
        };
        Ok(contents.into())
    }

    fn reading(&self) -> MutexGuard<'_, Reading> {
        self.reading.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[allow(non_snake_case, reason = "named by COM")]
impl ISequentialStream_Impl for Contents_Impl {
    fn Read(&self, out: *mut c_void, wanted: u32, got: *mut u32) -> HRESULT {
        let read = guard(|| {
            if wanted == 0 {
                return Ok(0);
            }
            if out.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: COM callers give `wanted` writable bytes at `out`.
            let buf = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), wanted as usize) };
            self.reading().fill(buf)
        });
        // SAFETY: COM callers pass a writable count or null.
        if let Some(got) = unsafe { got.as_mut() } {
            *got = read.as_ref().map_or(0, |read| *read as u32);
        }
        read.map_or_else(|e| e.code(), |_| S_OK)
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_INVALIDFUNCTION
    }
}

#[allow(non_snake_case, reason = "named by COM")]
impl IStream_Impl for Contents_Impl {
    fn Seek(&self, by: i64, from: STREAM_SEEK, out: *mut u64) -> Result<()> {
        let mut reading = self.reading();
        let start = match from {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => reading.at,
            STREAM_SEEK_END => self.size,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        reading.at = start.checked_add_signed(by).ok_or(STG_E_INVALIDFUNCTION)?;
        // SAFETY: COM callers pass a writable position or null.
        if let Some(out) = unsafe { out.as_mut() } {
            *out = reading.at;
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn CopyTo(
        &self,
        to: Ref<'_, IStream>,
        most: u64,
        read_out: *mut u64,
        written_out: *mut u64,
    ) -> Result<()> {
        let mut copied = 0;
        let done = guard(|| {
            let to = to.ok()?;
            let mut buf = vec![0; COPY_BYTES];
            while copied < most {
                let len = (most - copied).min(COPY_BYTES as u64) as usize;
                let got = self.reading().fill(&mut buf[..len])?;
                if got == 0 {
                    break;
                }
                // SAFETY: `buf` has `got` readable bytes.
                unsafe { to.Write(buf.as_ptr().cast(), got as u32, None) }.ok()?;
                copied += got as u64;
            }
            Ok(())
        });
        for out in [read_out, written_out] {
            // SAFETY: COM callers pass writable counts or null.
            if let Some(out) = unsafe { out.as_mut() } {
                *out = copied;
            }
        }
        done
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        // SAFETY: COM callers pass a writable STATSTG.
        let out = unsafe { out.as_mut() }.ok_or(E_POINTER)?;
        let written = FILETIME {
            dwLowDateTime: self.modified as u32,
            dwHighDateTime: (self.modified >> 32) as u32,
        };
        *out = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.size,
            mtime: written,
            ..STATSTG::default()
        };
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        guard(|| {
            let about = VirtualFile {
                path: String::new(),
                size: self.size,
                modified: self.modified,
                dir: false,
            };
            let at = self.reading().at;
            Contents::open(&self.files, self.index, &about, at)
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::System::Memory::GlobalSize;
    use windows::Win32::System::Ole::ReleaseStgMedium;
    use windows_core::Interface;

    use super::*;

    /// Files in memory. One of them fails at some place.
    struct Fake {
        files: Vec<(VirtualFile, Vec<u8>)>,
        fails: Option<(usize, u64, VirtualReadError)>,
        pasting: AtomicBool,
    }

    struct FakeRead {
        bytes: Vec<u8>,
        fails: Option<(u64, VirtualReadError)>,
    }

    impl VirtualFiles for Fake {
        fn list(&self) -> Vec<VirtualFile> {
            self.files.iter().map(|(file, _)| file.clone()).collect()
        }

        fn set_pasting(&self, now: bool) {
            self.pasting.store(now, Ordering::SeqCst);
        }

        fn open(
            &self,
            index: usize,
        ) -> std::result::Result<Box<dyn VirtualRead>, VirtualReadError> {
            let fails = self.fails.filter(|(n, ..)| *n == index);
            let fails = fails.map(|(_, at, why)| (at, why));
            // From before its start on: it cannot even be opened.
            if let Some((_, why)) = fails.filter(|(at, _)| *at == u64::MAX) {
                return Err(why);
            }
            Ok(Box::new(FakeRead {
                bytes: self.files[index].1.clone(),
                fails,
            }))
        }
    }

    impl VirtualRead for FakeRead {
        fn read(
            &mut self,
            at: u64,
            buf: &mut [u8],
        ) -> std::result::Result<usize, VirtualReadError> {
            if let Some((_, why)) = self.fails.filter(|(from, _)| at >= *from) {
                return Err(why);
            }
            // A little at a time, as from a network.
            let rest = &self.bytes[self.bytes.len().min(at as usize)..];
            let len = rest.len().min(buf.len()).min(777);
            buf[..len].copy_from_slice(&rest[..len]);
            Ok(len)
        }
    }

    fn files(fails: Option<(usize, u64, VirtualReadError)>) -> Arc<Fake> {
        let file = |path: &str, size: usize, dir| {
            let about = VirtualFile {
                path: path.to_owned(),
                size: size as u64,
                modified: 5,
                dir,
            };
            (about, (0..size).map(|n| (n * 7) as u8).collect())
        };
        let files = vec![
            file("d", 0, true),
            file("d/a", 10_000, false),
            file("empty", 0, false),
        ];
        Arc::new(Fake {
            files,
            fails,
            pasting: AtomicBool::new(false),
        })
    }

    fn offer(files: &Arc<Fake>) -> IDataObject {
        let blocks = Arc::new(vec![(EXTRA, vec![1, 2, 3, 4])]);
        data_object(files.clone(), blocks)
    }

    /// Any number in the range for registered formats.
    const EXTRA: u32 = 0xC123;

    fn format(id: u32, index: i32, medium: TYMED) -> FORMATETC {
        FORMATETC {
            cfFormat: id as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: index,
            tymed: medium.0 as u32,
        }
    }

    /// What Windows gets for a format that comes as a block.
    fn bytes_of(object: &IDataObject, id: u32) -> Result<Vec<u8>> {
        // SAFETY: the block is only read before it is given back.
        unsafe {
            let mut medium = object.GetData(&format(id, -1, TYMED_HGLOBAL))?;
            let block = medium.u.hGlobal;
            let start = GlobalLock(block).cast::<u8>();
            let bytes = std::slice::from_raw_parts(start, GlobalSize(block)).to_vec();
            let _ = GlobalUnlock(block);
            ReleaseStgMedium(&mut medium);
            Ok(bytes)
        }
    }

    fn stream(object: &IDataObject, index: i32) -> Result<IStream> {
        // SAFETY: a static name.
        let id = unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) };
        // SAFETY: the stream is taken out of the medium, which then owns
        // nothing.
        unsafe {
            let medium = object.GetData(&format(id, index, TYMED_ISTREAM))?;
            let stream = ManuallyDrop::into_inner(std::ptr::read(&raw const medium.u.pstm));
            Ok(stream.unwrap())
        }
    }

    /// Reads `len` bytes, or fewer at the end.
    fn read(stream: &IStream, len: usize) -> Result<Vec<u8>> {
        let (mut buf, mut got) = (vec![0; len], 0);
        // SAFETY: `buf` has room for `len` bytes.
        unsafe { stream.Read(buf.as_mut_ptr().cast(), len as u32, Some(&mut got)) }.ok()?;
        buf.truncate(got as usize);
        Ok(buf)
    }

    fn contents() -> Vec<u8> {
        (0..10_000).map(|n| (n * 7) as u8).collect()
    }

    #[test]
    fn names_and_contents_are_there() {
        let object = offer(&files(None));
        // SAFETY: a static name.
        let names = unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) };
        assert_eq!(bytes_of(&object, names).unwrap().len(), list_size(3));
        assert_eq!(bytes_of(&object, EXTRA).unwrap()[..4], [1, 2, 3, 4]);
        assert_eq!(
            read(&stream(&object, 1).unwrap(), 20_000).unwrap(),
            contents()
        );
        assert_eq!(read(&stream(&object, 2).unwrap(), 10).unwrap(), []);
        // A folder has no contents, and there is no fourth entry.
        for index in [0, 3, -1] {
            assert_eq!(stream(&object, index).unwrap_err().code(), DV_E_LINDEX);
        }
        // Asked first, as Windows does, and for what is not there.
        let ask = |id, medium| {
            // SAFETY: a valid format.
            unsafe { object.QueryGetData(&format(id, -1, medium)) }
        };
        assert_eq!(ask(names, TYMED_HGLOBAL), S_OK);
        assert_eq!(ask(names, TYMED_ISTREAM), DV_E_TYMED);
        assert_eq!(ask(13, TYMED_HGLOBAL), DV_E_FORMATETC);
        assert_eq!(bytes_of(&object, 13).unwrap_err().code(), DV_E_FORMATETC);
        let listed = listed(&object);
        assert_eq!(listed.len(), 3);
        assert!(listed.contains(&names) && listed.contains(&EXTRA));
    }

    /// The formats on offer, best first.
    fn listed(object: &IDataObject) -> Vec<u32> {
        // SAFETY: room for more formats than there are.
        unsafe {
            let formats = object.EnumFormatEtc(DATADIR_GET.0 as u32).unwrap();
            let mut out = [FORMATETC::default(); 8];
            let mut count = 0;
            let _ = formats.Next(&mut out, Some(&mut count));
            let out = out[..count as usize].iter();
            out.map(|format| format.cfFormat.into()).collect()
        }
    }

    /// Dragged files that are elsewhere at first, and here a little later.
    #[test]
    fn real_files_are_offered_once_they_are_here() {
        let blocks = Arc::new(vec![(EXTRA, vec![1])]);
        let real = Arc::new(OnceLock::new());
        let away: Arc<dyn VirtualFiles> = files(None);
        let object = drag_object(Some(away), Arc::clone(&blocks), Arc::clone(&real));
        assert!(bytes_of(&object, CF_HDROP).is_err());
        assert_eq!(listed(&object).len(), 3);
        real.set(vec![7; 40]).unwrap();
        assert_eq!(bytes_of(&object, CF_HDROP).unwrap()[..40], [7; 40]);
        assert_eq!((listed(&object)[0], listed(&object).len()), (CF_HDROP, 4));
        assert_eq!(read(&stream(&object, 1).unwrap(), 9).unwrap().len(), 9);
        // Held by whoever still has the data object.
        assert_eq!(Arc::strong_count(&real), 2);
        drop(object);
        assert_eq!(Arc::strong_count(&real), 1);
        // And some that have been here all along.
        let object = drag_object(None, blocks, real);
        assert_eq!(listed(&object), [CF_HDROP, EXTRA]);
        assert_eq!(stream(&object, 0).unwrap_err().code(), DV_E_FORMATETC);
    }

    /// Lets a folder window stay usable, and says when a paste is over.
    #[test]
    fn a_program_may_paste_on_a_thread_of_its_own() {
        let files = files(None);
        let object: IDataObjectAsyncCapability = offer(&files).cast().unwrap();
        let pasting = || {
            // SAFETY: a plain call on a live object.
            let told = unsafe { object.InOperation() }.unwrap().as_bool();
            assert_eq!(files.pasting.load(Ordering::SeqCst), told);
            told
        };
        // SAFETY: as above.
        unsafe {
            assert!(object.GetAsyncMode().unwrap().as_bool());
            assert!(!pasting());
            object.StartOperation(None).unwrap();
            object.StartOperation(None).unwrap();
            object.EndOperation(S_OK, None, 1).unwrap();
            assert!(pasting());
            // One too many does no harm.
            for _ in 0..2 {
                object.EndOperation(S_OK, None, 1).unwrap();
                assert!(!pasting());
            }
        }
    }

    #[test]
    fn a_stream_can_be_moved_around_in_and_copied() {
        let object = offer(&files(None));
        let first = stream(&object, 1).unwrap();
        // SAFETY: plain calls on a live stream.
        unsafe {
            first.Seek(9_990, STREAM_SEEK_SET, None).unwrap();
            assert_eq!(read(&first, 100).unwrap(), contents()[9_990..]);
            first.Seek(-10_000, STREAM_SEEK_END, None).unwrap();
            assert_eq!(read(&first, 5).unwrap(), contents()[..5]);
            let mut at = 0;
            first.Seek(-2, STREAM_SEEK_CUR, Some(&mut at)).unwrap();
            assert_eq!(at, 3);
            assert!(first.Seek(-4, STREAM_SEEK_CUR, None).is_err());
            let second = first.Clone().unwrap();
            assert_eq!(read(&second, 5).unwrap(), contents()[3..8]);
            assert_eq!(read(&first, 5).unwrap(), contents()[3..8]);
            let mut about = STATSTG::default();
            first.Stat(&mut about, STATFLAG(1)).unwrap();
            assert_eq!((about.cbSize, about.mtime.dwLowDateTime), (10_000, 5));
        }
    }

    /// What File Explorer makes of these is in the clipboard's tests.
    #[test]
    fn a_failed_file_and_an_ended_paste_differ() {
        for why in [VirtualReadError::File, VirtualReadError::Ended] {
            let object = offer(&files(Some((1, 5_000, why))));
            let file = stream(&object, 1).unwrap();
            // What came before is not lost, and it stays failed.
            assert!(read(&file, 8_000).unwrap().len() >= 5_000);
            for _ in 0..2 {
                assert_eq!(read(&file, 10).unwrap_err().code(), CANCELLED);
            }
            assert_eq!(read(&stream(&object, 2).unwrap(), 10).unwrap(), []);
        }
        let object = offer(&files(Some((1, u64::MAX, VirtualReadError::File))));
        let file = stream(&object, 1).unwrap();
        assert_eq!(read(&file, 10).unwrap_err().code(), CANCELLED);
        let object = offer(&files(Some((1, u64::MAX, VirtualReadError::Ended))));
        assert_eq!(stream(&object, 1).unwrap_err().code(), CANCELLED);
    }
}
