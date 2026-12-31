//! Pictures on their way into a window, through the graphics card.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::Result;
use yoink_media::{FilmPart, Patch};

use super::card::Card;
use super::film::Player;
use super::scale::Fit;

/// Pictures that are under way to the screen.
const BUFFERS: u32 = 2;

type Size = (u32, u32);

/// Fills a window with pictures, whatever its size. Used by one thread at a time.
pub struct Surface {
    /// As an integer: `HWND` is not `Send`.
    hwnd: isize,
    card: Card,
    chain: IDXGISwapChain1,
    /// How large what is on the screen is: as the window was then.
    shown: Size,
    /// The last picture that came as it is. The next one is made from it.
    exact: Option<(ID3D11Texture2D, Size)>,
    /// The film that is playing, and its last picture.
    player: Option<Player>,
    film: Option<(ID3D11Texture2D, Size)>,
    fit: Option<Fit>,
}

// SAFETY: like `Card`, it moves as a whole and is used by one thread at a time.
unsafe impl Send for Surface {}

/// How large the inside of the window is, but never empty.
fn inside(hwnd: isize) -> Size {
    let mut area = RECT::default();
    // SAFETY: a live variable. A window that is gone leaves it empty.
    let _ = unsafe { GetClientRect(HWND(hwnd as _), &mut area) };
    (area.right.max(1) as u32, area.bottom.max(1) as u32)
}

/// The upper left part of a picture.
fn part((width, height): Size) -> D3D11_BOX {
    D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: width,
        bottom: height,
        back: 1,
    }
}

impl Surface {
    pub fn new(hwnd: HWND) -> Result<Self> {
        let (card, shown) = (Card::get()?, inside(hwnd.0 as isize));
        let about = DXGI_SWAP_CHAIN_DESC1 {
            Width: shown.0,
            Height: shown.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: BUFFERS,
            // Only for the moment in which the window has a new size already.
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        // SAFETY: a live device and a complete description. A window that is
        // gone by now only gives an error.
        let chain = unsafe {
            let factory: IDXGIFactory2 = card.dxgi()?.GetAdapter()?.GetParent()?;
            let chain = factory.CreateSwapChainForHwnd(&card.device, hwnd, &about, None, None)?;
            // The keys belong to the other PC.
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            chain
        };
        Ok(Self {
            hwnd: hwnd.0 as isize,
            card,
            chain,
            shown,
            exact: None,
            player: None,
            film: None,
            fit: None,
        })
    }

    /// Takes in what is new of a picture. `false` when what was there before is missing.
    /// After an error the card may be gone, and with it all of this.
    pub fn take(&mut self, patch: &Patch) -> Result<bool> {
        let size = patch.size();
        let before = self.exact.take().filter(|(_, old)| *old == size);
        let (texture, _) = match before {
            Some(exact) => self.exact.insert(exact),
            None if patch.is_whole() => {
                let look = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                let new = self.card.texture(size, D3D11_USAGE_DEFAULT, look, 0)?;
                self.exact.insert((new, size))
            }
            None => return Ok(false),
        };
        let context = &self.card.context;
        patch.each(|tile, pixels| {
            let to = D3D11_BOX {
                left: tile.x,
                top: tile.y,
                front: 0,
                right: tile.x + tile.width,
                bottom: tile.y + tile.height,
                back: 1,
            };
            // The driver keeps a copy of all rows, so they are no longer than they must be.
            let (from, row) = (pixels.as_ptr().cast(), tile.width * 4);
            // SAFETY: a part of the texture, and as many pixels, in rows without gaps.
            unsafe { context.UpdateSubresource(&*texture, 0, Some(&to), from, row, 0) };
        });
        self.film = None;
        Ok(true)
    }

    /// Takes in the next part of a film. The last exact picture is still there after
    /// that. After an error the film has to begin anew.
    pub fn play(&mut self, part: &FilmPart) -> Result<()> {
        let size = (part.width, part.height);
        let player = self.player.take();
        let player = player.filter(|player| player.size() == size && !part.anew);
        let mut player = match player {
            Some(player) => player,
            None => Player::new(&self.card, size)?,
        };
        let picture = player.next(&self.card, &part.bytes)?.clone();
        (self.player, self.film) = (Some(player), Some((picture, size)));
        Ok(())
    }

    /// Nothing is painted for a while.
    pub fn rest(&self) {
        self.card.rest();
    }

    /// Whether the window has another size than what is on the screen.
    pub fn is_stale(&self) -> bool {
        self.shown != inside(self.hwnd)
    }

    /// Puts the last picture on the screen, as large as the window is now.
    pub fn show(&mut self) -> Result<()> {
        let Some((picture, size)) = self.film.as_ref().or(self.exact.as_ref()) else {
            return Ok(());
        };
        let to = inside(self.hwnd);
        if to != self.shown {
            // SAFETY: nobody holds one of its buffers.
            unsafe {
                let (format, same) = (DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0));
                let chain = &self.chain;
                chain.ResizeBuffers(BUFFERS, to.0, to.1, format, same)?;
            }
            self.shown = to;
        }
        // SAFETY: a live chain with this buffer.
        let next: ID3D11Texture2D = unsafe { self.chain.GetBuffer(0) }?;
        if *size == to {
            let (context, all) = (&self.card.context, part(to));
            // SAFETY: a buffer of this size on the same card, and a picture that is at
            // least as large.
            unsafe { context.CopySubresourceRegion(&next, 0, 0, 0, 0, picture, 0, Some(&all)) };
        } else {
            let fit = self.fit.take().filter(|fit| fit.is_for(*size, to));
            let fit = match fit {
                Some(fit) => fit,
                None => Fit::new(&self.card, *size, to)?,
            };
            self.fit.insert(fit).paint(&self.card, picture, &next)?;
        }
        // Not waiting for the screen keeps the delay small.
        // SAFETY: a plain call.
        unsafe { self.chain.Present(0, DXGI_PRESENT(0)).ok() }
    }
}
