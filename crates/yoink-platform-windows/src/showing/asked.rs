//! Pictures of a window without Windows' own capture: the window is asked to
//! paint itself into our memory. That works everywhere, but costs the program
//! time, and menus are missing.

use std::ffi::c_void;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, HBITMAP, HDC, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsHungAppWindow};
use yoink_media::Picture;
use yoink_platform::{FilmLook, Look, PATIENCE, WindowGone, WindowView};

use super::film::Films;
use super::{frame, is_minimized, is_open, title};

/// The least time between two pictures.
const PAUSE: Duration = Duration::from_millis(33);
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

    /// The part of it that starts at `x` and `y`, as large as `picture`.
    fn copy(&self, (x, y): (u32, u32), picture: &mut Picture) {
        let (width, row) = (picture.width() as usize * 4, self.width as usize * 4);
        for (n, to) in picture.bytes_mut().chunks_exact_mut(width).enumerate() {
            let from = (y as usize + n) * row + x as usize * 4;
            // SAFETY: `x` and `y` leave room for the picture, so the row ends
            // within the bitmap.
            to.copy_from_slice(unsafe { std::slice::from_raw_parts(self.bits.add(from), width) });
        }
    }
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

/// The windows whose pictures come this way now.
static ASKED: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Whether the pictures of a window come this way, so without its dialogs.
pub fn is_asked(hwnd: HWND) -> bool {
    let all = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    all.contains(&(hwnd.0 as isize))
}

/// See the module documentation.
pub struct Asked {
    /// As an integer: `HWND` is not `Send`.
    hwnd: isize,
    canvas: Option<Canvas>,
    /// What was given last as a picture, and as a part of a film.
    last: Option<Picture>,
    filmed: Option<Picture>,
    films: Films,
    asked: Option<Instant>,
}

impl Asked {
    pub fn new(hwnd: HWND) -> Result<Self, WindowGone> {
        if !is_open(hwnd) {
            return Err(WindowGone::Closed);
        }
        let mut all = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
        all.push(hwnd.0 as isize);
        drop(all);
        Ok(Self {
            hwnd: hwnd.0 as isize,
            canvas: None,
            last: None,
            filmed: None,
            films: Films::default(),
            asked: None,
        })
    }

    /// How it looks now; `None` when it does not answer.
    fn ask(&mut self) -> Option<Picture> {
        let hwnd = HWND(self.hwnd as _);
        // What is around the frame that one sees belongs to the window too.
        let mut whole = RECT::default();
        // SAFETY: a live variable; a window that is gone changes nothing.
        unsafe { GetWindowRect(hwnd, &mut whole) }.ok()?;
        if whole.left == TASKBAR {
            return None;
        }
        let seen = frame(hwnd)?;
        let size = |r: &RECT| {
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?))
        };
        let ((width, height), (w, h)) = (size(&whole)?, size(&seen)?);
        let x = u32::try_from(seen.left - whole.left).ok()?;
        let y = u32::try_from(seen.top - whole.top).ok()?;
        let mut picture = Picture::new(w, h)?;
        if x + w > width || y + h > height {
            return None;
        }
        let canvas = self.canvas.take();
        let canvas = canvas.filter(|c| (c.width, c.height) == (width, height));
        let canvas = canvas.or_else(|| Canvas::new(width, height))?;
        // SAFETY: a canvas of our own. A program that hangs is not asked.
        let painted = unsafe {
            let ok = !IsHungAppWindow(hwnd).as_bool()
                && PrintWindow(hwnd, canvas.dc, PW_RENDERFULLCONTENT).as_bool();
            ok && GdiFlush().as_bool()
        };
        canvas.copy((x, y), &mut picture);
        self.canvas = Some(canvas);
        painted.then_some(picture)
    }
}

impl Asked {
    /// Asks until it looks different from the last time, as a picture or for a
    /// film: those do not count for each other.
    fn wait(&mut self, film: bool) -> Result<Look, WindowGone> {
        let start = Instant::now();
        while start.elapsed() < PATIENCE {
            let rest = self.asked.and_then(|at| PAUSE.checked_sub(at.elapsed()));
            std::thread::sleep(rest.unwrap_or_default());
            self.asked = Some(Instant::now());
            let hwnd = HWND(self.hwnd as _);
            if !is_open(hwnd) {
                return Err(WindowGone::Closed);
            }
            if is_minimized(hwnd) {
                continue;
            }
            let now = self.ask();
            let last = if film {
                &mut self.filmed
            } else {
                &mut self.last
            };
            if now.is_some() && now != *last {
                *last = now;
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

impl Drop for Asked {
    fn drop(&mut self) {
        let mut all = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
        let own = all.iter().position(|hwnd| *hwnd == self.hwnd);
        own.map(|own| all.swap_remove(own));
    }
}

impl WindowView for Asked {
    fn next(&mut self, picture: &mut Picture) -> Result<Look, WindowGone> {
        self.films.rest();
        let look = self.wait(false)?;
        if let (Look::New, Some(last)) = (look, &self.last) {
            picture.clone_from(last);
        }
        Ok(look)
    }

    fn can_film(&mut self) -> bool {
        let size = self.last.as_ref().map(|p| (p.width(), p.height()));
        size.is_some_and(|size| self.films.ready(None, size))
    }

    fn next_as_film(&mut self, anew: bool) -> Result<FilmLook, WindowGone> {
        Ok(match (self.wait(true)?, &self.filmed) {
            (Look::New, Some(now)) => {
                let size = (now.width(), now.height());
                let seen = self.films.see(size, |maker| maker.look_at(now));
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
