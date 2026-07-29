//! guma — a parallel macOS disk analyzer.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use clap::Parser;
use clap::builder::styling;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use guma::export::{self, Snapshot, snapshot};
use guma::recipes::{self, Found, Reclaim};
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
  guma --print --reclaim        a reclaim report, for a script or a log
  guma --json > scan.json       an ncdu-compatible export
  guma --save last-week.snap    keep this scan to compare against later
  guma --diff last-week.snap    what has grown since that scan

Keys:
  ↵ descend   ⌫ ascend   space mark   d delete     s sort   S reverse
  j k ↓ ↑     g G        home end     pgup pgdn    ? all of the keys
  r rescan    c reclaim  / filter     ctrl+d delete without confirming
  y copy path to the clipboard        o reveal in the Finder
  esc clear the filter, then the marks
  q quit

Deletion is permanent — not the Trash, which sits on the same volume and so
frees nothing. Every deletion asks you to type 'delete' first, and a denylist
refuses anything macOS needs to boot.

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
    #[arg(long, conflicts_with_all = ["json", "save", "diff"])]
    print: bool,

    /// How many entries --print and --diff should list
    #[arg(long, value_name = "N", default_value_t = 20)]
    top: usize,

    /// Write the tree to stdout as ncdu-compatible JSON
    #[arg(long, conflicts_with_all = ["save", "diff"])]
    json: bool,

    /// Save this scan for a later --diff
    #[arg(long, value_name = "FILE", conflicts_with = "diff")]
    save: Option<PathBuf>,

    /// Report what changed since a saved scan
    #[arg(long, value_name = "FILE")]
    diff: Option<PathBuf>,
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

    // Every headless mode ahead of the interface, so a flag combination never
    // silently opens a full-screen interface when a file was asked for.
    if args.json {
        return write_json(&root, workers);
    }
    if let Some(saved) = args.diff.clone() {
        return diff_against(&root, workers, &saved, &args);
    }
    if let Some(destination) = args.save.clone() {
        return save_snapshot(&root, workers, &destination, &args);
    }
    if args.print {
        report(&root, workers, &args)
    } else {
        interactive(&root, workers, &args)
    }
}

/// The floor a snapshot records at: `--min-size` when given, or a sensible
/// default that keeps a home-directory snapshot small.
fn snapshot_floor(args: &Args) -> u64 {
    args.min_size.unwrap_or(snapshot::DEFAULT_FLOOR)
}

/// Stream the whole tree to stdout in ncdu's format.
fn write_json(root: &Path, workers: usize) -> io::Result<()> {
    let state = scan_blocking(root, workers)?;
    let stdout = io::stdout();
    // Locked and buffered: this writes a line per filesystem entry, and an
    // unbuffered `write` per node turns a seven-second scan into minutes.
    let mut out = io::BufWriter::with_capacity(256 * 1024, stdout.lock());
    export::ncdu::write(&state, &mut out, export::now())
}

fn save_snapshot(root: &Path, workers: usize, destination: &Path, args: &Args) -> io::Result<()> {
    let state = scan_blocking(root, workers)?;
    let snapshot = Snapshot::capture(&state, snapshot_floor(args), export::now());
    let mut file = io::BufWriter::new(std::fs::File::create(destination)?);
    snapshot.write(&mut file)?;

    eprintln!(
        "saved {} directories over {} to {}",
        guma::ui::format::thousands(snapshot.sizes.len() as u64),
        human_bytes(snapshot.floor),
        destination.display()
    );
    Ok(())
}

fn diff_against(root: &Path, workers: usize, saved: &Path, args: &Args) -> io::Result<()> {
    // Read and parsed before the scan, and reported as a plain sentence rather
    // than a propagated io::Error: pointing `--diff` at the wrong file is an
    // ordinary mistake, and spending seven seconds walking a volume before
    // saying so would be rude on top of unhelpful.
    let before = std::fs::read_to_string(saved)
        .map_err(|why| format!("{}: {why}", saved.display()))
        .and_then(|text| Snapshot::parse(&text));
    let before = match before {
        Ok(snapshot) => snapshot,
        Err(why) => {
            eprintln!("guma: {why}");
            eprintln!("       --diff takes a file written by --save");
            std::process::exit(2);
        }
    };

    let state = scan_blocking(root, workers)?;
    let after = Snapshot::capture(&state, snapshot_floor(args), export::now());
    if let Some(complaint) = export::mismatch(&before, &after) {
        eprintln!("guma: {complaint}");
    }

    for line in diff_lines(&before, &after, args.top) {
        println!("{line}");
    }
    Ok(())
}

/// The lines a `--diff` prints.
///
/// Split out from the I/O so the arithmetic and the wording can be asserted
/// directly. Growth first because that is the question being asked, but
/// shrinkage is on the same list rather than a separate section: a directory
/// that shrank by 30 GB is exactly as interesting as one that grew by 30 GB when
/// you are trying to work out what happened.
fn diff_lines(before: &Snapshot, after: &Snapshot, top: usize) -> Vec<String> {
    let changes = export::compare(before, after);
    let mut lines = vec![format!(
        "{} · {} changed of {} directories",
        after.root.display(),
        guma::ui::format::thousands(changes.len() as u64),
        guma::ui::format::thousands(after.sizes.len() as u64),
    )];
    if changes.is_empty() {
        lines.push("  nothing moved".to_string());
        return lines;
    }

    for change in changes.iter().take(top) {
        let delta = change.delta();
        let note = if change.appeared() {
            "new".to_string()
        } else if change.vanished() {
            "gone".to_string()
        } else {
            format!("was {}", human_bytes(change.before))
        };
        // Sign and figure padded as one field. Padding between them puts the
        // `+` at the far left of the column, where it reads as a bullet rather
        // than as the direction the number moved.
        let sign = if delta > 0 { '+' } else { '-' };
        let moved = format!("{sign}{}", human_bytes(delta.unsigned_abs()));
        lines.push(format!("  {moved:>10}  {:<44}  {note}", change.path));
    }
    if changes.len() > top {
        lines.push(format!("  and {} more", changes.len() - top));
    }
    lines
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

/// The reclaim section of a `--print` report: what each recipe would free, and
/// how to free it.
///
/// The instruction column is the point, exactly as it is in the interface —
/// several of the biggest wins are not deletions, and a report that listed them
/// as though they were would be worse than no report. Returned as lines rather
/// than printed so the layout can be asserted without a subprocess.
fn reclaim_lines(found: &[Found], floor: u64, top: usize) -> Vec<String> {
    let total: u64 = found.iter().map(|hit| hit.bytes).sum();
    let mut lines = vec![format!(
        "reclaimable · {} in {} places",
        human_bytes(total),
        found.len()
    )];
    for hit in found.iter().filter(|hit| hit.bytes >= floor).take(top) {
        let label = if hit.count() > 1 {
            format!("{} ×{}", hit.recipe.name, hit.count())
        } else {
            hit.recipe.name.to_string()
        };
        let how = match hit.recipe.reclaim {
            Reclaim::Delete => "safe to delete",
            Reclaim::Command(command) => command,
        };
        lines.push(format!(
            "  {:>9}  {label:<28}  {how}",
            human_bytes(hit.bytes)
        ));
    }
    lines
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

    // Asked for specifically, so it leads. The rest of the report follows,
    // because "what else is big" is the next question either way.
    if args.reclaim {
        println!();
        for line in reclaim_lines(
            &recipes::find(&state, recipes::RECIPES, &recipes::home()),
            floor,
            top,
        ) {
            println!("{line}");
        }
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

    // Quitting mid-deletion waits for it rather than leaving a half-removed
    // directory behind. Said out loud, because the interface is already gone and
    // an unexplained pause at the shell looks like a hang.
    if app.is_deleting() {
        eprintln!("guma: finishing the deletion before exiting…");
    }

    // The scan threads borrow shared state; stop them and let them finish
    // before the process tears down the arena they are writing into.
    app.shutdown();
    result
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> io::Result<()> {
    loop {
        // A page key moves by whatever the list pane can show, and only the
        // layout knows how tall that is. Handed over before the frame it
        // describes, so a resize is accounted for by the next keypress.
        app.set_viewport(render::visible_rows(terminal.size()?));

        // Draw before ticking so a state the tick is about to replace -- the
        // reclaim view's "matching" frame -- reaches the screen first.
        terminal.draw(|frame| render::draw(frame, app))?;
        app.tick();

        if event::poll(FRAME)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Char('c') if ctrl => return Ok(()),
                // Held here rather than in on_key, which sees only the key code:
                // ctrl+d and a plain d must not mean the same thing.
                KeyCode::Char('d') if ctrl => app.delete_now(),
                code => app.on_key(code),
            }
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
    use guma::recipes::{Recipe, Target};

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

    fn hit(name: &'static str, reclaim: Reclaim, bytes: u64, count: usize) -> Found {
        Found {
            recipe: Recipe {
                name,
                target: Target::AnyDirNamed(name),
                reclaim,
                note: "n/a",
                only_if: None,
                requires: None,
            },
            nodes: (0..count as u32).map(guma::scan::arena::NodeId).collect(),
            example: PathBuf::from("/somewhere"),
            bytes,
            marked: 0,
        }
    }

    fn snapshot_of(pairs: &[(&str, u64)]) -> Snapshot {
        Snapshot {
            root: PathBuf::from("/Users/adam"),
            taken: 0,
            floor: snapshot::DEFAULT_FLOOR,
            sizes: pairs
                .iter()
                .map(|(path, bytes)| (path.to_string(), *bytes))
                .collect(),
        }
    }

    #[test]
    fn a_diff_leads_with_the_biggest_movement_and_says_which_way() {
        let before = snapshot_of(&[
            ("carvago/guma", 1_000_000_000),
            ("Downloads", 4_000_000_000),
        ]);
        let after = snapshot_of(&[
            ("carvago/guma", 3_000_000_000),
            ("Downloads", 4_000_000_000),
        ]);

        let lines = diff_lines(&before, &after, 20);

        assert!(lines[0].contains("/Users/adam"), "{:?}", lines[0]);
        assert!(lines[0].contains("1 changed of 2"), "{:?}", lines[0]);
        assert!(lines[1].contains("+2.0G"), "{:?}", lines[1]);
        assert!(lines[1].contains("carvago/guma"), "{:?}", lines[1]);
        assert!(lines[1].contains("was 1.0G"), "{:?}", lines[1]);
    }

    #[test]
    fn a_diff_marks_what_arrived_and_what_went() {
        let before = snapshot_of(&[("gone", 9_000_000_000)]);
        let after = snapshot_of(&[("arrived", 2_000_000_000)]);

        let lines = diff_lines(&before, &after, 20).join("\n");

        assert!(lines.contains("-9.0G"), "{lines}");
        assert!(lines.contains("gone"), "{lines}");
        assert!(lines.contains("+2.0G"), "{lines}");
        assert!(lines.contains("new"), "{lines}");
    }

    #[test]
    fn a_diff_of_an_unchanged_tree_says_so_rather_than_printing_a_bare_heading() {
        let same = snapshot_of(&[("a", 5_000_000)]);

        let lines = diff_lines(&same, &same, 20);

        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("nothing moved"), "{:?}", lines[1]);
    }

    #[test]
    fn a_diff_accounts_for_what_it_did_not_list() {
        let before = snapshot_of(&[("a", 1), ("b", 1), ("c", 1)]);
        let after = snapshot_of(&[("a", 9_000_000), ("b", 8_000_000), ("c", 7_000_000)]);

        let lines = diff_lines(&before, &after, 2);

        assert!(
            lines.last().unwrap().contains("and 1 more"),
            "a silent cut-off reads as 'that was everything': {lines:?}"
        );
    }

    #[test]
    fn the_reclaim_report_says_what_to_free_and_how_to_free_it() {
        let found = vec![
            hit("node_modules", Reclaim::Delete, 14_400_000_000, 1656),
            hit(
                "Docker virtual disk",
                Reclaim::Command("Docker Desktop → resize disk image"),
                11_000_000_000,
                1,
            ),
        ];

        let lines = reclaim_lines(&found, 0, 20);

        assert!(
            lines[0].contains("25.4G in 2 places"),
            "the headline should total the lot: {:?}",
            lines[0]
        );
        assert!(
            lines[1].contains("node_modules ×1656") && lines[1].contains("safe to delete"),
            "{:?}",
            lines[1]
        );
        assert!(
            lines[2].contains("resize disk image"),
            "a recipe that must not be deleted has to say so in a report too: {:?}",
            lines[2]
        );
    }

    #[test]
    fn the_reclaim_report_honours_min_size_and_top() {
        let found = vec![
            hit("big", Reclaim::Delete, 2_000_000_000, 1),
            hit("small", Reclaim::Delete, 1_000, 1),
        ];

        let listed = reclaim_lines(&found, 1_000_000, 20);
        assert_eq!(listed.len(), 2, "headline plus the one above the floor");
        assert!(listed[1].contains("big"));

        assert_eq!(reclaim_lines(&found, 0, 1).len(), 2, "--top caps the list");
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
