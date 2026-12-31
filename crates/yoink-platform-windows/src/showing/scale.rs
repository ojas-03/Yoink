//! Pictures that are larger or smaller on this screen than they are.
//!
//! The graphics card by itself looks at four neighbours for each pixel. Letters become
//! pale and soft by that, each in another way. Here all pixels count that lie there
//! (Lanczos), and the result is sharpened a little, but never beyond what was there. One
//! direction is done after the other, in bands: so the picture in between is small, and
//! one for all windows is enough.

use std::f64::consts::PI;
use std::ffi::c_void;
use std::sync::PoisonError;

use windows::Win32::Graphics::Direct3D::{
    D3D_SRV_DIMENSION_BUFFER, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_BUFFER_SRV, D3D11_BUFFER_SRV_0, D3D11_BUFFER_SRV_1,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT, ID3D11Buffer,
    ID3D11Multithread, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R32_FLOAT,
};
use windows::core::{Error, Interface, Result};

use super::card::Card;

const EVERYTHING: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/scale.vs"));
const PIXEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/scale.ps"));

/// The rows of the picture in between.
const BAND: u32 = 256;
/// Its width grows by so much at a time.
const STEP: u32 = 256;
/// How far a pixel reaches, in pixels of the larger of the two pictures.
const REACH: f64 = 2.0;
/// How much of its neighbours is taken away from each new pixel.
const SHARPER: f64 = 0.15;

/// How much each old pixel of a row counts for the new ones.
#[derive(Debug, Clone, PartialEq)]
struct Weights {
    from: u32,
    to: u32,
    /// How many old ones count for a new one.
    count: usize,
    /// For each new one the number of the first of them, and then its share and those of
    /// the ones after it.
    all: Vec<f32>,
}

/// Lanczos: 1 in the middle, 0 at every other whole number and beyond the reach.
fn share(distance: f64) -> f64 {
    let x = distance.abs();
    if x < 1e-9 {
        1.0
    } else if x < REACH {
        let sinc = |x: f64| (PI * x).sin() / (PI * x);
        sinc(x) * sinc(x / REACH)
    } else {
        0.0
    }
}

/// No new pixel is darker or lighter than all old ones that are so near. A little more, so
/// that rounding does not decide about those that are just as far away.
fn near_by(ratio: f32) -> f32 {
    ratio.max(1.0) + 0.01
}

impl Weights {
    fn new(from: u32, to: u32) -> Self {
        let ratio = f64::from(from) / f64::from(to);
        let wide = ratio.max(1.0);
        let reach = REACH * wide + ratio;
        let count = (2.0 * reach).ceil() as usize + 1;
        let mut all = Vec::with_capacity(to as usize * (count + 1));
        for new in 0..to {
            let middle = (f64::from(new) + 0.5) * ratio - 0.5;
            let first = (middle - reach).ceil();
            let shares = (0..count).map(|n| {
                let away = first + n as f64 - middle;
                let beside = share((away - ratio) / wide) + share((away + ratio) / wide);
                (1.0 + 2.0 * SHARPER) * share(away / wide) - SHARPER * beside
            });
            let shares: Vec<f64> = shares.collect();
            let sum: f64 = shares.iter().sum();
            all.push(first as f32);
            all.extend(shares.iter().map(|share| (share / sum) as f32));
        }
        Self {
            from,
            to,
            count,
            all,
        }
    }

    /// How many old pixels a new one is.
    fn ratio(&self) -> f32 {
        self.from as f32 / self.to as f32
    }

    /// The old ones that these new ones need.
    fn needs(&self, new: std::ops::Range<u32>) -> std::ops::Range<u32> {
        let first = |new: u32| self.all[new as usize * (self.count + 1)] as i64;
        let last = i64::from(self.from) - 1;
        let from = first(new.start).clamp(0, last) as u32;
        let to = (first(new.end - 1) + self.count as i64 - 1).clamp(0, last) as u32;
        from..to + 1
    }

    /// How many new ones can be made of so many old ones.
    fn makes(&self, old: u32) -> u32 {
        let room = f64::from(old) - self.count as f64 - 1.0;
        ((room / f64::from(self.ratio())) as u32).max(1)
    }
}

/// What the graphics card is told before each pass, as it is in `scale.hlsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct About {
    count: i32,
    across: i32,
    last: i32,
    below: i32,
    above: i32,
    ratio: f32,
    near_by: f32,
    unused: f32,
}

/// The picture in between: how wide it is, and both ways to get at it.
struct Between {
    width: u32,
    to: ID3D11RenderTargetView,
    from: ID3D11ShaderResourceView,
}

/// What all windows of a graphics card share for this.
pub struct Scaler {
    everything: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    about: ID3D11Buffer,
    between: Option<Between>,
}

/// Nobody else gives the card orders while this is there.
struct Alone(ID3D11Multithread);

impl Alone {
    fn on(card: &Card) -> Result<Self> {
        let all: ID3D11Multithread = card.device.cast()?;
        // SAFETY: a live device; `Drop` is the other half.
        unsafe { all.Enter() };
        Ok(Self(all))
    }
}

impl Drop for Alone {
    fn drop(&mut self) {
        // SAFETY: entered in `on`, on this thread.
        unsafe { self.0.Leave() };
    }
}

fn made<T>(made: Option<T>) -> Result<T> {
    made.ok_or_else(Error::empty)
}

impl Scaler {
    fn new(card: &Card) -> Result<Self> {
        let (mut everything, mut pixel, mut about) = (None, None, None);
        let room = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<About>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        // SAFETY: programs that were compiled for this, and live variables.
        unsafe {
            let device = &card.device;
            device.CreateVertexShader(EVERYTHING, None, Some(&mut everything))?;
            device.CreatePixelShader(PIXEL, None, Some(&mut pixel))?;
            device.CreateBuffer(&room, None, Some(&mut about))?;
        }
        Ok(Self {
            everything: made(everything)?,
            pixel: made(pixel)?,
            about: made(about)?,
            between: None,
        })
    }

    /// The picture in between, at least this wide.
    fn between(&mut self, card: &Card, width: u32) -> Result<&Between> {
        let before = self.between.take();
        let between = match before.filter(|between| between.width >= width) {
            Some(between) => between,
            None => {
                let width = width.next_multiple_of(STEP);
                let both = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0;
                let picture = card.make(D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: BAND,
                    // Finer than the screen, as it is rounded twice.
                    Format: DXGI_FORMAT_R10G10B10A2_UNORM,
                    BindFlags: both as u32,
                    ..Default::default()
                })?;
                Between {
                    width,
                    to: target(card, &picture)?,
                    from: source(card, &picture)?,
                }
            }
        };
        Ok(self.between.insert(between))
    }
}

/// A picture to paint into.
fn target(card: &Card, picture: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView> {
    let mut view = None;
    // SAFETY: a picture of this card, and a live variable.
    unsafe {
        card.device
            .CreateRenderTargetView(picture, None, Some(&mut view))
    }?;
    made(view)
}

/// A picture to look at.
fn source(card: &Card, picture: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
    let mut view = None;
    // SAFETY: as above.
    unsafe {
        card.device
            .CreateShaderResourceView(picture, None, Some(&mut view))
    }?;
    made(view)
}

/// The weights of a direction, and where the graphics card finds them.
struct Way {
    weights: Weights,
    view: ID3D11ShaderResourceView,
}

impl Way {
    fn new(card: &Card, from: u32, to: u32) -> Result<Self> {
        let weights = Weights::new(from, to);
        let room = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(weights.all.as_slice()) as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let content = D3D11_SUBRESOURCE_DATA {
            pSysMem: weights.all.as_ptr().cast(),
            ..Default::default()
        };
        let look = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_FLOAT,
            ViewDimension: D3D_SRV_DIMENSION_BUFFER,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D11_BUFFER_SRV {
                    Anonymous1: D3D11_BUFFER_SRV_0 { FirstElement: 0 },
                    Anonymous2: D3D11_BUFFER_SRV_1 {
                        NumElements: weights.all.len() as u32,
                    },
                },
            },
        };
        let (mut buffer, mut view) = (None, None);
        // SAFETY: complete descriptions, a content of the size that is said, and live
        // variables.
        unsafe {
            let device = &card.device;
            device.CreateBuffer(&room, Some(&content), Some(&mut buffer))?;
            let buffer: ID3D11Buffer = made(buffer)?;
            device.CreateShaderResourceView(&buffer, Some(&look), Some(&mut view))?;
        }
        Ok(Self {
            weights,
            view: made(view)?,
        })
    }

    fn about(&self, across: bool, below: u32, above: u32) -> About {
        let ratio = self.weights.ratio();
        About {
            count: self.weights.count as i32,
            across: across.into(),
            last: self.weights.from as i32 - 1,
            below: below as i32,
            above: above as i32,
            ratio,
            near_by: near_by(ratio),
            unused: 0.0,
        }
    }
}

/// Makes pictures of one size as large as another.
pub struct Fit {
    across: Way,
    down: Way,
}

impl Fit {
    pub fn new(card: &Card, from: (u32, u32), to: (u32, u32)) -> Result<Self> {
        Ok(Self {
            across: Way::new(card, from.0, to.0)?,
            down: Way::new(card, from.1, to.1)?,
        })
    }

    /// Whether it is for these two sizes.
    pub fn is_for(&self, from: (u32, u32), to: (u32, u32)) -> bool {
        let (across, down) = (&self.across.weights, &self.down.weights);
        (across.from, down.from, across.to, down.to) == (from.0, from.1, to.0, to.1)
    }

    /// Paints the upper left part of `picture` into `to`, which it fills.
    pub fn paint(
        &self,
        card: &Card,
        picture: &ID3D11Texture2D,
        to: &ID3D11Texture2D,
    ) -> Result<()> {
        let (picture, to) = (source(card, picture)?, target(card, to)?);
        let mut shared = card.scaler.lock().unwrap_or_else(PoisonError::into_inner);
        let scaler = match &mut *shared {
            Some(scaler) => scaler,
            none => none.insert(Scaler::new(card)?),
        };
        let (width, height) = (self.across.weights.to, self.down.weights.to);
        scaler.between(card, width)?;
        let Some(between) = &scaler.between else {
            return Err(Error::empty());
        };
        let _alone = Alone::on(card)?;
        let context = &card.context;
        let pass = |way: &Way, about: About, from: &_, to: &_, (y, rows): (u32, u32)| {
            let from = [Some(Clone::clone(from)), Some(way.view.clone())];
            let view = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: y as f32,
                Width: width as f32,
                Height: rows as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            // SAFETY: live objects of this card, and what it is told is as large as the
            // buffer for that. The picture that was painted last is no longer a target
            // before it is looked at.
            unsafe {
                let what = (&raw const about).cast::<c_void>();
                context.UpdateSubresource(&scaler.about, 0, None, what, 0, 0);
                context.PSSetShaderResources(0, Some(&[None, None]));
                context.OMSetRenderTargets(Some(&[Some(Clone::clone(to))]), None);
                context.PSSetShaderResources(0, Some(&from));
                context.RSSetViewports(Some(&[view]));
                context.Draw(3, 0);
            }
        };
        // SAFETY: as above. Whatever others have set before does not matter after this, and
        // nothing of ours stays.
        unsafe {
            context.ClearState();
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&scaler.everything, None);
            context.PSSetShader(&scaler.pixel, None);
            context.PSSetConstantBuffers(0, Some(&[Some(scaler.about.clone())]));
        }
        let rows = self.down.weights.makes(BAND);
        for top in (0..height).step_by(rows as usize) {
            let band = top..height.min(top + rows);
            let old = self.down.weights.needs(band.clone());
            let high = (old.end - old.start).min(BAND);
            let about = self.across.about(true, old.start, 0);
            pass(&self.across, about, &picture, &between.to, (0, high));
            let about = self.down.about(false, 0, old.start);
            pass(&self.down, about, &between.from, &to, (top, band.end - top));
        }
        // SAFETY: as above.
        unsafe { context.ClearState() };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    use super::*;

    /// Larger and smaller, by much and by little, as the two PCs have it.
    const SIZES: [(u32, u32); 7] = [
        (1797, 1366),
        (1360, 1789),
        (1000, 999),
        (500, 501),
        (2560, 640),
        (64, 300),
        (3, 2),
    ];

    #[test]
    fn nothing_gets_lost_and_nothing_is_added() {
        for (from, to) in SIZES {
            let weights = Weights::new(from, to);
            assert_eq!(weights.all.len(), to as usize * (weights.count + 1));
            for new in weights.all.chunks_exact(weights.count + 1) {
                let sum: f32 = new[1..].iter().sum();
                assert!((sum - 1.0).abs() < 1e-5, "{from} to {to}: {sum}");
            }
        }
    }

    /// What is on the left of the old picture is as far on the left of the new one, and
    /// those that count most lie where the new pixel is.
    #[test]
    fn everything_stays_in_its_place() {
        for (from, to) in SIZES {
            let weights = Weights::new(from, to);
            for (new, row) in weights.all.chunks_exact(weights.count + 1).enumerate() {
                let places = (0..weights.count).map(|n| f64::from(row[0]) + n as f64 + 0.5);
                let middle: f64 = places
                    .zip(&row[1..])
                    .map(|(at, w)| at * f64::from(*w))
                    .sum();
                let wanted = (new as f64 + 0.5) * f64::from(from) / f64::from(to);
                assert!(
                    (middle - wanted).abs() < 0.13,
                    "{from} to {to}: {middle}, not {wanted}"
                );
            }
        }
    }

    #[test]
    fn a_band_has_all_that_its_pixels_need() {
        for (from, to) in SIZES {
            let weights = Weights::new(from, to);
            let rows = weights.makes(BAND);
            for top in (0..to).step_by(rows as usize) {
                let old = weights.needs(top..to.min(top + rows));
                assert!(old.end - old.start <= BAND, "{from} to {to}: {old:?}");
                assert!(old.end <= from);
            }
        }
    }

    /// The same as the graphics card, slowly.
    fn by_hand(picture: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<f32> {
        let one_way = |old: &[f32], (w, h): (usize, usize), weights: &Weights| {
            // Turned around, so that twice makes it right again.
            let mut new = vec![0f32; weights.to as usize * h * 3];
            let ratio = f64::from(weights.from) / f64::from(weights.to);
            for (x, row) in weights.all.chunks_exact(weights.count + 1).enumerate() {
                let middle = (x as f64 + 0.5) * ratio - 0.5;
                for y in 0..h {
                    for c in 0..3 {
                        let (mut sum, mut low, mut high) = (0f32, 1f32, 0f32);
                        for (n, share) in row[1..].iter().enumerate() {
                            let place = f64::from(row[0]) + n as f64;
                            let at = (place as i64).clamp(0, w as i64 - 1) as usize;
                            let color = old[(y * w + at) * 3 + c];
                            sum += color * share;
                            if (place - middle).abs() <= near_by(ratio as f32).into() {
                                (low, high) = (low.min(color), high.max(color));
                            }
                        }
                        new[(x * h + y) * 3 + c] = sum.clamp(low, high);
                    }
                }
            }
            new
        };
        let (w, h) = (from.0 as usize, from.1 as usize);
        let pixels = picture.as_chunks::<4>().0.iter();
        let old: Vec<f32> = pixels
            .flat_map(|p| [p[0], p[1], p[2]].map(|c| f32::from(c) / 255.0))
            .collect();
        let across = one_way(&old, (w, h), &Weights::new(from.0, to.0));
        one_way(&across, (h, to.0 as usize), &Weights::new(from.1, to.1))
    }

    /// Letters are black on white, thin and thick, close to each other.
    fn text_like((w, h): (u32, u32)) -> Vec<u8> {
        let pixel = |(x, y): (u32, u32)| {
            let ink = (x * 7 + y * y * 3) % 11 < 4 && (x / 9 + y / 13) % 3 != 0;
            let color = ((x * 5) as u8, (y * 3) as u8);
            if ink {
                [20, 30, 25, 0]
            } else {
                [255, 200 | color.0, 180 | color.1, 0]
            }
        };
        let places = (0..h).flat_map(|y| (0..w).map(move |x| (x, y)));
        places.flat_map(pixel).collect()
    }

    /// The graphics card does what the numbers say, also beyond one band, and with a part
    /// of a larger texture.
    #[test]
    fn the_card_does_as_it_is_told() {
        let card = Card::get().unwrap();
        for (from, to) in [
            ((300, 700), (228, 532)),
            ((221, 340), (290, 447)),
            ((90, 40), (31, 7)),
        ] {
            let picture = text_like(from);
            let larger = card
                .texture(
                    (from.0 + 10, from.1 + 6),
                    D3D11_USAGE_DEFAULT,
                    D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    0,
                )
                .unwrap();
            let both = D3D11_BIND_RENDER_TARGET.0 as u32;
            let painted = card.texture(to, D3D11_USAGE_DEFAULT, both, 0).unwrap();
            let staging = card
                .make(D3D11_TEXTURE2D_DESC {
                    Width: to.0,
                    Height: to.1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                })
                .unwrap();
            let part = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: from.0,
                bottom: from.1,
                back: 1,
            };
            // SAFETY: a part of the texture, with rows as long as said.
            unsafe {
                card.context.UpdateSubresource(
                    &larger,
                    0,
                    Some(&part),
                    picture.as_ptr().cast(),
                    from.0 * 4,
                    0,
                )
            };
            let fit = Fit::new(&card, from, to).unwrap();
            assert!(fit.is_for(from, to) && !fit.is_for(to, from));
            fit.paint(&card, &larger, &painted).unwrap();
            let wanted = by_hand(&picture, from, to);
            let mut seen = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: textures of one size, and what is mapped is read before that ends.
            unsafe {
                card.context.CopyResource(&staging, &painted);
                card.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut seen))
                    .unwrap();
                for y in 0..to.1 as usize {
                    let row = seen.pData.cast::<u8>().add(y * seen.RowPitch as usize);
                    let row = std::slice::from_raw_parts(row, to.0 as usize * 4);
                    for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                        for c in 0..3 {
                            let wanted = wanted[(y * to.0 as usize + x) * 3 + c] * 255.0;
                            let off = (f32::from(pixel[c]) - wanted).abs();
                            assert!(
                                off < 2.0,
                                "{from:?} to {to:?} at {x},{y}: {pixel:?}, not {wanted}"
                            );
                        }
                    }
                }
                card.context.Unmap(&staging, 0);
            }
        }
    }
}
