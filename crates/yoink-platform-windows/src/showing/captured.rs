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
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Error, Interface, Result};
use yoink_media::Picture;
use yoink_platform::{Look, PATIENCE, WindowGone, WindowView};

use super::{is_minimized, is_open, title};

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
/// Frames that Windows may have under way.
const BUFFERS: i32 = 2;
/// How long Windows may take to say whether a border is needed.
const ACCESS_TIMEOUT: Duration = Duration::from_secs(1);

/// How the window looked last.
#[derive(Default)]
struct Latest {
    texture: Option<(SizeInt32, ID3D11Texture2D)>,
    /// Grows with every change.
    number: u64,
    closed: bool,
    /// The window has become larger than the frames can be.
    outgrown: bool,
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

/// The graphics card.
#[derive(Clone)]
struct Card {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// The same device for Windows' capture.
    for_capture: IDirect3DDevice,
}

// SAFETY: a device and its wrapper for Windows' capture may be used on any
// thread. The context is only used by whoever holds the lock in `Shared`.
unsafe impl Send for Card {}

impl Card {
    fn new() -> Result<Self> {
        let (mut device, mut context) = (None, None);
        // SAFETY: live variables for what comes back.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device: ID3D11Device = device.ok_or_else(Error::empty)?;
        let dxgi: IDXGIDevice = device.cast()?;
        // SAFETY: a live device.
        let for_capture = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;
        Ok(Self {
            device,
            context: context.ok_or_else(Error::empty)?,
            for_capture,
        })
    }

    fn texture(&self, size: SizeInt32, usage: D3D11_USAGE, access: u32) -> Result<ID3D11Texture2D> {
        let about = D3D11_TEXTURE2D_DESC {
            Width: size.Width as u32,
            Height: size.Height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            CPUAccessFlags: access,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: a complete description and a live variable.
        unsafe {
            self.device
                .CreateTexture2D(&about, None, Some(&mut texture))
        }?;
        texture.ok_or_else(Error::empty)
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
    /// The last number that was asked for.
    seen: u64,
}

impl Captured {
    pub fn new(hwnd: HWND) -> std::result::Result<Self, WindowGone> {
        if !is_open(hwnd) {
            return Err(WindowGone::Closed);
        }
        Self::begin(hwnd).map_err(|error| {
            tracing::info!(%error, "Windows does not capture this window");
            WindowGone::Refused
        })
    }

    fn begin(hwnd: HWND) -> Result<Self> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: a window that may be gone by now only gives an error.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }?;
        let card = Card::new()?;
        let room = room_for(hwnd, item.Size()?);
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &card.for_capture,
            FORMAT,
            BUFFERS,
            room,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(false)?;
        // Older versions of Windows have neither of the two.
        let _ = session.SetIncludeSecondaryWindows(true);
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
                    tracing::debug!(%error, "a frame was lost");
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
                let new = self.card.texture(*size, D3D11_USAGE_STAGING, access)?;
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

/// How large the frames are to be: as the screen, so that the window hardly
/// ever outgrows them.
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
    SizeInt32 {
        Width: window.Width.max(screen.right - screen.left),
        Height: window.Height.max(screen.bottom - screen.top),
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
        latest.outgrown = true;
        drop(latest);
        shared.news.notify_all();
        return frame.Close();
    }
    let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    let texture = latest.texture.take().filter(|(old, _)| *old == content);
    let texture = match texture {
        Some((_, texture)) => texture,
        None => card.texture(content, D3D11_USAGE_DEFAULT, 0)?,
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

impl WindowView for Captured {
    fn next(&mut self, picture: &mut Picture) -> std::result::Result<Look, WindowGone> {
        let (end, hwnd) = (Instant::now() + PATIENCE, HWND(self.hwnd as _));
        if self.shared.latest().outgrown {
            // Windows says what it looks like now when a capture begins, but
            // not when the one that is there gets more room.
            *self = Self::new(hwnd)?;
        }
        let shared = Arc::clone(&self.shared);
        let mut latest = shared.latest();
        loop {
            if latest.closed || !is_open(hwnd) {
                return Err(WindowGone::Closed);
            }
            if latest.outgrown {
                return Ok(Look::Same);
            }
            // While it shrinks into the taskbar there are pictures of that.
            if latest.number != self.seen && !is_minimized(hwnd) {
                self.seen = latest.number;
                match self.read(&latest, picture) {
                    Ok(()) => return Ok(Look::New),
                    Err(error) => tracing::debug!(%error, "a picture could not be read"),
                }
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let minimized = is_minimized(hwnd);
                return Ok(if minimized {
                    Look::Minimized
                } else {
                    Look::Same
                });
            }
            let waited = shared.news.wait_timeout(latest, left);
            latest = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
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
fn may_go_without_border() -> bool {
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
