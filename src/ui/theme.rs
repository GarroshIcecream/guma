//! The Dracula palette, and the one idea this interface is built around.
//!
//! Dracula ships something most themes do not: an ordered ramp of hues that
//! reads as intensity — red, orange, yellow, green, cyan, then the muted
//! comment blue. That makes it possible to encode *how much of this directory
//! does this entry occupy* as colour, so a screen of numbers becomes a heat map
//! you can read before you read a word.
//!
//! Everything measurable uses one denominator: share of the current directory.
//! Bar length, percentage, and colour all mean the same thing, so they agree.

use ratatui::style::{Color, Modifier, Style};

/// The palette as plain channels, so the terminal interface and the command
/// line can share one definition rather than drifting apart.
pub mod rgb {
    pub const BACKGROUND: (u8, u8, u8) = (0x28, 0x2a, 0x36);
    pub const CURRENT_LINE: (u8, u8, u8) = (0x44, 0x47, 0x5a);
    pub const FOREGROUND: (u8, u8, u8) = (0xf8, 0xf8, 0xf2);
    pub const COMMENT: (u8, u8, u8) = (0x62, 0x72, 0xa4);
    pub const CYAN: (u8, u8, u8) = (0x8b, 0xe9, 0xfd);
    pub const GREEN: (u8, u8, u8) = (0x50, 0xfa, 0x7b);
    pub const ORANGE: (u8, u8, u8) = (0xff, 0xb8, 0x6c);
    pub const PINK: (u8, u8, u8) = (0xff, 0x79, 0xc6);
    pub const PURPLE: (u8, u8, u8) = (0xbd, 0x93, 0xf9);
    pub const RED: (u8, u8, u8) = (0xff, 0x55, 0x55);
    pub const YELLOW: (u8, u8, u8) = (0xf1, 0xfa, 0x8c);
}

const fn colour((r, g, b): (u8, u8, u8)) -> Color {
    Color::Rgb(r, g, b)
}

pub const BACKGROUND: Color = colour(rgb::BACKGROUND);
pub const CURRENT_LINE: Color = colour(rgb::CURRENT_LINE);
pub const FOREGROUND: Color = colour(rgb::FOREGROUND);
pub const COMMENT: Color = colour(rgb::COMMENT);
pub const CYAN: Color = colour(rgb::CYAN);
pub const GREEN: Color = colour(rgb::GREEN);
pub const ORANGE: Color = colour(rgb::ORANGE);
pub const PINK: Color = colour(rgb::PINK);
pub const PURPLE: Color = colour(rgb::PURPLE);
pub const RED: Color = colour(rgb::RED);
pub const YELLOW: Color = colour(rgb::YELLOW);

/// The ground every other colour is chosen against.
pub fn base() -> Style {
    Style::default().bg(BACKGROUND).fg(FOREGROUND)
}

/// Chrome: borders, rules, and anything that frames content without being it.
pub fn chrome() -> Style {
    Style::default().bg(BACKGROUND).fg(COMMENT)
}

/// Panel titles.
pub fn title() -> Style {
    Style::default()
        .bg(BACKGROUND)
        .fg(PURPLE)
        .add_modifier(Modifier::BOLD)
}

/// The row under the cursor.
pub fn cursor() -> Style {
    Style::default().bg(CURRENT_LINE).fg(FOREGROUND)
}

/// Colour for a quantity occupying `share` of its directory.
///
/// The thresholds are deliberately uneven. Disk usage is not uniformly
/// distributed — a directory typically has one or two entries worth looking at
/// and a long tail of noise — so the ramp spends its resolution at the top,
/// where decisions get made, and collapses everything under a twentieth into a
/// single muted band.
pub fn heat(share: f64) -> Color {
    match share {
        s if s >= 0.50 => RED,
        s if s >= 0.25 => ORANGE,
        s if s >= 0.10 => YELLOW,
        s if s >= 0.05 => GREEN,
        s if s > 0.0 => CYAN,
        _ => COMMENT,
    }
}

/// `colour` faded `weight` of the way toward `ground`.
///
/// What an unfilled bar segment is painted with: the same hue as the filled part
/// rather than a neutral grey, so the empty half of a bar still says which entry
/// it belongs to and the whole column stays one object. Blending toward the
/// background of the row it sits on rather than a fixed colour, because the row
/// under the cursor has a lighter ground and a tint mixed for the darker one
/// disappears into it.
///
/// Anything that is not a plain RGB colour is returned unchanged: there is
/// nothing to interpolate through a terminal's palette index, and guessing would
/// be worse than leaving it alone.
pub fn mix(colour: Color, ground: Color, weight: f64) -> Color {
    let (Color::Rgb(r, g, b), Color::Rgb(gr, gg, gb)) = (colour, ground) else {
        return colour;
    };
    let weight = weight.clamp(0.0, 1.0);
    let blend = |from: u8, to: u8| (from as f64 * weight + to as f64 * (1.0 - weight)) as u8;
    Color::Rgb(blend(r, gr), blend(g, gg), blend(b, gb))
}

/// The scan's activity indicator.
///
/// Driven by the scan's own clock, which freezes on completion — so the spinner
/// stops because the work stopped, not because a separate timer was told to.
pub fn spinner(elapsed_millis: u128) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[(elapsed_millis / 80) as usize % FRAMES.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heat_climbs_the_ramp_as_a_directory_fills_up() {
        assert_eq!(heat(0.80), RED, "dominates the directory");
        assert_eq!(heat(0.30), ORANGE);
        assert_eq!(heat(0.15), YELLOW);
        assert_eq!(heat(0.07), GREEN);
        assert_eq!(heat(0.01), CYAN);
    }

    #[test]
    fn an_empty_entry_is_muted_rather_than_coloured() {
        assert_eq!(heat(0.0), COMMENT, "nothing to reclaim, nothing to look at");
    }

    #[test]
    fn heat_is_defined_at_every_threshold_boundary() {
        assert_eq!(heat(0.50), RED);
        assert_eq!(heat(0.25), ORANGE);
        assert_eq!(heat(0.10), YELLOW);
        assert_eq!(heat(0.05), GREEN);
    }

    #[test]
    fn heat_survives_a_share_beyond_one() {
        // Totals grow while a scan runs, so a child can briefly exceed the
        // parent snapshot the caller divided by.
        assert_eq!(heat(1.4), RED);
    }

    #[test]
    fn the_spinner_cycles_and_never_indexes_out_of_range() {
        assert_eq!(spinner(0), "⠋");
        assert_ne!(spinner(0), spinner(80));
        assert_eq!(spinner(0), spinner(800), "ten frames at 80ms each");
        let _ = spinner(u128::MAX);
    }
}
