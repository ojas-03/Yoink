//! With the real mouse, so they only run when asked to: on the lab's empty
//! desktop.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{LPARAM, POINTL, WPARAM};
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    OleInitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{CFSTR_FILECONTENTS, DragAcceptFiles, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW, MSG, PostThreadMessageW,
    SetForegroundWindow, WM_DROPFILES, WM_QUIT, WS_CAPTION, WS_VISIBLE,
};
use windows::core::{Ref, implement};
use yoink_platform::{
    InputEvent, InputInjector as _, MouseButton, VirtualFile, VirtualFiles, VirtualRead,
    VirtualReadError,
};

use super::*;
use crate::files::dropped_paths;
use crate::input::WinInputInjector;

/// The mouse, as Yoink moves it.
struct Mouse(WinInputInjector, PxPoint);

impl Mouse {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("yoink-drag-mouse-{}", std::process::id()));
        Self(WinInputInjector::new(dir), PxPoint::default())
    }

    fn to(&mut self, x: i32, y: i32) {
        let from = self.1;
        for n in 1..=20 {
            let (x, y) = (
                from.x + (x - from.x) * n / 20,
                from.y + (y - from.y) * n / 20,
            );
            self.0.inject(&InputEvent::MouseMove { x, y }).unwrap();
            std::thread::sleep(Duration::from_millis(4));
        }
        self.1 = PxPoint { x, y };
    }

    fn button(&mut self, down: bool) {
        let PxPoint { x, y } = self.1;
        let button = MouseButton::Left;
        let event = InputEvent::MouseButton { button, down, x, y };
        self.0.inject(&event).unwrap();
    }
}

/// What a program got dropped.
#[derive(Debug, PartialEq, Eq)]
enum Got {
    Paths(Vec<PathBuf>),
    Contents(Vec<u8>),
}

/// A program's window that takes files. It reads them when the drop is long
/// over.
struct Program {
    hwnd: isize,
    thread: u32,
    got: Receiver<Got>,
}

/// What a program takes.
#[derive(Clone, Copy, PartialEq)]
enum Takes {
    All,
    /// Only files on disk; it asks for them once, when the drag comes in.
    OnDisk,
    /// The same, but it is told the old way.
    OldWay,
}

#[implement(IDropTarget)]
struct Target {
    got: Sender<Got>,
    takes: Takes,
    willing: Cell<bool>,
}

thread_local! {
    static DROPPED: RefCell<Vec<IDataObject>> = const { RefCell::new(Vec::new()) };
    static OLD_WAY: RefCell<Option<Sender<Got>>> = const { RefCell::new(None) };
}

const AT: (i32, i32) = (500, 300);

impl Program {
    fn new() -> Self {
        Self::that(Takes::All)
    }

    fn that(takes: Takes) -> Self {
        let (ready, started) = mpsc::channel();
        let (tx, got) = mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: a window of this thread, which pumps its messages.
            unsafe {
                OleInitialize(None).unwrap();
                let module = GetModuleHandleW(PCWSTR::null()).unwrap();
                let class = WNDCLASSW {
                    lpfnWndProc: Some(plain),
                    hInstance: module.into(),
                    lpszClassName: w!("Yoink.DragTest"),
                    ..Default::default()
                };
                RegisterClassW(&class);
                let (class, style) = (class.lpszClassName, WS_VISIBLE | WS_CAPTION);
                let module = Some(module.into());
                let (x, y) = AT;
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST,
                    class,
                    class,
                    style,
                    x,
                    y,
                    300,
                    300,
                    None,
                    None,
                    module,
                    None,
                );
                let hwnd = hwnd.unwrap();
                let _ = SetForegroundWindow(hwnd);
                if takes == Takes::OldWay {
                    OLD_WAY.with(|cell| *cell.borrow_mut() = Some(tx.clone()));
                    DragAcceptFiles(hwnd, true);
                } else {
                    let (got, willing) = (tx.clone(), Cell::new(false));
                    let target = Target {
                        got,
                        takes,
                        willing,
                    };
                    RegisterDragDrop(hwnd, &IDropTarget::from(target)).unwrap();
                }
                ready.send((hwnd.0 as isize, GetCurrentThreadId())).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                    if let Some(object) = DROPPED.with(|all| all.borrow_mut().pop()) {
                        std::thread::sleep(Duration::from_millis(300));
                        let _ = tx.send(read(&object));
                    }
                }
                let _ = RevokeDragDrop(hwnd);
            }
        });
        let (hwnd, thread) = started.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        Self { hwnd, thread, got }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        // SAFETY: a thread that may be gone; then it fails harmlessly.
        let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        std::thread::sleep(Duration::from_millis(100));
    }
}

unsafe extern "system" fn plain(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    if msg == WM_DROPFILES {
        // SAFETY: Windows hands over the list.
        let paths = unsafe { dropped_paths(HDROP(w.0 as _)) };
        OLD_WAY.with(|cell| {
            if let Some(got) = cell.borrow().as_ref() {
                let _ = got.send(Got::Paths(paths));
            }
        });
    }
    // SAFETY: the arguments of this call.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn format(id: u32, medium: i32, index: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: id as u16,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: index,
        tymed: medium as u32,
    }
}

/// The best there is: real files, or the contents of the first one.
fn read(object: &IDataObject) -> Got {
    // SAFETY: valid formats; what comes back is only read, then given back.
    unsafe {
        if let Ok(mut medium) = object.GetData(&format(CF_HDROP.0.into(), TYMED_HGLOBAL.0, -1)) {
            let paths = dropped_paths(HDROP(medium.u.hGlobal.0));
            ReleaseStgMedium(&mut medium);
            return Got::Paths(paths);
        }
        let contents = RegisterClipboardFormatW(CFSTR_FILECONTENTS);
        let medium = object.GetData(&format(contents, TYMED_ISTREAM.0, 0));
        let mut medium = medium.unwrap();
        let (mut buf, mut len) = (vec![0u8; 1 << 20], 0);
        let stream = medium.u.pstm.as_ref().unwrap();
        stream
            .Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut len))
            .unwrap();
        ReleaseStgMedium(&mut medium);
        buf.truncate(len as usize);
        Got::Contents(buf)
    }
}

#[allow(non_snake_case, reason = "named by COM")]
impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        object: Ref<'_, IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        at: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let on_disk = format(CF_HDROP.0.into(), TYMED_HGLOBAL.0, -1);
        // SAFETY: a valid format.
        let there = unsafe { object.ok()?.QueryGetData(&on_disk) }.is_ok();
        self.willing.set(self.takes == Takes::All || there);
        self.DragOver(keys, at, effect)
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let mine = if self.willing.get() {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        // SAFETY: OLE passes a writable effect.
        unsafe { *effect &= mine };
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        Ok(())
    }

    fn Drop(
        &self,
        object: Ref<'_, IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        // SAFETY: as above.
        unsafe { *effect &= DROPEFFECT_COPY };
        // SAFETY: as above.
        if unsafe { *effect } == DROPEFFECT_NONE {
            let _ = self.got.send(Got::Paths(Vec::new()));
        }
        DROPPED.with(|all| all.borrow_mut().push(object.ok().unwrap().clone()));
        Ok(())
    }
}

/// One file that is elsewhere.
struct Away;

impl VirtualFiles for Away {
    fn list(&self) -> Vec<VirtualFile> {
        vec![VirtualFile {
            path: "away.txt".to_owned(),
            size: 5,
            modified: 0,
            dir: false,
        }]
    }

    fn open(&self, _: usize) -> std::result::Result<Box<dyn VirtualRead>, VirtualReadError> {
        Ok(Box::new(Away))
    }
}

impl VirtualRead for Away {
    fn read(&mut self, at: u64, buf: &mut [u8]) -> std::result::Result<usize, VirtualReadError> {
        let rest = &b"hello"[at.min(5) as usize..];
        buf[..rest.len()].copy_from_slice(rest);
        Ok(rest.len())
    }
}

fn away() -> ClipboardFiles {
    ClipboardFiles::Away(Arc::new(Away))
}

#[track_caller]
fn wait(mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(3);
    while !done() {
        assert!(Instant::now() < end, "it never happened");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A drag of `files` begins at the mouse.
fn begin(drags: &WinFileDrags, files: ClipboardFiles) {
    drags.carry(7, files);
    let begun = drags.events().recv_blocking().unwrap();
    assert_eq!(begun, DragEvent::Begun(7));
    wait(|| drags.dragging());
}

fn a_file() -> PathBuf {
    let file = std::env::temp_dir().join(format!("yoink-dragged-{}.txt", std::process::id()));
    std::fs::write(&file, "here").unwrap();
    file
}

#[test]
#[ignore = "moves the real mouse"]
fn files_are_taken_and_stay() {
    let (mut mouse, file) = (Mouse::new(), a_file());
    // One of them stands in for a program with files.
    let (other, drags) = (WinFileDrags::new().unwrap(), WinFileDrags::new().unwrap());
    let program = Program::new();
    for round in 0..20 {
        mouse.to(200, 200);
        assert!(!drags.dragging());
        assert!(!drags.take(mouse.1), "there is nothing to take");
        // What is no list of files is told apart.
        let files = round % 3 != 2;
        let dragged = [file.clone(), std::env::temp_dir()];
        let what = match files {
            true => ClipboardFiles::Here(dragged.to_vec()),
            false => away(),
        };
        begin(&other, what);
        // Over a program that would take them.
        mouse.to(AT.0 + 100, AT.1 + 150);
        assert!(drags.take(mouse.1));
        let released = Instant::now();
        mouse.to(AT.0 + 100, AT.1 + 151);
        mouse.button(false);
        let taken = drags.events().recv_blocking().unwrap();
        let expected = if files { &dragged[..] } else { &[] };
        assert_eq!(taken, DragEvent::Taken(expected.to_vec()), "round {round}");
        assert!(released.elapsed() < Duration::from_secs(1));
        wait(|| !drags.dragging());
    }
    std::thread::sleep(Duration::from_millis(600));
    assert!(program.got.try_recv().is_err(), "a program got something");
    assert_eq!(std::fs::read(&file).unwrap(), b"here");
    std::fs::remove_file(file).unwrap();
}

#[test]
#[ignore = "moves the real mouse"]
fn a_window_being_moved_is_no_drag() {
    let (mut mouse, drags) = (Mouse::new(), WinFileDrags::new().unwrap());
    let _program = Program::new();
    mouse.to(AT.0 + 100, AT.1 + 12);
    mouse.button(true);
    mouse.to(AT.0 + 200, AT.1 + 100);
    assert!(!drags.dragging());
    mouse.button(false);
}

#[test]
#[ignore = "moves the real mouse"]
fn carried_files_are_dropped() {
    let (mut mouse, drags) = (Mouse::new(), WinFileDrags::new().unwrap());
    let program = Program::new();
    let hello = Got::Contents(b"hello".to_vec());
    for round in 0..10 {
        mouse.to(200, 200);
        // SAFETY: no preconditions.
        let front = || unsafe { GetForegroundWindow() }.0 as isize;
        assert_eq!(front(), program.hwnd);
        begin(&drags, away());
        assert_eq!(front(), program.hwnd, "the program in front stays there");
        // They arrive while the drag is under way.
        let fetched = round % 2 == 1;
        if fetched {
            drags.fetched(6, vec![PathBuf::from("not these")]);
            drags.fetched(7, vec![PathBuf::from("C:/here.txt")]);
        }
        mouse.to(AT.0 + 150, AT.1 + 150);
        mouse.button(false);
        let got = program.got.recv_timeout(Duration::from_secs(3)).unwrap();
        let real = Got::Paths(vec![PathBuf::from("C:/here.txt")]);
        assert_eq!(
            got,
            if fetched {
                real
            } else {
                Got::Contents(b"hello".to_vec())
            }
        );
    }
    // Let go in the same moment as it begins.
    mouse.to(AT.0 + 150, AT.1 + 150);
    drags.carry(8, away());
    assert_eq!(drags.events().recv_blocking().unwrap(), DragEvent::Begun(8));
    mouse.button(false);
    let got = program.got.recv_timeout(Duration::from_secs(1));
    assert!(got.is_err() || got.unwrap() == hello);
    wait(|| !drags.dragging());
}

/// Many programs only take files on disk, and decide once whether they take
/// a drag. The files get there while the cursor is over them already.
#[test]
#[ignore = "moves the real mouse"]
fn programs_are_asked_again_once_the_files_are_here() {
    let real = vec![PathBuf::from("C:/here.txt")];
    let (mut mouse, drags) = (Mouse::new(), WinFileDrags::new().unwrap());
    for takes in [Takes::OnDisk, Takes::OldWay] {
        let program = Program::that(takes);
        for fetched in [true, false, true] {
            mouse.to(200, 200);
            begin(&drags, away());
            mouse.to(AT.0 + 150, AT.1 + 150);
            if fetched {
                drags.fetched(7, real.clone());
                std::thread::sleep(Duration::from_millis(60));
            }
            mouse.button(false);
            let got = program.got.recv_timeout(Duration::from_secs(1));
            assert_eq!(got.ok(), fetched.then(|| Got::Paths(real.clone())));
            wait(|| !drags.dragging());
        }
    }
    // Let go in that same moment, they are dropped all the same.
    let program = Program::new();
    for round in 0..20 {
        mouse.to(200, 200);
        begin(&drags, away());
        mouse.to(AT.0 + 150, AT.1 + 150);
        drags.fetched(7, real.clone());
        std::thread::sleep(Duration::from_millis(round / 4));
        mouse.button(false);
        assert!(
            program.got.recv_timeout(Duration::from_secs(1)).is_ok(),
            "{round}"
        );
        wait(|| !drags.dragging());
    }
}

/// The hand does not hold still for Yoink.
#[test]
#[ignore = "moves the real mouse"]
fn a_drag_begins_under_a_moving_hand() {
    let (mut mouse, drags) = (Mouse::new(), WinFileDrags::new().unwrap());
    let program = Program::new();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for round in 0..30 {
        mouse.to(200, 200 + round);
        let done = Arc::clone(&stop);
        done.store(false, std::sync::atomic::Ordering::SeqCst);
        let hand = std::thread::spawn(move || {
            let mut mouse = Mouse::new();
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                for dx in [25; 16].into_iter().chain([-25; 16]) {
                    let step = InputEvent::MouseDelta { dx, dy: 0 };
                    mouse.0.inject(&step).unwrap();
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        });
        std::thread::sleep(Duration::from_millis(20));
        begin(&drags, away());
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        hand.join().unwrap();
        mouse.to(AT.0 + 150, AT.1 + 150);
        mouse.button(false);
        let got = program.got.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(got, Got::Contents(b"hello".to_vec()));
    }
}

#[test]
#[ignore = "moves the real mouse"]
fn a_cancelled_drag_drops_nothing() {
    let (mut mouse, drags) = (Mouse::new(), WinFileDrags::new().unwrap());
    let program = Program::new();
    for _ in 0..5 {
        mouse.to(200, 200);
        begin(&drags, away());
        mouse.to(AT.0 + 150, AT.1 + 150);
        drags.cancel();
        mouse.button(false);
        wait(|| !drags.dragging());
    }
    // At its very start, whoever is quicker.
    for _ in 0..10 {
        mouse.to(200, 200);
        drags.carry(9, away());
        drags.cancel();
        mouse.to(AT.0 + 150, AT.1 + 150);
        mouse.button(false);
        wait(|| !drags.dragging());
    }
    std::thread::sleep(Duration::from_millis(600));
    assert!(program.got.try_recv().is_err());
}

#[test]
#[ignore = "moves the real mouse"]
fn dropped_where_they_came_from_nothing_is_copied() {
    let mut mouse = Mouse::new();
    let program = Program::new();
    let (tx, events) = async_channel::unbounded();
    for (origin, dropped) in [(program.thread, false), (1, true)] {
        mouse.to(200, 200);
        let files = ClipboardFiles::Here(vec![a_file()]);
        let _carried = Carried::start(1, files, Some(origin), tx.clone());
        assert_eq!(events.recv_blocking().unwrap(), DragEvent::Begun(1));
        wait(|| dragging_thread().is_some());
        mouse.to(AT.0 + 150, AT.1 + 150);
        mouse.button(false);
        let got = program.got.recv_timeout(Duration::from_secs(1));
        assert_eq!(got.is_ok(), dropped);
    }
}
