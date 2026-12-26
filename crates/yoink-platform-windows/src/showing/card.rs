//! The graphics card, for pictures of windows on their way in and out.

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_UNSUPPORTED, IDXGIDevice};
use windows::core::{Error, Interface, Result};

/// A graphics card, and the way to give it orders.
#[derive(Clone)]
pub struct Card {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

// SAFETY: a device may be used on any thread. Its context takes orders from one
// thread at a time, and whoever shares a card sees to that.
unsafe impl Send for Card {}

impl Card {
    /// The one Windows prefers, or a slow one in software when there is none.
    /// While its driver begins anew there is an error: try again soon.
    pub fn new() -> Result<Self> {
        let mut last = Error::empty();
        let films = D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        for (kind, films) in [
            (D3D_DRIVER_TYPE_HARDWARE, films),
            (D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_FLAG(0)),
            (D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_FLAG(0)),
        ] {
            let (mut device, mut context) = (None, None);
            // SAFETY: live variables for what comes back.
            let made = unsafe {
                D3D11CreateDevice(
                    None,
                    kind,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | films,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            match (made, device, context) {
                (Ok(()), Some(device), Some(context)) => {
                    // The encoder and the decoder use it on threads of their own.
                    let both: ID3D11Multithread = device.cast()?;
                    // SAFETY: a live device.
                    let _ = unsafe { both.SetMultithreadProtected(true) };
                    return Ok(Self { device, context });
                }
                (Err(error), ..) if error.code() != DXGI_ERROR_UNSUPPORTED => return Err(error),
                (Err(error), ..) => last = error,
                _ => {}
            }
        }
        Err(last)
    }

    /// Whether it still works. It does not once its driver has begun anew.
    pub fn is_alive(&self) -> bool {
        // SAFETY: a plain query.
        unsafe { self.device.GetDeviceRemovedReason() }.is_ok()
    }

    pub fn dxgi(&self) -> Result<IDXGIDevice> {
        self.device.cast()
    }

    /// Room for a picture of this size.
    pub fn texture(
        &self,
        (width, height): (u32, u32),
        usage: D3D11_USAGE,
        access: u32,
    ) -> Result<ID3D11Texture2D> {
        self.make(D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Usage: usage,
            CPUAccessFlags: access,
            ..Default::default()
        })
    }

    /// Room for one picture as described.
    pub fn make(&self, about: D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        let about = D3D11_TEXTURE2D_DESC {
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..about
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
