//! The colors a terminal grid is drawn in: the 16 ANSI colors, the xterm
//! 256-color cube and gray ramp, and the default foreground and background.

use deck_protocol::Rgb;

pub(crate) const FOREGROUND: Rgb = Rgb::new(0xd4, 0xd4, 0xd4);
pub(crate) const BACKGROUND: Rgb = Rgb::new(0x1e, 0x1e, 0x1e);

const ANSI: [Rgb; 16] = [
    Rgb::new(0x1e, 0x1e, 0x1e),
    Rgb::new(0xcd, 0x31, 0x31),
    Rgb::new(0x0d, 0xbc, 0x79),
    Rgb::new(0xe5, 0xe5, 0x10),
    Rgb::new(0x24, 0x72, 0xc8),
    Rgb::new(0xbc, 0x3f, 0xbc),
    Rgb::new(0x11, 0xa8, 0xcd),
    Rgb::new(0xe5, 0xe5, 0xe5),
    Rgb::new(0x66, 0x66, 0x66),
    Rgb::new(0xf1, 0x4c, 0x4c),
    Rgb::new(0x23, 0xd1, 0x8b),
    Rgb::new(0xf5, 0xf5, 0x43),
    Rgb::new(0x3b, 0x8e, 0xea),
    Rgb::new(0xd6, 0x70, 0xd6),
    Rgb::new(0x29, 0xb8, 0xdb),
    Rgb::new(0xff, 0xff, 0xff),
];

/// The color at an index of the 256-color palette.
pub(crate) fn indexed(index: u8) -> Rgb {
    match index {
        0..=15 => ANSI[usize::from(index)],
        16..=231 => {
            // The 6x6x6 cube, with xterm's channel levels.
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let offset = index - 16;
            Rgb::new(
                LEVELS[usize::from(offset / 36)],
                LEVELS[usize::from(offset / 6 % 6)],
                LEVELS[usize::from(offset % 6)],
            )
        }
        232..=255 => {
            let level = 8 + (index - 232) * 10;
            Rgb::new(level, level, level)
        }
    }
}

/// A color two thirds as bright, for dim text.
pub(crate) fn dim(color: Rgb) -> Rgb {
    let scale = |channel: u8| u8::try_from(u16::from(channel) * 2 / 3).unwrap_or(channel);
    Rgb::new(scale(color.red), scale(color.green), scale(color.blue))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_covers_the_cube_and_gray_ramp_ends() {
        assert_eq!(indexed(16), Rgb::new(0, 0, 0));
        assert_eq!(indexed(231), Rgb::new(255, 255, 255));
        assert_eq!(indexed(196), Rgb::new(255, 0, 0));
        assert_eq!(indexed(232), Rgb::new(8, 8, 8));
        assert_eq!(indexed(255), Rgb::new(238, 238, 238));
    }
}
