//! [`WinClipboard`] against the real system clipboard, with PowerShell
//! playing the other programs. They replace the user's clipboard, so they
//! run only on demand:
//! `cargo test -p yoink-platform-windows --lib clipboard -- --ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::Cursor;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use yoink_platform::{ImageFile, VirtualFile, VirtualRead, VirtualReadError, encode_image_files};

use super::*;

/// The share limit most tests read with.
const CAP: u64 = 32 << 20;

/// There is one clipboard: these tests take turns.
static TURN: Mutex<()> = Mutex::new(());

/// A clipboard with its own cache folder, and the turn to use it.
struct Desk {
    clip: Option<WinClipboard>,
    dir: PathBuf,
    _turn: MutexGuard<'static, ()>,
}

impl Desk {
    fn new(label: &str) -> Self {
        let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("yoink-clip-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self {
            clip: Some(WinClipboard::new(dir.join("cache")).unwrap()),
            dir,
            _turn: turn,
        }
    }

    fn clip(&self) -> &WinClipboard {
        self.clip.as_ref().unwrap()
    }

    /// What the clipboard offers, once another program's copy is done.
    fn read(&self) -> Result<Vec<(ClipboardFormat, Vec<u8>)>, ClipboardError> {
        thread::sleep(Duration::from_millis(250));
        self.clip().read(CAP).map(|snapshot| snapshot.formats)
    }

    /// Writes `formats` the way a peer's copy arrives.
    fn receive(&self, formats: Vec<(ClipboardFormat, Vec<u8>)>) {
        self.show(ClipboardContent::Formats(formats), false);
    }

    /// Replaces whatever is there with `content`.
    fn show(&self, content: ClipboardContent, keep: bool) -> Option<KeptClipboard> {
        let write = ClipboardWrite {
            content,
            over: self.clip().seq(),
            keep,
            discreet: keep,
        };
        self.clip().write(write).unwrap().kept
    }

    /// The changes seen since the last call that were not our own.
    fn foreign_changes(&self) -> Vec<ClipboardChange> {
        thread::sleep(Duration::from_millis(500));
        let events = self.clip().events();
        std::iter::from_fn(|| events.try_recv().ok())
            .filter(|change| !change.ours)
            .collect()
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        drop(self.clip.take());
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Runs a script as another program would and returns what it printed.
fn powershell(script: &str) -> String {
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
         $clip = [System.Windows.Forms.Clipboard]; {script}"
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", &script])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Another program copies the files at `paths`, as File Explorer does.
fn copy_files(paths: &[&PathBuf]) {
    let adds: String = paths
        .iter()
        .map(|path| format!("[void]$l.Add('{}'); ", path.display()))
        .collect();
    powershell(&format!(
        "$l = New-Object System.Collections.Specialized.StringCollection; {adds}\
         $clip::SetFileDropList($l)"
    ));
}

/// A picture with a different colour at every pixel, as `format` bytes.
fn picture(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
    let picture = RgbImage::from_fn(width, height, |x, y| {
        Rgb([(x * 7) as u8, (y * 5) as u8, (x + y) as u8])
    });
    let mut out = Cursor::new(Vec::new());
    DynamicImage::from(picture)
        .write_to(&mut out, format)
        .unwrap();
    out.into_inner()
}

/// Pastes the picture another program sees: its size and one pixel.
fn paste_picture() -> String {
    powershell(
        "$i = $clip::GetImage(); if ($i) { \
         $p = ([System.Drawing.Bitmap]$i).GetPixel(3, 2); \
         \"$($i.Width)x$($i.Height) $($p.R),$($p.G),$($p.B)\" } else { 'none' }",
    )
}

/// Files and folders are named, whatever they are and however large: their
/// contents are not read here.
#[test]
#[ignore = "touches the real system clipboard"]
fn copied_files_are_named() {
    let desk = Desk::new("files");
    let (a, b) = (desk.dir.join("Holiday 1.PNG"), desk.dir.join("é 2.txt"));
    let folder = desk.dir.join("a folder");
    fs::write(&a, picture(64, 32, ImageFormat::Png)).unwrap();
    fs::write(&b, "x").unwrap();
    fs::create_dir(&folder).unwrap();
    for paths in [vec![&a], vec![&a, &b, &folder]] {
        copy_files(&paths);
        thread::sleep(Duration::from_millis(250));
        let snapshot = desk.clip().read(1).unwrap();
        assert_eq!(snapshot.formats, []);
        assert_eq!(snapshot.files.iter().collect::<Vec<_>>(), paths);
    }
}

/// A plain bitmap, what most programs copy, is read as a PNG.
#[test]
#[ignore = "touches the real system clipboard"]
fn a_copied_bitmap_is_read_as_png() {
    let desk = Desk::new("bitmap");
    powershell(
        "$b = New-Object System.Drawing.Bitmap 640,360; \
         [System.Drawing.Graphics]::FromImage($b).Clear([System.Drawing.Color]::Teal); \
         $clip::SetImage($b)",
    );
    let formats = desk.read().unwrap();
    assert_eq!(formats.len(), 1);
    assert_eq!(formats[0].0, ClipboardFormat::Png);
    let png = image::load_from_memory(&formats[0].1).unwrap().into_rgb8();
    assert_eq!(png.dimensions(), (640, 360));
    assert_eq!(png.get_pixel(320, 180), &Rgb([0, 128, 128]));
}

/// A program's own PNG is taken as it is, even beside a bitmap that
/// cannot be rendered, and right after a write of ours.
#[test]
#[ignore = "touches the real system clipboard"]
fn a_png_is_read_as_it_is() {
    let desk = Desk::new("png");
    desk.receive(vec![(ClipboardFormat::Text, b"from a peer".to_vec())]);
    assert_eq!(desk.foreign_changes(), []);
    let png = picture(64, 32, ImageFormat::Png);
    {
        let _open = Open::new(HWND::default()).unwrap();
        empty().unwrap();
        set_bytes(desk.clip().ids.png, &png).unwrap();
        set_bytes(desk.clip().ids.can_history, &1u32.to_le_bytes()).unwrap();
        set_bytes(desk.clip().ids.can_cloud, &1u32.to_le_bytes()).unwrap();
        // SAFETY: a promised CF_BITMAP with no owner to render it.
        let _ = unsafe { SetClipboardData(2, None) };
    }
    assert!(!desk.foreign_changes().is_empty());
    assert_eq!(desk.read().unwrap(), [(ClipboardFormat::Png, png)]);
}

/// A received picture pastes in another program, whatever it was sent
/// as, and none of it reads back as the user's own copy.
#[test]
#[ignore = "touches the real system clipboard"]
fn a_received_picture_pastes_elsewhere() {
    let desk = Desk::new("receive");
    let png = picture(300, 200, ImageFormat::Png);
    desk.receive(vec![(ClipboardFormat::Png, png.clone())]);
    assert_eq!(paste_picture(), "300x200 21,10,5");
    // Raw bitmaps still come from older builds.
    let dib = image_to_dib(&png, MAX_PICTURE_PIXELS).unwrap();
    desk.receive(vec![(ClipboardFormat::Image, dib)]);
    assert_eq!(paste_picture(), "300x200 21,10,5");
    assert_eq!(desk.foreign_changes(), []);
    assert_eq!(desk.read(), Err(ClipboardError::Ours));
}

/// A received image file pastes as a file, and as a picture where files
/// are not taken. Once Yoink is gone the files are too, and only the
/// picture stays.
#[test]
#[ignore = "touches the real system clipboard"]
fn a_received_image_file_pastes_as_file_and_picture() {
    let mut desk = Desk::new("receive-file");
    let jpeg = picture(300, 200, ImageFormat::Jpeg);
    let file = |name: &str| ImageFile {
        name: name.to_owned(),
        bytes: jpeg.clone(),
    };
    let one = encode_image_files(&[file("cat.jpg")]);
    desk.receive(vec![(ClipboardFormat::ImageFiles, one)]);
    let pasted = PathBuf::from(powershell("$clip::GetFileDropList()"));
    assert_eq!(pasted.file_name().unwrap(), "cat.jpg");
    assert_eq!(fs::read(&pasted).unwrap(), jpeg);
    assert!(paste_picture().starts_with("300x200 "));

    // Several files are files only: which picture would it be?
    let two = encode_image_files(&[file("a.jpg"), file("b.jpg")]);
    desk.receive(vec![(ClipboardFormat::ImageFiles, two)]);
    assert_eq!(powershell("$clip::GetFileDropList().Count"), "2");
    assert_eq!(paste_picture(), "none");

    let one = encode_image_files(&[file("cat.jpg")]);
    desk.receive(vec![(ClipboardFormat::ImageFiles, one)]);
    drop(desk.clip.take());
    assert!(!desk.dir.join("cache").exists());
    assert_eq!(powershell("$clip::ContainsFileDropList()"), "False");
    assert!(paste_picture().starts_with("300x200 "));
}

/// A write over content that has changed since is refused.
#[test]
#[ignore = "touches the real system clipboard"]
fn a_later_copy_wins() {
    let desk = Desk::new("later");
    powershell("$clip::SetText('old')");
    let over = desk.clip().seq();
    powershell("$clip::SetText('the user was faster')");
    let late = desk.clip().write(ClipboardWrite {
        content: ClipboardContent::Formats(Vec::new()),
        over,
        keep: false,
        discreet: false,
    });
    assert_eq!(late, Err(ClipboardError::Superseded));
    assert_eq!(powershell("$clip::GetText()"), "the user was faster");
}

/// ADR 0017: what a visitor's clipboard displaces comes back whole, down
/// to formats Yoink does not know, a bitmap and a list of files; private
/// content does not.
#[test]
#[ignore = "touches the real system clipboard"]
fn displaced_content_comes_back_whole() {
    let desk = Desk::new("displaced");
    let visitor = || {
        let text = vec![(ClipboardFormat::Text, b"visitor".to_vec())];
        ClipboardContent::Formats(text)
    };
    powershell(
        "$o = New-Object System.Windows.Forms.DataObject; $o.SetText('mine'); \
         $o.SetData('Some App Format', $false, (New-Object IO.MemoryStream(,[byte[]](1,2,3)))); \
         $o.SetImage((New-Object System.Drawing.Bitmap 40,30)); $clip::SetDataObject($o, $true)",
    );
    let kept = desk.show(visitor(), true).unwrap();
    assert_eq!(powershell("$clip::GetText()"), "visitor");
    // Out of Win+V, and private to anyone who looks.
    assert_eq!(
        powershell("$clip::GetDataObject().GetDataPresent('CanIncludeInClipboardHistory')"),
        "True"
    );
    desk.show(ClipboardContent::Kept(kept), false);
    assert_eq!(
        powershell(
            "$o = $clip::GetDataObject(); $s = $o.GetData('Some App Format'); \
             \"$($clip::GetText()) $($s.Length) $($clip::GetImage().Width)\""
        ),
        "mine 3 40"
    );

    let notes = desk.dir.join("notes.txt");
    fs::write(&notes, "x").unwrap();
    copy_files(&[&notes]);
    let kept = desk.show(visitor(), true).unwrap();
    assert_eq!(powershell("$clip::ContainsFileDropList()"), "False");
    desk.show(ClipboardContent::Kept(kept), false);
    assert_eq!(PathBuf::from(powershell("$clip::GetFileDropList()")), notes);

    powershell(
        "$o = New-Object System.Windows.Forms.DataObject; $o.SetText('secret'); \
         $o.SetData('ExcludeClipboardContentFromMonitorProcessing', $false, \
         (New-Object IO.MemoryStream(,[byte[]](1)))); $clip::SetDataObject($o, $true)",
    );
    assert_eq!(desk.show(visitor(), true), None);
}

/// What the user had copied in File Explorer is still there when Yoink ends,
/// also after a visitor's clipboard was shown in between.
#[test]
#[ignore = "touches the real system clipboard"]
fn the_users_own_files_outlast_yoink() {
    let mut desk = Desk::new("outlast");
    let notes = desk.dir.join("notes.txt");
    fs::write(&notes, "x").unwrap();
    let visitor = || vec![(ClipboardFormat::Text, b"visitor".to_vec())];
    copy_files(&[&notes]);
    let kept = desk
        .show(ClipboardContent::Formats(visitor()), true)
        .unwrap();
    desk.show(ClipboardContent::Kept(kept), false);
    let here = desk.dir.join("cache");
    drop(desk.clip.take());
    assert_eq!(PathBuf::from(powershell("$clip::GetFileDropList()")), notes);
    // The same for a copy the engine knows as files.
    desk.clip = Some(WinClipboard::new(here).unwrap());
    let files = ClipboardFiles::Here(vec![notes.clone()]);
    desk.show(ClipboardContent::Files(files, visitor()), false);
    drop(desk.clip.take());
    assert_eq!(PathBuf::from(powershell("$clip::GetFileDropList()")), notes);
}

/// Text goes both ways unchanged, every update our write causes reads as
/// ours, and what a read saw is covered by its sequence number.
#[test]
#[ignore = "touches the real system clipboard"]
fn text_roundtrips_and_changes_are_told_apart() {
    let desk = Desk::new("text");
    let text = "grüße\r\n你好 👋";
    desk.receive(vec![(ClipboardFormat::Text, text.as_bytes().to_vec())]);
    let units = powershell("($clip::GetText().ToCharArray() | % { [int]$_ }) -join ','");
    let expected: Vec<String> = text.encode_utf16().map(|u| u.to_string()).collect();
    assert_eq!(units, expected.join(","));
    assert_eq!(desk.foreign_changes(), []);

    powershell("$clip::SetText('one'); $clip::SetText('two')");
    let snapshot = desk.clip().read(CAP).unwrap();
    assert_eq!(snapshot.formats, [(ClipboardFormat::Text, b"two".to_vec())]);
    let changes = desk.foreign_changes();
    assert!(!changes.is_empty());
    assert!(changes.iter().all(|c| c.seq <= snapshot.seq), "{changes:?}");
}

/// Content a password manager marks private is never read.
#[test]
#[ignore = "touches the real system clipboard"]
fn private_content_is_not_read() {
    let desk = Desk::new("private");
    for flag in [
        "'ExcludeClipboardContentFromMonitorProcessing', $false, (New-Object IO.MemoryStream(,[byte[]](1)))",
        "'CanIncludeInClipboardHistory', $false, (New-Object IO.MemoryStream(,[byte[]](0,0,0,0)))",
    ] {
        powershell(&format!(
            "$o = New-Object System.Windows.Forms.DataObject; $o.SetText('secret'); \
             $o.SetData({flag}); $clip::SetDataObject($o, $true)"
        ));
        assert_eq!(desk.read(), Err(ClipboardError::Private), "{flag}");
    }
}

/// Another program holding the clipboard open delays a call; it neither
/// loses it nor hangs it.
#[test]
#[ignore = "touches the real system clipboard"]
fn a_busy_clipboard_is_waited_for() {
    let desk = Desk::new("busy");
    let hold = |time: Duration| {
        let (held, holding) = mpsc::channel();
        let holder = thread::spawn(move || {
            let open = Open::new(HWND::default()).expect("nobody else has it");
            held.send(()).unwrap();
            thread::sleep(time);
            drop(open);
        });
        holding.recv().unwrap();
        holder
    };
    let holder = hold(Duration::from_millis(1_200));
    let started = Instant::now();
    desk.receive(vec![(ClipboardFormat::Text, b"patience".to_vec())]);
    assert!(started.elapsed() >= Duration::from_secs(1));
    holder.join().unwrap();
    assert_eq!(powershell("$clip::GetText()"), "patience");

    let holder = hold(OPEN_DEADLINE + Duration::from_secs(1));
    let started = Instant::now();
    let clear = ClipboardWrite {
        content: ClipboardContent::Formats(Vec::new()),
        over: desk.clip().seq(),
        keep: false,
        discreet: false,
    };
    assert_eq!(desk.clip().write(clear), Err(ClipboardError::Busy));
    assert!(started.elapsed() < CALL_TIMEOUT);
    holder.join().unwrap();
    assert_eq!(powershell("$clip::GetText()"), "patience");
}

/// Files on another PC, with contents made up as they are read.
struct Elsewhere {
    files: Vec<VirtualFile>,
    /// Reading this file fails from this place on.
    fails: Option<(usize, u64, VirtualReadError)>,
    /// How often a file was asked for.
    opened: std::sync::atomic::AtomicUsize,
    /// How long every read takes.
    pace: Duration,
}

struct Reader {
    index: usize,
    size: u64,
    pace: Duration,
    fails: Option<(u64, VirtualReadError)>,
}

/// The byte at `at` of the file at `index`.
fn made_up(index: usize, at: u64) -> u8 {
    ((at.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 29) ^ index as u64) as u8
}

impl Elsewhere {
    fn new(files: &[(&str, u64)]) -> Self {
        let files = files.iter().map(|(path, size)| VirtualFile {
            path: path.trim_end_matches('/').to_owned(),
            size: *size,
            modified: 133_500_000_000_000_000,
            dir: path.ends_with('/'),
        });
        Self {
            files: files.collect(),
            fails: None,
            opened: 0.into(),
            pace: Duration::ZERO,
        }
    }
}

impl VirtualFiles for Elsewhere {
    fn list(&self) -> Vec<VirtualFile> {
        self.files.clone()
    }

    fn open(&self, index: usize) -> Result<Box<dyn VirtualRead>, VirtualReadError> {
        self.opened
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some((failed, _, why @ VirtualReadError::Ended)) = self.fails
            && index > failed
        {
            return Err(why);
        }
        let fails = self.fails.filter(|(n, ..)| *n == index);
        Ok(Box::new(Reader {
            index,
            size: self.files[index].size,
            pace: self.pace,
            fails: fails.map(|(_, at, why)| (at, why)),
        }))
    }
}

impl VirtualRead for Reader {
    fn read(&mut self, at: u64, buf: &mut [u8]) -> Result<usize, VirtualReadError> {
        if let Some((_, why)) = self.fails.filter(|(from, _)| at >= *from) {
            return Err(why);
        }
        thread::sleep(self.pace);
        let len = self.size.saturating_sub(at).min(buf.len() as u64) as usize;
        for (n, byte) in buf[..len].iter_mut().enumerate() {
            *byte = made_up(self.index, at + n as u64);
        }
        Ok(len)
    }
}

/// The folder [`paste_elsewhere`] pastes into.
const PASTE_INTO: &str = "YOINK_TEST_PASTE_INTO";

/// Pastes into `folder` as File Explorer does, in a program of its own, and
/// returns once nothing has changed there for a while.
fn paste_into(folder: &std::path::Path) {
    fs::create_dir_all(folder).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "--nocapture"])
        .arg("clipboard::tests::paste_elsewhere")
        .env(PASTE_INTO, folder)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// The other program of [`paste_into`]: runs the folder's own "paste", what
/// Ctrl+V does in File Explorer.
#[test]
#[ignore = "runs as a program of its own"]
fn paste_elsewhere() {
    use windows::Win32::UI::Shell::{
        BHID_SFUIObject, CMF_NORMAL, CMINVOKECOMMANDINFO, IContextMenu, IShellItem,
        SHCreateItemFromParsingName,
    };
    use windows::Win32::UI::WindowsAndMessaging::{CreatePopupMenu, PM_REMOVE, SW_SHOWNORMAL};
    use windows::core::{HSTRING, s};

    let Some(folder) = std::env::var_os(PASTE_INTO).map(PathBuf::from) else {
        return;
    };
    // SAFETY: COM and the shell on this thread, which pumps its messages;
    // the command's text is static.
    unsafe {
        OleInitialize(None).unwrap();
        let path = HSTRING::from(folder.as_path());
        let item: IShellItem = SHCreateItemFromParsingName(&path, None).unwrap();
        let menu: IContextMenu = item.BindToHandler(None, &BHID_SFUIObject).unwrap();
        let list = CreatePopupMenu().unwrap();
        menu.QueryContextMenu(list, 0, 1, 0x7FFF, CMF_NORMAL)
            .unwrap();
        let paste = CMINVOKECOMMANDINFO {
            cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
            lpVerb: s!("paste"),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        // Fails when the paste is cancelled.
        let _ = menu.InvokeCommand(&paste);
    }
    // Everything below `folder`: names, sizes and dates.
    let state = || {
        let (mut seen, mut todo) = (Vec::new(), vec![folder.clone()]);
        while let Some(entry) = todo.pop() {
            for entry in fs::read_dir(entry).into_iter().flatten().flatten() {
                let about = entry.metadata().map(|m| (m.len(), m.modified().ok()));
                seen.push((entry.path(), about.ok()));
                todo.push(entry.path());
            }
        }
        seen
    };
    let (mut last, mut since) = (state(), Instant::now());
    let mut msg = MSG::default();
    while since.elapsed() < Duration::from_secs(if last.is_empty() { 10 } else { 2 }) {
        for _ in 0..50 {
            // SAFETY: `msg` is live.
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                // SAFETY: as above.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        let now = state();
        if now != last {
            (last, since) = (now, Instant::now());
        }
    }
}

/// The files below `folder` that are there in full, checked byte by byte,
/// and the paths of all others.
fn pasted(folder: &std::path::Path, files: &[VirtualFile]) -> (Vec<String>, Vec<String>) {
    use std::io::Read as _;
    let (mut whole, mut others) = (Vec::new(), Vec::new());
    let mut todo = vec![folder.to_path_buf()];
    while let Some(at) = todo.pop() {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(folder).unwrap().to_str().unwrap();
            let name = name.replace(std::path::MAIN_SEPARATOR, "/");
            let index = files.iter().position(|file| file.path == name);
            if path.is_dir() {
                todo.push(path);
                continue;
            }
            let same = index.is_some_and(|index| {
                let file = fs::File::open(&path).unwrap();
                let bytes = std::io::BufReader::with_capacity(1 << 20, file).bytes();
                fs::metadata(&path).unwrap().len() == files[index].size
                    && bytes
                        .enumerate()
                        .all(|(at, byte)| byte.unwrap() == made_up(index, at as u64))
            });
            if same { &mut whole } else { &mut others }.push(name);
        }
    }
    whole.sort();
    (whole, others)
}

/// Files that are elsewhere paste in File Explorer, folders and all, and
/// read as our own write.
#[test]
#[ignore = "touches the real system clipboard"]
fn files_from_elsewhere_paste_like_any_other() {
    let desk = Desk::new("elsewhere");
    let away = Arc::new(Elsewhere::new(&[
        ("trip/", 0),
        ("trip/empty/", 0),
        ("trip/day 1/", 0),
        ("trip/day 1/ünï 😀.bin", 3_000_000),
        ("trip/none.txt", 0),
        ("one.bin", 1),
    ]));
    let files = ClipboardFiles::Away(away.clone());
    let content = ClipboardContent::Files(files, Vec::new());
    desk.show(content.clone(), true);
    assert_eq!(desk.foreign_changes(), []);
    assert_eq!(desk.read(), Err(ClipboardError::Ours));
    let folder = desk.dir.join("out");
    for round in 0..2 {
        let _ = fs::remove_dir_all(&folder);
        paste_into(&folder);
        let (whole, others) = pasted(&folder, &away.files);
        let wanted = ["one.bin", "trip/day 1/ünï 😀.bin", "trip/none.txt"];
        assert_eq!(
            (&whole[..], &others[..]),
            (&wanted.map(String::from)[..], &[][..])
        );
        assert!(folder.join("trip/empty").is_dir(), "round {round}");
    }
    let written = fs::metadata(folder.join("one.bin")).unwrap();
    assert_eq!(yoink_platform::file_time(&written), away.files[5].modified);
    assert_eq!(desk.foreign_changes(), []);

    // A copy made by someone else ends it, and so does something of ours.
    powershell("$clip::SetText('next')");
    assert_eq!(desk.read().unwrap().len(), 1);
    desk.show(content.clone(), false);
    desk.receive(vec![(ClipboardFormat::Text, b"text".to_vec())]);
    assert_eq!(powershell("$clip::GetText()"), "text");
    assert_eq!(
        powershell("$clip::GetDataObject().GetFormats().Count -gt 6"),
        "False"
    );
    // Once Yoink is gone there is nothing to paste any more.
    let mut desk = desk;
    desk.show(content, false);
    drop(desk.clip.take());
    assert_eq!(powershell("$clip::GetDataObject().GetFormats().Count"), "0");
}

/// How File Explorer takes a file that cannot be had, and the end of a whole
/// paste: without a word, and without leaving half a file behind.
#[test]
#[ignore = "touches the real system clipboard"]
fn a_failed_file_is_left_out_and_a_cancel_ends_the_paste() {
    let desk = Desk::new("failing");
    let folder = desk.dir.join("out");
    let paste = |fails: Option<(usize, u64, VirtualReadError)>| {
        let mut away = Elsewhere::new(&[
            ("a.bin", 300_000),
            ("b.bin", 3_000_000),
            ("c.bin", 300_000),
            ("d/", 0),
            ("d/e.bin", 10),
            ("f.bin", 10),
        ]);
        away.fails = fails;
        let away = Arc::new(away);
        let files = ClipboardFiles::Away(away.clone());
        desk.show(ClipboardContent::Files(files, Vec::new()), false);
        let _ = fs::remove_dir_all(&folder);
        paste_into(&folder);
        let (whole, others) = pasted(&folder, &away.files);
        assert_eq!(others, [""; 0]);
        let opened = away.opened.load(std::sync::atomic::Ordering::SeqCst);
        (whole.join(" "), opened)
    };
    assert_eq!(paste(None), ("a.bin b.bin c.bin d/e.bin f.bin".into(), 5));
    for at in [0, 1_000_000] {
        let one = paste(Some((1, at, VirtualReadError::File)));
        assert_eq!(one, ("a.bin c.bin d/e.bin f.bin".into(), 5), "at {at}");
        // The next file is asked for and refused, and that was it.
        let all = paste(Some((1, at, VirtualReadError::Ended)));
        assert_eq!(all, ("a.bin".into(), 3), "at {at}");
    }
}

/// Copying something else, here or on another PC, does not stop a paste that
/// is under way: neither the file at work nor those that follow.
#[test]
#[ignore = "touches the real system clipboard"]
fn a_paste_goes_on_after_the_next_copy() {
    let desk = Desk::new("goes-on");
    let folder = desk.dir.join("out");
    for from_a_peer in [true, false] {
        let mut away = Elsewhere::new(&[
            ("a.bin", 300_000),
            ("b.bin", 3_000_000),
            ("c.bin", 300_000),
            ("d.bin", 5),
        ]);
        away.pace = Duration::from_millis(150);
        let away = Arc::new(away);
        let files = ClipboardFiles::Away(away.clone());
        desk.show(ClipboardContent::Files(files, Vec::new()), false);
        let _ = fs::remove_dir_all(&folder);
        thread::scope(|threads| {
            let paste = threads.spawn(|| paste_into(&folder));
            let started = Instant::now();
            while away.opened.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                assert!(started.elapsed() < Duration::from_secs(20));
                thread::sleep(Duration::from_millis(20));
            }
            if from_a_peer {
                desk.receive(vec![(ClipboardFormat::Text, b"next".to_vec())]);
            } else {
                powershell("$clip::SetText('next')");
            }
            paste.join().unwrap();
        });
        assert_eq!(powershell("$clip::GetText()"), "next");
        let (whole, others) = pasted(&folder, &away.files);
        assert_eq!(
            (whole.join(" "), others.len()),
            ("a.bin b.bin c.bin d.bin".into(), 0),
            "from a peer: {from_a_peer}"
        );
    }
}

/// Larger than any 32-bit number, on disk for a moment.
#[test]
#[ignore = "touches the real system clipboard and writes 5 GB"]
fn a_file_over_4_gb_arrives_whole() {
    let desk = Desk::new("large");
    let away = Arc::new(Elsewhere::new(&[
        ("large.bin", (5 << 30) + 7),
        ("after.bin", 3),
    ]));
    let files = ClipboardFiles::Away(away.clone());
    desk.show(ClipboardContent::Files(files, Vec::new()), false);
    let folder = desk.dir.join("out");
    paste_into(&folder);
    let (whole, others) = pasted(&folder, &away.files);
    assert_eq!(
        (whole.join(" "), others.len()),
        ("after.bin large.bin".into(), 0)
    );
}
