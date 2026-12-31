//! The colours of the windows that Yoink paints itself: the greys of Windows, light or dark
//! as the user has it, and the user's accent colour. All of them as `0xRRGGBB`.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::UI::ViewManagement::{UIColorType, UISettings};

/// So long they stay as they are. Nobody waits for that who changes them in the settings.
const KNOWN: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Look {
    /// The ground of a window, and a bar or a row on it.
    pub ground: u32,
    pub raised: u32,
    /// That with the mouse over it, and pressed.
    pub hot: u32,
    pub held: u32,
    /// What there is to read, and what matters less.
    pub text: u32,
    pub quiet: u32,
    /// What stands out.
    pub accent: u32,
}

impl Look {
    const DARK: Self = Self {
        ground: 0x202020,
        raised: 0x2B2B2B,
        hot: 0x3D3D3D,
        held: 0x4A4A4A,
        text: 0xFFFFFF,
        quiet: 0xB4B4B4,
        accent: 0x4CC2FF,
    };
    const LIGHT: Self = Self {
        ground: 0xF3F3F3,
        raised: 0xFBFBFB,
        hot: 0xE5E5E5,
        held: 0xD6D6D6,
        text: 0x1B1B1B,
        quiet: 0x5A5A5A,
        accent: 0x005FB8,
    };

    /// As the user has it now.
    pub fn now() -> Self {
        Self::both().0
    }

    /// Always dark: for what lies over other windows, half to be seen through.
    pub fn dark() -> Self {
        Self::both().1
    }

    fn both() -> (Self, Self) {
        static LAST: Mutex<Option<(Instant, (Look, Look))>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, both)) = *last
            && at.elapsed() < KNOWN
        {
            return both;
        }
        let light = color_of(UIColorType::Foreground).is_some_and(|text| text & 0xFF < 0x80);
        let with_accent = |usual: Self, light| Self {
            accent: accent_color(light).unwrap_or(usual.accent),
            ..usual
        };
        let dark = with_accent(Self::DARK, false);
        let now = if light {
            with_accent(Self::LIGHT, true)
        } else {
            dark
        };
        *last = Some((Instant::now(), (now, dark)));
        (now, dark)
    }
}

/// So much of the way from `a` to `b`, from 0 to 1.
pub(crate) fn mix(a: u32, b: u32, way: f32) -> u32 {
    let part = |shift: u32| {
        let (a, b) = ((a >> shift & 0xFF) as f32, (b >> shift & 0xFF) as f32);
        ((a + (b - a) * way.clamp(0.0, 1.0)).round() as u32) << shift
    };
    part(16) | part(8) | part(0)
}

/// The accent colour that the user has chosen in Windows' settings, in the shade that
/// programs use on a light or a dark ground. `None` if Windows does not say.
pub fn accent_color(light: bool) -> Option<u32> {
    color_of(if light {
        UIColorType::AccentDark1
    } else {
        UIColorType::AccentLight2
    })
}

fn color_of(what: UIColorType) -> Option<u32> {
    let color = UISettings::new().ok()?.GetColorValue(what).ok()?;
    Some(u32::from_be_bytes([0, color.R, color.G, color.B]))
}
