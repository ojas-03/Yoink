//! Both ends of the exact format together.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use proptest::prelude::*;

use crate::{
    BadPacket, FilmPart, MAX_PIXELS, Packet, Patch, Picture, TILE, Tile, TileDecoder, TileEncoder,
};

/// A picture of one colour.
fn plain(width: u32, height: u32, color: u8) -> Picture {
    let mut picture = Picture::new(width, height).unwrap();
    for pixel in picture.bytes_mut().as_chunks_mut::<4>().0 {
        *pixel = [color, color, color, 255];
    }
    picture
}

fn paint(picture: &mut Picture, (x, y): (u32, u32), color: [u8; 3]) {
    let at = ((y * picture.width() + x) * 4) as usize;
    picture.bytes_mut()[at..at + 3].copy_from_slice(&color);
}

/// What one side of the format says to the other.
struct Link {
    encoder: TileEncoder,
    decoder: TileDecoder,
    /// What is on the screen over there.
    shown: Picture,
}

impl Default for Link {
    fn default() -> Self {
        Self {
            encoder: TileEncoder::default(),
            decoder: TileDecoder::default(),
            shown: Picture::new(1, 1).unwrap(),
        }
    }
}

impl Link {
    /// Takes in a packet and shows it.
    fn take(&mut self, packet: &[u8]) -> Result<Vec<Tile>, BadPacket> {
        let patch = self.decoder.decode(packet)?;
        patch.paint_into(&mut self.shown);
        Ok(patch.tiles().to_vec())
    }

    /// The tiles that have changed over there; `None` when nothing was sent.
    fn send(&mut self, picture: &Picture) -> Option<usize> {
        let packet = self.encoder.encode(picture)?;
        let changed = self.take(&packet).unwrap().len();
        assert_eq!(&self.shown, picture);
        Some(changed)
    }
}

#[test]
fn a_still_picture_sends_nothing() {
    let mut link = Link::default();
    let picture = plain(300, 200, 7);
    assert_eq!(link.send(&picture), Some(5 * 4));
    assert_eq!(link.send(&picture), None);
}

#[test]
fn one_letter_sends_one_tile() {
    let mut link = Link::default();
    let mut picture = plain(1400, 820, 255);
    link.send(&picture).unwrap();
    for x in 0..9 {
        paint(&mut picture, (130 + x, 70), [0, 0, 0]);
    }
    let packet = link.encoder.encode(&picture).unwrap();
    assert!(packet.len() < 400, "{} bytes", packet.len());
    let changed = link.take(&packet).unwrap();
    assert_eq!(changed.len(), 1);
    let tile = &changed[0];
    assert_eq!((tile.x, tile.y), (2 * TILE, TILE));
    assert_eq!((tile.width, tile.height), (TILE, TILE));
    assert_eq!(link.shown, picture);
}

/// The tiles at the right and at the bottom are smaller.
#[test]
fn a_new_size_starts_over() {
    let mut link = Link::default();
    link.send(&plain(65, 64, 1)).unwrap();
    assert_eq!(link.send(&plain(64, 65, 1)), Some(2));
    let packet = link.encoder.encode(&plain(130, 70, 1)).unwrap();
    let changed = link.take(&packet).unwrap();
    let last = changed.last().unwrap();
    assert_eq!((last.x, last.y, last.width, last.height), (128, 64, 2, 6));
}

/// A packet that never arrived leaves a hole, so nothing that builds on it is
/// shown. The next whole picture fills it.
#[test]
fn a_lost_packet_asks_for_a_whole_one() {
    let mut link = Link::default();
    let mut picture = plain(200, 100, 0);
    link.send(&picture).unwrap();
    paint(&mut picture, (0, 0), [1, 2, 3]);
    link.encoder.encode(&picture).unwrap();
    paint(&mut picture, (150, 90), [4, 5, 6]);
    let next = link.encoder.encode(&picture).unwrap();
    assert_eq!(link.take(&next).unwrap_err(), BadPacket::Missing);
    link.encoder.start_over();
    assert_eq!(link.send(&picture), Some(4 * 2));
}

/// The fourth byte of a pixel means nothing.
#[test]
fn only_colours_count() {
    let mut link = Link::default();
    let mut picture = plain(80, 80, 9);
    link.send(&picture).unwrap();
    picture.bytes_mut()[3] = 0;
    picture.bytes_mut()[7] = 0;
    assert_eq!(link.send(&picture), None);
}

#[test]
fn no_picture_is_too_large_or_empty() {
    for (width, height) in [(0, 1), (1, 0), (MAX_PIXELS, 2), (u32::MAX, u32::MAX)] {
        assert!(Picture::new(width, height).is_none(), "{width}x{height}");
    }
    assert!(Picture::new(5120, 2880).is_some());
}

/// Whatever a peer sends: an error, no panic, and no more memory than a
/// picture of the largest size (I8).
#[test]
fn hostile_packets_are_refused() {
    let whole = TileEncoder::default().encode(&plain(200, 130, 3)).unwrap();
    for cut in 0..whole.len() {
        assert!(
            TileDecoder::default().decode(&whole[..cut]).is_err(),
            "{cut}"
        );
    }
    let mut long = whole.clone();
    long.push(0);
    assert!(TileDecoder::default().decode(&long).is_err());
    // A size nobody has.
    let mut huge = whole.clone();
    huge[..8].copy_from_slice(&[255; 8]);
    let refused = TileDecoder::default().decode(&huge).unwrap_err();
    assert_eq!(refused, BadPacket::Malformed);
}

/// A made-up program fills a part of its window: where, how large, with which
/// colour, and whether that is even.
type Step = ((u32, u32), (u32, u32), [u8; 3], bool);

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let (place, size) = ((0u32..300, 0u32..300), (1u32..150, 1u32..150));
    prop::collection::vec((place, size, any::<[u8; 3]>(), any::<bool>()), 1..12)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn what_arrives_is_what_was_sent(width in 1u32..300, height in 1u32..300, steps in steps()) {
        let (mut link, mut picture) = (Link::default(), plain(width, height, 40));
        link.send(&picture);
        for ((left, top), (w, h), color, even) in steps {
            for y in top..(top + h).min(height) {
                for x in left..(left + w).min(width) {
                    let grain = if even { 0 } else { ((x * 31) ^ (y * 17)) as u8 };
                    paint(&mut picture, (x, y), color.map(|c| c ^ grain));
                }
            }
            link.send(&picture);
        }
    }

    #[test]
    fn noise_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..400)) {
        let mut decoder = TileDecoder::default();
        let _ = Packet::read(&bytes);
        let _ = decoder.decode(&bytes);
        // The same behind a header that is right.
        let mut packet = TileEncoder::default().encode(&plain(100, 100, 1)).unwrap();
        let keep = packet.len().min(13);
        packet.truncate(keep);
        packet.extend(bytes);
        let _ = decoder.decode(&packet);
    }
}

#[test]
fn comparing_says_how_much_has_changed() {
    let mut encoder = TileEncoder::default();
    let mut picture = plain(200, 100, 7);
    let all = encoder.compare(&picture);
    assert!(all.is_whole());
    assert_eq!(all.pixels(), 200 * 100);
    // Only packing makes a difference.
    assert!(encoder.compare(&picture).is_whole());
    encoder.pack(&picture, all).unwrap();
    assert_eq!(encoder.compare(&picture).pixels(), 0);
    paint(&mut picture, (0, 0), [1, 2, 3]);
    paint(&mut picture, (199, 99), [1, 2, 3]);
    let some = encoder.compare(&picture);
    assert!(!some.is_whole());
    assert_eq!(some.pixels(), TILE * TILE + (200 - 3 * TILE) * (100 - TILE));
}

/// One pixel, wherever it is, in one colour or in the byte that means nothing: the look of
/// its tile is another one, and that of no other tile.
#[test]
fn every_pixel_counts() {
    let mut encoder = TileEncoder::default();
    let mut picture = plain(131, 67, 200);
    encoder.encode(&picture).unwrap();
    for (n, at) in (0..131 * 67).step_by(37).enumerate() {
        let (x, y) = (at % 131, at / 131);
        picture.bytes_mut()[at as usize * 4 + n % 3] ^= 1;
        let changes = encoder.compare(&picture);
        let area = |side: u32, all: u32| TILE.min(all - side / TILE * TILE);
        assert_eq!(changes.pixels(), area(x, 131) * area(y, 67), "{x},{y}");
        encoder.pack(&picture, changes).unwrap();
    }
}

/// A part of a picture and all of it, without a packet.
#[test]
fn a_patch_paints_what_it_is_of() {
    let (mut shown, mut picture) = (plain(1, 1, 0), plain(150, 90, 30));
    paint(&mut picture, (149, 89), [9, 8, 7]);
    let whole = Patch::whole(&picture);
    assert!(whole.is_whole());
    assert_eq!(whole.size(), (150, 90));
    whole.paint_into(&mut shown);
    assert_eq!(shown, picture);
    paint(&mut picture, (3, 4), [1, 2, 3]);
    paint(&mut picture, (100, 80), [4, 5, 6]);
    let part = Tile {
        x: 2,
        y: 3,
        width: 20,
        height: 5,
    };
    let patch = Patch::of(&picture, &[part]);
    assert!(!patch.is_whole());
    patch.each(|tile, pixels| {
        assert_eq!((tile, pixels.len()), (part, 20 * 5 * 4));
        assert_eq!(pixels[(20 + 1) * 4..][..3], [1, 2, 3]);
    });
    patch.paint_into(&mut shown);
    assert_ne!(shown, picture);
    paint(&mut shown, (100, 80), [4, 5, 6]);
    assert_eq!(shown, picture);
    // What is in it does not get into a log.
    assert_eq!(format!("{patch:?}"), "Patch(1 tiles of 150x90)");
}

#[test]
fn packets_are_told_apart() {
    let tiles = TileEncoder::default().encode(&plain(9, 9, 1)).unwrap();
    let packet = Packet::of_tiles(tiles.clone());
    assert_eq!(Packet::read(&packet), Ok(Packet::Tiles(&tiles)));
    let part = |width, height, bytes: &[u8]| FilmPart {
        width,
        height,
        anew: true,
        bytes: bytes.to_vec(),
    };
    for anew in [true, false] {
        let part = FilmPart {
            anew,
            ..part(1367, 901, b"abc")
        };
        let packet = Packet::of_film(part.clone());
        assert_eq!(Packet::read(&packet), Ok(Packet::Film(part)));
    }
    // Nothing of that can be shown.
    for bad in [
        part(0, 9, b"abc"),
        part(9, 0, b"abc"),
        part(9, 9, b""),
        part(u32::MAX, 2, b"abc"),
    ] {
        let packet = Packet::of_film(bad);
        assert_eq!(Packet::read(&packet), Err(BadPacket::Malformed));
    }
    let mut packet = Packet::of_film(part(9, 9, b"abc"));
    let last = packet.len() - 1;
    packet[last - 1] = 2;
    assert_eq!(Packet::read(&packet), Err(BadPacket::Malformed));
    packet[last] = 2;
    assert_eq!(Packet::read(&packet), Err(BadPacket::Malformed));
    assert_eq!(Packet::read(&[]), Err(BadPacket::Malformed));
    assert_eq!(Packet::read(&[1, 2, 3, 1]), Err(BadPacket::Malformed));
    // What is in it does not get into a log.
    let logged = format!("{:?}", part(9, 9, b"abc"));
    assert_eq!(logged, "FilmPart(9x9, anew: true, 3 bytes)");
}
