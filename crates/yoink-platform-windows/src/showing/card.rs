//! The graphics card, for pictures of windows on their way in and out.
//!
//! All windows share one: each has costs of its own, some 40 MB, however small the
//! pictures are. It goes with the last window.

use std::ops::Deref;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_UNSUPPORTED, IDXGIDevice, IDXGIDevice3};
use windows::core::{Error, Interface, Result};

use super::scale::Scaler;

/// A graphics card, and the way to give it orders.
#[derive(Clone)]
pub struct Card(Arc<Parts>);

/// What it consists of.
pub struct Parts {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    /// Makes pictures larger and smaller. There from the first time on.
    pub scaler: Mutex<Option<Scaler>>,
}

// SAFETY: a device may be used on any thread. Its context takes one order after the
// other, as it is told to in `Card::make_one`. Nobody relies on what an earlier order has
// set: there are copies, conversions that keep all they need to themselves, and the
// scaler, which lets nobody in between.
unsafe impl Send for Parts {}
// SAFETY: as above.
unsafe impl Sync for Parts {}

impl Deref for Card {
    type Target = Parts;

    fn deref(&self) -> &Parts {
        &self.0
    }
}

/// The one that is in use, if one is.
static IN_USE: Mutex<Weak<Parts>> = Mutex::new(Weak::new());

impl Card {
    /// The one that others use already. It is a new one when there is none, or when that
    /// one no longer works.
    pub fn get() -> Result<Self> {
        let mut in_use = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(card) = in_use.upgrade().map(Self).filter(Self::is_alive) {
            return Ok(card);
        }
        let card = Self::make_one()?;
        *in_use = Arc::downgrade(&card.0);
        Ok(card)
    }

    /// The one Windows prefers, or a slow one in software when there is none.
    /// While its driver begins anew there is an error: try again soon.
    fn make_one() -> Result<Self> {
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
                    // All windows use it, each on threads of its own.
                    let both: ID3D11Multithread = device.cast()?;
                    // SAFETY: a live device.
                    let _ = unsafe { both.SetMultithreadProtected(true) };
                    let scaler = Mutex::default();
                    return Ok(Self(Arc::new(Parts {
                        device,
                        context,
                        scaler,
                    })));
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

    /// Nothing happens for a while: its driver gives back what it has only kept to be
    /// faster the next time.
    pub fn rest(&self) {
        let device: Result<IDXGIDevice3> = self.device.cast();
        if let Ok(device) = device {
            // SAFETY: a plain call on a live device.
            unsafe { device.Trim() };
        }
    }

    /// Room for a picture of this size.
    pub fn texture(
        &self,
        (width, height): (u32, u32),
        usage: D3D11_USAGE,
        bind: u32,
        access: u32,
    ) -> Result<ID3D11Texture2D> {
        self.make(D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Usage: usage,
            BindFlags: bind,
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Whether both are the same one.
    fn same(one: &Card, other: &Card) -> bool {
        Arc::ptr_eq(&one.0, &other.0)
    }

    /// All share one, also on other threads. It takes one order after the other.
    #[test]
    fn all_windows_share_one_card() {
        let one = Card::get().unwrap();
        let other = std::thread::spawn(|| Card::get().unwrap()).join().unwrap();
        assert!(same(&one, &other));
        let locked: ID3D11Multithread = one.device.cast().unwrap();
        // SAFETY: a plain query.
        assert!(unsafe { locked.GetMultithreadProtected() }.as_bool());
    }

    /// Many threads that copy at the same time each get what is theirs.
    #[test]
    fn nobody_disturbs_the_copies_of_another() {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_DEFAULT,
            D3D11_USAGE_STAGING,
        };
        let work = |colour: u8| {
            let card = Card::get().unwrap();
            let size = (64, 64);
            let reader = D3D11_CPU_ACCESS_READ.0 as u32;
            let staging = card.texture(size, D3D11_USAGE_STAGING, 0, reader).unwrap();
            let picture = card.texture(size, D3D11_USAGE_DEFAULT, 0, 0).unwrap();
            for round in 0..200u8 {
                let bytes = vec![colour ^ round; 64 * 64 * 4];
                let mut seen = D3D11_MAPPED_SUBRESOURCE::default();
                // SAFETY: textures of one size and card, bytes for all of it, and what is
                // mapped is read before that ends.
                unsafe {
                    let (context, from) = (&card.context, bytes.as_ptr().cast());
                    context.UpdateSubresource(&picture, 0, None, from, 64 * 4, 0);
                    context.CopyResource(&staging, &picture);
                    let to = Some(&raw mut seen);
                    context.Map(&staging, 0, D3D11_MAP_READ, 0, to).unwrap();
                    let row = std::slice::from_raw_parts(seen.pData.cast::<u8>(), 64 * 4);
                    let is_mine = row.iter().all(|byte| *byte == colour ^ round);
                    context.Unmap(&staging, 0);
                    assert!(is_mine);
                }
            }
        };
        std::thread::scope(|scope| {
            for colour in [1, 2, 4, 8, 16, 32] {
                scope.spawn(move || work(colour));
            }
        });
    }
}
