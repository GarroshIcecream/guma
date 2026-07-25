//! guma — a parallel macOS disk analyzer.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use clap::Parser;
use clap::builder::styling;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use guma::scan::engine::{default_workers, scan_blocking, spawn_scan};
use guma::ui::app::App;
use guma::ui::format::{human_bytes, parse_size};
use guma::ui::render;
use guma::ui::theme;

/// Redraw budget. Fast enough to feel live, slow enough that the scan threads
/// keep the disk busy rather than the terminal.
const FRAME: Duration = Duration::from_millis(33);

/// Where the user's data actually lives. `/` is the sealed system volume and
/// holds barely a tenth of what a Mac reports as used.
const DATA_VOLUME: &str = "/System/Volumes/Data";

/// Reading this requires Full Disk Access, so it doubles as a probe.
const TCC_PROBE: &str = "/Library/Application Support/com.apple.TCC/TCC.db";

/// Help in the same palette as the interface it describes.
///
/// clap does this through `anstyle`, which it already depends on, so matching
/// the Dracula theme costs no new dependency — and the channels come from
/// [`theme::rgb`] so the two cannot drift apart.
const fn rgb((r, g, b): (u8, u8, u8)) -> Option<styling::Color> {
    Some(styling::Color::Rgb(styling::RgbColor(r, g, b)))
}

const HELP_STYLES: styling::Styles = styling::Styles::styled()
    .header(
        styling::Style::new()
            .bold()
            .fg_color(rgb(theme::rgb::PURPLE)),
    )
    .usage(styling::Style::new().bold().fg_color(rgb(theme::rgb::PINK)))
    .literal(styling::Style::new().fg_color(rgb(theme::rgb::CYAN)))
    .placeholder(styling::Style::new().fg_color(rgb(theme::rgb::COMMENT)))
    .valid(styling::Style::new().fg_color(rgb(theme::rgb::GREEN)))
    .invalid(styling::Style::new().fg_color(rgb(theme::rgb::ORANGE)))
    .error(styling::Style::new().bold().fg_color(rgb(theme::rgb::RED)));

const EXAMPLES: &str = "\
Examples:
  guma                          scan the current directory
  guma ~/Library                scan somewhere specific
  guma /System/Volumes/Data     scan the whole data volume
  guma --reclaim                open straight into known reclaimable locations
  guma --min-size 100M          hide the long tail of small entries
  guma --print --top 30 /opt    a report, no interface

Keys:
  ↵ descend   ⌫ ascend   space mark   d trash   s sort
  r rescan    c reclaim  / filter     q quit

For a whole-volume scan, grant your terminal Full Disk Access in System
Settings → Privacy & Security. Without it macOS hides whole subtrees and the
total is a lower bound; the header keeps a count of what could not be read.";

#[derive(Parser, Debug)]
#[command(
    name = "guma",
    version,
    about = "Find out what is actually using your disk",
    long_about = "Find out what is actually using your disk.\n\n\
                  Walks a volume in parallel, reports what is really on disk \
                  rather than what files claim, and offers known reclaimable \
                  locations with the right way to reclaim each one.",
    after_help = EXAMPLES,
    styles = HELP_STYLES,
)]
struct Args {
    /// Directory to scan [default: the current directory]
    #[arg(value_name = "PATH")]
    path: Option<PathBuf>,

    /// Open straight into known reclaimable locations
    #[arg(short = 'c', long)]
    reclaim: bool,

    /// Hide entries smaller than this, e.g. 100M or 2G
    #[arg(short = 'm', long, value_name = "SIZE", value_parser = parse_size)]
    min_size: Option<u64>,

    /// Print a report instead of opening the interface
    #[arg(long)]
    print: bool,

    /// How many entries --print should list
    #[arg(long, value_name = "N", default_value_t = 20)]
    top: usize,
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    let root = args.path.clone().unwrap_or_else(default_root);
    let workers = default_workers();

    if !root.is_dir() {
        eprintln!("guma: {} is not a directory", root.display());
        std::process::exit(2);
    }
    warn_if_no_full_disk_access(&root);
    warn_if_scanning_the_sealed_volume(&root);

    if args.print {
        report(&root, workers, &args)
    } else {
        interactive(&root, workers, &args)
    }
}

/// Where to scan when nothing is named: here.
///
/// Most of the time the question is "what is big in this project", not "what is
/// big on this disk", and the whole-volume answer is a keystroke away.
fn default_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Scanning `/` is legal and almost never what someone means.
///
/// On modern macOS `/` is the sealed system volume; everything a user owns is
/// on the data volume, reached through firmlinks. The scan will not cross onto
/// it — they are different devices — so a total of about a tenth of the disk is
/// correct and thoroughly misleading.
fn warn_if_scanning_the_sealed_volume(root: &Path) {
    if root == Path::new("/") && Path::new(DATA_VOLUME).is_dir() {
        eprintln!(
            "guma: / is the sealed system volume. Your files are on the data\n\
             \x20     volume: try `guma {DATA_VOLUME}`."
        );
    }
}

/// Without Full Disk Access the scan silently misses whole subtrees, so say so
/// up front rather than letting the user trust a total that is too low.
fn warn_if_no_full_disk_access(root: &Path) {
    let system_wide = root.starts_with("/System") || root == Path::new("/");
    if !system_wide || std::fs::File::open(TCC_PROBE).is_ok() {
        return;
    }
    eprintln!(
        "guma: no Full Disk Access — some directories will be unreadable and the\n\
         \x20     total will be too low. Grant it to your terminal in System Settings →\n\
         \x20     Privacy & Security → Full Disk Access. The header shows how many\n\
         \x20     directories were denied."
    );
}

fn report(root: &Path, workers: usize, args: &Args) -> io::Result<()> {
    let top = args.top;
    let floor = args.min_size.unwrap_or(0);
    let state = scan_blocking(root, workers)?;
    let elapsed = state.elapsed();

    let stats = &state.stats;
    let files = stats.files.load(Ordering::Relaxed);
    let dirs = stats.dirs.load(Ordering::Relaxed);

    println!("{}", state.root_path.display());
    println!(
        "{} in {} files across {} dirs · {:.2}s · {:.0} entries/s",
        human_bytes(state.total_bytes()),
        guma::ui::format::thousands(files),
        guma::ui::format::thousands(dirs),
        elapsed.as_secs_f64(),
        (files + dirs) as f64 / elapsed.as_secs_f64().max(0.001),
    );
    let denied = stats.denied.load(Ordering::Relaxed);
    if denied > 0 {
        println!("{denied} directories could not be read; the total is a lower bound");
    }

    let mut children: Vec<_> = state
        .arena
        .get(state.root)
        .children()
        .iter()
        .map(|id| state.arena.get(*id))
        .collect();
    children.sort_by_key(|node| std::cmp::Reverse(node.total()));

    // --min-size means the same thing here as it does in the interface.
    println!("\nlargest entries");
    for node in children
        .iter()
        .filter(|node| node.total() >= floor)
        .take(top)
    {
        println!("  {:>9}  {}", human_bytes(node.total()), node.name);
    }

    println!("\nlargest files");
    for (bytes, path) in stats
        .top
        .snapshot()
        .into_iter()
        .filter(|(bytes, _)| *bytes >= floor)
        .take(top)
    {
        println!("  {:>9}  {}", human_bytes(bytes), path.display());
    }

    Ok(())
}

fn interactive(root: &Path, workers: usize, args: &Args) -> io::Result<()> {
    let (state, scan) = spawn_scan(root, workers)?;
    let mut app = App::new(state);
    app.attach(scan, workers);
    app.min_size = args.min_size.unwrap_or(0);
    if args.reclaim {
        app.open_reclaim();
    }

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app);
    ratatui::restore();

    // The scan threads borrow shared state; stop them and let them finish
    // before the process tears down the arena they are writing into.
    app.shutdown();
    result
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> io::Result<()> {
    loop {
        // Draw before ticking so a state the tick is about to replace -- the
        // reclaim view's "matching" frame -- reaches the screen first.
        terminal.draw(|frame| render::draw(frame, app))?;
        app.tick();

        if event::poll(FRAME)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            let quit_combo =
                key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
            if quit_combo {
                return Ok(());
            }
            app.on_key(key.code);
        }

        if app.should_quit {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_command_line_definition_is_internally_consistent() {
        // Catches duplicate short flags, bad value names, and the other
        // definition mistakes that otherwise only show up when a user hits one.
        Args::command().debug_assert();
    }

    #[test]
    fn sizes_are_accepted_the_way_the_interface_prints_them() {
        let args = Args::try_parse_from(["guma", "--min-size", "500M"]).unwrap();
        assert_eq!(args.min_size, Some(500_000_000));
    }

    #[test]
    fn an_unparseable_size_is_rejected_with_a_usable_message() {
        let error = Args::try_parse_from(["guma", "--min-size", "huge"])
            .unwrap_err()
            .to_string();
        assert!(error.contains("try 500M"), "got {error}");
    }

    #[test]
    fn the_help_shows_how_to_use_the_thing_not_just_what_the_flags_are() {
        let help = Args::command().render_long_help().to_string();
        assert!(help.contains("Examples:"), "no examples in help");
        assert!(help.contains("space mark"), "no key reference in help");
        assert!(
            help.contains("Full Disk Access"),
            "no mention of the caveat"
        );
    }

    #[test]
    fn defaults_match_what_the_help_promises() {
        let args = Args::try_parse_from(["guma"]).unwrap();
        assert_eq!(args.path, None, "help says the current directory");
        assert_eq!(args.min_size, None);
        assert!(!args.reclaim);
        assert_eq!(args.top, 20);
    }

    #[test]
    fn no_argument_means_here() {
        assert_eq!(default_root(), std::env::current_dir().unwrap());
    }

    #[test]
    fn a_named_directory_still_wins() {
        let args = Args::try_parse_from(["guma", "/opt"]).unwrap();
        assert_eq!(args.path, Some(PathBuf::from("/opt")));
    }
}
