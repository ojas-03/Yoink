//! The exact format (ADR 0021): only what has changed, but that as it is.
//!
//! A packet is `width`, `height`, `number` (32 bits each, low byte first), a
//! byte that is 1 for a whole picture, one bit for each tile that has changed,
//! and those tiles packed with LZ4. Before that the colours of a tile are put
//! one after the other, each value as the difference to its left neighbour:
//! what windows show is mostly even, and packs far better that way.

use crate::Picture;
use crate::picture::fits;

/// The side of a tile. Those at the right and at the bottom may be smaller.
pub const TILE: u32 = 64;
/// Bytes before the bits.
const HEADER: usize = 13;
/// LZ4 makes nothing smaller than this part of it.
const LZ4_BEST: usize = 255;

/// A part of a picture that has changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tile {
    /// Its left edge.
    pub x: u32,
    /// Its upper edge.
    pub y: u32,
    /// Pixels in a row.
    pub width: u32,
    /// Rows.
    pub height: u32,
}

impl Tile {
    fn rows(self) -> std::ops::Range<u32> {
        self.y..self.y + self.height
    }

    /// Its size before it is packed.
    fn len(self) -> usize {
        (self.width * self.height * 3) as usize
    }
}

/// The tiles of a picture, row by row.
fn tiles(width: u32, height: u32) -> impl Iterator<Item = Tile> {
    let columns = move |y| (0..width).step_by(TILE as usize).map(move |x| (x, y));
    let places = (0..height).step_by(TILE as usize).flat_map(columns);
    places.map(move |(x, y)| Tile {
        x,
        y,
        width: TILE.min(width - x),
        height: TILE.min(height - y),
    })
}

/// Why a packet is of no use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BadPacket {
    /// It builds on one that has not arrived. A whole picture helps.
    #[error("a packet before it is missing")]
    Missing,
    /// It is not in this format.
    #[error("not in the format of a picture")]
    Malformed,
}

/// The side that shows a window to others.
#[derive(Debug, Default)]
pub struct TileEncoder {
    /// What the other side has: the size of the picture, and a number for the look of
    /// each tile. The picture itself would be several megabytes.
    last: Option<((u32, u32), Vec<u64>)>,
    /// The number of the last packet.
    number: u32,
}

/// What the other side does not have yet of a picture.
#[derive(Debug)]
pub struct Changes {
    /// It has nothing at all, or a picture of another size.
    whole: bool,
    /// One for each tile.
    bits: Vec<u8>,
    tiles: Vec<Tile>,
    /// How all of them look now.
    looks: Vec<u64>,
}

impl Changes {
    /// Whether all of it is needed, no matter what has changed.
    pub fn is_whole(&self) -> bool {
        self.whole
    }

    /// The pixels in all tiles that have changed.
    pub fn pixels(&self) -> u32 {
        self.tiles.iter().map(|tile| tile.width * tile.height).sum()
    }
}

impl TileEncoder {
    /// What the other side needs to have this picture too; `None` when it does.
    pub fn encode(&mut self, picture: &Picture) -> Option<Vec<u8>> {
        let changes = self.compare(picture);
        self.pack(picture, changes)
    }

    /// What the other side does not have yet. That changes nothing.
    pub fn compare(&self, picture: &Picture) -> Changes {
        let size = (picture.width(), picture.height());
        let last = self.last.as_ref();
        let last = last.and_then(|(before, looks)| (*before == size).then_some(looks));
        let mut changes = Changes {
            whole: last.is_none(),
            bits: Vec::new(),
            tiles: Vec::new(),
            looks: Vec::with_capacity(last.map_or(0, Vec::len)),
        };
        for (n, tile) in tiles(size.0, size.1).enumerate() {
            if n % 8 == 0 {
                changes.bits.push(0u8);
            }
            let rows = tile.rows().map(|y| picture.part(tile.x, y, tile.width));
            let look = look(rows.map(|row| &picture.bytes()[row]));
            changes.looks.push(look);
            if last.is_none_or(|last| last[n] != look) {
                changes.bits[n / 8] |= 1 << (n % 8);
                changes.tiles.push(tile);
            }
        }
        changes
    }

    /// Packs these changes of `picture`. The other side has it after that;
    /// `None` when it does already.
    pub fn pack(&mut self, picture: &Picture, changes: Changes) -> Option<Vec<u8>> {
        if changes.tiles.is_empty() {
            return None;
        }
        self.number = self.number.wrapping_add(1);
        let size = (picture.width(), picture.height());
        let mut flat = Vec::with_capacity(changes.tiles.iter().map(|tile| tile.len()).sum());
        for tile in &changes.tiles {
            flatten(picture, *tile, &mut flat);
        }
        let mut packet = Vec::new();
        for word in [size.0, size.1, self.number] {
            packet.extend(word.to_le_bytes());
        }
        packet.push(changes.whole.into());
        packet.extend(&changes.bits);
        packet.extend(lz4_flex::block::compress(&flat));
        self.last = Some((size, changes.looks));
        Some(packet)
    }

    /// The next packet is a whole picture.
    pub fn start_over(&mut self) {
        self.last = None;
    }
}

/// A number for how rows of pixels look. Others have the same one about once in 2^64
/// times. The fourth byte of a pixel does not count.
pub fn look<'a>(rows: impl Iterator<Item = &'a [u8]>) -> u64 {
    // Any odd numbers do; these are well tried (wyhash).
    const A: u64 = 0xa076_1d64_78bd_642f;
    const B: u64 = 0xe703_7ed1_a0b4_28db;
    const COLORS: u64 = 0x00ff_ffff_00ff_ffff;
    let mix = |a: u64, b: u64| {
        let wide = u128::from(a) * u128::from(b);
        wide as u64 ^ (wide >> 64) as u64
    };
    let mut sum = A;
    let mut take = |part: &[u8; 16]| {
        let both = u128::from_le_bytes(*part);
        let (one, two) = (both as u64 & COLORS, (both >> 64) as u64 & COLORS);
        sum = mix(one ^ B, two ^ sum);
    };
    for row in rows {
        let (parts, rest) = row.as_chunks::<16>();
        parts.iter().for_each(&mut take);
        if !rest.is_empty() {
            let mut last = [0; 16];
            last[..rest.len()].copy_from_slice(rest);
            take(&last);
        }
    }
    mix(sum ^ B, A)
}

fn flatten(picture: &Picture, tile: Tile, flat: &mut Vec<u8>) {
    for color in 0..3 {
        for y in tile.rows() {
            let row = &picture.bytes()[picture.part(tile.x, y, tile.width)];
            let mut left = 0u8;
            flat.extend(row.as_chunks::<4>().0.iter().map(|pixel| {
                let step = pixel[color].wrapping_sub(left);
                left = pixel[color];
                step
            }));
        }
    }
}

/// What has arrived of a picture: the tiles that are new.
#[derive(Clone, PartialEq, Eq)]
pub struct Patch {
    width: u32,
    height: u32,
    whole: bool,
    tiles: Vec<Tile>,
    /// Their colours one after the other, as they are packed.
    flat: Vec<u8>,
}

impl Patch {
    /// These tiles of a picture.
    pub fn of(picture: &Picture, tiles: &[Tile]) -> Self {
        let mut flat = Vec::new();
        for tile in tiles {
            flatten(picture, *tile, &mut flat);
        }
        Self {
            width: picture.width(),
            height: picture.height(),
            whole: false,
            tiles: tiles.to_vec(),
            flat,
        }
    }

    /// All of a picture.
    pub fn whole(picture: &Picture) -> Self {
        let all: Vec<Tile> = tiles(picture.width(), picture.height()).collect();
        Self {
            whole: true,
            ..Self::of(picture, &all)
        }
    }

    /// The width and height of the picture.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Whether it needs nothing before it.
    pub fn is_whole(&self) -> bool {
        self.whole
    }

    /// The tiles that are new.
    pub fn tiles(&self) -> &[Tile] {
        &self.tiles
    }

    /// Gives each of them with its pixels: blue, green, red and a byte that means
    /// nothing, row by row without gaps.
    pub fn each(&self, mut give: impl FnMut(Tile, &[u8])) {
        let (mut flat, mut pixels) = (self.flat.as_slice(), Vec::new());
        for tile in &self.tiles {
            let own;
            (own, flat) = flat.split_at(tile.len());
            pixels.resize((tile.width * tile.height * 4) as usize, 0);
            unflatten(&mut pixels, tile.width as usize, own);
            give(*tile, &pixels);
        }
    }

    /// Paints it into `picture`, which gets the size of a whole one.
    pub fn paint_into(&self, picture: &mut Picture) {
        if self.whole
            && let Some(new) = Picture::new(self.width, self.height)
        {
            *picture = new;
        }
        self.each(|tile, pixels| {
            let rows = pixels.chunks_exact(tile.width as usize * 4);
            for (y, row) in tile.rows().zip(rows) {
                let part = picture.part(tile.x, y, tile.width);
                picture.bytes_mut()[part].copy_from_slice(row);
            }
        });
    }
}

/// What it shows is nobody's business (I6).
impl std::fmt::Debug for Patch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { width, height, .. } = self;
        write!(f, "Patch({} tiles of {width}x{height})", self.tiles.len())
    }
}

/// The side that shows the window of another PC. What has arrived is not kept here.
#[derive(Debug, Default)]
pub struct TileDecoder {
    /// The size of the last picture, and the number of its packet.
    last: Option<((u32, u32), u32)>,
}

impl TileDecoder {
    /// Takes in a packet; returns what is new. After an error it is as if that packet had
    /// not been there.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Patch, BadPacket> {
        let (head, rest) = packet
            .split_first_chunk::<HEADER>()
            .ok_or(BadPacket::Malformed)?;
        let word = |n: usize| u32::from_le_bytes([0, 1, 2, 3].map(|k| head[n * 4 + k]));
        let (width, height, number) = (word(0), word(1), word(2));
        let whole = match head[HEADER - 1] {
            0 => false,
            1 => true,
            _ => return Err(BadPacket::Malformed),
        };
        let expected = self.last.map(|(size, last)| (size, last.wrapping_add(1)));
        if !whole && expected != Some(((width, height), number)) {
            return Err(BadPacket::Missing);
        }
        if !fits(width, height) {
            return Err(BadPacket::Malformed);
        }
        let count = width.div_ceil(TILE) as usize * height.div_ceil(TILE) as usize;
        let (bits, packed) = rest
            .split_at_checked(count.div_ceil(8))
            .ok_or(BadPacket::Malformed)?;
        let is_set = |n: usize| bits[n / 8] >> (n % 8) & 1 == 1;
        if (count..bits.len() * 8).any(is_set) || whole && !(0..count).all(is_set) {
            return Err(BadPacket::Malformed);
        }
        let all = tiles(width, height).enumerate();
        let changed: Vec<Tile> = all.filter(|(n, _)| is_set(*n)).map(|(_, t)| t).collect();
        let len = changed.iter().map(|tile| tile.len()).sum();
        if packed.len().saturating_mul(LZ4_BEST) < len {
            return Err(BadPacket::Malformed);
        }
        let mut flat = vec![0; len];
        if lz4_flex::block::decompress_into(packed, &mut flat).ok() != Some(len) {
            return Err(BadPacket::Malformed);
        }
        self.last = Some(((width, height), number));
        Ok(Patch {
            width,
            height,
            whole,
            tiles: changed,
            flat,
        })
    }
}

/// The pixels of a tile that is `width` wide, from its colours.
fn unflatten(pixels: &mut [u8], width: usize, flat: &[u8]) {
    let mut rows = flat.chunks_exact(width);
    for color in 0..3 {
        for (row, steps) in pixels.chunks_exact_mut(width * 4).zip(rows.by_ref()) {
            let mut left = 0u8;
            for (pixel, step) in row.as_chunks_mut::<4>().0.iter_mut().zip(steps) {
                left = left.wrapping_add(*step);
                pixel[color] = left;
            }
        }
    }
}
