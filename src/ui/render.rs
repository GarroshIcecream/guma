//! Drawing. Reads [`App`] and never mutates it.
//!
//! The visual idea lives in [`crate::ui::theme`]: an entry's share of the
//! current directory drives both its percentage and its colour, so the number
//! and the hue always agree and the list reads as a heat map before it reads as
//! text. Bar *length* is the one thing measured differently — against the
//! largest sibling rather than the directory total — because a bar is a ruler
//! for comparing rows, and normalising it to the total would leave every bar
//! stuck in the first quarter of its column with nothing to compare.

use std::path::Path;
use std::sync::atomic::Ordering;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect, Size};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::fs::attrlist::EntryKind;
use crate::fs::volume::Volume;
use crate::recipes::Reclaim;
use crate::ui::app::{App, Row, View};
use crate::ui::format::{STALE_SECONDS, age, bar, human_bytes, percent, thousands, truncate};
use crate::ui::theme;

/// Three content rows — progress, scan accounting, disk accounting — plus borders.
const HEADER_HEIGHT: u16 = 5;

/// Rows reserved for the biggest-files pane, dropped on short terminals.
pub const TOP_PANE_HEIGHT: u16 = 8;

/// Below this height the biggest-files pane is dropped so the tree keeps room.
const MIN_HEIGHT_FOR_TOP_PANE: u16 = 19;

/// Widest the bar column is allowed to get, so long names keep their room.
const MAX_BAR_WIDTH: usize = 18;

/// Narrower than this and the age column costs more than it earns.
const MIN_WIDTH_FOR_AGE: usize = 66;

/// How much of an entry's own colour an unlit bar segment keeps.
///
/// Enough to read as the same hue and to stay visible against both row
/// backgrounds; little enough that eighteen unlit segments never compete with
/// the lit ones for attention in a full screen of rows.
const UNLIT_SEGMENT_WEIGHT: f64 = 0.32;

/// Where each part of the interface goes on a terminal of a given size.
struct Panes {
    header: Rect,
    list: Rect,
    /// Dropped on terminals too short to spare the rows.
    biggest: Option<Rect>,
    footer: Rect,
}

/// Divide the terminal up. `None` when nothing meaningful fits.
///
/// Its own function because the app has to know how tall the list pane is —
/// a page key moves by whatever the pane can show — and working that out twice
/// is how the two ends come to disagree about what a page is.
fn panes(area: Rect) -> Option<Panes> {
    if area.height < 3 || area.width < 8 {
        return None;
    }

    let show_biggest = area.height >= MIN_HEIGHT_FOR_TOP_PANE;
    let constraints = if show_biggest {
        vec![
            Constraint::Length(HEADER_HEIGHT),
            Constraint::Min(3),
            Constraint::Length(TOP_PANE_HEIGHT),
            Constraint::Length(1),
        ]
    } else {
        vec![
            Constraint::Length(HEADER_HEIGHT),
            Constraint::Min(1),
            Constraint::Length(1),
        ]
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    Some(if show_biggest {
        Panes {
            header: chunks[0],
            list: chunks[1],
            biggest: Some(chunks[2]),
            footer: chunks[3],
        }
    } else {
        Panes {
            header: chunks[0],
            list: chunks[1],
            biggest: None,
            footer: chunks[2],
        }
    })
}

/// Rows the list pane can show on a terminal this size.
///
/// The figure the app scrolls and pages by; [`crate::ui::app::App::set_viewport`]
/// takes it once a frame.
pub fn visible_rows(size: Size) -> usize {
    let area = Rect::new(0, 0, size.width, size.height);
    panes(area).map_or(0, |panes| list_rows(panes.list))
}

/// Content rows inside a bordered list pane.
fn list_rows(area: Rect) -> usize {
    area.height.saturating_sub(2) as usize
}

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();

    // Paint the ground first. The heat ramp is chosen against this exact
    // background, so the interface supplies it rather than inheriting whatever
    // the terminal happens to use.
    frame.render_widget(Block::default().style(theme::base()), area);

    let Some(panes) = panes(area) else {
        // Nothing meaningful fits; say so rather than draw a broken layout.
        frame.render_widget(Paragraph::new("too small").style(theme::chrome()), area);
        return;
    };

    draw_header(frame, app, panes.header);
    match app.view {
        View::Tree => draw_tree(frame, app, panes.list),
        View::Reclaim => draw_reclaim(frame, app, panes.list),
    }
    if let Some(biggest) = panes.biggest {
        draw_biggest(frame, app, biggest);
    }
    draw_footer(frame, app, panes.footer);

    // The key reference sits under the confirmation, which is the one thing
    // that must never be obscured.
    if app.help {
        draw_help(frame, area);
    }
    if app.confirm.is_some() {
        draw_confirm(frame, app, area);
    }
}

/// A framed panel in the house style.
fn panel(title: Line<'_>) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::chrome())
        .style(theme::base())
        .title(title)
}

/// The capacity line, written so the figures visibly reconcile.
///
/// A scan can only account for what it could read, so the difference between
/// what was scanned and what the volume reports is stated as its own term
/// rather than left as two numbers that silently disagree. The equation is only
/// meaningful when the scan root *is* the volume root; anywhere else the two
/// quantities measure different things and are reported side by side.
pub fn capacity_line(scanned: u64, denied: u64, volume: Option<&Volume>, root: &Path) -> String {
    // The denied count is the reason a gap exists, so it belongs on this line
    // and appears here exactly once rather than being repeated in the header.
    let note = if denied > 0 {
        format!(" ({denied} denied)")
    } else {
        String::new()
    };

    let Some(volume) = volume else {
        return format!("{} scanned{note}", human_bytes(scanned));
    };

    let tail = format!(
        "{} used · {} free",
        human_bytes(volume.used_bytes),
        human_bytes(volume.free_bytes)
    );

    let at_volume_root = root == volume.mount;
    if !at_volume_root || scanned > volume.used_bytes {
        return format!("{} scanned{note} · volume {tail}", human_bytes(scanned));
    }

    match volume.used_bytes - scanned {
        0 => format!("{} scanned{note} = {tail}", human_bytes(scanned)),
        gap if denied > 0 => format!(
            "{} scanned + {} unreachable ({denied} denied) = {tail}",
            human_bytes(scanned),
            human_bytes(gap)
        ),
        gap => format!(
            "{} scanned + {} filesystem overhead = {tail}",
            human_bytes(scanned),
            human_bytes(gap)
        ),
    }
}

/// The line that has to agree with System Settings → General → Storage.
///
/// Settings reports the whole boot volume group, in decimal units, and computes
/// free as capacity minus used rather than from available blocks. Matching all
/// three is the only way a user can check this tool against the number they
/// already know.
pub fn container_line(volume: Option<&Volume>) -> Option<String> {
    let volume = volume?;
    Some(format!(
        "{} of {} used on disk · {} free",
        human_bytes(volume.container_used_bytes),
        human_bytes(volume.total_bytes),
        human_bytes(volume.container_free_bytes())
    ))
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let stats = &app.state.stats;
    let finished = app.state.is_finished();
    let denied = stats.denied.load(Ordering::Relaxed);
    let label = Style::default().bg(theme::BACKGROUND).fg(theme::COMMENT);
    let figure = Style::default().bg(theme::BACKGROUND).fg(theme::FOREGROUND);

    let (mark, mark_style, phase) = if finished {
        ("●", theme::GREEN, "done")
    } else {
        (
            theme::spinner(app.state.elapsed().as_millis()),
            theme::YELLOW,
            "scanning",
        )
    };

    let progress = Line::from(vec![
        Span::styled(
            format!("{mark} "),
            Style::default().bg(theme::BACKGROUND).fg(mark_style),
        ),
        Span::styled(
            format!("{phase:<9}"),
            Style::default().bg(theme::BACKGROUND).fg(mark_style),
        ),
        Span::styled(thousands(stats.files.load(Ordering::Relaxed)), figure),
        Span::styled(" files · ", label),
        Span::styled(thousands(stats.dirs.load(Ordering::Relaxed)), figure),
        Span::styled(" dirs · ", label),
        // The scan owns this clock and freezes it on completion, so a finished
        // scan does not sit there counting upwards — and the spinner above
        // stops with it.
        Span::styled(format!("{:.1}s", app.state.elapsed().as_secs_f64()), figure),
    ]);

    let volume = app.volume.as_ref();
    // Green when the figures close, orange when they do not. The colour says
    // whether to trust the total before the words explain why.
    let accounting_colour = if denied > 0 {
        theme::ORANGE
    } else {
        theme::GREEN
    };
    let mut lines = vec![
        progress,
        Line::styled(
            capacity_line(
                app.state.total_bytes(),
                denied,
                volume,
                &app.state.root_path,
            ),
            Style::default().bg(theme::BACKGROUND).fg(accounting_colour),
        ),
    ];
    if let Some(text) = container_line(volume) {
        lines.push(Line::styled(text, label));
    }

    let title = Line::from(vec![
        Span::styled(
            " guma ",
            Style::default()
                .fg(theme::PINK)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("· ", Style::default().fg(theme::COMMENT)),
        Span::styled(
            format!("{} ", app.state.root_path.display()),
            Style::default().fg(theme::PURPLE),
        ),
    ]);
    frame.render_widget(Paragraph::new(lines).block(panel(title)), area);
}

fn draw_tree(frame: &mut Frame, app: &App, area: Rect) {
    let rows = app.rows();
    let total = app.state.arena.get(app.cwd).total();
    // Bars are scaled to the biggest row on screen so the column uses its full
    // range; the percentage beside them still reads against the directory.
    let largest = rows.iter().map(|row| row.bytes).max().unwrap_or(0).max(1);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or(0);

    let inner_width = area.width.saturating_sub(2) as usize;
    let bar_width = MAX_BAR_WIDTH.min(inner_width / 4);
    let show_age = inner_width >= MIN_WIDTH_FOR_AGE;
    // marker(1) + size(9) + gaps(2) + percent(4) + gaps(2) + bar + gaps(2)
    let fixed = 20 + bar_width + if show_age { 6 } else { 0 };
    let name_width = inner_width.saturating_sub(fixed).max(8);

    // Normalise the app's window rather than trusting it: a resize since the
    // last keypress must not be able to scroll the cursor off screen.
    let visible = list_rows(area);
    let offset = crate::ui::app::scrolled(app.scroll, app.selected, rows.len(), visible);

    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
        .map(|(index, row)| {
            tree_row(
                row,
                app.name_of(row.id),
                RowLayout {
                    total,
                    largest,
                    bar_width,
                    name_width,
                    show_age,
                    now,
                },
                index == app.selected,
            )
        })
        .collect();

    let title = if app.editing_filter || !app.filter.is_empty() {
        Line::from(vec![
            Span::styled(" filter ", Style::default().fg(theme::PINK)),
            Span::styled(
                format!("{} ", app.filter),
                Style::default().fg(theme::FOREGROUND),
            ),
            Span::styled("▏", Style::default().fg(theme::PINK)),
        ])
    } else {
        let mut parts = vec![
            Span::styled(
                format!(" {} ", relative_cwd(app)),
                Style::default().fg(theme::PURPLE),
            ),
            // The arrow earns its cell: with a reverse key, "by size" alone no
            // longer says which end of the list you are looking at.
            Span::styled(
                format!(
                    "· by {} {} ",
                    app.sort.label(),
                    if app.sort_reverse { "↑" } else { "↓" }
                ),
                Style::default().fg(theme::COMMENT),
            ),
        ];
        // Weigh the batch here rather than only inside the modal, so the
        // decision to press `d` is made with the total already in view. The
        // count is what `d` would act on, not how many keys were pressed: a
        // mark inside another mark is not a second deletion.
        let (marked, marked_bytes) = app.marked_batch();
        if marked > 0 {
            parts.push(Span::styled(
                format!("· {marked} marked, {} ", human_bytes(marked_bytes)),
                Style::default().fg(theme::PINK),
            ));
        }
        Line::from(parts)
    };

    frame.render_widget(Paragraph::new(lines).block(panel(title)), area);
}

/// Column widths and the shared figures every row is measured against.
struct RowLayout {
    total: u64,
    largest: u64,
    bar_width: usize,
    name_width: usize,
    show_age: bool,
    now: i64,
}

/// One entry, coloured by how much of the directory it occupies.
///
/// The name is passed in rather than carried by the [`Row`]: the arena owns it,
/// and a listing that copied one string per entry was rebuilding thousands of
/// them per frame.
fn tree_row<'a>(row: &'a Row, name: &str, layout: RowLayout, selected: bool) -> Line<'a> {
    let RowLayout {
        total,
        largest,
        bar_width,
        name_width,
        show_age,
        now,
    } = layout;
    let share = if total == 0 {
        0.0
    } else {
        row.bytes as f64 / total as f64
    };
    let hot = theme::heat(share);
    let background = if selected {
        theme::CURRENT_LINE
    } else {
        theme::BACKGROUND
    };
    let paint = |colour| Style::default().bg(background).fg(colour);

    let (marker, marker_colour) = match (selected, row.marked) {
        (_, true) => ("●", theme::PINK),
        (true, false) => ("▍", theme::PINK),
        _ => (" ", theme::COMMENT),
    };

    let (name_colour, suffix, suffix_colour) = if row.denied {
        (theme::RED, "/ denied", theme::RED)
    } else {
        match row.kind {
            EntryKind::Dir => (theme::PURPLE, "/", theme::COMMENT),
            EntryKind::Symlink => (theme::COMMENT, " →", theme::COMMENT),
            _ => (theme::FOREGROUND, "", theme::COMMENT),
        }
    };
    let name_style = if row.marked {
        paint(theme::PINK)
    } else if selected {
        paint(name_colour).add_modifier(Modifier::BOLD)
    } else {
        paint(name_colour)
    };

    // Two runs of segments: lit ones in the entry's heat colour, the rest in the
    // same hue faded into the row's own background. A neutral grey track would
    // have read as furniture belonging to the column; the tint keeps the whole
    // bar one object, and blending against *this row's* ground rather than a
    // fixed one is what keeps the unlit half visible under the cursor, where the
    // background is lighter.
    let drawn = bar(row.bytes, largest, bar_width);
    let faded = theme::mix(hot, background, UNLIT_SEGMENT_WEIGHT);

    let mut spans = vec![
        Span::styled(marker, paint(marker_colour)),
        Span::styled(format!("{:>9}", human_bytes(row.bytes)), paint(hot)),
        Span::styled("  ", paint(theme::COMMENT)),
        Span::styled(percent(row.bytes, total), paint(theme::COMMENT)),
        Span::styled("  ", paint(theme::COMMENT)),
        Span::styled(drawn.lit(), paint(hot)),
        Span::styled(drawn.unlit(), paint(faded)),
    ];

    if show_age {
        // Quiet until it matters. A year untouched is the point at which age
        // stops being trivia and starts being a reason to delete something.
        let since = now.saturating_sub(row.modified);
        let (text, colour) = match row.modified {
            0 => ("·".to_string(), theme::CURRENT_LINE),
            _ if since >= STALE_SECONDS => (age(since), theme::YELLOW),
            _ => (age(since), theme::COMMENT),
        };
        spans.push(Span::styled("  ", paint(theme::COMMENT)));
        spans.push(Span::styled(format!("{text:>4}"), paint(colour)));
    }

    spans.push(Span::styled("  ", paint(theme::COMMENT)));
    spans.push(Span::styled(truncate(name, name_width), name_style));
    spans.push(Span::styled(suffix, paint(suffix_colour)));
    Line::from(spans)
}

fn relative_cwd(app: &App) -> String {
    let path = app.state.path_of(app.cwd);
    path.strip_prefix(&app.state.root_path)
        .map(|rest| {
            if rest.as_os_str().is_empty() {
                ".".to_string()
            } else {
                rest.display().to_string()
            }
        })
        .unwrap_or_else(|_| path.display().to_string())
}

/// Known reclaimable locations, with how to reclaim each one.
///
/// The instruction column is the point of this pane. Several of the biggest
/// wins on a developer's Mac are not deletions — deleting Docker's virtual disk
/// destroys your containers — so the recipe says what to run instead, and
/// refuses to be marked for deletion.
fn draw_reclaim(frame: &mut Frame, app: &App, area: Rect) {
    if app.matching {
        // The match walks the whole tree. Say so, on a frame drawn before the
        // walk starts, rather than letting the interface sit frozen.
        let line = Line::from(vec![
            Span::styled(
                format!("{} ", theme::spinner(app.state.elapsed().as_millis())),
                Style::default().bg(theme::BACKGROUND).fg(theme::YELLOW),
            ),
            Span::styled(
                "matching known reclaimable locations…",
                Style::default().bg(theme::BACKGROUND).fg(theme::COMMENT),
            ),
        ]);
        let title = Line::from(Span::styled(
            " reclaimable ",
            Style::default().fg(theme::PURPLE),
        ));
        frame.render_widget(Paragraph::new(line).block(panel(title)), area);
        return;
    }

    let inner = area.width.saturating_sub(2) as usize;
    let name_width = 26.min(inner / 3);
    let how_width = inner.saturating_sub(name_width + 16).max(10);

    let visible = list_rows(area);
    let offset = crate::ui::app::scrolled(
        app.found_scroll,
        app.found_selected,
        app.found.len(),
        visible,
    );

    let lines: Vec<Line> = app
        .found
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
        .map(|(index, hit)| {
            let selected = index == app.found_selected;
            let background = if selected {
                theme::CURRENT_LINE
            } else {
                theme::BACKGROUND
            };
            let paint = |colour| Style::default().bg(background).fg(colour);

            let (marker, marker_colour) = match (hit.all_marked(), selected) {
                (true, _) => ("●", theme::PINK),
                (false, true) => ("▍", theme::PINK),
                _ => (" ", theme::COMMENT),
            };

            let label = if hit.count() > 1 {
                format!("{} ×{}", hit.recipe.name, hit.count())
            } else {
                hit.recipe.name.to_string()
            };
            let (how, how_colour) = match hit.recipe.reclaim {
                Reclaim::Delete => ("safe to delete".to_string(), theme::GREEN),
                Reclaim::Command(command) => (command.to_string(), theme::ORANGE),
            };

            Line::from(vec![
                Span::styled(marker, paint(marker_colour)),
                Span::styled(
                    format!("{:>9}", human_bytes(hit.bytes)),
                    paint(theme::heat(1.0)),
                ),
                Span::styled("  ", paint(theme::COMMENT)),
                Span::styled(
                    format!(
                        "{:<width$}",
                        truncate(&label, name_width),
                        width = name_width
                    ),
                    paint(theme::FOREGROUND),
                ),
                Span::styled("  ", paint(theme::COMMENT)),
                Span::styled(truncate(&how, how_width), paint(how_colour)),
            ])
        })
        .collect();

    let mut title = vec![
        Span::styled(" reclaimable ", Style::default().fg(theme::PURPLE)),
        Span::styled(
            format!(
                "· {} in {} places ",
                human_bytes(app.reclaimable_bytes()),
                app.found.len()
            ),
            Style::default().fg(theme::COMMENT),
        ),
    ];
    let (marked, marked_bytes) = app.marked_batch();
    if marked > 0 {
        // Without this the pane gave no sign of what `d` was about to act on.
        title.push(Span::styled(
            format!("· {marked} marked, {} ", human_bytes(marked_bytes)),
            Style::default().fg(theme::PINK),
        ));
    }
    if !app.state.is_finished() {
        // These figures are a lower bound until the walk finishes, and saying
        // so is cheaper than having someone act on a number that is still
        // climbing.
        title.push(Span::styled(
            "· still scanning ",
            Style::default().fg(theme::YELLOW),
        ));
    }
    let title = Line::from(title);
    frame.render_widget(Paragraph::new(lines).block(panel(title)), area);
}

fn draw_biggest(frame: &mut Frame, app: &App, area: Rect) {
    let width = area.width.saturating_sub(14) as usize;
    let lines: Vec<Line> = app
        .biggest()
        .iter()
        .take(area.height.saturating_sub(2) as usize)
        .map(|(bytes, path)| {
            let shown = path
                .strip_prefix(&app.state.root_path)
                .unwrap_or(path)
                .display()
                .to_string();
            let shown = truncate(&shown, width);
            // Dim the route, light up the file: the last component is the part
            // you act on.
            let split = shown.rfind('/').map(|i| i + 1).unwrap_or(0);
            Line::from(vec![
                Span::styled(
                    format!("{:>9}", human_bytes(*bytes)),
                    Style::default().bg(theme::BACKGROUND).fg(theme::ORANGE),
                ),
                Span::styled("  ", Style::default().bg(theme::BACKGROUND)),
                Span::styled(
                    shown[..split].to_string(),
                    Style::default().bg(theme::BACKGROUND).fg(theme::COMMENT),
                ),
                Span::styled(
                    shown[split..].to_string(),
                    Style::default().bg(theme::BACKGROUND).fg(theme::FOREGROUND),
                ),
            ])
        })
        .collect();

    let title = Line::from(Span::styled(
        " biggest files ",
        Style::default().fg(theme::PURPLE),
    ));
    frame.render_widget(Paragraph::new(lines).block(panel(title)), area);
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    // A deletion in flight outranks everything else the footer could say: it is
    // the one thing the user is waiting on, and a batch of build directories
    // takes long enough that silence reads as a hang.
    if let Some(progress) = app.removal_progress() {
        let line = Line::from(vec![
            Span::styled(
                format!(" {progress}"),
                Style::default()
                    .bg(theme::BACKGROUND)
                    .fg(theme::RED)
                    .add_modifier(Modifier::BOLD),
            ),
            // Said plainly, because the keys that stop everything else in this
            // interface do not stop this.
            Span::styled(
                " · cannot be cancelled",
                Style::default().bg(theme::BACKGROUND).fg(theme::COMMENT),
            ),
        ]);
        frame.render_widget(Paragraph::new(line).style(theme::base()), area);
        return;
    }

    // In the reclaim list the note explains *why* an entry is safe, which is
    // more use than a key reminder.
    if app.status.is_none()
        && app.view == View::Reclaim
        && let Some(hit) = app.selected_found()
    {
        // Show the everyday path, not the data-volume mount the scan walks.
        let shown = crate::fs::paths::strip_data_volume(hit.example.clone());
        let line = Line::from(vec![
            Span::styled(
                format!(" {} ", shown.display()),
                Style::default().bg(theme::BACKGROUND).fg(theme::PURPLE),
            ),
            Span::styled(
                format!("· {}", hit.recipe.note),
                Style::default().bg(theme::BACKGROUND).fg(theme::COMMENT),
            ),
        ]);
        frame.render_widget(Paragraph::new(line).style(theme::base()), area);
        return;
    }

    let line = match &app.status {
        Some(status) => Line::styled(
            format!(" {status}"),
            Style::default()
                .bg(theme::BACKGROUND)
                .fg(theme::YELLOW)
                .add_modifier(Modifier::BOLD),
        ),
        None => Line::from(key_hints(area.width as usize)),
    };
    frame.render_widget(Paragraph::new(line).style(theme::base()), area);
}

/// The key reference, in priority order.
///
/// More keys than a narrow terminal can hold, so the order is the answer: the
/// footer takes as many as fit and stops. Navigation and the two destructive
/// keys come first because those are the ones you cannot guess.
const KEYS: [(&str, &str); 12] = [
    // First because it is the answer to everything this line cannot fit: the
    // overlay lists the aliases, the jumps and the page keys in full.
    ("?", "keys"),
    ("↵", "enter"),
    ("⌫", "up"),
    ("space", "mark"),
    ("d", "delete"),
    ("y", "copy"),
    ("o", "finder"),
    ("s", "sort"),
    ("/", "filter"),
    ("c", "reclaim"),
    ("r", "rescan"),
    ("q", "quit"),
];

/// Lay out as many key hints as `width` cells will hold.
///
/// Dropping whole hints rather than letting the line run off the edge: a
/// half-written `recl` is worse than no hint at all, and it is the last few —
/// the ones a user is least likely to need spelled out — that go.
fn key_hints(width: usize) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(" ", Style::default().bg(theme::BACKGROUND))];
    let mut used = 1usize;
    for (key, action) in KEYS {
        // key, a space, the action, and two cells of gap after it.
        let cost = key.chars().count() + action.chars().count() + 3;
        if used + cost > width {
            break;
        }
        used += cost;
        spans.push(Span::styled(
            key,
            Style::default().bg(theme::BACKGROUND).fg(theme::PINK),
        ));
        spans.push(Span::styled(
            format!(" {action}  "),
            Style::default().bg(theme::BACKGROUND).fg(theme::COMMENT),
        ));
    }
    spans
}

/// Every binding, in two columns: the keys you reach for constantly on the
/// left, the jumps and the occasional ones on the right.
///
/// This is where the aliases live. The footer has one row and spends it on the
/// keys you cannot guess; `j`, `k`, `m`, the page keys and `ctrl+d` are only
/// guessable if someone tells you, and this is the telling. An empty row is a
/// gap between groups.
const HELP: [(&str, &str, &str, &str); 12] = [
    ("j  ↓", "down a row", "g  home", "first row"),
    ("k  ↑", "up a row", "G  end", "last row"),
    ("↵  →", "into the directory", "pgdn", "down a page"),
    ("⌫  ←", "back out of it", "pgup", "up a page"),
    ("", "", "", ""),
    ("space  m", "mark", "esc", "clear filter, then marks"),
    ("d", "delete for good", "ctrl+d", "delete, no confirming"),
    ("y", "copy the path", "o", "reveal in the Finder"),
    ("", "", "", ""),
    ("s", "sort: size, name, age", "S", "reverse the sort"),
    ("/", "filter", "c", "reclaimable locations"),
    ("r", "rescan", "q", "quit"),
];

/// Key column, action column, key column. The last action takes what is left.
const HELP_COLUMNS: [usize; 3] = [10, 22, 9];

/// Widest the overlay grows, and what the columns above add up to.
const HELP_WIDTH: u16 = 69;

/// The key reference, in full, over the top of everything.
///
/// Worth a whole overlay rather than more footer: the footer is one row that has
/// to fit an 80-column terminal, and the keys someone needs when they are lost
/// are precisely the ones it drops first.
fn draw_help(frame: &mut Frame, area: Rect) {
    let quiet = Style::default().bg(theme::BACKGROUND).fg(theme::COMMENT);
    let loud = Style::default().bg(theme::BACKGROUND).fg(theme::FOREGROUND);
    let keys = Style::default().bg(theme::BACKGROUND).fg(theme::PINK);

    let mut body: Vec<Line> = HELP
        .iter()
        .map(|(key, action, other, other_action)| {
            Line::from(vec![
                Span::styled(" ", quiet),
                Span::styled(format!("{key:<width$}", width = HELP_COLUMNS[0]), keys),
                Span::styled(format!("{action:<width$}", width = HELP_COLUMNS[1]), loud),
                Span::styled(format!("{other:<width$}", width = HELP_COLUMNS[2]), keys),
                Span::styled((*other_action).to_string(), loud),
            ])
        })
        .collect();
    body.push(Line::from(""));
    body.push(Line::styled(" ? or esc to close", quiet));

    let width = area.width.saturating_sub(4).min(HELP_WIDTH);
    let height = (body.len() as u16 + 2).min(area.height);
    let modal = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    frame.render_widget(Clear, modal);
    frame.render_widget(
        Paragraph::new(body).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().bg(theme::BACKGROUND).fg(theme::PURPLE))
                .style(theme::base())
                .title(Line::from(Span::styled(
                    " keys ",
                    Style::default()
                        .fg(theme::PINK)
                        .add_modifier(Modifier::BOLD),
                ))),
        ),
        modal,
    );
}

/// Content rows the modal needs: the listed items, the overflow and skipped
/// notes, the total, and the five rows of prompt and keys.
fn body_height(confirm: &crate::ui::app::Confirm) -> u16 {
    let listed = confirm.targets.len().min(3) as u16;
    let overflow = u16::from(confirm.targets.len() > 3);
    let skipped = u16::from(!confirm.skipped.is_empty());
    listed + overflow + skipped + 7
}

fn draw_confirm(frame: &mut Frame, app: &App, area: Rect) {
    let Some(confirm) = app.confirm.as_ref() else {
        return;
    };

    let width = area.width.saturating_sub(4).min(72);
    let height = (body_height(confirm) + 2).min(area.height);
    let modal = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    let armed = confirm.is_armed();
    let inner = width.saturating_sub(4) as usize;
    let quiet = Style::default().bg(theme::BACKGROUND).fg(theme::COMMENT);
    let loud = Style::default().bg(theme::BACKGROUND).fg(theme::FOREGROUND);

    // Show enough of the batch to recognise it, then account for the rest —
    // a silent "and others" is how people delete the wrong thing.
    const LISTED: usize = 3;
    let mut body: Vec<Line> = confirm
        .targets
        .iter()
        .take(LISTED)
        .map(|item| {
            Line::from(vec![
                Span::styled(format!("{:>9}  ", human_bytes(item.bytes)), quiet),
                Span::styled(
                    truncate(&item.path.display().to_string(), inner.saturating_sub(11)),
                    loud,
                ),
            ])
        })
        .collect();
    if confirm.targets.len() > LISTED {
        body.push(Line::styled(
            format!("           and {} more", confirm.targets.len() - LISTED),
            quiet,
        ));
    }
    if !confirm.skipped.is_empty() {
        body.push(Line::styled(
            format!("{} protected, not included", confirm.skipped.len()),
            Style::default().bg(theme::BACKGROUND).fg(theme::ORANGE),
        ));
    }
    body.extend([
        Line::from(vec![
            Span::styled(
                human_bytes(confirm.bytes()),
                Style::default().bg(theme::BACKGROUND).fg(theme::RED),
            ),
            // "deleted for good" rather than a euphemism: there is no Trash to
            // fish this back out of, and the box is the last place to say so.
            Span::styled(
                if confirm.targets.len() == 1 {
                    " goes for good — not recoverable".to_string()
                } else {
                    format!(
                        " across {} items goes for good — not recoverable",
                        confirm.targets.len()
                    )
                },
                quiet,
            ),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("type ", quiet),
            Span::styled(
                crate::ui::app::Confirm::REQUIRED,
                Style::default().bg(theme::BACKGROUND).fg(theme::PINK),
            ),
            Span::styled(" to confirm", quiet),
        ]),
        Line::from(vec![
            Span::styled("› ", quiet),
            Span::styled(
                confirm.typed.clone(),
                Style::default().bg(theme::BACKGROUND).fg(if armed {
                    theme::GREEN
                } else {
                    theme::FOREGROUND
                }),
            ),
            Span::styled("▏", Style::default().bg(theme::BACKGROUND).fg(theme::PINK)),
        ]),
        Line::from(""),
        Line::styled(
            if armed {
                "↵ confirm · esc cancel"
            } else {
                "esc cancel"
            },
            quiet,
        ),
        // Where it is worth knowing: the box is what ctrl+d skips.
        Line::styled("ctrl+d deletes without this box", quiet),
    ]);

    let border = if armed { theme::GREEN } else { theme::RED };
    frame.render_widget(Clear, modal);
    frame.render_widget(
        Paragraph::new(body).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().bg(theme::BACKGROUND).fg(border))
                .style(theme::base())
                .title(Line::from(Span::styled(
                    " Delete for good ",
                    Style::default().fg(border).add_modifier(Modifier::BOLD),
                ))),
        ),
        modal,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::engine::scan_blocking;
    use crate::testutil::Fixture;
    use crate::ui::theme;
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    fn rendered(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        text_lines(terminal.backend().buffer())
    }

    fn text_lines(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn app_over(fx: &Fixture) -> App {
        App::new(scan_blocking(fx.root(), 4).unwrap())
    }

    /// The name on the last row of the tree, which is what the scrolling tests
    /// look for on screen.
    fn last_row_name(app: &App) -> String {
        let id = app.rows().last().unwrap().id;
        app.name_of(id).to_string()
    }

    /// Decimal, matching what the tool now prints.
    const GB: u64 = 1_000_000_000;

    fn volume_of(used: u64, free: u64, mount: &str) -> Volume {
        Volume {
            mount: std::path::PathBuf::from(mount),
            total_bytes: used + free,
            used_bytes: used,
            free_bytes: free,
            container_used_bytes: used,
        }
    }

    #[test]
    fn capacity_line_accounts_for_what_the_scan_could_not_read() {
        let volume = volume_of(320 * GB, 100 * GB, "/System/Volumes/Data");

        let line = capacity_line(
            300 * GB,
            441,
            Some(&volume),
            Path::new("/System/Volumes/Data"),
        );

        assert_eq!(
            line,
            "300.0G scanned + 20.0G unreachable (441 denied) = 320.0G used · 100.0G free"
        );
    }

    #[test]
    fn a_gap_with_no_denials_is_filesystem_overhead_not_a_missing_directory() {
        let volume = volume_of(320 * GB, 100 * GB, "/System/Volumes/Data");

        let line = capacity_line(
            300 * GB,
            0,
            Some(&volume),
            Path::new("/System/Volumes/Data"),
        );

        assert_eq!(
            line,
            "300.0G scanned + 20.0G filesystem overhead = 320.0G used · 100.0G free"
        );
    }

    #[test]
    fn a_fully_accounted_scan_states_the_equality_plainly() {
        let volume = volume_of(320 * GB, 100 * GB, "/System/Volumes/Data");

        let line = capacity_line(
            320 * GB,
            0,
            Some(&volume),
            Path::new("/System/Volumes/Data"),
        );

        assert_eq!(line, "320.0G scanned = 320.0G used · 100.0G free");
    }

    #[test]
    fn scanning_a_subdirectory_does_not_pretend_the_figures_reconcile() {
        let volume = volume_of(320 * GB, 100 * GB, "/System/Volumes/Data");

        let line = capacity_line(8 * GB, 0, Some(&volume), Path::new("/Users/adam/Library"));

        assert_eq!(
            line, "8.0G scanned · volume 320.0G used · 100.0G free",
            "a subtree total and a volume total are different quantities"
        );
    }

    #[test]
    fn a_subdirectory_scan_still_reports_what_it_could_not_read() {
        let volume = volume_of(320 * GB, 100 * GB, "/System/Volumes/Data");

        let line = capacity_line(8 * GB, 152, Some(&volume), Path::new("/Users/adam/Library"));

        assert_eq!(
            line,
            "8.0G scanned (152 denied) · volume 320.0G used · 100.0G free"
        );
    }

    #[test]
    fn scanning_more_than_the_volume_reports_falls_back_instead_of_underflowing() {
        let volume = volume_of(320 * GB, 100 * GB, "/System/Volumes/Data");

        let line = capacity_line(
            330 * GB,
            0,
            Some(&volume),
            Path::new("/System/Volumes/Data"),
        );

        assert_eq!(line, "330.0G scanned · volume 320.0G used · 100.0G free");
    }

    #[test]
    fn capacity_line_without_volume_information_reports_only_the_scan() {
        assert_eq!(
            capacity_line(8 * GB, 0, None, Path::new("/Users/adam/Library")),
            "8.0G scanned"
        );
    }

    #[test]
    fn container_line_matches_the_storage_pane() {
        let volume = Volume {
            mount: std::path::PathBuf::from("/"),
            total_bytes: 494_384_795_648,
            used_bytes: 12_566_171_648,
            free_bytes: 108_957_982_720,
            container_used_bytes: 373_759_422_464,
        };

        // Settings shows "373,92 GB of 494,38 GB used" with 120,47 GB free.
        assert_eq!(
            container_line(Some(&volume)).unwrap(),
            "373.8G of 494.4G used on disk · 120.6G free"
        );
    }

    #[test]
    fn container_line_is_absent_without_volume_information() {
        assert_eq!(container_line(None), None);
    }

    #[test]
    fn shows_the_scan_root_and_live_counters_in_the_header() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(screen.contains("guma"), "{screen}");
        assert!(
            screen.contains("files"),
            "header should report a file count:\n{screen}"
        );
        assert!(
            screen.contains("denied"),
            "denied count must stay visible:\n{screen}"
        );
    }

    #[test]
    fn lists_each_entry_with_a_human_readable_size() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(screen.contains("a.txt"), "{screen}");
        assert!(screen.contains("sub"), "{screen}");
        assert!(
            screen.contains("102.4K"),
            "a.txt occupies 102400 allocated bytes, decimal-formatted:\n{screen}"
        );
    }

    /// The foreground colour of the first painted cell on the line naming
    /// `needle` — in practice the size figure, which carries the heat colour.
    fn heat_of_row(app: &App, needle: &str) -> ratatui::style::Color {
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();

        let y = (0..buffer.area.height)
            .find(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, *y)].symbol())
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row named {needle}"));

        // Skip the border and the cursor/mark column so this reads the size
        // figure, which is what carries the heat colour.
        (2..buffer.area.width)
            .map(|x| &buffer[(x, y)])
            .find(|cell| !cell.symbol().trim().is_empty())
            .map(|cell| cell.fg)
            .unwrap_or(ratatui::style::Color::Reset)
    }

    #[test]
    fn the_entry_dominating_a_directory_is_painted_hotter_than_the_tail() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        // a.txt is ~92% of the fixture root; sub is ~7% of it.
        assert_eq!(
            heat_of_row(&app, "a.txt"),
            theme::RED,
            "the entry worth acting on should read as urgent"
        );
        assert_eq!(heat_of_row(&app, "sub"), theme::GREEN);
    }

    #[test]
    fn an_empty_entry_is_muted_rather_than_coloured() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        assert_eq!(
            heat_of_row(&app, "loop_link"),
            theme::COMMENT,
            "nothing to reclaim should not compete for attention"
        );
    }

    #[test]
    fn the_interface_paints_its_own_background() {
        let fx = Fixture::build();
        let app = app_over(&fx);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();

        // The heat ramp is chosen against this exact ground, so it cannot be
        // left to whatever the terminal happens to use.
        assert_eq!(terminal.backend().buffer()[(0, 0)].bg, theme::BACKGROUND);
    }

    #[test]
    fn the_cursor_row_is_lifted_by_the_selection_background() {
        let fx = Fixture::build();
        let app = app_over(&fx);
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();

        let y = (0..buffer.area.height)
            .find(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, *y)].symbol())
                    .collect::<String>()
                    .contains("a.txt")
            })
            .unwrap();

        assert_eq!(buffer[(1, y)].bg, theme::CURRENT_LINE);
    }

    #[test]
    fn marks_an_unreadable_directory_so_its_zero_is_not_mistaken_for_empty() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let screen = rendered(&app, 100, 24).join("\n");

        let locked_line = screen
            .lines()
            .find(|line| line.contains("locked"))
            .unwrap_or_default()
            .to_string();
        assert!(
            locked_line.contains("denied"),
            "the locked directory must be labelled, got {locked_line:?}"
        );
    }

    #[test]
    fn draws_the_confirmation_modal_over_the_tree() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('d'));

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(screen.contains("Delete for good"), "{screen}");
        assert!(
            screen.contains("a.txt"),
            "the modal must name what is about to go:\n{screen}"
        );
    }

    #[test]
    fn shows_the_filter_prompt_while_filtering() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('/'));
        for c in "loc".chars() {
            app.on_key(KeyCode::Char(c));
        }

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(
            screen.contains("filter loc"),
            "the typed filter must be visible:\n{screen}"
        );
    }

    #[test]
    fn the_marked_batch_is_weighed_before_it_is_confirmed() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char(' '));

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(
            screen.contains("1 marked, 102.4K"),
            "the batch total belongs on screen before the modal:\n{screen}"
        );
    }

    #[test]
    fn a_recently_written_entry_shows_its_age_quietly() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let screen = rendered(&app, 100, 24).join("\n");
        let line = screen.lines().find(|l| l.contains("a.txt")).unwrap();

        assert!(line.contains("0d"), "written moments ago: {line:?}");
    }

    #[test]
    fn the_age_column_is_dropped_before_the_name_is_squeezed() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let narrow = rendered(&app, 50, 24).join("\n");
        let line = narrow.lines().find(|l| l.contains("a.txt")).unwrap();

        assert!(
            !line.contains("0d"),
            "no room for age at 50 cells: {line:?}"
        );
        assert!(line.contains("a.txt"), "the name always survives");
    }

    #[test]
    fn the_reclaim_pane_shows_what_is_marked() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char(' '));
        app.on_key(KeyCode::Char('c'));
        while app.matching {
            app.tick();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(
            screen.contains("1 marked"),
            "the pane must show what `d` would act on:\n{screen}"
        );
    }

    #[test]
    fn opening_the_reclaim_view_says_it_is_working() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('c'));

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(
            screen.contains("matching known reclaimable"),
            "the frame drawn before the walk must explain the wait:\n{screen}"
        );
    }

    #[test]
    fn the_key_reference_comes_back_once_a_status_message_lapses() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('d'));
        app.on_key(KeyCode::Esc);

        let screen = rendered(&app, 100, 24).join("\n");
        assert!(screen.contains("cancelled"), "{screen}");
        assert!(
            !screen.contains("space mark"),
            "the note owns the footer while it is up"
        );

        app.expire_status(std::time::Instant::now() + crate::ui::app::STATUS_TTL);

        let screen = rendered(&app, 100, 24).join("\n");
        assert!(
            screen.contains("space mark"),
            "the keys have to return, not be lost for the session:\n{screen}"
        );
    }

    #[test]
    fn the_footer_advertises_the_mark_key() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(screen.contains("space mark"), "{screen}");
    }

    #[test]
    fn the_footer_points_at_the_overlay_that_holds_the_rest_of_the_keys() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        // Narrow enough that most hints are dropped: this one must not be.
        let screen = rendered(&app, 30, 24).join("\n");

        assert!(screen.contains("? keys"), "{screen}");
    }

    #[test]
    fn the_key_reference_lists_what_the_footer_cannot_fit() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('?'));

        let screen = rendered(&app, 100, 30).join("\n");

        for key in ["j", "pgdn", "ctrl+d", "esc", "S", "g", "G"] {
            assert!(
                screen.contains(key),
                "no {key:?} in the reference:\n{screen}"
            );
        }
        assert!(screen.contains("reverse the sort"), "{screen}");
        assert!(screen.contains("esc to close"), "{screen}");

        app.on_key(KeyCode::Esc);
        let screen = rendered(&app, 100, 30).join("\n");
        assert!(!screen.contains("esc to close"), "{screen}");
    }

    #[test]
    fn the_confirmation_stays_on_top_of_the_key_reference() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('d'));
        assert!(app.confirm.is_some());
        // Not reachable by keyboard — the confirmation swallows `?` — but the
        // draw order is what makes that true, so it is worth pinning down.
        app.help = true;

        let screen = rendered(&app, 100, 30).join("\n");

        assert!(screen.contains("Delete for good"), "{screen}");
        assert!(
            !screen.contains("reverse the sort"),
            "the reference must not be readable through the box:\n{screen}"
        );
    }

    /// The cells of one rendered row, so a test can ask about colour and not
    /// just about characters.
    fn row_cells(
        app: &App,
        width: u16,
        height: u16,
        containing: &str,
    ) -> Vec<ratatui::buffer::Cell> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let y = text_lines(&buffer)
            .iter()
            .position(|line| line.contains(containing))
            .unwrap_or_else(|| panic!("no row containing {containing:?}"));
        (0..width).map(|x| buffer[(x, y as u16)].clone()).collect()
    }

    /// The cells of a row's bar, split into lit and unlit segments.
    fn segments_of(
        cells: &[ratatui::buffer::Cell],
    ) -> (Vec<&ratatui::buffer::Cell>, Vec<&ratatui::buffer::Cell>) {
        let of = |glyph: char| -> Vec<&ratatui::buffer::Cell> {
            cells
                .iter()
                .filter(|cell| cell.symbol() == glyph.to_string())
                .collect()
        };
        (
            of(crate::ui::format::Bar::LIT),
            of(crate::ui::format::Bar::UNLIT),
        )
    }

    #[test]
    fn a_bar_is_drawn_as_segments_rather_than_one_solid_block() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        // Anything but the largest sibling has unlit segments to draw.
        let cells = row_cells(&app, 100, 24, "sub");
        let (lit, unlit) = segments_of(&cells);

        assert!(!lit.is_empty(), "some of the bar is reached");
        assert!(!unlit.is_empty(), "and the rest of it is still drawn");
        assert!(
            !cells.iter().any(|cell| cell.symbol() == "░"),
            "the dithered track is what this replaced"
        );
    }

    #[test]
    fn an_unlit_segment_is_the_entrys_own_colour_faded_into_its_row() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let cells = row_cells(&app, 100, 24, "sub");
        let (lit, unlit) = segments_of(&cells);
        let hot = lit[0].fg;
        let faded = unlit[0].fg;

        assert_ne!(faded, hot, "the unlit part has to read as unlit");
        assert_ne!(faded, unlit[0].bg, "and still be visible at all");
        assert_ne!(
            faded,
            theme::CURRENT_LINE,
            "a neutral grey would belong to the column rather than the entry"
        );
    }

    #[test]
    fn the_unlit_segments_stay_visible_on_the_row_under_the_cursor() {
        // The tint is mixed against the row's own background, and the row under
        // the cursor has a lighter one: mixed against the wrong ground, the
        // unlit half of the bar vanished exactly where someone is looking.
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Down);
        let name = app.name_of(app.selected_row().unwrap().id).to_string();

        let cells = row_cells(&app, 100, 24, &name);
        let (_, unlit) = segments_of(&cells);

        assert!(!unlit.is_empty(), "expected unlit segments on {name}");
        for cell in unlit {
            assert_eq!(cell.bg, theme::CURRENT_LINE, "this is the selected row");
            assert_ne!(cell.fg, cell.bg, "and its segments must still be there");
        }
    }

    #[test]
    fn the_title_says_which_way_round_the_sort_is() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        assert!(rendered(&app, 100, 24).join("\n").contains("by size ↓"));

        app.on_key(KeyCode::Char('S'));

        assert!(rendered(&app, 100, 24).join("\n").contains("by size ↑"));
    }

    /// Rows the tree pane actually drew. Every row carries a percentage and
    /// nothing else on screen does.
    fn drawn_rows(screen: &[String]) -> usize {
        screen.iter().filter(|line| line.contains('%')).count()
    }

    #[test]
    fn the_pane_draws_as_many_rows_as_the_app_is_told_it_can() {
        // The figure the app pages and scrolls by has to be the figure the
        // renderer honours, or a page key moves by the wrong amount.
        let fx = Fixture::build();
        let app = app_over(&fx);
        let total = app.rows().len();

        for height in [10u16, 12, 16, 19, 24, 40] {
            let promised = visible_rows(Size { width: 100, height }).min(total);
            assert_eq!(
                drawn_rows(&rendered(&app, 100, height)),
                promised,
                "at height {height}"
            );
        }
    }

    #[test]
    fn a_scrolled_pane_still_shows_what_is_below_the_cursor() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        // Four visible rows over five entries, cursor on the fourth: the old
        // viewport pinned it to the bottom row and hid the fifth.
        let height = 12;
        assert_eq!(visible_rows(Size { width: 100, height }), 4);
        let last = last_row_name(&app);
        app.set_viewport(4);
        app.on_key(KeyCode::Down);
        app.on_key(KeyCode::Down);
        app.on_key(KeyCode::Down);
        assert_eq!(app.selected, 3);

        let screen = rendered(&app, 100, height).join("\n");

        assert!(
            screen.contains(&last),
            "the row below the cursor is off screen:\n{screen}"
        );
    }

    #[test]
    fn the_last_row_can_be_reached_and_is_drawn_at_the_bottom() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.set_viewport(4);
        app.on_key(KeyCode::Char('G'));

        let screen = rendered(&app, 100, 12);
        let last = last_row_name(&app);

        assert!(
            screen.iter().any(|line| line.contains(&last)),
            "{}",
            screen.join("\n")
        );
        assert_eq!(drawn_rows(&screen), 4, "a full pane, no blank rows");
    }

    #[test]
    fn the_footer_offers_the_keys_that_get_a_path_out_of_the_tool() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let screen = rendered(&app, 100, 24).join("\n");

        assert!(screen.contains("y copy"), "{screen}");
        assert!(screen.contains("o finder"), "{screen}");
    }

    #[test]
    fn key_hints_drop_whole_entries_rather_than_running_off_the_edge() {
        for width in [0usize, 1, 9, 24, 40, 80, 100, 200] {
            let rendered: String = key_hints(width)
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert!(
                rendered.chars().count() <= width.max(1),
                "{width} cells produced {rendered:?}"
            );
            assert!(
                !rendered.contains("recl") || rendered.contains("reclaim"),
                "a hint was cut in half at {width}: {rendered:?}"
            );
        }

        // Widest first: the ones you cannot guess must survive a narrow footer.
        let narrow: String = key_hints(24)
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(narrow.contains("↵ enter"), "{narrow:?}");
        assert!(!narrow.contains("rescan"), "{narrow:?}");
    }

    #[test]
    fn survives_a_terminal_too_small_for_the_full_layout() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        // Must not panic: ratatui will happily subtract past zero if the
        // layout hard-codes heights the terminal cannot supply.
        let _ = rendered(&app, 20, 4);
        let _ = rendered(&app, 4, 2);
    }
}
