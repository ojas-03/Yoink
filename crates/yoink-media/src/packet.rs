//! What a packet holds: tiles, or a part of a film.

use crate::{BadPacket, MAX_PIXELS};

/// The last byte of a packet says which of the two it is.
const TILES: u8 = 0;
const FILM: u8 = 1;
/// What comes before that for a film: width, height, and whether it begins.
const TRAILER: usize = 9;

/// A part of a film, H.264 with start codes: one picture. The pictures of a film
/// are even in width and height, so a column or a row may be too much.
#[derive(Clone, PartialEq, Eq)]
pub struct FilmPart {
    /// Pixels in a row of the picture.
    pub width: u32,
    /// Its rows.
    pub height: u32,
    /// The film begins with it: it needs nothing before.
    pub anew: bool,
    /// What the encoder gave.
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for FilmPart {
    /// Not what is to be seen (invariant I6).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { width, height, .. } = self;
        write!(f, "FilmPart({width}x{height}, anew: {}, ", self.anew)?;
        write!(f, "{} bytes)", self.bytes.len())
    }
}

/// What a packet holds.
#[derive(Debug, PartialEq, Eq)]
pub enum Packet<'a> {
    /// Tiles, for a [`TileDecoder`](crate::TileDecoder).
    Tiles(&'a [u8]),
    /// A part of a film.
    Film(FilmPart),
}

impl Packet<'_> {
    /// Makes a packet of what a [`TileEncoder`](crate::TileEncoder) gave.
    pub fn of_tiles(mut tiles: Vec<u8>) -> Vec<u8> {
        tiles.push(TILES);
        tiles
    }

    /// Makes a packet of a part of a film.
    pub fn of_film(part: FilmPart) -> Vec<u8> {
        let mut packet = part.bytes;
        packet.extend(part.width.to_le_bytes());
        packet.extend(part.height.to_le_bytes());
        packet.extend([part.anew.into(), FILM]);
        packet
    }
}

impl<'a> Packet<'a> {
    /// Looks at what has arrived.
    pub fn read(packet: &'a [u8]) -> Result<Self, BadPacket> {
        let (kind, rest) = packet.split_last().ok_or(BadPacket::Malformed)?;
        match *kind {
            TILES => return Ok(Self::Tiles(rest)),
            FILM => {}
            _ => return Err(BadPacket::Malformed),
        }
        let (bytes, trailer) = rest
            .split_last_chunk::<TRAILER>()
            .ok_or(BadPacket::Malformed)?;
        let word = |n: usize| u32::from_le_bytes([0, 1, 2, 3].map(|k| trailer[n * 4 + k]));
        let (width, height) = (word(0), word(1));
        let pixels = width.checked_mul(height);
        let fits = pixels.is_some_and(|n| (1..=MAX_PIXELS).contains(&n));
        if !fits || trailer[TRAILER - 1] > 1 || bytes.is_empty() {
            return Err(BadPacket::Malformed);
        }
        Ok(Self::Film(FilmPart {
            width,
            height,
            anew: trailer[TRAILER - 1] == 1,
            bytes: bytes.to_vec(),
        }))
    }
}
