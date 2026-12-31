//! Pictures of a window without Windows' own capture: the window is asked to
//! paint itself into our memory. That works everywhere, but costs the program
//! time.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, HALFTONE, HBITMAP, HDC, SRCCOPY, SelectObject,
    SetStretchBltMode, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::HiDpi::{GetWindowDpiAwarenessContext, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsHungAppWindow};
use yoink_media::{Picture, look};
use yoink_platform::{FilmLook, Look, PATIENCE, WindowGone, WindowView};

use super::card::Card;
use super::family::Source;
use super::film::Films;
use super::{frame, is_minimized, is_open, title, unseen};

/// The least time between two pictures.
const PAUSE: Duration = Duration::from_millis(33);
/// One that is out of sight and that nobody uses is asked less often the longer nothing has
/// happened in it: after this part of that time, but never later than this. Each picture
/// takes Windows' own time, and with a dozen of them all else would have to wait for it.
const PART: u32 = 20;
const LONGEST: Duration = Duration::from_secs(1);
/// Asks for what is on the screen, not only for what old programs paint. It
/// has no name in the Windows headers.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Where minimised windows lie. One that comes back is still there for a moment.
const TASKBAR: i32 = -32_000;

/// A bitmap that programs can paint into.
#[derive(Debug)]
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    bits: *const u8,
    width: u32,
    height: u32,
}

// SAFETY: it moves between threads as a whole, and is used by one at a time.
unsafe impl Send for Canvas {}

impl Canvas {
    fn new(width: u32, height: u32) -> Option<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // From the top.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: `info` is complete and `bits` live; both objects are freed
        // when the canvas is dropped.
        unsafe {
            let dc = CreateCompatibleDC(None);
            let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
            let Ok(bitmap) = bitmap else {
                let _ = DeleteDC(dc);
                return None;
            };
            SelectObject(dc, bitmap.into());
            Some(Self {
                dc,
                bitmap,
                bits: bits.cast(),
                width,
                height,
            })
        }
    }

    /// The same as `from`, larger or smaller.
    fn stretch(&self, from: &Self) -> bool {
        let (width, height) = (self.width as i32, self.height as i32);
        let (w, h) = (from.width as i32, from.height as i32);
        // SAFETY: two canvases of our own.
        unsafe {
            SetStretchBltMode(self.dc, HALFTONE);
            StretchBlt(
                self.dc,
                0,
                0,
                width,
                height,
                Some(from.dc),
                0,
                0,
                w,
                h,
                SRCCOPY,
            )
            .as_bool()
                && GdiFlush().as_bool()
        }
    }

    /// All of it from the first pixel of a part on. The part has to lie in it.
    fn from(&self, part: Part) -> &[u8] {
        let len = self.width as usize * self.height as usize * 4;
        // SAFETY: that is how large the bitmap is, and it lives as long as this.
        let bits = unsafe { std::slice::from_raw_parts(self.bits, len) };
        let first = (part.y * self.width + part.x) as usize * 4;
        bits.get(first..).unwrap_or_default()
    }

    /// The rows of a part of it.
    fn rows(&self, part: Part) -> impl Iterator<Item = &[u8]> {
        let rows = self.from(part).chunks(self.width as usize * 4);
        let rows = rows.take(part.height as usize);
        rows.filter_map(move |row| row.get(..part.width as usize * 4))
    }

    /// The same as a picture.
    fn copy(&self, part: Part, picture: &mut Picture) -> Option<()> {
        let size = (part.width, part.height);
        if (picture.width(), picture.height()) != size {
            *picture = Picture::new(size.0, size.1)?;
        }
        let to = picture.bytes_mut().chunks_exact_mut(size.0 as usize * 4);
        for (to, from) in to.zip(self.rows(part)) {
            to.copy_from_slice(from);
        }
        Some(())
    }
}

/// Where the window is in what was painted, without the edges that nobody sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: made in `new`, and nobody has them any more.
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

/// See the module documentation.
pub struct Asked {
    /// As an integer: `HWND` is not `Send`.
    hwnd: isize,
    canvas: Option<Canvas>,
    /// For a window that is larger on the screen than its program knows.
    larger: Option<Canvas>,
    /// Where the window is in the last one that was painted, and a number for how it
    /// looked when it was given as a picture, and as a part of a film.
    part: Option<Part>,
    last: Option<(Part, u64)>,
    filmed: Option<(Part, u64)>,
    films: Films,
    asked: Option<Instant>,
    /// When it looked different the last time.
    changed: Instant,
    #[cfg(test)]
    pub times: usize,
}

impl Asked {
    pub fn new(hwnd: HWND) -> Result<Self, WindowGone> {
        if !is_open(hwnd) {
            return Err(WindowGone::Closed);
        }
        Ok(Self {
            hwnd: hwnd.0 as isize,
            canvas: None,
            larger: None,
            part: None,
            last: None,
            filmed: None,
            films: Films::default(),
            asked: None,
            changed: Instant::now(),
            #[cfg(test)]
            times: 0,
        })
    }

    /// Has it painted; `None` when it does not answer. Otherwise a number for how it
    /// looks now.
    fn ask(&mut self) -> Option<(Part, u64)> {
        let hwnd = HWND(self.hwnd as _);
        // What is around the frame that one sees belongs to the window too.
        let mut whole = RECT::default();
        // SAFETY: a live variable; a window that is gone changes nothing.
        unsafe { GetWindowRect(hwnd, &mut whole) }.ok()?;
        if whole.left == TASKBAR {
            return None;
        }
        let seen = frame(hwnd)?;
        let ((width, height), (w, h)) = (size(&whole)?, size(&seen)?);
        let x = u32::try_from(seen.left - whole.left).ok()?;
        let y = u32::try_from(seen.top - whole.top).ok()?;
        if x + w > width || y + h > height {
            return None;
        }
        let part = Part {
            x,
            y,
            width: w,
            height: h,
        };
        let painted_size = own_size(hwnd)?;
        let canvas = canvas_of(self.canvas.take(), painted_size)?;
        // SAFETY: a canvas of our own. A program that hangs is not asked.
        let painted = unsafe {
            let ok = !IsHungAppWindow(hwnd).as_bool()
                && PrintWindow(hwnd, canvas.dc, PW_RENDERFULLCONTENT).as_bool();
            ok && GdiFlush().as_bool()
        };
        let done = if painted_size == (width, height) {
            painted
        } else {
            let larger = canvas_of(self.larger.take(), (width, height))?;
            let done = painted && larger.stretch(&canvas);
            self.larger = Some(larger);
            done
        };
        if painted_size == (width, height) {
            self.larger = None;
        }
        self.canvas = Some(canvas);
        self.part = Some(part);
        let look = look(self.painted()?.0.rows(part));
        done.then_some((part, look))
    }

    /// What was painted last, and where the window is in it.
    fn painted(&self) -> Option<(&Canvas, Part)> {
        Some((self.larger.as_ref().or(self.canvas.as_ref())?, self.part?))
    }
}

fn size(r: &RECT) -> Option<(u32, u32)> {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?))
}

/// The last one if it is as large as this, or else a new one.
fn canvas_of(last: Option<Canvas>, (width, height): (u32, u32)) -> Option<Canvas> {
    let last = last.filter(|c| (c.width, c.height) == (width, height));
    last.or_else(|| Canvas::new(width, height))
}

/// How large a window is for its own program. An old one knows nothing of scaling:
/// Windows shows it larger, but it paints itself as large as it believes to be.
fn own_size(hwnd: HWND) -> Option<(u32, u32)> {
    let mut whole = RECT::default();
    // SAFETY: a live variable. For this one question the thread counts as the window's
    // program does.
    let known = unsafe {
        let before = SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd));
        let known = GetWindowRect(hwnd, &mut whole);
        if !before.is_invalid() {
            SetThreadDpiAwarenessContext(before);
        }
        known
    };
    known.ok()?;
    size(&whole)
}

impl Asked {
    /// How long after the last time it is asked again.
    fn pause(&self) -> Duration {
        if !unseen::rests(HWND(self.hwnd as _)) {
            return PAUSE;
        }
        (self.changed.elapsed() / PART).clamp(PAUSE, LONGEST)
    }

    /// Asks until it looks different from the last time, as a picture or for a
    /// film: those do not count for each other.
    fn wait(&mut self, film: bool, patience: Duration) -> Result<Look, WindowGone> {
        let (start, hwnd) = (Instant::now(), HWND(self.hwnd as _));
        while start.elapsed() < patience {
            let since = self.asked.map(|at| at.elapsed());
            let rest = since.and_then(|since| self.pause().checked_sub(since));
            if let Some(rest) = rest {
                // Somebody may begin to use it meanwhile.
                std::thread::sleep(rest.min(PAUSE));
            }
            if !is_open(hwnd) {
                return Err(WindowGone::Closed);
            }
            if rest.is_some_and(|rest| rest > PAUSE) {
                continue;
            }
            self.asked = Some(Instant::now());
            if is_minimized(hwnd) {
                continue;
            }
            #[cfg(test)]
            {
                self.times += 1;
            }
            let now = self.ask();
            let last = if film {
                &mut self.filmed
            } else {
                &mut self.last
            };
            if now.is_some() && now != *last {
                *last = now;
                self.changed = Instant::now();
                return Ok(Look::New);
            }
        }
        let minimized = is_minimized(HWND(self.hwnd as _));
        Ok(if minimized {
            Look::Minimized
        } else {
            Look::Same
        })
    }
}

impl Source for Asked {
    fn next_within(
        &mut self,
        picture: &mut Picture,
        patience: Duration,
    ) -> Result<Look, WindowGone> {
        self.films.rest();
        let look = self.wait(false, patience)?;
        if let (Look::New, Some((canvas, part))) = (look, self.painted()) {
            canvas.copy(part, picture).ok_or(WindowGone::Refused)?;
        }
        Ok(look)
    }

    fn card(&self) -> Option<Card> {
        None
    }

    fn has_border(&self) -> bool {
        false
    }
}

impl WindowView for Asked {
    fn next(&mut self, picture: &mut Picture) -> Result<Look, WindowGone> {
        self.next_within(picture, PATIENCE)
    }

    fn again(&mut self) {
        self.last = None;
    }

    fn can_film(&mut self) -> bool {
        let size = self.part.map(|part| (part.width, part.height));
        size.is_some_and(|size| self.films.ready(None, size))
    }

    fn next_as_film(&mut self, anew: bool) -> Result<FilmLook, WindowGone> {
        let look = self.wait(true, PATIENCE)?;
        let painted = self.larger.as_ref().or(self.canvas.as_ref());
        Ok(match (look, painted.zip(self.part)) {
            (Look::New, Some((canvas, part))) => {
                let size = (part.width, part.height);
                let (bytes, row) = (canvas.from(part), canvas.width * 4);
                let seen = self.films.see(size, |maker| maker.look_at(bytes, row));
                let part = seen.then(|| self.films.next(anew)).flatten();
                part.map_or(FilmLook::No, FilmLook::Part)
            }
            (Look::Minimized, _) => FilmLook::Minimized,
            _ => FilmLook::Same,
        })
    }

    fn title(&self) -> String {
        title(HWND(self.hwnd as _))
    }
}
