//! Presentation helpers shared by the panes.

/// Decimal units, one decimal place above the byte range.
///
/// Decimal rather than binary because every number macOS shows a user — Finder,
/// Get Info, About This Mac, the Storage pane — is decimal. A tool whose whole
/// job is explaining the Storage pane has to speak its units, or every figure
/// it prints looks 7% too small.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
    if bytes < 1000 {
        return format!("{bytes}B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1}{}", UNITS[unit])
}

/// Render a proportional bar `width` cells wide, to eighth-cell precision.
///
/// Whole cells alone are too coarse here: a directory holding a fiftieth of its
/// parent rounds to zero cells and becomes indistinguishable from an empty one.
/// The partial block makes "small" and "nothing" look different, which is the
/// distinction a person scanning the list actually needs.
pub fn bar(value: u64, total: u64, width: usize) -> String {
    const EIGHTHS: [char; 8] = ['\u{2588}', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    const TRACK: char = '░';

    if width == 0 {
        return String::new();
    }
    let cells = if total == 0 {
        0.0
    } else {
        (value as f64 / total as f64 * width as f64).clamp(0.0, width as f64)
    };

    let mut full = cells.floor() as usize;
    let mut eighths = ((cells - full as f64) * 8.0).round() as usize;
    if eighths >= 8 {
        full += 1;
        eighths = 0;
    }
    full = full.min(width);

    let mut out = String::with_capacity(width * 3);
    out.extend(std::iter::repeat_n(EIGHTHS[0], full));
    if eighths > 0 && full < width {
        out.push(EIGHTHS[eighths]);
        out.extend(std::iter::repeat_n(TRACK, width - full - 1));
    } else {
        out.extend(std::iter::repeat_n(TRACK, width - full));
    }
    out
}

/// A share of a whole, as a percentage that fits a four-cell column.
pub fn percent(value: u64, total: u64) -> String {
    if total == 0 {
        return "  0%".to_string();
    }
    let share = (value as f64 / total as f64 * 100.0).round() as u64;
    format!("{:>3}%", share.min(100))
}

/// Parse a size written the way this tool prints one.
///
/// Decimal, to match every figure the interface shows and every figure macOS
/// shows. A bare number is bytes.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    let digits = trimmed
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .trim();
    let unit = trimmed[digits.len()..].trim().to_ascii_uppercase();

    let value: f64 = digits
        .parse()
        .map_err(|_| format!("{text:?} is not a size, try 500M or 2G"))?;
    if value < 0.0 {
        return Err(format!("{text:?} is negative"));
    }

    let scale = match unit.trim_end_matches('B') {
        "" => 1.0,
        "K" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        other => return Err(format!("{other:?} is not a unit, try K, M, G or T")),
    };
    Ok((value * scale) as u64)
}

/// How long ago, in at most four cells.
///
/// Deliberately coarse. Nobody deciding what to delete needs the difference
/// between 200 and 210 days; they need to know it has been most of a year.
pub fn age(seconds_ago: i64) -> String {
    const DAY: i64 = 86_400;
    match seconds_ago {
        s if s < 0 => "·".to_string(),
        s if s < 30 * DAY => format!("{}d", s / DAY),
        s if s < 365 * DAY => format!("{}mo", s / (30 * DAY)),
        s => format!("{}y", (s / (365 * DAY)).min(99)),
    }
}

/// Untouched for this long and it is worth a second look.
pub const STALE_SECONDS: i64 = 365 * 86_400;

/// Group digits so six- and seven-figure counts can be read at a glance.
pub fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Shorten `text` to at most `width` characters, marking the elision.
///
/// Width is counted in characters rather than terminal cells, so a name made
/// of double-width glyphs still fits its column count but not its cell count.
/// Every path component macOS puts in the directories this tool targets is
/// narrow, and the alternative is a Unicode width table for no real gain.
pub fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(width - 1).collect();
    out.push('\u{2026}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_bytes_into_the_decimal_units_macos_displays() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(999), "999B");
        assert_eq!(human_bytes(1000), "1.0K");
        assert_eq!(human_bytes(1500), "1.5K");
        assert_eq!(human_bytes(10_000), "10.0K");
        assert_eq!(human_bytes(1_000_000), "1.0M");
        // The figures from the Storage pane this tool has to agree with.
        assert_eq!(human_bytes(373_920_000_000), "373.9G");
        assert_eq!(human_bytes(494_380_000_000), "494.4G");
        assert_eq!(human_bytes(3_000_000_000_000), "3.0T");
    }

    #[test]
    fn sizes_parse_the_way_they_are_printed() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("512"), Ok(512));
        assert_eq!(parse_size("1K"), Ok(1_000));
        assert_eq!(parse_size("500M"), Ok(500_000_000));
        assert_eq!(parse_size("1.5G"), Ok(1_500_000_000));
        assert_eq!(parse_size("2T"), Ok(2_000_000_000_000));
    }

    #[test]
    fn size_parsing_tolerates_the_ways_people_write_them() {
        assert_eq!(parse_size(" 500 mb "), Ok(500_000_000));
        assert_eq!(parse_size("500MB"), Ok(500_000_000));
        assert_eq!(parse_size("500m"), Ok(500_000_000));
    }

    #[test]
    fn a_size_that_makes_no_sense_says_what_would() {
        assert!(parse_size("big").unwrap_err().contains("try 500M"));
        assert!(parse_size("10X").unwrap_err().contains("not a unit"));
        assert!(parse_size("-5").is_err());
    }

    #[test]
    fn parsing_a_printed_size_returns_roughly_what_was_printed() {
        for bytes in [0u64, 999, 1_500, 500_000_000, 1_500_000_000] {
            let printed = human_bytes(bytes);
            let round_tripped = parse_size(&printed).unwrap();
            let drift = round_tripped.abs_diff(bytes);
            assert!(
                drift <= bytes / 100 + 1,
                "{bytes} printed as {printed:?} parsed back as {round_tripped}"
            );
        }
    }

    #[test]
    fn ages_are_coarse_and_fit_four_cells() {
        const DAY: i64 = 86_400;
        assert_eq!(age(0), "0d", "modified today");
        assert_eq!(age(3 * DAY), "3d");
        assert_eq!(age(29 * DAY), "29d");
        assert_eq!(age(45 * DAY), "1mo");
        assert_eq!(age(364 * DAY), "12mo");
        assert_eq!(age(400 * DAY), "1y");
        assert_eq!(age(4000 * DAY), "10y");

        for days in [0i64, 1, 29, 30, 200, 364, 365, 4000, 400_000] {
            assert!(
                age(days * DAY).chars().count() <= 4,
                "{days}d rendered as {:?}",
                age(days * DAY)
            );
        }
    }

    #[test]
    fn an_unknown_or_future_time_is_marked_rather_than_guessed() {
        assert_eq!(age(-1), "·");
    }

    #[test]
    fn groups_digits_into_thousands() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(4_435_575), "4,435,575");
    }

    #[test]
    fn bar_fills_in_proportion_to_the_total() {
        assert_eq!(bar(0, 100, 4), "░░░░");
        assert_eq!(bar(100, 100, 4), "████");
        assert_eq!(bar(50, 100, 4), "██░░");
    }

    #[test]
    fn bar_shows_a_partial_cell_rather_than_rounding_small_entries_to_nothing() {
        let tiny = bar(1, 100, 10);

        assert_eq!(tiny.chars().count(), 10, "the bar must fill its column");
        assert_eq!(
            tiny.chars().next(),
            Some('▏'),
            "a hundredth of the total should still be visible: {tiny:?}"
        );
        assert_ne!(tiny, bar(0, 100, 10), "small must not look like empty");
    }

    #[test]
    fn bar_keeps_its_width_at_every_fraction() {
        for value in 0..=100u64 {
            assert_eq!(
                bar(value, 100, 7).chars().count(),
                7,
                "width drifted at {value}%"
            );
        }
    }

    #[test]
    fn percentages_fit_a_four_cell_column() {
        assert_eq!(percent(0, 100), "  0%");
        assert_eq!(percent(5, 100), "  5%");
        assert_eq!(percent(736, 1000), " 74%");
        assert_eq!(percent(100, 100), "100%");
        assert_eq!(percent(10, 0), "  0%", "no total, no share");
        assert_eq!(
            percent(200, 100),
            "100%",
            "a growing scan must not overflow"
        );
    }

    #[test]
    fn bar_of_a_zero_total_is_empty_rather_than_a_division_by_zero() {
        assert_eq!(bar(0, 0, 3), "░░░");
    }

    #[test]
    fn bar_never_exceeds_its_width_even_when_value_exceeds_total() {
        assert_eq!(bar(500, 100, 4), "████");
    }

    #[test]
    fn truncate_marks_where_text_was_removed() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("a-very-long-directory-name", 10), "a-very-lo…");
    }

    #[test]
    fn truncate_counts_characters_so_multibyte_names_are_not_split() {
        assert_eq!(truncate("日本語のフォルダ", 4), "日本語…");
    }
}
