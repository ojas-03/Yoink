//! Pictures of a window through Windows' own capture (ADR 0002).
//!
//! Windows hands over a frame when the window has changed, but only while one
//! of its few buffers is free. So each is copied and given back at once, on
//! the thread it comes on, whether or not anyone wants a picture: otherwise
//! the last change before a rest could be missing for good.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Foundation::{ERROR_NOT_SUPPORTED, HANDLE, HWND};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Error, Interface, Result};
use yoink_media::Picture;
use yoink_platform::{FilmLook, Look, PATIENCE, WindowGone, WindowView};

use super::card::Card;
use super::family::Source;
use super::film::Films;
use super::stage::CARD_TIMEOUT;
use super::{frame, is_minimized, is_open, title};

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
/// Frames that Windows may have under way.
const BUFFERS: i32 = 2;
/// They are larger than the window by up to one and a half times this.
const ROOM: i32 = 256;
/// How long the frames may take to become as large as the window.
const SETTLES: Duration = Duration::from_millis(300);
/// After so many times without a change the memory for pictures is given back.
const QUIET: u32 = 10;
/// How long Windows may take to say whether a border is needed.
const ACCESS_TIMEOUT: Duration = Duration::from_secs(1);

/// How the window looked last.
#[derive(Default)]
struct Latest {
    texture: Option<(SizeInt32, ID3D11Texture2D)>,
    /// Grows with every change.
    number: u64,
    closed: bool,
    /// Nothing more will come: the window has become larger than the frames
    /// can be, or the graphics card has begun anew.
    over: bool,
}

/// What Windows' threads and ours share. The lock is also the one for drawing:
/// a graphics card takes orders from one thread at a time.
#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    news: Condvar,
}

impl Shared {
    fn latest(&self) -> MutexGuard<'_, Latest> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// See the module documentation.
pub struct Captured {
    /// As an integer: `HWND` is not `Send`.
    hwnd: isize,
    card: Card,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    shared: Arc<Shared>,
    /// Where the processor can read it.
    staging: Option<(SizeInt32, ID3D11Texture2D)>,
    /// The last number that was given as a picture, and as a part of a film.
    seen: u64,
    filmed: u64,
    films: Films,
    /// Since when no new capture could be begun.
    trouble: Option<Instant>,
    /// Since when the frames are not as large as the window.
    odd: Option<Instant>,
    /// How often in a row nothing has changed.
    rests: u32,
}

impl Captured {
    /// With a graphics card that is at hand already it begins faster.
    pub fn new(hwnd: HWND, card: Option<Card>) -> std::result::Result<Self, WindowGone> {
        if !is_open(hwnd) {
            return Err(WindowGone::Closed);
        }
        Self::begin(hwnd, card).map_err(|error| {
            tracing::info!(%error, "Windows does not capture this window");
            WindowGone::Refused
        })
    }

    /// As if the driver of the graphics card had begun anew.
    #[cfg(test)]
    pub fn lose_card(&self) {
        self.shared.latest().over = true;
    }

    fn begin(hwnd: HWND, card: Option<Card>) -> Result<Self> {
        if !is_usual_desktop() {
            return Err(ERROR_NOT_SUPPORTED.into());
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: a window that may be gone by now only gives an error.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }?;
        let card = card.map_or_else(Card::get, Ok)?;
        // SAFETY: a live device.
        let device = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&card.dxgi()?) }?;
        let device: IDirect3DDevice = device.cast()?;
        let room = room_for(hwnd, item.Size()?);
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, FORMAT, BUFFERS, room)?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(false)?;
        // Older versions of Windows do not have that.
        if may_go_without_border() {
            let _ = session.SetIsBorderRequired(false);
        }

        let shared = Arc::<Shared>::default();
        let (theirs, drawing) = (Arc::clone(&shared), card.clone());
        let one_at_a_time = Mutex::new(());
        pool.FrameArrived(&TypedEventHandler::new(
            move |pool: windows::core::Ref<'_, Direct3D11CaptureFramePool>, _| {
                // No panic may reach Windows (I5).
                let done = catch_unwind(AssertUnwindSafe(|| {
                    let _one = one_at_a_time.lock();
                    let pool = pool.as_ref();
                    pool.map_or(Ok(()), |pool| take_in(pool, &drawing, &theirs, room))
                }));
                if let Ok(Err(error)) = done {
                    tracing::info!(%error, "a frame was lost");
                    theirs.latest().over = true;
                    theirs.news.notify_all();
                }
                Ok(())
            },
        ))?;
        let theirs = Arc::clone(&shared);
        item.Closed(&TypedEventHandler::new(move |_, _| {
            theirs.latest().closed = true;
            theirs.news.notify_all();
            Ok(())
        }))?;
        session.StartCapture()?;
        Ok(Self {
            hwnd: hwnd.0 as isize,
            card,
            pool,
            session,
            shared,
            staging: None,
            seen: 0,
            filmed: 0,
            films: Films::default(),
            trouble: None,
            odd: None,
            rests: 0,
        })
    }

    /// Copies how the window looks now into `picture`.
    fn read(&mut self, latest: &Latest, picture: &mut Picture) -> Result<()> {
        let Some((size, texture)) = &latest.texture else {
            return Err(Error::empty());
        };
        let staging = self.staging.take().filter(|(old, _)| old == size);
        let (_, staging) = match staging {
            Some(staging) => self.staging.insert(staging),
            None => {
                let access = D3D11_CPU_ACCESS_READ.0 as u32;
                let new = self.card.texture(
                    (size.Width as u32, size.Height as u32),
                    D3D11_USAGE_STAGING,
                    0,
                    access,
                )?;
                self.staging.insert((*size, new))
            }
        };
        let (width, height) = (size.Width as u32, size.Height as u32);
        if (picture.width(), picture.height()) != (width, height) {
            *picture = Picture::new(width, height).ok_or_else(Error::empty)?;
        }
        let context = &self.card.context;
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures are of this device and this size. While it is
        // mapped, the rows are `RowPitch` bytes apart and each at least as
        // long as one of the picture.
        unsafe {
            context.CopyResource(&*staging, texture);
            context.Map(&*staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let row = width as usize * 4;
            for (y, to) in picture.bytes_mut().chunks_exact_mut(row).enumerate() {
                let from = map.pData.cast::<u8>().add(y * map.RowPitch as usize);
                to.copy_from_slice(std::slice::from_raw_parts(from, row));
            }
            context.Unmap(&*staging, 0);
        }
        Ok(())
    }
}

/// Whether this is the desktop on which a user has his windows. On any other one Windows
/// refuses to capture them, but only in the middle of it, and not every driver of a
/// graphics card gets over that.
fn is_usual_desktop() -> bool {
    let mut name = [0u16; 16];
    // SAFETY: plain queries, and a live buffer that says its size.
    let known = unsafe {
        let Ok(desktop) = GetThreadDesktop(GetCurrentThreadId()) else {
            return true;
        };
        let (to, size) = (name.as_mut_ptr().cast(), size_of_val(&name) as u32);
        GetUserObjectInformationW(HANDLE(desktop.0), UOI_NAME, Some(to), size, None)
    };
    // A name that is too long for it is another one.
    let len = name.iter().position(|c| *c == 0).unwrap_or_default();
    known.is_ok() && String::from_utf16_lossy(&name[..len]) == "Default"
}

/// How large the frames are to be: a little larger than the window, so that it does not
/// outgrow them with every step, but no larger than the screen. For each window there are
/// some of them.
fn room_for(hwnd: HWND, window: SizeInt32) -> SizeInt32 {
    let mut about = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a live variable that says its size; without an answer it stays
    // empty.
    let _ = unsafe {
        GetMonitorInfoW(
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
            &mut about,
        )
    };
    let screen = about.rcMonitor;
    let room = |window: i32, screen: i32| {
        let larger = (window + ROOM / 2) / ROOM * ROOM + ROOM;
        larger.min(screen).max(window)
    };
    SizeInt32 {
        Width: room(window.Width, screen.right - screen.left),
        Height: room(window.Height, screen.bottom - screen.top),
    }
}

/// Copies the newest frame and gives all of them back.
fn take_in(
    pool: &Direct3D11CaptureFramePool,
    card: &Card,
    shared: &Shared,
    room: SizeInt32,
) -> Result<()> {
    let mut newest = None;
    while let Ok(frame) = pool.TryGetNextFrame() {
        if let Some(older) = newest.replace(frame) {
            older.Close()?;
        }
    }
    let Some(frame) = newest else {
        return Ok(());
    };
    let content = frame.ContentSize()?;
    let mut latest = shared.latest();
    if content.Width > room.Width || content.Height > room.Height {
        latest.over = true;
        drop(latest);
        shared.news.notify_all();
        return frame.Close();
    }
    let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    let texture = latest.texture.take().filter(|(old, _)| *old == content);
    let texture = match texture {
        Some((_, texture)) => texture,
        None => card.texture(
            (content.Width as u32, content.Height as u32),
            D3D11_USAGE_DEFAULT,
            0,
            0,
        )?,
    };
    let part = D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: content.Width as u32,
        bottom: content.Height as u32,
        back: 1,
    };
    // SAFETY: both textures are of this device, and the frame's is at least as
    // large as this part.
    unsafe {
        let from: ID3D11Texture2D = surface.GetInterface()?;
        let context = &card.context;
        context.CopySubresourceRegion(&texture, 0, 0, 0, 0, &from, 0, Some(&part));
    }
    latest.texture = Some((content, texture));
    latest.number += 1;
    drop(latest);
    shared.news.notify_all();
    frame.Close()
}

/// What waiting for the next look brings.
enum Next<T> {
    New(T),
    Same,
    Minimized,
}

impl Captured {
    /// Waits until the window looks different from the last time and takes that
    /// in, as a picture or for a film: those do not count for each other.
    fn wait<T>(
        &mut self,
        film: bool,
        patience: Duration,
        mut take: impl FnMut(&mut Self, &Latest) -> Result<T>,
    ) -> std::result::Result<Next<T>, WindowGone> {
        let (end, hwnd) = (Instant::now() + patience, HWND(self.hwnd as _));
        if self.shared.latest().over || !self.card.is_alive() {
            // Windows says what it looks like now when a capture begins, but
            // not when the one that is there gets more room.
            match Self::new(hwnd, None) {
                Ok(new) => *self = new,
                Err(WindowGone::Closed) => return Err(WindowGone::Closed),
                Err(refused) => {
                    let since = *self.trouble.get_or_insert_with(Instant::now);
                    if since.elapsed() > CARD_TIMEOUT {
                        return Err(refused);
                    }
                    std::thread::sleep(PATIENCE);
                    return Ok(Next::Same);
                }
            }
        }
        let shared = Arc::clone(&self.shared);
        let mut latest = shared.latest();
        loop {
            if latest.closed || !is_open(hwnd) {
                return Err(WindowGone::Closed);
            }
            if latest.over {
                return Ok(Next::Same);
            }
            // While it shrinks into the taskbar there are pictures of that.
            let seen = if film { self.filmed } else { self.seen };
            if latest.number != seen && !is_minimized(hwnd) && self.is_as_large(&latest) {
                *(if film {
                    &mut self.filmed
                } else {
                    &mut self.seen
                }) = latest.number;
                self.rests = 0;
                match take(self, &latest) {
                    Ok(taken) => return Ok(Next::New(taken)),
                    Err(error) => tracing::debug!(%error, "a picture could not be read"),
                }
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.rests += 1;
                if self.rests == QUIET {
                    self.staging = None;
                    self.card.rest();
                }
                let minimized = is_minimized(hwnd);
                return Ok(if minimized {
                    Next::Minimized
                } else {
                    Next::Same
                });
            }
            let waited = shared.news.wait_timeout(latest, left);
            latest = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Whether the frame is as large as the window. For a moment it is not when
    /// the window comes back from the taskbar or is pulled larger; if it never
    /// is, it does as well.
    fn is_as_large(&mut self, latest: &Latest) -> bool {
        let window = frame(HWND(self.hwnd as _));
        let window = window.map(|w| (w.right - w.left, w.bottom - w.top));
        let content = latest.texture.as_ref();
        let content = content.map(|(size, _)| (size.Width, size.Height));
        if window == content {
            self.odd = None;
        }
        window == content || self.odd.get_or_insert_with(Instant::now).elapsed() > SETTLES
    }

    /// How large it is now.
    fn size(&self) -> Option<(u32, u32)> {
        let latest = self.shared.latest();
        let (size, _) = latest.texture.as_ref()?;
        Some((size.Width as u32, size.Height as u32))
    }
}

impl Source for Captured {
    fn next_within(
        &mut self,
        picture: &mut Picture,
        patience: Duration,
    ) -> std::result::Result<Look, WindowGone> {
        self.films.rest();
        let next = self.wait(false, patience, |view, latest| view.read(latest, picture))?;
        Ok(match next {
            Next::New(()) => Look::New,
            Next::Same => Look::Same,
            Next::Minimized => Look::Minimized,
        })
    }

    fn card(&self) -> Option<Card> {
        Some(self.card.clone())
    }

    fn has_border(&self) -> bool {
        !may_go_without_border()
    }
}

impl WindowView for Captured {
    fn next(&mut self, picture: &mut Picture) -> std::result::Result<Look, WindowGone> {
        self.next_within(picture, PATIENCE)
    }

    fn again(&mut self) {
        self.seen = 0;
    }

    fn can_film(&mut self) -> bool {
        let size = self.size();
        size.is_some_and(|size| self.films.ready(Some(&self.card), size))
    }

    fn next_as_film(&mut self, anew: bool) -> std::result::Result<FilmLook, WindowGone> {
        // It looks at the picture while nobody else draws, and works on it when
        // others may again.
        let next = self.wait(true, PATIENCE, |view, latest| {
            let (size, texture) = latest.texture.as_ref().ok_or_else(Error::empty)?;
            let size = (size.Width as u32, size.Height as u32);
            Ok(view.films.see(size, |maker| {
                maker.see(texture);
                Ok(())
            }))
        })?;
        Ok(match next {
            Next::New(true) => self.films.next(anew).map_or(FilmLook::No, FilmLook::Part),
            Next::New(false) => FilmLook::No,
            Next::Same => FilmLook::Same,
            Next::Minimized => FilmLook::Minimized,
        })
    }

    fn title(&self) -> String {
        title(HWND(self.hwnd as _))
    }
}

impl std::fmt::Debug for Captured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Captured").finish_non_exhaustive()
    }
}

impl Drop for Captured {
    fn drop(&mut self) {
        // Nothing comes after this. Errors only say that it was over already.
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Whether Windows lets us leave out the border it draws around what is being
/// captured. Asked once.
pub fn may_go_without_border() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        // It might ask the user, and that can take any time.
        std::thread::spawn(move || {
            let kind = GraphicsCaptureAccessKind::Borderless;
            let answer = GraphicsCaptureAccess::RequestAccessAsync(kind);
            let _ = tx.send(answer.and_then(|answer| answer.join()));
        });
        let answer = rx.recv_timeout(ACCESS_TIMEOUT);
        tracing::info!(?answer, "capture without a border");
        matches!(answer, Ok(Ok(AppCapabilityAccessStatus::Allowed)))
    })
}
