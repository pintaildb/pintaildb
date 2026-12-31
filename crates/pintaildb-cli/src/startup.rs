//! What the shell shows when it starts at a prompt: the bird, the version and a hint.

use crate::highlight::{PrintColor, PrintIntensity, RESET_TERMINAL_CODE, terminal_code};

/// `StartupText` (`.startup_text`): how much of it is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupText {
    None,
    Version,
    All,
}

impl StartupText {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::None),
            "version" => Some(Self::Version),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// A pintail drake on the water, one character per pixel ([`pixel_color`]).
const BIRD: &str = include_str!("startup_bird.txt");

/// The columns the bird takes.
pub const BIRD_WIDTH: usize = 40;

/// The color of a pixel, picked to show on dark and on light terminals; `None` leaves the background.
fn pixel_color(pixel: u8) -> Option<u8> {
    match pixel {
        b'h' => Some(94),  // head: brown
        b'e' => Some(16),  // eye: black
        b'b' => Some(67),  // bill: blue-gray
        b'w' => Some(252), // breast: white
        b'g' => Some(246), // flank: gray
        b'd' => Some(242), // wing: dark gray
        b'y' => Some(180), // rump: cream
        b'k' => Some(240), // tail: darker gray
        b'~' => Some(31),  // water: blue
        _ => None,
    }
}

/// The bird in terminal colors. A character shows two pixels, one above the other: a half block in the color of
/// one on the color of the other.
pub fn bird() -> String {
    let rows: Vec<&[u8]> = BIRD.lines().map(str::as_bytes).collect();
    let mut text = String::new();
    for pair in rows.chunks(2) {
        let pixel = |row: usize, x: usize| pair.get(row).and_then(|r| r.get(x)).and_then(|&p| pixel_color(p));
        let width = pair.iter().map(|row| row.len()).max().unwrap_or(0);
        for x in 0..width {
            let (block, color, background) = match (pixel(0, x), pixel(1, x)) {
                (None, None) => {
                    text.push(' ');
                    continue;
                }
                (Some(top), None) => ('▀', top, None),
                (None, Some(bottom)) => ('▄', bottom, None),
                (Some(top), Some(bottom)) if top == bottom => ('█', top, None),
                (Some(top), Some(bottom)) => ('▀', top, Some(bottom)),
            };
            text += &terminal_code(PrintColor::Code(color), PrintIntensity::Standard);
            if let Some(background) = background {
                text += &format!("\x1b[48;5;{background}m");
            }
            text.push(block);
            text += RESET_TERMINAL_CODE;
        }
        text.push('\n');
    }
    text
}

/// The text to print before the first prompt.
pub fn startup_text(shown: StartupText, version: &str, with_bird: bool) -> String {
    match shown {
        StartupText::None => String::new(),
        StartupText::Version => format!("{version}\n"),
        StartupText::All => {
            let bird = if with_bird { bird() + "\n" } else { String::new() };
            format!("{bird}{version}\nEnter \".help\" for usage hints.\n")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bird_has_known_pixels_and_fits_its_width() {
        for row in BIRD.lines() {
            assert!(row.len() <= BIRD_WIDTH, "{row}");
            assert!(row.bytes().all(|p| p == b'.' || pixel_color(p).is_some()), "{row}");
        }
        assert_eq!(BIRD.lines().map(str::len).max(), Some(BIRD_WIDTH));
    }

    #[test]
    fn two_rows_of_pixels_make_a_line() {
        let bird = bird();
        assert_eq!(bird.lines().count(), BIRD.lines().count().div_ceil(2));
        // no color runs on into the next line
        assert!(bird.lines().all(|line| line.ends_with(RESET_TERMINAL_CODE)));
    }

    #[test]
    fn the_setting_picks_what_is_shown() {
        assert_eq!(startup_text(StartupText::None, "v1", true), "");
        assert_eq!(startup_text(StartupText::Version, "v1", true), "v1\n");
        let plain = "v1\nEnter \".help\" for usage hints.\n";
        assert_eq!(startup_text(StartupText::All, "v1", false), plain);
        assert_eq!(
            startup_text(StartupText::All, "v1", true),
            format!("{}\n{plain}", bird())
        );
    }
}
