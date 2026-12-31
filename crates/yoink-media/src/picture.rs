//! A picture in memory.

use std::fmt;

/// The longest side of a picture.
const MAX_SIDE: u32 = 16_384;
/// The most pixels of a picture: more than a 5K screen has.
pub const MAX_PIXELS: u32 = 1 << 24;
/// No packet of a picture is larger than this. One that cannot be packed grows
/// by a 255th.
pub const MAX_PACKET_BYTES: usize = MAX_PIXELS as usize * 3 / 255 * 256 + (1 << 16);

/// A picture: blue, green, red and a byte that means nothing for each pixel,
/// rows from the top, without gaps.
#[derive(Clone)]
pub struct Picture {
    width: u32,
    height: u32,
    bytes: Vec<u8>,
}

impl Picture {
    /// A black one. `None` for a size that no window has.
    pub fn new(width: u32, height: u32) -> Option<Self> {
        fits(width, height).then(|| Self {
            width,
            height,
            bytes: vec![0; (width * height * 4) as usize],
        })
    }

    /// Pixels in a row.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Rows.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// All rows, one after the other.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The same, to paint into.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Whether both have the same size.
    fn is_as_large_as(&self, other: &Self) -> bool {
        (self.width, self.height) == (other.width, other.height)
    }

    /// Where `width` pixels from `x` on are in row `y`.
    pub(crate) fn part(&self, x: u32, y: u32, width: u32) -> std::ops::Range<usize> {
        let from = ((y * self.width + x) * 4) as usize;
        from..from + (width * 4) as usize
    }
}

/// Whether a window can be this large.
pub(crate) fn fits(width: u32, height: u32) -> bool {
    let side = 1..=MAX_SIDE;
    side.contains(&width) && side.contains(&height) && width * height <= MAX_PIXELS
}

/// Only colours count.
impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        let pixels = |p: &'_ Self| p.bytes.as_chunks::<4>().0.to_vec();
        self.is_as_large_as(other)
            && pixels(self)
                .iter()
                .zip(pixels(other))
                .all(|(a, b)| a[..3] == b[..3])
    }
}

/// What it shows is nobody's business (I6).
impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Picture({}x{})", self.width, self.height)
    }
}
