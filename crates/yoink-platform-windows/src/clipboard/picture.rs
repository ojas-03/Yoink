//! Picture conversion for [`super::WinClipboard`] (ADR 0015): pictures
//! travel as PNG and land as PNG plus a plain bitmap. All pure and
//! memory-safe; the bytes may come from a peer, so every decode is
//! bounded (I8).

use std::borrow::Cow;
use std::io::Cursor;

use image::codecs::bmp::BmpDecoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader, Limits};

/// Most pixels a clipboard picture may have; an 8K screen has 33 million.
pub const MAX_PICTURE_PIXELS: u64 = 64_000_000;

/// Most pixels an image *file* may have to get a bitmap beside the file.
/// A bigger one still pastes as a file; its bitmap would only take
/// hundreds of megabytes of clipboard memory.
pub const MAX_FILE_BITMAP_PIXELS: u64 = 25_000_000;

/// Bytes in a `BITMAPINFOHEADER`.
const INFO_HEADER_BYTES: usize = 40;
/// Bytes in a `BITMAPV4HEADER`, the first with the colour masks inside.
const V4_HEADER_BYTES: usize = 108;
/// The compression value for "see the colour masks".
const BI_BITFIELDS: u32 = 3;

/// A `CF_DIB`/`CF_DIBV5` payload as PNG. `None` when it is not a bitmap
/// we can decode.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let dib = with_repeated_masks(dib);
    let decoder = BmpDecoder::new_without_file_header(Cursor::new(&*dib)).ok()?;
    if !fits(decoder.dimensions(), MAX_PICTURE_PIXELS) {
        return None;
    }
    let picture = DynamicImage::from_decoder(decoder).ok()?;
    // Windows fills in an alpha channel of zeros when it converts between
    // bitmap formats: "all transparent" means "no transparency".
    let picture = match picture {
        DynamicImage::ImageRgba8(rgba) if rgba.pixels().any(|p| p.0[3] != 0) => {
            DynamicImage::ImageRgba8(rgba)
        }
        other => DynamicImage::ImageRgb8(other.into_rgb8()),
    };
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive)
        .write_image(
            picture.as_bytes(),
            picture.width(),
            picture.height(),
            picture.color().into(),
        )
        .ok()?;
    Some(png)
}

/// V4 and V5 headers hold the colour masks themselves. Windows still
/// repeats them behind the header when it converts a bitmap, other
/// programs do not. The decoder expects the repeat, so it is added when
/// the block is too short to contain it.
fn with_repeated_masks(dib: &[u8]) -> Cow<'_, [u8]> {
    let repeated = || {
        let field = |at: usize| Some(u32::from_le_bytes(*dib.get(at..)?.first_chunk()?));
        let header = dib.get(..field(0)? as usize)?;
        if header.len() < V4_HEADER_BYTES || field(16)? != BI_BITFIELDS {
            return None;
        }
        let (width, height) = (field(4)? as i32, field(8)? as i32);
        let bits = u64::from(width.unsigned_abs()) * u64::from(field(12)? >> 16);
        let pixels = (bits.div_ceil(32) * 4).saturating_mul(height.unsigned_abs().into());
        let masks = &header[40..52];
        let whole = pixels.saturating_add((header.len() + masks.len()) as u64);
        ((dib.len() as u64) < whole).then(|| [header, masks, &dib[header.len()..]].concat())
    };
    repeated().map_or(Cow::Borrowed(dib), Cow::Owned)
}

/// Any supported image file's bytes as a `CF_DIB` payload, turned the
/// way its EXIF data says. `None` when it cannot be decoded or has more
/// than `max_pixels`.
pub fn image_to_dib(bytes: &[u8], max_pixels: u64) -> Option<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    // 16 bytes per pixel is the widest layout a decoder may use.
    limits.max_alloc = Some(max_pixels.saturating_mul(16));
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    if !fits(decoder.dimensions(), max_pixels) {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(orientation);
    Some(to_dib(&picture))
}

/// Whether `bytes` start like a PNG file.
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// Whether a picture of this size is neither empty nor over `max_pixels`.
fn fits((width, height): (u32, u32), max_pixels: u64) -> bool {
    (1..=max_pixels).contains(&(u64::from(width) * u64::from(height)))
}

/// `picture` as a bottom-up 24-bit bitmap, the layout every app reads.
/// Transparent parts become white, as they would on paper; apps that
/// understand transparency take the PNG.
fn to_dib(picture: &DynamicImage) -> Vec<u8> {
    let rgba = picture.to_rgba8();
    let (width, height) = rgba.dimensions();
    let stride = (width as usize * 3).next_multiple_of(4);
    let size = stride * height as usize;
    let mut dib = Vec::with_capacity(INFO_HEADER_BYTES + size);
    dib.extend_from_slice(&(INFO_HEADER_BYTES as u32).to_le_bytes());
    dib.extend_from_slice(&(width as i32).to_le_bytes());
    dib.extend_from_slice(&(height as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&24u16.to_le_bytes()); // bits per pixel
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&(size as u32).to_le_bytes());
    dib.extend_from_slice(&[0; 16]); // resolution and palette: unset
    for row in rgba.as_raw().chunks_exact(width as usize * 4).rev() {
        let start = dib.len();
        for &[r, g, b, a] in row.as_chunks::<4>().0 {
            let on_white = |c: u8| {
                let (c, a) = (u32::from(c), u32::from(a));
                ((c * a + 255 * (255 - a) + 127) / 255) as u8
            };
            dib.extend_from_slice(&[on_white(b), on_white(g), on_white(r)]);
        }
        dib.resize(start + stride, 0);
    }
    dib
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use image::{ImageFormat, Rgb, RgbImage, RgbaImage};

    use super::*;

    /// A 3x2 picture whose six pixels all differ, so a flipped, mirrored
    /// or channel-swapped conversion cannot pass.
    fn sample() -> RgbImage {
        RgbImage::from_fn(3, 2, |x, y| {
            Rgb([10 + x as u8 * 40, 200 - y as u8 * 90, x as u8 * 7 + 3])
        })
    }

    fn encode(picture: DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        picture.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    /// A DIB header; rows are bottom-up unless `height` is negative.
    fn header(size: u32, width: i32, height: i32, bpp: u16, compression: u32) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(&width.to_le_bytes());
        h.extend_from_slice(&height.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&bpp.to_le_bytes());
        h.extend_from_slice(&compression.to_le_bytes());
        h.resize(size as usize, 0);
        h
    }

    /// [`sample`]'s rows in the given order as 32-bit pixels with the
    /// unused byte zero.
    fn bgrx(rows: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        for &y in rows {
            for x in 0..3 {
                let Rgb([r, g, b]) = *sample().get_pixel(x, y);
                out.extend_from_slice(&[b, g, r, 0]);
            }
        }
        out
    }

    #[test]
    fn png_to_dib_and_back_keeps_every_pixel() {
        let png = encode(sample().into(), ImageFormat::Png);
        let dib = image_to_dib(&png, 100).unwrap();
        // 3 pixels of 3 bytes pad to 12 bytes a row.
        assert_eq!(dib.len(), 40 + 12 * 2);
        let back = image::load_from_memory(&dib_to_png(&dib).unwrap()).unwrap();
        assert_eq!(back.into_rgb8(), sample());
    }

    /// The shapes real programs put on the clipboard: plain 32-bit, the
    /// Snipping Tool's `BI_BITFIELDS`, and top-down rows.
    #[test]
    fn dibs_from_real_programs_decode_opaque() {
        let mut plain = header(40, 3, 2, 32, 0);
        plain.extend(bgrx(&[1, 0]));
        let mut fields = header(40, 3, 2, 32, 3);
        for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF] {
            fields.extend_from_slice(&mask.to_le_bytes());
        }
        fields.extend(bgrx(&[1, 0]));
        let mut top_down = header(40, 3, -2, 32, 0);
        top_down.extend(bgrx(&[0, 1]));
        for (name, dib) in [("plain", plain), ("fields", fields), ("top-down", top_down)] {
            let png = dib_to_png(&dib).unwrap_or_else(|| panic!("{name} did not decode"));
            let picture = image::load_from_memory(&png).unwrap();
            assert!(!picture.color().has_alpha(), "{name}");
            assert_eq!(picture.into_rgb8(), sample(), "{name}");
        }
    }

    /// A V5 bitmap keeps real transparency, but an alpha channel of
    /// zeros — what Windows fills in — means opaque. Both layouts seen in
    /// the wild decode alike.
    #[test]
    fn v5_alpha_is_kept_only_when_it_says_something() {
        for repeat_masks in [true, false] {
            let v5 = |alphas: [u8; 2]| {
                let mut dib = header(124, 2, 1, 32, BI_BITFIELDS);
                for (at, mask) in [
                    (40, 0x00FF_0000u32),
                    (44, 0xFF00),
                    (48, 0xFF),
                    (52, 0xFF00_0000),
                ] {
                    dib[at..at + 4].copy_from_slice(&mask.to_le_bytes());
                }
                if repeat_masks {
                    dib.extend_from_within(40..52);
                }
                dib.extend_from_slice(&[1, 2, 3, alphas[0], 4, 5, 6, alphas[1]]);
                image::load_from_memory(&dib_to_png(&dib).unwrap()).unwrap()
            };
            let see_through = v5([0, 128]).into_rgba8().into_raw();
            assert_eq!(see_through, [3, 2, 1, 0, 6, 5, 4, 128]);
            let opaque = v5([0, 0]);
            assert!(!opaque.color().has_alpha());
            assert_eq!(opaque.into_rgb8().into_raw(), [3, 2, 1, 6, 5, 4]);
        }
    }

    #[test]
    fn transparent_pixels_land_on_white() {
        let picture = RgbaImage::from_raw(2, 1, vec![0, 0, 0, 0, 200, 0, 0, 128]).unwrap();
        let dib = to_dib(&picture.into());
        assert_eq!(&dib[40..46], &[255, 255, 255, 127, 127, 227]);
    }

    /// Phone photos are stored sideways with a note saying so.
    #[test]
    fn exif_orientation_is_applied() {
        let mut jpeg = encode(RgbImage::new(16, 8).into(), ImageFormat::Jpeg);
        // An APP1 segment right after the start marker: big-endian EXIF
        // with one entry, Orientation (0x0112) = 6, "rotate 90 degrees".
        let mut exif = b"\xFF\xE1\x00\x22Exif\0\0MM\0\x2A\0\0\0\x08\0\x01".to_vec();
        exif.extend_from_slice(b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0");
        jpeg.splice(2..2, exif);
        let dib = image_to_dib(&jpeg, 1_000).unwrap();
        let side = |at: usize| i32::from_le_bytes(dib[at..at + 4].try_into().unwrap());
        assert_eq!((side(4), side(8)), (8, 16));
    }

    #[test]
    fn oversized_and_broken_input_is_refused() {
        let png = encode(sample().into(), ImageFormat::Png);
        assert!(is_png(&png));
        assert_eq!(image_to_dib(&png, 5), None, "6 pixels over a limit of 5");
        assert_eq!(image_to_dib(&png[..png.len() / 2], 100), None);
        assert_eq!(image_to_dib(b"not an image", 100), None);
        // A tiny bitmap that claims to be enormous.
        assert_eq!(dib_to_png(&header(40, 60_000, 60_000, 32, 0)), None);
        assert_eq!(dib_to_png(&header(40, 0, 0, 32, 0)), None);
        assert_eq!(dib_to_png(&[]), None);
    }
}
