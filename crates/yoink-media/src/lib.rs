//! Pictures of windows on their way to another PC: how they are packed there
//! and unpacked here. This is one of the two crates allowed to contain
//! `unsafe` code; every `unsafe` block needs a `// SAFETY:` comment.
#![warn(missing_docs)]

mod packet;
mod picture;
#[cfg(test)]
mod tests;
mod tiles;

pub use packet::{FilmPart, Packet};
pub use picture::{MAX_PACKET_BYTES, MAX_PIXELS, Picture};
pub use tiles::{BadPacket, Changes, Patch, TILE, Tile, TileDecoder, TileEncoder, look};
