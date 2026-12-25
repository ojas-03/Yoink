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
use yoink_platform::ImageFile;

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

/// The owner's case: a picture copied as a file in File Explorer. Up to
/// alpha build 21 it read as an empty clipboard.
#[test]
#[ignore = "touches the real system clipboard"]
fn copied_image_files_are_read_as_files() {
    let desk = Desk::new("files");
    let (a, b) = (desk.dir.join("Holiday 1.PNG"), desk.dir.join("é 2.jpg"));
    fs::write(&a, picture(64, 32, ImageFormat::Png)).unwrap();
    fs::write(&b, picture(20, 10, ImageFormat::Jpeg)).unwrap();
    copy_files(&[&a, &b]);
    let formats = desk.read().unwrap();
    assert_eq!(formats.len(), 1);
    assert_eq!(formats[0].0, ClipboardFormat::ImageFiles);
    let files = decode_image_files(&formats[0].1).unwrap();
    assert_eq!(files[0].name, "Holiday 1.PNG");
    assert_eq!(files[0].bytes, fs::read(&a).unwrap());
    assert_eq!(files[1].name, "é 2.jpg");

    // Over the limit it says so; other files are not carried yet.
    assert!(matches!(
        desk.clip().read(100),
        Err(ClipboardError::TooLarge(_))
    ));
    let text = desk.dir.join("notes.txt");
    fs::write(&text, "x").unwrap();
    copy_files(&[&a, &text]);
    assert_eq!(desk.read(), Err(ClipboardError::Empty));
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
