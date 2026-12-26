//! The exact format (ADR 0021): only what has changed, but that as it is.
//!
//! A packet is `width`, `height`, `number` (32 bits each, low byte first), a
//! byte that is 1 for a whole picture, one bit for each tile that has changed,
//! and those tiles packed with LZ4. Before that the colours of a tile are put
//! one after the other, each value as the difference to its left neighbour:
//! what windows show is mostly even, and packs far better that way.

use crate::Picture;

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
    /// What the other side has, and the number it came with.
    last: Option<Picture>,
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
        self.pack(picture, &changes)
    }

    /// What the other side does not have yet. That changes nothing.
    pub fn compare(&self, picture: &Picture) -> Changes {
        let last = self.last.as_ref().filter(|p| p.is_as_large_as(picture));
        let same = |tile: Tile| {
            last.is_some_and(|last| {
                tile.rows().all(|y| {
                    let part = picture.part(tile.x, y, tile.width);
                    last.bytes()[part.clone()] == picture.bytes()[part]
                })
            })
        };
        let mut changes = Changes {
            whole: last.is_none(),
            bits: Vec::new(),
            tiles: Vec::new(),
        };
        for (n, tile) in tiles(picture.width(), picture.height()).enumerate() {
            if n % 8 == 0 {
                changes.bits.push(0u8);
            }
            if !same(tile) {
                changes.bits[n / 8] |= 1 << (n % 8);
                changes.tiles.push(tile);
            }
        }
        changes
    }

    /// Packs these changes of `picture`. The other side has it after that;
    /// `None` when it does already.
    pub fn pack(&mut self, picture: &Picture, changes: &Changes) -> Option<Vec<u8>> {
        if changes.tiles.is_empty() {
            return None;
        }
        let (whole, mut flat) = (changes.whole, Vec::new());
        for tile in &changes.tiles {
            flatten(picture, *tile, &mut flat);
        }
        self.number = self.number.wrapping_add(1);
        let mut packet = Vec::new();
        for word in [picture.width(), picture.height(), self.number] {
            packet.extend(word.to_le_bytes());
        }
        packet.push(whole.into());
        packet.extend(&changes.bits);
        packet.extend(lz4_flex::block::compress(&flat));
        match &mut self.last {
            Some(last) if !whole => last.clone_from(picture),
            last => *last = Some(picture.clone()),
        }
        Some(packet)
    }

    /// The next packet is a whole picture.
    pub fn start_over(&mut self) {
        self.last = None;
    }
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

/// The side that shows the window of another PC.
#[derive(Debug, Default)]
pub struct TileDecoder {
    picture: Option<Picture>,
    number: u32,
}

impl TileDecoder {
    /// What the other side shows, as far as it has arrived.
    pub fn picture(&self) -> Option<&Picture> {
        self.picture.as_ref()
    }

    /// Takes in a packet; returns what has changed. After an error the picture
    /// is as it was, or none at all.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<Tile>, BadPacket> {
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
        let here = self.picture.as_ref().map(|p| (p.width(), p.height()));
        if !whole && (here != Some((width, height)) || number != self.number.wrapping_add(1)) {
            return Err(BadPacket::Missing);
        }
        if width
            .checked_mul(height)
            .is_none_or(|n| n > crate::MAX_PIXELS)
        {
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
        if here != Some((width, height)) {
            self.picture = Picture::new(width, height);
        }
        let picture = self.picture.as_mut().ok_or(BadPacket::Malformed)?;
        let mut flat = flat.as_slice();
        for tile in &changed {
            let (own, rest) = flat.split_at(tile.len());
            unflatten(picture, *tile, own);
            flat = rest;
        }
        self.number = number;
        Ok(changed)
    }
}

fn unflatten(picture: &mut Picture, tile: Tile, flat: &[u8]) {
    let mut rows = flat.chunks_exact(tile.width as usize);
    for color in 0..3 {
        for (y, steps) in tile.rows().zip(rows.by_ref()) {
            let part = picture.part(tile.x, y, tile.width);
            let row = picture.bytes_mut()[part].as_chunks_mut::<4>().0;
            let mut left = 0u8;
            for (pixel, step) in row.iter_mut().zip(steps) {
                left = left.wrapping_add(*step);
                pixel[color] = left;
            }
        }
    }
}
