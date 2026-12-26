//! Pictures on their way into a window, through the graphics card.

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, D3D11_USAGE_DEFAULT, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIFactory2, IDXGISwapChain1,
};
use windows::core::Result;
use yoink_media::{FilmPart, Picture, Tile};

use super::card::Card;
use super::film::Player;

/// Pictures that are under way to the screen.
const BUFFERS: u32 = 2;

/// Fills a window with pictures, whatever its size: Windows scales them. Used
/// by one thread at a time.
pub struct Surface {
    card: Card,
    chain: IDXGISwapChain1,
    /// The size of what is on the screen.
    shown: (u32, u32),
    /// The last picture. The next one is made from it.
    content: ID3D11Texture2D,
    size: (u32, u32),
    /// There has been no picture of this size yet.
    empty: bool,
    /// The film that is playing.
    player: Option<Player>,
}

// SAFETY: like `Card`, it moves as a whole and is used by one thread at a time.
unsafe impl Send for Surface {}

impl Surface {
    /// For pictures of this size in `hwnd`.
    pub fn new(hwnd: HWND, size: (u32, u32)) -> Result<Self> {
        let card = Card::new()?;
        let about = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: BUFFERS,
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
        let content = card.texture(size, D3D11_USAGE_DEFAULT, 0)?;
        Ok(Self {
            card,
            chain,
            shown: size,
            content,
            size,
            empty: true,
            player: None,
        })
    }

    /// Shows `picture`. Only the parts in `changed` differ from the last one.
    /// After an error the card may be gone, and with it all of this.
    pub fn paint(&mut self, picture: &Picture, changed: &[Tile]) -> Result<()> {
        let size = (picture.width(), picture.height());
        if size != self.size {
            self.content = self.card.texture(size, D3D11_USAGE_DEFAULT, 0)?;
            (self.size, self.empty) = (size, true);
        }
        let everything = [Tile {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        }];
        let (context, row) = (&self.card.context, size.0 * 4);
        for tile in if self.empty { &everything } else { changed } {
            let part = D3D11_BOX {
                left: tile.x,
                top: tile.y,
                front: 0,
                right: tile.x + tile.width,
                bottom: tile.y + tile.height,
                back: 1,
            };
            let from = &picture.bytes()[(tile.y * row + tile.x * 4) as usize..];
            // SAFETY: the part lies within the picture, whose rows are `row`
            // bytes apart, and within a texture of the same size.
            unsafe {
                let (to, from) = (&self.content, from.as_ptr().cast());
                context.UpdateSubresource(to, 0, Some(&part), from, row, 0);
            }
        }
        self.empty = false;
        self.show(&self.content.clone(), size)
    }

    /// Shows the next part of a film. The last picture is still there after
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
        self.player = Some(player);
        self.show(&picture, size)
    }

    /// Puts this on the screen: the upper left part of `size`.
    fn show(&mut self, picture: &ID3D11Texture2D, size: (u32, u32)) -> Result<()> {
        if size != self.shown {
            // SAFETY: nobody holds one of its buffers.
            unsafe {
                let (format, same) = (DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0));
                let chain = &self.chain;
                chain.ResizeBuffers(BUFFERS, size.0, size.1, format, same)?;
            }
            self.shown = size;
        }
        let part = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: size.0,
            bottom: size.1,
            back: 1,
        };
        // SAFETY: a buffer of this size on the same card, and a picture that is
        // at least as large. Not waiting for the screen keeps the delay small.
        unsafe {
            let next: ID3D11Texture2D = self.chain.GetBuffer(0)?;
            let context = &self.card.context;
            context.CopySubresourceRegion(&next, 0, 0, 0, 0, picture, 0, Some(&part));
            self.chain.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}
