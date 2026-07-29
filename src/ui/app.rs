//! Application state and key dispatch.
//!
//! Kept free of rendering and of terminal I/O so that every interaction is
//! testable by pressing keys and inspecting state.

use std::cell::{Ref, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::KeyCode;

use crate::fs::attrlist::EntryKind;
use crate::fs::volume::{self, Volume};
use crate::recipes::{self, Found, Reclaim};
use crate::scan::arena::NodeId;
use crate::scan::engine::{self, ScanState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Size,
    Name,
    /// Oldest first: what you have not touched is what you can spare.
    Age,
}

impl Sort {
    fn next(self) -> Sort {
        match self {
            Sort::Size => Sort::Name,
            Sort::Name => Sort::Age,
            Sort::Age => Sort::Size,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Sort::Size => "size",
            Sort::Name => "name",
            Sort::Age => "age",
        }
    }
}

/// A cursor movement, in rows or to an end of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Up(usize),
    Down(usize),
    Top,
    Bottom,
}

/// Where the cursor lands after `step` in a list of `len` rows.
///
/// Pure and free of [`App`] so the awkward cases — an empty list, a jump past
/// either end — are testable as arithmetic rather than through a scan.
pub fn stepped(selected: usize, len: usize, step: Step) -> usize {
    let last = len.saturating_sub(1);
    match step {
        Step::Up(rows) => selected.saturating_sub(rows),
        Step::Down(rows) => selected.saturating_add(rows).min(last),
        Step::Top => 0,
        Step::Bottom => last,
    }
}

/// Rows of context kept between the cursor and the edge of a scrolled pane.
///
/// The point of the margin: a cursor pinned to the bottom row can be moved down
/// but never *aimed*, because what it is about to move onto is off screen.
const SCROLLOFF: usize = 3;

/// First visible row of a pane `visible` rows tall listing `len` rows with the
/// cursor on `selected`, given where the pane was scrolled to last.
///
/// Normalises `scroll` rather than trusting it. The renderer calls this with
/// whatever the app last settled on, so a terminal resize — or a cursor moved
/// by something other than a keypress, like the jump out of the reclaim list —
/// cannot leave the cursor off screen. One function, both callers, so the app's
/// idea of the window and the drawn window can never disagree.
pub fn scrolled(scroll: usize, selected: usize, len: usize, visible: usize) -> usize {
    if visible == 0 || len <= visible {
        return 0;
    }
    // A short pane has no room for the full margin; half of it is the most that
    // can be given away before the cursor has nowhere left to sit.
    let margin = SCROLLOFF.min(visible.saturating_sub(1) / 2);
    let furthest = len - visible;
    let offset = scroll.min(furthest);
    // Above the window or inside its top margin: pull the window up to suit.
    let offset = offset.min(selected.saturating_sub(margin));
    // Below the window or inside its bottom margin: push it down. Clamped last,
    // so the final page shows the end of the list rather than empty rows.
    let lowest = (selected + margin + 1).saturating_sub(visible);
    offset.max(lowest).min(furthest)
}

/// Which pane has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Tree,
    /// Known reclaimable locations, matched against the scan.
    Reclaim,
}

/// One line in the tree pane.
///
/// `Copy`, and deliberately without the entry's name: a listing is rebuilt
/// whenever the tree under it moves, and a `String` per child made that the
/// most expensive thing the interface did. The arena already owns every name —
/// [`App::name_of`] borrows it from there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub id: NodeId,
    pub bytes: u64,
    pub kind: EntryKind,
    pub denied: bool,
    pub marked: bool,
    /// Newest modification anywhere beneath this entry, as Unix seconds.
    pub modified: i64,
}

/// The listing, and what it was built from.
#[derive(Default)]
struct RowCache {
    key: Option<RowsKey>,
    rows: Vec<Row>,
    /// How many times the listing has been built from the tree. Kept so the
    /// tests can hold the line on the caching, which is otherwise invisible:
    /// every observable answer is the same either way, only slower.
    builds: u64,
}

/// Everything [`App::rows`] reads, in a form that is cheap to compare.
///
/// Every field is a counter, a flag or a copy — nothing in here walks the tree,
/// so establishing that the cached listing still stands costs nothing next to
/// building another one.
#[derive(PartialEq, Eq)]
struct RowsKey {
    /// Which scan this listing belongs to. Without it a rescan that happened to
    /// arrive at the same counters would leave the previous tree's node ids on
    /// screen, naming whatever now occupies those slots.
    epoch: u64,
    cwd: NodeId,
    sort: Sort,
    reverse: bool,
    min_size: u64,
    filter: String,
    marked: usize,
    removed: usize,
    /// The directory's own total, which climbs while the scan is still adding to
    /// it and takes the size order with it.
    bytes: u64,
    /// How many nodes the arena holds, so children appearing under a directory
    /// whose bytes have not moved still count as a change.
    nodes: usize,
}

/// One item queued for deletion.
#[derive(Debug, Clone)]
pub struct Doomed {
    pub node: NodeId,
    pub path: PathBuf,
    pub bytes: u64,
}

/// A deletion in flight on its own thread.
struct Removing {
    /// Yields one outcome per target, in the order they were handed over.
    job: std::thread::JoinHandle<Vec<Result<(), String>>>,
    /// Kept so the results can be paired back up with their nodes, and so the
    /// progress line can weigh what has gone so far.
    targets: Vec<Doomed>,
    /// How many targets the worker has finished with. Read every frame.
    done: Arc<AtomicUsize>,
    /// When it started, which is all the spinner in the footer needs.
    started: Instant,
}

/// The typed-confirmation modal.
#[derive(Debug, Clone)]
pub struct Confirm {
    pub targets: Vec<Doomed>,
    /// Marked items the denylist refused, listed so their absence is explained.
    pub skipped: Vec<String>,
    pub typed: String,
}

impl Confirm {
    /// The word every deletion is confirmed with, single item or batch.
    ///
    /// Asking one item for its own name looked like the stronger guard, but the
    /// name is on screen: it gets copied character by character instead of read,
    /// and the effort scales with how long it happens to be. One word, always
    /// the same, is a habit worth having — and `ctrl+d` exists for anyone who
    /// does not want a box at all.
    pub const REQUIRED: &'static str = "delete";

    /// Deletion stays disabled until the required text has been typed in full.
    pub fn is_armed(&self) -> bool {
        self.typed == Self::REQUIRED
    }

    pub fn bytes(&self) -> u64 {
        self.targets.iter().map(|item| item.bytes).sum()
    }
}

pub struct App {
    pub state: Arc<ScanState>,
    pub cwd: NodeId,
    pub selected: usize,
    /// First visible row of the tree pane. A hint: the renderer normalises it
    /// through [`scrolled`] rather than taking it as given.
    pub scroll: usize,
    pub sort: Sort,
    /// Flip the sort key's direction. Held apart from [`Sort`] so `s` keeps
    /// cycling the key while `S` reverses whichever key is in force.
    pub sort_reverse: bool,
    /// Rows the focused list pane can show, handed over by the renderer each
    /// frame. Paging is decided here but only the layout knows how tall the
    /// pane is; the default only ever applies before the first draw.
    pub viewport: usize,
    /// The key reference overlay, which lists what the one-line footer cannot.
    pub help: bool,
    pub filter: String,
    pub editing_filter: bool,
    pub marked: BTreeSet<NodeId>,
    pub confirm: Option<Confirm>,
    /// A transient note in the footer. Read through the field, written through
    /// [`App::set_status`], which stamps it so it can expire.
    pub status: Option<String>,
    status_at: Instant,
    pub should_quit: bool,
    /// Nodes deleted this session, hidden from the tree.
    pub removed: BTreeSet<NodeId>,
    /// Cached disk capacity. Querying it costs a `getfsstat` plus a
    /// `getattrlist` per volume, which is not worth paying thirty times a
    /// second; it does need refreshing, since deleting something changes it.
    pub volume: Option<Volume>,
    volume_read_at: Instant,
    /// Where `~` points when matching recipes. Held rather than read from the
    /// environment at match time, so nothing has to mutate a global to test it.
    pub home: PathBuf,
    /// Entries below this are hidden. Set from --min-size.
    pub min_size: u64,
    pub view: View,
    /// Recipe matches, recomputed each time the view is opened.
    pub found: Vec<Found>,
    pub found_selected: usize,
    /// First visible row of the reclaim pane, on the same terms as [`Self::scroll`].
    pub found_scroll: usize,
    /// True until the first match lands: there is nothing to show yet.
    /// Later re-matches leave it false so the results stay on screen.
    pub matching: bool,
    found_matched_at: Instant,
    /// A match in flight. Matching walks the whole tree, which on a full volume
    /// is a tenth of a second — three dropped frames if done on this thread.
    matcher: Option<std::thread::JoinHandle<Vec<Found>>>,
    /// How long the last match took, used to keep the matcher's duty cycle low
    /// while the scan is competing for the same cores.
    last_match_cost: Duration,
    /// Whether a match has been started since the scan finished.
    ///
    /// Every match before that one saw a partial tree, so the list it produced
    /// can be missing anything the walk had not reached yet — including a
    /// `.venv` whose `pyvenv.cfg` had not been recorded when the matcher went
    /// past it. Exactly one more match once the walk is done settles it.
    matched_since_finish: bool,
    /// The running scan, so a rescan can stop it before starting another.
    scan: Option<std::thread::JoinHandle<()>>,
    workers: usize,
    /// Where the cursor was before a rescan. A fresh scan has not reached that
    /// directory yet, so the walk back down happens on later frames.
    pending_cwd: Option<PathBuf>,
    /// A deletion in flight. One at a time: a second batch would race the first
    /// for the same nodes, and there is nothing useful to do with two.
    removing: Option<Removing>,
    /// The current listing, rebuilt only when [`RowsKey`] says it must be.
    ///
    /// Behind a `RefCell` because the renderer holds `&App` and asks for this
    /// once a frame, the tick asks again, and every cursor key asks a third
    /// time. Built afresh for each of those, a flat cache directory of tens of
    /// thousands of entries cost that many allocations and a full sort, thirty
    /// times a second.
    rows: RefCell<RowCache>,
    /// Which walk the tree in hand is. Bumped by [`Self::rescan`] so that no
    /// cached listing outlives the arena it describes.
    epoch: u64,
    /// The biggest-files list as of the last look.
    ///
    /// The scan's own list lives behind the mutex that every worker offering a
    /// file has to take, and drawing it meant cloning a few hundred paths and
    /// re-sorting them per frame — on that same lock. This is what the pane
    /// reads instead.
    biggest: Vec<(u64, PathBuf)>,
    biggest_version: u64,
    biggest_read_at: Instant,
    /// What the tree and the marks looked like when [`Self::refresh_found`] last
    /// ran. `None` means the next tick must run it regardless.
    found_signature: Option<(u64, usize, usize)>,
}

/// Pane height assumed until the first frame reports the real one. Only page
/// keys pressed before anything has been drawn can ever see it.
const DEFAULT_VIEWPORT: usize = 20;

/// How stale the capacity figures are allowed to get.
const VOLUME_REFRESH: Duration = Duration::from_secs(1);

/// How often the biggest-files pane may re-read the scan's list.
///
/// Only ever pays for itself when the list has actually changed — see
/// [`crate::scan::stats::TopFiles::version`] — but even then, five times a
/// second is as fast as a list of two hundred files needs to settle, and it
/// keeps the render thread off a lock the workers are using.
const TOP_REFRESH: Duration = Duration::from_millis(200);

/// How often to look for new recipe matches while a scan is still running.
const REMATCH_INTERVAL: Duration = Duration::from_millis(750);

/// How long a note holds the footer before the key reference comes back.
///
/// The footer has one row and two jobs: say what just happened, and say which
/// keys do what. A note that never lapses wins that argument permanently — one
/// cancelled deletion and the keys are gone for the rest of the session. Long
/// enough to read a sentence, short enough that the keys are never far away.
pub const STATUS_TTL: Duration = Duration::from_secs(4);

impl App {
    pub fn new(state: Arc<ScanState>) -> App {
        let cwd = state.root;
        let cwd_path = state.root_path.clone();
        // Version before list, never after: a snapshot that turns out to be
        // newer than the version recorded beside it costs one redundant refresh,
        // where the other order would miss an update altogether.
        let biggest_version = state.stats.top.version();
        let biggest = state.stats.top.snapshot();
        App {
            state,
            cwd,
            selected: 0,
            scroll: 0,
            sort: Sort::Size,
            sort_reverse: false,
            viewport: DEFAULT_VIEWPORT,
            help: false,
            filter: String::new(),
            editing_filter: false,
            marked: BTreeSet::new(),
            confirm: None,
            status: None,
            status_at: Instant::now(),
            should_quit: false,
            removed: BTreeSet::new(),
            volume: volume::for_path(&cwd_path).ok(),
            volume_read_at: Instant::now(),
            home: recipes::home(),
            min_size: 0,
            view: View::Tree,
            found: Vec::new(),
            found_selected: 0,
            found_scroll: 0,
            matching: false,
            found_matched_at: Instant::now(),
            matcher: None,
            last_match_cost: Duration::ZERO,
            matched_since_finish: false,
            scan: None,
            workers: engine::default_workers(),
            pending_cwd: None,
            removing: None,
            rows: RefCell::new(RowCache::default()),
            epoch: 0,
            biggest,
            biggest_version,
            biggest_read_at: Instant::now(),
            found_signature: None,
        }
    }

    /// Hand the app the running scan so it can stop and replace it.
    pub fn attach(&mut self, scan: std::thread::JoinHandle<()>, workers: usize) {
        self.scan = Some(scan);
        self.workers = workers;
    }

    /// Stop the scan and wait for its threads before the process exits.
    pub fn shutdown(&mut self) {
        self.state.cancel();
        if let Some(scan) = self.scan.take() {
            let _ = scan.join();
        }
        // The matcher holds a reference into the arena; let it finish before
        // anything drops.
        if let Some(job) = self.matcher.take() {
            let _ = job.join();
        }
        // A deletion is waited out rather than abandoned. Killing the process
        // part-way through a `remove_dir_all` leaves a half-removed directory,
        // and the user asked for the whole thing to go.
        if let Some(removing) = self.removing.take() {
            let _ = removing.job.join();
        }
    }

    /// Throw away the tree and walk it again.
    ///
    /// Deleting keeps the totals honest on its own, but nothing else does:
    /// anything that changed on disk behind the tool's back — a build that ran,
    /// a download that finished — is invisible until the tree is rebuilt.
    fn rescan(&mut self) {
        // A rescan replaces the arena the deletion's nodes belong to, and
        // [`Self::shutdown`] would wait for the worker on this thread — the very
        // freeze the worker exists to avoid.
        if self.busy_deleting() {
            return;
        }
        let here = self.state.path_of(self.cwd);
        let root = self.state.root_path.clone();
        self.shutdown();

        match engine::spawn_scan(&root, self.workers) {
            Ok((state, scan)) => {
                let returning = here.strip_prefix(&root).ok().map(Path::to_path_buf);
                self.state = state;
                self.scan = Some(scan);
                // Every cached listing and every figure below describes the tree
                // that was just thrown away.
                self.epoch += 1;
                self.biggest.clear();
                self.biggest_version = 0;
                self.found_signature = None;
                self.cwd = self.state.root;
                self.cursor_to_top();
                self.filter.clear();
                self.editing_filter = false;
                self.marked.clear();
                self.removed.clear();
                self.confirm = None;
                self.matched_since_finish = false;
                self.pending_cwd = returning.filter(|p| !p.as_os_str().is_empty());
                self.set_status("rescanning");
            }
            Err(why) => self.set_status(format!("rescan failed: {why}")),
        }
    }

    /// Leave a note in the footer, timestamped so it lapses on its own.
    ///
    /// Every message goes through here rather than assigning the field, so
    /// there is no way to leave one behind that never expires.
    pub(crate) fn set_status(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
        self.status_at = Instant::now();
    }

    /// Drop the footer note if it has been up for [`STATUS_TTL`] as of `now`.
    ///
    /// Takes the instant rather than reading the clock so the behaviour can be
    /// tested without waiting several seconds for it.
    pub(crate) fn expire_status(&mut self, now: Instant) {
        if self.status.is_some() && now.saturating_duration_since(self.status_at) >= STATUS_TTL {
            self.status = None;
        }
    }

    /// Tell the app how tall the focused list pane is.
    ///
    /// Called once a frame from the loop that owns the terminal, because a page
    /// is however much the pane can show and the app has no other way to know.
    pub fn set_viewport(&mut self, rows: usize) {
        self.viewport = rows.max(1);
    }

    /// How far a page key moves: a paneful less one row, so a landmark carries
    /// over between pages instead of the list jumping to somewhere unrecognised.
    fn page(&self) -> usize {
        self.viewport.saturating_sub(1).max(1)
    }

    /// Move the focused pane's cursor and bring the window along with it.
    fn move_cursor(&mut self, step: Step) {
        match self.view {
            View::Tree => {
                let len = self.rows().len();
                self.selected = stepped(self.selected, len, step);
                self.scroll = scrolled(self.scroll, self.selected, len, self.viewport);
            }
            View::Reclaim => {
                let len = self.found.len();
                self.found_selected = stepped(self.found_selected, len, step);
                self.found_scroll =
                    scrolled(self.found_scroll, self.found_selected, len, self.viewport);
            }
        }
    }

    /// Put the tree cursor on the first row, window and all. What every change
    /// that reshuffles the list — a new sort, a new filter, a new directory —
    /// leaves behind.
    fn cursor_to_top(&mut self) {
        self.selected = 0;
        self.scroll = 0;
    }

    /// Back out of whatever is narrowing the view: the filter first, then the
    /// marks.
    ///
    /// Two presses rather than one, because throwing away a batch someone spent
    /// time marking should never be a side effect of dropping a filter. Says
    /// which it did, since with the filter already empty the first press would
    /// otherwise look like nothing happened.
    fn clear_narrowing(&mut self) {
        if !self.filter.is_empty() {
            self.filter.clear();
            self.cursor_to_top();
            self.set_status("filter cleared");
        } else if !self.marked.is_empty() {
            let count = self.marked.len();
            self.marked.clear();
            self.set_status(format!("{count} unmarked"));
        }
    }

    /// Re-seat the tree's window around wherever its cursor now is.
    ///
    /// For the paths that move the cursor without a key being pressed for it —
    /// ascending onto the directory just left, the jump out of the reclaim list,
    /// a deletion shortening the list under it.
    ///
    /// Not called once a frame: it costs a [`Self::rows`], and the renderer
    /// normalises the window through the same function anyway, so the only
    /// reason to do it here is to leave a sensible figure behind for the *next*
    /// keypress to page from.
    fn follow_cursor(&mut self) {
        let len = self.rows().len();
        self.scroll = scrolled(self.scroll, self.selected, len, self.viewport);
    }

    /// The biggest files the scan has found, largest first, as of the last
    /// refresh. What the pane draws; see [`Self::biggest`] for why it is a copy.
    pub fn biggest(&self) -> &[(u64, PathBuf)] {
        &self.biggest
    }

    /// Take the biggest-files list again, but only if it has changed.
    ///
    /// The version check is lock-free, so a finished scan costs an atomic load
    /// per refresh and nothing else — no lock, no clone, no sort.
    fn refresh_biggest(&mut self) {
        self.biggest_read_at = Instant::now();
        let version = self.state.stats.top.version();
        if version == self.biggest_version {
            return;
        }
        self.biggest = self.state.stats.top.snapshot();
        self.biggest_version = version;
    }

    /// A cheap stand-in for everything [`Self::refresh_found`] reads.
    ///
    /// The root total moves whenever a worker rolls bytes up or a deletion is
    /// discounted from its ancestors; the arena grows while the walk runs; the
    /// marked count changes when anything is marked. All three are counters
    /// already to hand, so comparing them costs nothing per frame.
    fn found_signature(&self) -> (u64, usize, usize) {
        (
            self.state.total_bytes(),
            self.state.arena.len(),
            self.marked.len(),
        )
    }

    /// Refresh anything that goes stale on a timer. Called once per frame.
    pub fn tick(&mut self) {
        self.collect_removal();
        self.expire_status(Instant::now());
        if self.volume_read_at.elapsed() >= VOLUME_REFRESH {
            self.volume = volume::for_path(&self.state.root_path).ok();
            self.volume_read_at = Instant::now();
        }
        if self.biggest_read_at.elapsed() >= TOP_REFRESH {
            self.refresh_biggest();
        }
        self.follow_pending_cwd();

        if self.view == View::Reclaim {
            self.collect_match();
            // Only when something it reads has moved. Arriving at the same
            // answer means walking every matched node — a couple of thousand
            // directories for `node_modules` alone — and on a finished tree with
            // nothing newly marked, that answer is the one already on screen.
            let signature = self.found_signature();
            if self.found_signature != Some(signature) {
                self.refresh_found();
                self.found_signature = Some(signature);
            }
            // The re-rank above moves the cursor to keep it on the same recipe,
            // so the window it sits in has to be re-seated around it.
            self.found_scroll = scrolled(
                self.found_scroll,
                self.found_selected,
                self.found.len(),
                self.viewport,
            );
            // A running scan keeps turning up locations the last match could
            // not see, so look again — on a thread, never on this one.
            if self.matcher.is_none() && (self.matching || self.rematch_due()) {
                self.spawn_match();
            }
        }
    }

    /// Walk back down to where the cursor was before a rescan, once the new
    /// scan has reached that far. Gives up if the scan finishes without ever
    /// finding the path — the directory is gone, which is often the point.
    fn follow_pending_cwd(&mut self) {
        let Some(target) = self.pending_cwd.clone() else {
            return;
        };
        if let Some(node) = self.state.find(&target) {
            self.cwd = node;
            self.cursor_to_top();
            self.pending_cwd = None;
        } else if self.state.is_finished() {
            self.pending_cwd = None;
        }
    }

    /// The visible children of the current directory, filtered and sorted.
    ///
    /// Borrowed from a cache that is rebuilt only when [`RowsKey`] moves, so the
    /// frames and keypresses that ask for the same listing over and over pay
    /// nothing for it.
    ///
    /// Do not hold the returned borrow across another call to this method: with
    /// a scan still running the second call may want to rebuild, and rather than
    /// panic it will hand back the listing already being read.
    pub fn rows(&self) -> Ref<'_, [Row]> {
        let key = self.rows_key();
        if let Ok(mut cache) = self.rows.try_borrow_mut()
            && cache.key.as_ref() != Some(&key)
        {
            self.build_rows(&mut cache.rows);
            cache.builds += 1;
            cache.key = Some(key);
        }
        Ref::map(self.rows.borrow(), |cache| cache.rows.as_slice())
    }

    /// How many listings have been built since this app started. Test-only; see
    /// [`RowCache::builds`].
    #[cfg(test)]
    fn rows_built(&self) -> u64 {
        self.rows.borrow().builds
    }

    /// An entry's name, borrowed from the tree that owns it.
    pub fn name_of(&self, id: NodeId) -> &str {
        &self.state.arena.get(id).name
    }

    fn rows_key(&self) -> RowsKey {
        RowsKey {
            epoch: self.epoch,
            cwd: self.cwd,
            sort: self.sort,
            reverse: self.sort_reverse,
            min_size: self.min_size,
            filter: self.filter.clone(),
            marked: self.marked.len(),
            removed: self.removed.len(),
            bytes: self.state.arena.get(self.cwd).total(),
            nodes: self.state.arena.len(),
        }
    }

    /// Build the listing into `rows`, reusing whatever it had allocated.
    ///
    /// Each entry carries its name alongside it for the duration of the sort.
    /// Fetching it from the arena inside the comparator instead looked tidier
    /// and cost one lookup per *comparison* rather than per row — some fourteen
    /// times more of them on a directory of twenty thousand entries, every one
    /// of them a two-level index into the arena.
    fn build_rows(&self, rows: &mut Vec<Row>) {
        let arena = &self.state.arena;
        let needle = self.filter.to_lowercase();
        let mut keyed: Vec<(&str, Row)> = arena
            .get(self.cwd)
            .children()
            .iter()
            .copied()
            .filter(|id| !self.removed.contains(id))
            .map(|id| {
                let node = arena.get(id);
                (
                    &*node.name,
                    Row {
                        id,
                        bytes: node.total(),
                        kind: node.kind,
                        denied: node.is_denied(),
                        marked: self.marked.contains(&id),
                        modified: node.modified(),
                    },
                )
            })
            .filter(|(_, row)| row.bytes >= self.min_size)
            .filter(|(name, _)| needle.is_empty() || name.to_lowercase().contains(&needle))
            .collect();

        match self.sort {
            // Ties broken by name so the order never flickers between frames
            // while the scan is still adding bytes.
            Sort::Size => {
                keyed.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then_with(|| a.0.cmp(b.0)))
            }
            Sort::Name => keyed.sort_by(|a, b| a.0.cmp(b.0)),
            // Oldest first, and entries with no usable time last rather than
            // pretending they date from 1970.
            Sort::Age => keyed.sort_by_key(|(_, row)| {
                (
                    row.modified <= 0,
                    row.modified,
                    std::cmp::Reverse(row.bytes),
                )
            }),
        }

        if self.sort_reverse {
            match self.sort {
                // Entries with no usable time are a data-quality bucket, not
                // the newest thing here: they stay pinned at the end whichever
                // way round the dated entries are read.
                Sort::Age => {
                    let dated = keyed
                        .iter()
                        .position(|(_, row)| row.modified <= 0)
                        .unwrap_or(keyed.len());
                    keyed[..dated].reverse();
                }
                _ => keyed.reverse(),
            }
        }

        rows.clear();
        rows.extend(keyed.into_iter().map(|(_, row)| row));
    }

    pub fn selected_row(&self) -> Option<Row> {
        self.rows().get(self.selected).copied()
    }

    /// The marked set with anything already inside another mark dropped.
    ///
    /// Marking a directory and then something within it is easy to do by
    /// accident — mark, descend, mark again — and the inner mark is not a
    /// second thing to delete, it is part of the outer one. Left in, it
    /// doubles the batch total on screen and then reports the child as a
    /// failed deletion because its parent had already taken it.
    fn outermost_marks(&self) -> Vec<NodeId> {
        self.marked
            .iter()
            .copied()
            .filter(|id| !self.removed.contains(id))
            .filter(|id| !self.has_marked_ancestor(*id))
            .collect()
    }

    fn has_marked_ancestor(&self, node: NodeId) -> bool {
        let mut cursor = self.state.arena.get(node).parent;
        while let Some(id) = cursor {
            if self.marked.contains(&id) {
                return true;
            }
            cursor = self.state.arena.get(id).parent;
        }
        false
    }

    /// How many things `d` would act on, and what they weigh.
    ///
    /// Both in one pass: they are shown side by side and read as a single
    /// claim about the batch, so they must not be able to disagree.
    pub fn marked_batch(&self) -> (usize, u64) {
        let nodes = self.outermost_marks();
        let bytes = nodes
            .iter()
            .map(|id| self.state.arena.get(*id).total())
            .sum();
        (nodes.len(), bytes)
    }

    /// Total size of the marked set, so a batch can be weighed before it is
    /// confirmed rather than only inside the modal.
    pub fn marked_bytes(&self) -> u64 {
        self.marked_batch().1
    }

    pub fn at_root(&self) -> bool {
        self.cwd == self.state.root
    }

    /// The path under the *focused pane's* cursor.
    ///
    /// Pane-aware for the same reason [`Self::deletion_candidates`] is: reading
    /// the tree's cursor while the reclaim list has the keyboard would hand back
    /// something the user is not looking at. In the reclaim list it is the
    /// recipe's example — the shallowest of its matches, and the one the footer
    /// is already showing.
    pub fn selected_path(&self) -> Option<PathBuf> {
        match self.view {
            View::Tree => Some(self.state.path_of(self.selected_row()?.id)),
            View::Reclaim => Some(self.selected_found()?.example.clone()),
        }
    }

    /// Put the focused path on the clipboard.
    ///
    /// The whole point of finding a directory is usually to do something to it
    /// somewhere else, and retyping a path six levels deep is how people end up
    /// acting on the wrong one.
    fn copy_path(&mut self) {
        let Some(path) = self.selected_path() else {
            self.set_status("nothing selected");
            return;
        };
        match crate::actions::copy_to_clipboard(&path) {
            Ok(copied) => self.set_status(format!("copied {}", copied.display())),
            Err(why) => self.set_status(why),
        }
    }

    /// Show the focused path in the Finder.
    fn reveal(&mut self) {
        let Some(path) = self.selected_path() else {
            self.set_status("nothing selected");
            return;
        };
        match crate::actions::reveal_in_finder(&path) {
            Ok(shown) => self.set_status(format!("revealed {}", shown.display())),
            Err(why) => self.set_status(why),
        }
    }

    pub fn on_key(&mut self, key: KeyCode) {
        // The confirmation owns the keyboard first: nothing, least of all the
        // key reference, may open over an armed deletion.
        if self.confirm.is_some() {
            self.on_key_confirm(key);
        } else if self.help {
            self.on_key_help(key);
        } else if self.editing_filter {
            self.on_key_filter(key);
        } else if self.view == View::Reclaim {
            self.on_key_reclaim(key);
        } else {
            self.on_key_navigate(key);
        }
    }

    /// Match the shipped recipes against the current tree and show them.
    pub fn open_reclaim(&mut self) {
        self.view = View::Reclaim;
        self.matching = true;
        self.found_selected = 0;
        self.found_scroll = 0;
        self.status = None;
    }

    /// Start a match on its own thread. The interface keeps drawing meanwhile.
    fn spawn_match(&mut self) {
        let state = Arc::clone(&self.state);
        let home = self.home.clone();
        self.found_matched_at = Instant::now();
        // Recorded now, not on arrival: what matters is what the tree looked
        // like when this match started walking it.
        self.matched_since_finish = self.state.is_finished();
        self.matcher = std::thread::Builder::new()
            .name("guma-recipes".into())
            .spawn(move || recipes::find(&state, recipes::RECIPES, &home))
            .ok();

        if self.matcher.is_none() {
            // Out of threads. Better a stutter than a pane that never fills.
            let found = recipes::find(&self.state, recipes::RECIPES, &self.home);
            self.install_match(found);
        }
    }

    /// Take the result if the matcher has one, without ever waiting for it.
    fn collect_match(&mut self) {
        if !self.matcher.as_ref().is_some_and(|job| job.is_finished()) {
            return;
        }
        if let Some(job) = self.matcher.take()
            && let Ok(found) = job.join()
        {
            self.last_match_cost = self.found_matched_at.elapsed();
            self.install_match(found);
        }
    }

    fn install_match(&mut self, found: Vec<Found>) {
        let was = self.selected_found().map(|hit| hit.recipe.name);
        self.found = found;
        self.matching = false;
        // A list the matcher built knows nothing about what is marked, and its
        // sizes were read while it walked. Force the refresh that settles both.
        self.found_signature = None;
        self.restore_found_cursor(was);
        if self.found.is_empty() && self.state.is_finished() {
            self.set_status("nothing recognised here");
        }
    }

    /// Whether to look again for locations the last match could not see.
    ///
    /// Backed off to a few times its own cost, so on a tree where matching is
    /// expensive the matcher never takes a meaningful share of the cores the
    /// scan is using.
    fn rematch_due(&self) -> bool {
        if self.state.is_finished() {
            // One last look at the completed tree, then stop for good.
            return !self.matched_since_finish;
        }
        let interval = REMATCH_INTERVAL.max(self.last_match_cost * 4);
        self.found_matched_at.elapsed() >= interval
    }

    /// Re-read every match's size from the tree, drop what is gone, and re-rank.
    ///
    /// Sizes have to be read live: the totals a match was built from keep
    /// growing while the scan runs, so a figure captured when the view opened
    /// is already wrong a second later.
    ///
    /// Dropping deleted nodes has to happen here too, not just in the matcher.
    /// Once the scan finishes there is no rematch — [`Self::rematch_due`] says
    /// so — and without this the pane went on offering what it had just helped
    /// you delete, right down to arming a confirmation for a path that no
    /// longer existed.
    fn refresh_found(&mut self) {
        let was = self.selected_found().map(|hit| hit.recipe.name);
        for hit in &mut self.found {
            hit.nodes
                .retain(|id| !self.state.arena.get(*id).is_detached());
            hit.bytes = hit
                .nodes
                .iter()
                .map(|id| self.state.arena.get(*id).total())
                .sum();
            // Counted here, in the one pass that already walks these nodes,
            // rather than asked of the marked set per row while drawing.
            hit.marked = hit
                .nodes
                .iter()
                .filter(|id| self.marked.contains(id))
                .count();
        }
        // A recipe with nothing left to reclaim is not a recipe worth a row —
        // the same rule the matcher applies when it first builds the list.
        self.found
            .retain(|hit| !hit.nodes.is_empty() && hit.bytes > 0);
        self.found.sort_by_key(|hit| std::cmp::Reverse(hit.bytes));
        self.restore_found_cursor(was);
    }

    /// Keep the cursor on the same recipe after a re-rank, rather than letting
    /// it point at whatever slid into that row.
    fn restore_found_cursor(&mut self, was: Option<&'static str>) {
        self.found_selected = was
            .and_then(|name| self.found.iter().position(|hit| hit.recipe.name == name))
            .unwrap_or(self.found_selected.min(self.found.len().saturating_sub(1)));
    }

    pub fn selected_found(&self) -> Option<&Found> {
        self.found.get(self.found_selected)
    }

    /// Total the recipes would return, whether by deletion or by command.
    pub fn reclaimable_bytes(&self) -> u64 {
        self.found.iter().map(|hit| hit.bytes).sum()
    }

    /// The keys that mean the same thing in either list.
    ///
    /// Shared so the two panes cannot drift apart: a page key that worked in
    /// the tree and did nothing in the reclaim list is the kind of gap nobody
    /// reports, they just stop trusting the keys.
    ///
    /// Reports whether the key was one of them.
    fn on_key_movement(&mut self, key: KeyCode) -> bool {
        let step = match key {
            KeyCode::Down | KeyCode::Char('j') => Step::Down(1),
            KeyCode::Up | KeyCode::Char('k') => Step::Up(1),
            KeyCode::PageDown => Step::Down(self.page()),
            KeyCode::PageUp => Step::Up(self.page()),
            KeyCode::Home | KeyCode::Char('g') => Step::Top,
            KeyCode::End | KeyCode::Char('G') => Step::Bottom,
            _ => return false,
        };
        self.move_cursor(step);
        true
    }

    /// The overlay is a reference, not a mode with anything to do: every key
    /// that means "I am done here" anywhere else in the interface closes it,
    /// `q` included — quitting the tool from behind its own help screen is not
    /// what that press meant.
    fn on_key_help(&mut self, key: KeyCode) {
        if matches!(
            key,
            KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter
        ) {
            self.help = false;
        }
    }

    fn on_key_reclaim(&mut self, key: KeyCode) {
        if self.on_key_movement(key) {
            return;
        }
        match key {
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char(' ') | KeyCode::Char('m') => self.mark_found(),
            KeyCode::Enter | KeyCode::Right => self.jump_to_found(),
            KeyCode::Esc | KeyCode::Char('c') => self.view = View::Tree,
            KeyCode::Char('d') => self.start_delete(),
            KeyCode::Char('y') => self.copy_path(),
            KeyCode::Char('o') => self.reveal(),
            KeyCode::Char('r') => {
                self.view = View::Tree;
                self.rescan();
            }
            KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    /// Mark everything a recipe claims — but only when deleting is the answer.
    fn mark_found(&mut self) {
        let Some(hit) = self.selected_found().cloned() else {
            return;
        };
        match hit.recipe.reclaim {
            Reclaim::Command(command) => {
                // Marking would invite `d`, and `d` is the wrong move here.
                self.set_status(format!("not a deletion — run: {command}"));
            }
            Reclaim::Delete => {
                let already = hit.nodes.iter().all(|id| self.marked.contains(id));
                for node in &hit.nodes {
                    if already {
                        self.marked.remove(node);
                    } else {
                        self.marked.insert(*node);
                    }
                }
                // Straight onto the hit rather than left to the next refresh:
                // the frame that shows this keypress is drawn before the tick
                // that would notice, and a bullet that lags a frame behind the
                // key that set it reads as a dropped press.
                if let Some(hit) = self.found.get_mut(self.found_selected) {
                    hit.marked = if already { 0 } else { hit.nodes.len() };
                }
                self.status = None;
            }
        }
    }

    /// Leave the list and put the cursor on what the recipe found.
    fn jump_to_found(&mut self) {
        let Some(hit) = self.selected_found() else {
            return;
        };
        let node = hit.nodes[0];
        let parent = self.state.arena.get(node).parent.unwrap_or(self.state.root);
        self.view = View::Tree;
        self.cwd = parent;
        self.filter.clear();
        self.cursor_to_top();
        let landing = self
            .rows()
            .iter()
            .position(|row| row.id == node)
            .unwrap_or(0);
        self.selected = landing;
        self.follow_cursor();
    }

    fn on_key_confirm(&mut self, key: KeyCode) {
        match key {
            KeyCode::Esc => {
                self.confirm = None;
                self.set_status("cancelled");
            }
            KeyCode::Backspace => {
                if let Some(confirm) = self.confirm.as_mut() {
                    confirm.typed.pop();
                }
            }
            KeyCode::Char(c) => {
                if let Some(confirm) = self.confirm.as_mut() {
                    confirm.typed.push(c);
                }
            }
            KeyCode::Enter => self.execute_delete(),
            _ => {}
        }
    }

    fn on_key_filter(&mut self, key: KeyCode) {
        match key {
            KeyCode::Esc => {
                self.editing_filter = false;
                self.filter.clear();
                self.cursor_to_top();
            }
            KeyCode::Enter => self.editing_filter = false,
            KeyCode::Backspace => {
                self.filter.pop();
                self.cursor_to_top();
            }
            KeyCode::Char(c) => {
                self.filter.push(c);
                self.cursor_to_top();
            }
            _ => {}
        }
    }

    fn on_key_navigate(&mut self, key: KeyCode) {
        if self.on_key_movement(key) {
            return;
        }
        match key {
            KeyCode::Enter | KeyCode::Right => self.descend(),
            KeyCode::Backspace | KeyCode::Left => self.ascend(),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('s') => {
                self.sort = self.sort.next();
                self.cursor_to_top();
            }
            // Direction is separate from the key so `s` stays a three-state
            // cycle rather than a six-press walk back to where you were.
            KeyCode::Char('S') => {
                self.sort_reverse = !self.sort_reverse;
                self.cursor_to_top();
            }
            KeyCode::Esc => self.clear_narrowing(),
            KeyCode::Char('/') => {
                self.editing_filter = true;
                self.filter.clear();
                self.cursor_to_top();
            }
            // Space is the mark key; `m` stays bound for anyone used to it.
            // Both only reach here in navigation mode, so a space still types
            // a space while filtering or confirming.
            KeyCode::Char(' ') | KeyCode::Char('m') => self.toggle_mark(),
            KeyCode::Char('d') => self.start_delete(),
            KeyCode::Char('y') => self.copy_path(),
            KeyCode::Char('o') => self.reveal(),
            KeyCode::Char('r') => self.rescan(),
            KeyCode::Char('c') => self.open_reclaim(),
            KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    fn descend(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if row.kind != EntryKind::Dir {
            return;
        }
        self.cwd = row.id;
        self.filter.clear();
        self.cursor_to_top();
    }

    fn ascend(&mut self) {
        let Some(parent) = self.state.arena.get(self.cwd).parent else {
            return;
        };
        let leaving = self.cwd;
        self.cwd = parent;
        self.filter.clear();
        // Land on the directory we just came out of rather than at the top.
        self.cursor_to_top();
        let landing = self
            .rows()
            .iter()
            .position(|row| row.id == leaving)
            .unwrap_or(0);
        self.selected = landing;
        self.follow_cursor();
    }

    fn toggle_mark(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if !self.marked.remove(&row.id) {
            self.marked.insert(row.id);
        }
    }

    /// Marked items if there are any, otherwise whatever the cursor is on.
    /// What `d` acts on: the marked set, or failing that whatever the *focused
    /// pane's* cursor is on.
    ///
    /// The pane matters. Reading the tree's cursor while the reclaim list is
    /// focused meant an unmarked `d` in that list offered to delete the largest
    /// entry in the scan root — every user's home directory.
    fn deletion_candidates(&self) -> Vec<NodeId> {
        if !self.marked.is_empty() {
            return self.outermost_marks();
        }
        match self.view {
            View::Tree => self.selected_row().map(|row| row.id).into_iter().collect(),
            // Only ever the recipe under the cursor, and only when deleting is
            // what that recipe calls for.
            View::Reclaim => match self.selected_found() {
                Some(hit) if hit.recipe.reclaim == Reclaim::Delete => hit.nodes.clone(),
                _ => Vec::new(),
            },
        }
    }

    fn start_delete(&mut self) {
        if self.busy_deleting() {
            return;
        }
        self.confirm = self.prepare_delete();
    }

    /// Delete what `d` would offer, without the modal in between.
    ///
    /// Bound to ctrl+d, which no one hits by accident — and a box that is
    /// answered by rote is not a guard, so the users who have learnt what they
    /// are doing get to skip it. Everything else still applies: the denylist is
    /// consulted, protected targets are dropped, the same status line is left
    /// behind.
    pub fn delete_now(&mut self) {
        // The modal owns the keyboard while it is up; it has its own confirm key.
        if self.confirm.is_some() || self.busy_deleting() {
            return;
        }
        // ctrl+d arrives from the event loop rather than through [`Self::on_key`],
        // so it does not get the precedence that keeps a plain `d` inert behind
        // the overlay and inside the filter editor. Without this, the one key
        // that skips the confirmation would fire while the list it acts on is
        // hidden behind the key reference, or while `d` itself is being typed
        // into a filter. The press is spent putting the screen back.
        if self.help {
            self.help = false;
            return;
        }
        if self.editing_filter {
            return;
        }
        if let Some(confirm) = self.prepare_delete() {
            self.start_removing(confirm.targets);
        }
    }

    /// Refuse a second deletion while one is running, and say so rather than
    /// dropping the keystroke silently.
    ///
    /// The first batch owns the nodes it is working through: letting a second
    /// one arm against the same tree would double-count the bytes at best and
    /// point at a path the worker has already removed at worst.
    fn busy_deleting(&mut self) -> bool {
        if self.removing.is_none() {
            return false;
        }
        self.set_status("already deleting — wait for it to finish");
        true
    }

    /// Weigh up what a deletion would act on, refusing protected targets outright
    /// rather than building a confirmation that could never be honoured.
    ///
    /// `None` means nothing is deletable and `status` says why.
    fn prepare_delete(&mut self) -> Option<Confirm> {
        let candidates = self.deletion_candidates();
        if candidates.is_empty() {
            // In the reclaim list an empty candidate set usually means the
            // recipe under the cursor is one we must not delete. Say which.
            let why = match self.selected_found().map(|hit| hit.recipe.reclaim) {
                Some(Reclaim::Command(command)) if self.view == View::Reclaim => {
                    format!("not a deletion — run: {command}")
                }
                _ => "nothing selected".to_string(),
            };
            self.set_status(why);
            return None;
        }

        let mut targets = Vec::new();
        let mut skipped = Vec::new();
        let mut refusal = None;
        for node in candidates {
            let path = self.state.path_of(node);
            match crate::actions::check_deletable(&path) {
                Ok(_) => targets.push(Doomed {
                    node,
                    path,
                    bytes: self.state.arena.get(node).total(),
                }),
                Err(why) => {
                    skipped.push(self.state.arena.get(node).name.to_string());
                    refusal.get_or_insert(why);
                }
            }
        }

        if targets.is_empty() {
            // Everything was refused; say why rather than opening an empty box.
            if let Some(why) = refusal {
                self.set_status(why.to_string());
            }
            return None;
        }

        targets.sort_by_key(|item| std::cmp::Reverse(item.bytes));

        self.status = None;
        Some(Confirm {
            targets,
            skipped,
            typed: String::new(),
        })
    }

    fn execute_delete(&mut self) {
        let armed = self.confirm.as_ref().is_some_and(Confirm::is_armed);
        if !armed {
            self.set_status("type it exactly to confirm");
            return;
        }
        let Some(confirm) = self.confirm.take() else {
            return;
        };
        self.start_removing(confirm.targets);
    }

    /// Hand a batch to a worker thread and return to drawing.
    ///
    /// Deletion cannot happen on this thread. `remove_dir_all` over a
    /// `node_modules` or a Rust `target` walks a couple of hundred thousand
    /// entries, and doing that between two frames is what a frozen window is:
    /// no redraw, no keys read, no way to tell whether the tool is working or
    /// hung. The worker only touches the filesystem; the tree, the marks and
    /// the totals are settled back on this thread in [`Self::collect_removal`],
    /// so nothing else has to reason about a shared arena mid-deletion.
    fn start_removing(&mut self, targets: Vec<Doomed>) {
        if targets.is_empty() || self.removing.is_some() {
            return;
        }

        let paths: Vec<PathBuf> = targets.iter().map(|item| item.path.clone()).collect();
        let done = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&done);
        let job = std::thread::Builder::new()
            .name("guma-delete".into())
            .spawn(move || {
                paths
                    .iter()
                    .map(|path| {
                        let outcome = crate::actions::delete_permanently(path);
                        // Counted after the call, so the figure on screen is
                        // what has actually been removed rather than what has
                        // been started.
                        counter.fetch_add(1, Ordering::Release);
                        outcome.map(|_| ())
                    })
                    .collect()
            });

        match job {
            Ok(job) => {
                self.status = None;
                self.removing = Some(Removing {
                    job,
                    targets,
                    done,
                    started: Instant::now(),
                });
            }
            // Out of threads. Better a frozen window than a batch the user
            // confirmed and nothing did.
            Err(_) => {
                let outcomes = targets
                    .iter()
                    .map(|item| crate::actions::delete_permanently(&item.path).map(|_| ()))
                    .collect();
                self.settle_removal(targets, outcomes);
            }
        }
    }

    /// Take the result if the deletion has finished, without ever waiting.
    fn collect_removal(&mut self) {
        if !self
            .removing
            .as_ref()
            .is_some_and(|job| job.job.is_finished())
        {
            return;
        }
        let Some(removing) = self.removing.take() else {
            return;
        };
        match removing.job.join() {
            Ok(outcomes) => self.settle_removal(removing.targets, outcomes),
            // A panicked worker leaves the filesystem in whatever state it
            // reached; the tree is not updated, so a rescan is the honest advice.
            Err(_) => self.set_status("the deletion failed unexpectedly — press r"),
        }
    }

    /// Account for a finished batch: discount the bytes, forget the paths, and
    /// say what happened.
    fn settle_removal(&mut self, targets: Vec<Doomed>, outcomes: Vec<Result<(), String>>) {
        let attempted = targets.len();
        let mut freed = 0u64;
        let mut deleted = 0usize;
        let mut last_error = None;

        for (item, outcome) in targets.iter().zip(outcomes) {
            match outcome {
                Ok(()) => {
                    // Discount the subtree from its ancestors so every total up
                    // the tree stays right without waiting for a rescan.
                    freed += self.state.arena.detach(item.node);
                    // The biggest-files list is keyed by path, not by node, so
                    // detaching does not reach it and it has to be told.
                    self.state.stats.top.forget_under(&item.path);
                    self.removed.insert(item.node);
                    self.marked.remove(&item.node);
                    deleted += 1;
                }
                Err(why) => last_error = Some(why),
            }
        }

        // "freed" is now the truth rather than a figure of speech: the bytes are
        // gone from the volume, not moved to a folder on the same volume.
        let size = crate::ui::format::human_bytes(freed);
        let report = match (deleted, attempted - deleted, last_error) {
            (0, _, Some(why)) => why,
            (1, 0, _) => format!("deleted 1 item, {size} freed"),
            (n, 0, _) => format!("deleted {n} items, {size} freed"),
            (n, failed, Some(why)) => {
                format!("deleted {n}, {failed} failed ({why}), {size} freed")
            }
            (n, failed, None) => format!("deleted {n}, {failed} failed, {size} freed"),
        };
        self.set_status(report);

        // Deleting reaches the biggest-files list through `forget_under`, which
        // is not something the pane should show for another fifth of a second.
        self.refresh_biggest();

        let last = self.rows().len().saturating_sub(1);
        self.selected = self.selected.min(last);
        // The list just got shorter, so the window it was scrolled to may now
        // hang past the end of it.
        self.follow_cursor();
    }

    /// Whether a deletion is still running.
    pub fn is_deleting(&self) -> bool {
        self.removing.is_some()
    }

    /// What the footer says while a deletion is in flight.
    ///
    /// Both a count and a spinner. The count is what a batch of sixteen build
    /// directories needs — "4/16" is the difference between waiting and
    /// wondering — but a single `target` with two hundred thousand files in it
    /// would sit on "0/1" for the whole minute it takes, so something has to
    /// visibly move. One item is named instead of counted, since "0/1" tells
    /// nobody anything.
    pub fn removal_progress(&self) -> Option<String> {
        let removing = self.removing.as_ref()?;
        let spinner = crate::ui::theme::spinner(removing.started.elapsed().as_millis());
        let total = removing.targets.len();

        if let [only] = &removing.targets[..] {
            // The name, not the path: the confirmation just showed the path in
            // full, and the footer has one line to spend.
            let what = only
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| only.path.display().to_string());
            return Some(format!(
                "{spinner} deleting {what} · {}",
                crate::ui::format::human_bytes(only.bytes)
            ));
        }

        // Completed out of total, not "working on item n": the count has to pair
        // with the bytes beside it, and both are claims about what is gone.
        let done = removing.done.load(Ordering::Acquire);
        let bytes: u64 = removing
            .targets
            .iter()
            .take(done)
            .map(|item| item.bytes)
            .sum();
        Some(format!(
            "{spinner} deleting {done}/{total} · {} freed",
            crate::ui::format::human_bytes(bytes)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::engine::scan_blocking;
    use crate::testutil::Fixture;

    fn app_over(fx: &Fixture) -> App {
        App::new(scan_blocking(fx.root(), 4).unwrap())
    }

    fn names(app: &App) -> Vec<String> {
        app.rows()
            .iter()
            .map(|row| app.name_of(row.id).to_string())
            .collect()
    }

    /// Let a deletion the last keypress started run to completion, the way the
    /// frame loop would: the worker removes, `tick` collects it, the tree
    /// settles.
    ///
    /// Deletion is deliberately not synchronous — a `remove_dir_all` over a
    /// build directory would freeze the interface — so every test that asserts
    /// on the aftermath has to wait for it here.
    fn finish_deleting(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.is_deleting() && Instant::now() < deadline {
            app.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!app.is_deleting(), "the deletion never finished");
    }

    /// A reclaim list of `count` entries, enough to be scrolled.
    fn found_list(count: usize) -> Vec<Found> {
        use crate::recipes::{Recipe, Target};
        (0..count)
            .map(|i| Found {
                recipe: Recipe {
                    name: "cache",
                    target: Target::AnyDirNamed("cache"),
                    reclaim: Reclaim::Delete,
                    note: "n/a",
                    only_if: None,
                    requires: None,
                },
                nodes: vec![NodeId(i as u32)],
                example: PathBuf::from("/somewhere"),
                bytes: 1,
                marked: 0,
            })
            .collect()
    }

    #[test]
    fn the_movement_keys_mean_the_same_thing_in_the_reclaim_list() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.view = View::Reclaim;
        app.found = found_list(10);
        app.set_viewport(4);

        app.on_key(KeyCode::Char('G'));
        assert_eq!(app.found_selected, 9, "G reaches the last recipe");
        assert_eq!(app.found_scroll, 6, "and the window came with it");

        app.on_key(KeyCode::PageUp);
        assert_eq!(app.found_selected, 6, "a page is a page in either pane");

        app.on_key(KeyCode::Home);
        assert_eq!(app.found_selected, 0);
        assert_eq!(app.found_scroll, 0);

        app.on_key(KeyCode::Char('?'));
        assert!(app.help, "the reference is reachable from here too");
    }

    /// The rows visible in a pane `visible` tall, as indices into the list.
    fn window(
        scroll: usize,
        selected: usize,
        len: usize,
        visible: usize,
    ) -> std::ops::Range<usize> {
        let offset = scrolled(scroll, selected, len, visible);
        offset..(offset + visible).min(len)
    }

    #[test]
    fn a_scrolled_list_keeps_showing_what_is_below_the_cursor() {
        // The old rule pinned the cursor to the bottom row of the pane, which
        // left nothing on screen to aim at.
        let shown = window(0, 20, 100, 10);

        assert!(shown.contains(&20), "the cursor has to be on screen");
        assert!(
            shown.end - 21 >= 3,
            "three rows of context below the cursor, got {shown:?}"
        );
    }

    #[test]
    fn scrolling_stops_at_both_ends_of_the_list() {
        assert_eq!(
            window(50, 0, 100, 10),
            0..10,
            "the first row means the top of the list, whatever it was scrolled to"
        );
        assert_eq!(
            window(0, 99, 100, 10),
            90..100,
            "the last page is a full page, not one row and nine blanks"
        );
        assert_eq!(
            scrolled(0, 99, 100, 10),
            90,
            "and there is nothing below the last row to keep in view"
        );
    }

    #[test]
    fn a_list_that_fits_is_never_scrolled() {
        assert_eq!(scrolled(7, 4, 5, 20), 0, "five rows in twenty");
        assert_eq!(scrolled(0, 0, 0, 20), 0, "an empty list");
        assert_eq!(scrolled(3, 2, 100, 0), 0, "a pane with no room at all");
    }

    #[test]
    fn a_short_pane_gives_up_the_margin_rather_than_the_cursor() {
        // Two visible rows cannot hold a three-row margin; the cursor still has
        // to be on screen.
        for selected in 0..6usize {
            let shown = window(0, selected, 6, 2);
            assert!(
                shown.contains(&selected),
                "cursor {selected} off screen: {shown:?}"
            );
        }
    }

    #[test]
    fn the_window_follows_the_cursor_without_jumping_further_than_it_has_to() {
        // Walking down from the top: the list holds still until the cursor
        // reaches the margin, then moves a row at a time with it.
        let mut scroll = 0;
        for selected in 0..40usize {
            scroll = scrolled(scroll, selected, 40, 10);
        }
        assert_eq!(scroll, 30, "arrived at the last page");

        // And back up, ending where it started rather than somewhere else.
        for selected in (0..40usize).rev() {
            scroll = scrolled(scroll, selected, 40, 10);
        }
        assert_eq!(scroll, 0);
    }

    #[test]
    fn a_step_cannot_leave_the_list() {
        assert_eq!(stepped(0, 5, Step::Up(1)), 0);
        assert_eq!(stepped(4, 5, Step::Down(1)), 4);
        assert_eq!(stepped(0, 5, Step::Down(100)), 4);
        assert_eq!(stepped(3, 5, Step::Bottom), 4);
        assert_eq!(stepped(3, 5, Step::Top), 0);
        assert_eq!(stepped(0, 0, Step::Bottom), 0, "an empty list has no rows");
    }

    #[test]
    fn the_jump_keys_reach_both_ends_of_the_list() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let last = app.rows().len() - 1;

        app.on_key(KeyCode::Char('G'));
        assert_eq!(app.selected, last, "G goes to the last row");

        app.on_key(KeyCode::Char('g'));
        assert_eq!(app.selected, 0, "g comes back to the first");

        app.on_key(KeyCode::End);
        assert_eq!(app.selected, last, "end is G");

        app.on_key(KeyCode::Home);
        assert_eq!(app.selected, 0, "home is g");
    }

    #[test]
    fn a_page_moves_by_what_the_pane_can_show() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        // A pane taller than the fixture tree, so paging is not clamped by it.
        app.set_viewport(3);

        app.on_key(KeyCode::PageDown);
        assert_eq!(app.selected, 2, "a page overlaps the last row by one");

        app.on_key(KeyCode::PageUp);
        assert_eq!(app.selected, 0);

        app.on_key(KeyCode::PageDown);
        app.on_key(KeyCode::PageDown);
        app.on_key(KeyCode::PageDown);
        assert_eq!(
            app.selected,
            app.rows().len() - 1,
            "paging past the end stops at the end"
        );
    }

    #[test]
    fn a_page_key_before_the_first_frame_still_moves() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        // Nothing has been drawn, so nothing has reported a pane height.
        app.on_key(KeyCode::PageDown);

        assert_eq!(app.selected, app.rows().len() - 1);
    }

    #[test]
    fn a_pane_with_no_room_does_not_wedge_the_page_keys() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        // What a terminal too small for the layout reports.
        app.set_viewport(0);

        app.on_key(KeyCode::PageDown);

        assert_eq!(app.selected, 1, "a page of nothing is still a row");
    }

    #[test]
    fn reversing_the_sort_turns_the_list_round_without_changing_the_key() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let by_size = names(&app);

        app.on_key(KeyCode::Char('S'));

        assert_eq!(app.sort, Sort::Size, "S reverses, it does not re-sort");
        assert!(app.sort_reverse);
        let reversed = names(&app);
        assert_eq!(
            reversed,
            by_size.iter().rev().cloned().collect::<Vec<_>>(),
            "smallest first"
        );

        app.on_key(KeyCode::Char('S'));
        assert_eq!(names(&app), by_size, "and back again");
    }

    #[test]
    fn reversing_the_sort_puts_the_cursor_back_on_the_first_row() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('G'));

        app.on_key(KeyCode::Char('S'));

        assert_eq!(
            app.selected, 0,
            "the row under the cursor is not the row it was"
        );
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn reversing_by_age_gives_newest_first_and_still_ends_with_the_undated() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.sort = Sort::Age;
        app.sort_reverse = true;

        let rows = app.rows();
        let dated: Vec<i64> = rows
            .iter()
            .filter(|row| row.modified > 0)
            .map(|row| row.modified)
            .collect();
        let mut newest_first = dated.clone();
        newest_first.sort_by(|a, b| b.cmp(a));
        assert_eq!(dated, newest_first, "newest first");

        let undated = rows.iter().filter(|row| row.modified <= 0).count();
        if undated > 0 {
            assert!(
                rows[rows.len() - undated..]
                    .iter()
                    .all(|row| row.modified <= 0),
                "no usable time is not the same claim as brand new"
            );
        }
    }

    #[test]
    fn escape_drops_the_filter_before_it_drops_the_marks() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let total = app.rows().len();

        app.on_key(KeyCode::Char('/'));
        for c in "link".chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter); // commit the filter, leaving the editor
        app.on_key(KeyCode::Char(' '));
        assert_eq!(app.marked.len(), 1);

        app.on_key(KeyCode::Esc);
        assert_eq!(app.rows().len(), total, "the filter goes first");
        assert_eq!(app.marked.len(), 1, "the batch survives that press");

        app.on_key(KeyCode::Esc);
        assert!(app.marked.is_empty(), "the second press clears the marks");
    }

    #[test]
    fn the_key_reference_opens_and_closes_without_quitting() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('?'));
        assert!(app.help);

        // Behind the overlay every other key is inert: it is a reference, not
        // a mode with anything to press.
        app.on_key(KeyCode::Char('d'));
        assert!(app.confirm.is_none(), "no deletion from behind the help");
        app.on_key(KeyCode::Char('G'));
        assert_eq!(app.selected, 0);

        app.on_key(KeyCode::Char('q'));
        assert!(!app.help, "q closes the overlay");
        assert!(!app.should_quit, "and does not take the session with it");

        app.on_key(KeyCode::Char('q'));
        assert!(app.should_quit, "the next one does");
    }

    #[test]
    fn ctrl_d_does_not_fire_through_the_key_reference_or_the_filter_editor() {
        // It arrives from the event loop rather than through on_key, so it does
        // not inherit that precedence — and it is the one key with no
        // confirmation behind it.
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('?'));

        app.delete_now();

        assert!(
            fx.path("a.txt").exists(),
            "nothing may be deleted while the list is hidden behind the overlay"
        );
        assert!(!app.help, "the press puts the screen back instead");

        app.on_key(KeyCode::Char('/'));
        app.delete_now();
        assert!(
            fx.path("a.txt").exists(),
            "`d` types into a filter, so ctrl+d must not delete during one"
        );

        // And still works once neither owns the keyboard.
        app.on_key(KeyCode::Esc);
        app.delete_now();
        finish_deleting(&mut app);
        assert!(!fx.path("a.txt").exists());
    }

    #[test]
    fn the_key_reference_cannot_open_over_an_armed_deletion() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('d'));
        assert!(app.confirm.is_some());

        app.on_key(KeyCode::Char('?'));

        assert!(!app.help, "the confirmation must never be obscured");
        assert_eq!(
            app.confirm.as_ref().map(|c| c.typed.as_str()),
            Some("?"),
            "the box takes the keystroke, as it does any other character"
        );
    }

    #[test]
    fn a_minimum_size_hides_the_long_tail() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        assert!(names(&app).len() > 1);

        app.min_size = 50_000;

        assert_eq!(
            names(&app),
            vec!["a.txt"],
            "only the entry above the threshold survives"
        );
    }

    #[test]
    fn lists_the_current_directory_largest_first() {
        let fx = Fixture::build();
        let app = app_over(&fx);

        let listed = names(&app);
        assert_eq!(
            listed.first().map(String::as_str),
            Some("a.txt"),
            "a.txt is the largest entry, got {listed:?}"
        );
        assert_eq!(
            listed.len(),
            5,
            "five entries at the fixture root: {listed:?}"
        );
    }

    #[test]
    fn moving_down_and_up_stays_within_the_list() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Up);
        assert_eq!(app.selected, 0, "cannot move above the first row");

        for _ in 0..20 {
            app.on_key(KeyCode::Down);
        }
        assert_eq!(
            app.selected,
            app.rows().len() - 1,
            "cannot move past the last row"
        );
    }

    #[test]
    fn entering_a_directory_descends_and_resets_the_cursor() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        let sub = app.state.child_named(app.state.root, "sub").unwrap();
        let index = app.rows().iter().position(|r| r.id == sub).unwrap();
        app.selected = index;
        app.on_key(KeyCode::Enter);

        assert_eq!(app.cwd, sub);
        assert_eq!(app.selected, 0);
        assert!(names(&app).contains(&"c.txt".to_string()));
    }

    #[test]
    fn entering_a_file_does_nothing() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.selected = 0; // a.txt, the largest
        app.on_key(KeyCode::Enter);

        assert!(app.at_root(), "a file is not a directory to descend into");
    }

    #[test]
    fn backspace_ascends_and_is_inert_at_the_root() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        let sub = app.state.child_named(app.state.root, "sub").unwrap();
        app.cwd = sub;
        app.on_key(KeyCode::Backspace);
        assert!(app.at_root());

        app.on_key(KeyCode::Backspace);
        assert!(app.at_root(), "there is nowhere above the scan root");
    }

    #[test]
    fn sorting_by_age_puts_the_stalest_first() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.sort = Sort::Age;

        let ages: Vec<i64> = app
            .rows()
            .iter()
            .filter(|row| row.modified > 0)
            .map(|row| row.modified)
            .collect();
        let mut sorted = ages.clone();
        sorted.sort();

        assert_eq!(ages, sorted, "oldest first");
    }

    #[test]
    fn sorting_cycles_through_size_name_and_age() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        assert_eq!(app.sort, Sort::Size);
        app.on_key(KeyCode::Char('s'));
        assert_eq!(app.sort, Sort::Name);
        app.on_key(KeyCode::Char('s'));
        assert_eq!(app.sort, Sort::Age);
        app.on_key(KeyCode::Char('s'));
        assert_eq!(app.sort, Sort::Size);
    }

    #[test]
    fn sorting_toggles_between_size_and_name() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        assert_eq!(app.sort, Sort::Size);
        app.on_key(KeyCode::Char('s'));

        assert_eq!(app.sort, Sort::Name);
        let listed = names(&app);
        let mut alphabetical = listed.clone();
        alphabetical.sort();
        assert_eq!(listed, alphabetical);
    }

    #[test]
    fn every_row_carries_its_age() {
        let fx = Fixture::build();
        let app = app_over(&fx);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let fresh = app
            .rows()
            .iter()
            .find(|row| app.name_of(row.id) == "a.txt")
            .unwrap()
            .modified;
        assert!((fresh - now).abs() < 60, "just written, got {fresh}");
    }

    #[test]
    fn filtering_narrows_the_list_and_escape_restores_it() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let total = app.rows().len();

        app.on_key(KeyCode::Char('/'));
        assert!(app.editing_filter);
        for c in "link".chars() {
            app.on_key(KeyCode::Char(c));
        }

        let filtered = names(&app);
        assert_eq!(filtered.len(), 2, "link_to_sub and loop_link: {filtered:?}");

        app.on_key(KeyCode::Esc);
        assert!(!app.editing_filter);
        assert_eq!(app.rows().len(), total, "escape clears the filter");
    }

    #[test]
    fn typing_while_filtering_does_not_trigger_commands() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('/'));
        app.on_key(KeyCode::Char('q'));

        assert!(!app.should_quit, "'q' is a search term while filtering");
        assert_eq!(app.filter, "q");
    }

    #[test]
    fn space_toggles_the_mark() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let first = app.rows()[0].id;

        app.on_key(KeyCode::Char(' '));
        assert!(app.marked.contains(&first));
        assert!(app.rows()[0].marked);

        app.on_key(KeyCode::Char(' '));
        assert!(!app.marked.contains(&first));
    }

    #[test]
    fn space_is_a_literal_space_while_filtering() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('/'));
        app.on_key(KeyCode::Char('a'));
        app.on_key(KeyCode::Char(' '));

        assert_eq!(app.filter, "a ");
        assert!(app.marked.is_empty(), "space must not mark while filtering");
    }

    #[test]
    fn space_types_into_the_confirmation_box() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('d'));
        app.on_key(KeyCode::Char(' '));

        assert_eq!(app.confirm.as_ref().unwrap().typed, " ");
        assert!(
            app.marked.is_empty(),
            "space must not mark behind the modal"
        );
    }

    #[test]
    fn m_still_marks_for_anyone_with_the_habit() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let first = app.rows()[0].id;

        app.on_key(KeyCode::Char('m'));
        assert!(app.marked.contains(&first));
        assert!(app.rows()[0].marked);

        app.on_key(KeyCode::Char('m'));
        assert!(!app.marked.contains(&first));
    }

    #[test]
    fn delete_opens_a_modal_that_requires_the_word_typed_out() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('d'));

        let confirm = app.confirm.clone().expect("modal should open");
        assert!(!confirm.is_armed(), "an empty box must not be armed");

        for c in "delet".chars() {
            app.on_key(KeyCode::Char(c));
        }
        assert!(
            !app.confirm.as_ref().unwrap().is_armed(),
            "a partial word must not arm the delete"
        );

        app.on_key(KeyCode::Char('e'));
        assert!(app.confirm.as_ref().unwrap().is_armed());
    }

    #[test]
    fn a_single_item_asks_for_the_word_not_its_own_name() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('d'));
        for c in "a.txt".chars() {
            app.on_key(KeyCode::Char(c));
        }

        let confirm = app.confirm.clone().expect("modal should still be open");
        assert_eq!(confirm.targets.len(), 1);
        assert!(
            !confirm.is_armed(),
            "typing the entry's name must no longer arm anything"
        );

        app.on_key(KeyCode::Enter);
        assert!(
            fx.path("a.txt").exists(),
            "nothing should have been deleted"
        );
        assert_eq!(app.status.as_deref(), Some("type it exactly to confirm"));
    }

    #[test]
    fn deleting_works_when_the_scan_is_rooted_at_the_data_volume() {
        // The default scan root is /System/Volumes/Data, so every path the app
        // derives begins with /System. Reproduce that here: a user file under
        // the data mount must be deletable, not refused as a system location.
        let fx = Fixture::build();
        let via_data_volume = std::path::PathBuf::from("/System/Volumes/Data")
            .join(fx.root().strip_prefix("/").unwrap());

        let mut app = App::new(scan_blocking(&via_data_volume, 2).unwrap());
        app.on_key(KeyCode::Char('d'));

        assert!(
            app.confirm.is_some(),
            "expected a confirmation modal, got status {:?}",
            app.status
        );
    }

    /// Mark the rows named, leaving the cursor where it was.
    fn mark_all(app: &mut App, names: &[&str]) {
        for name in names {
            let id = app
                .rows()
                .iter()
                .find(|row| app.name_of(row.id) == *name)
                .unwrap_or_else(|| panic!("no row named {name}"))
                .id;
            app.marked.insert(id);
        }
    }

    #[test]
    fn a_batch_asks_for_the_same_word_a_single_item_does() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        mark_all(&mut app, &["a.txt", "sub"]);

        app.on_key(KeyCode::Char('d'));

        let confirm = app.confirm.clone().expect("modal should open");
        assert_eq!(confirm.targets.len(), 2);
        assert!(!confirm.is_armed());

        for c in Confirm::REQUIRED.chars() {
            app.on_key(KeyCode::Char(c));
        }
        assert!(app.confirm.as_ref().unwrap().is_armed());
    }

    /// Mark a directory and something inside it, which is easy to do by
    /// accident: mark the directory, descend, mark a child.
    fn app_with_nested_marks(fx: &Fixture) -> (App, NodeId) {
        let mut app = app_over(fx);
        let sub = app.state.child_named(app.state.root, "sub").unwrap();
        let child = app.state.child_named(sub, "c.txt").unwrap();
        app.marked.insert(sub);
        app.marked.insert(child);
        (app, sub)
    }

    #[test]
    fn a_mark_inside_another_mark_is_not_weighed_twice() {
        let fx = Fixture::build();
        let (app, sub) = app_with_nested_marks(&fx);

        assert_eq!(
            app.marked_bytes(),
            app.state.arena.get(sub).total(),
            "c.txt is already inside sub's total"
        );
    }

    #[test]
    fn a_mark_inside_another_mark_is_not_deleted_twice() {
        let fx = Fixture::build();
        let (mut app, sub) = app_with_nested_marks(&fx);
        let expected = app.state.arena.get(sub).total();

        app.on_key(KeyCode::Char('d'));

        let confirm = app.confirm.clone().expect("modal should open");
        assert_eq!(
            confirm.targets.len(),
            1,
            "deleting sub takes c.txt with it, so c.txt is not its own target"
        );
        assert_eq!(confirm.bytes(), expected);

        for c in Confirm::REQUIRED.chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter);
        finish_deleting(&mut app);

        assert!(!fx.path("sub").exists());
        assert_eq!(
            app.status.as_deref(),
            Some(
                format!(
                    "deleted 1 item, {} freed",
                    crate::ui::format::human_bytes(expected)
                )
                .as_str()
            ),
            "a child that went with its parent is not a failure"
        );
    }

    #[test]
    fn ctrl_d_deletes_without_opening_the_modal() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let expected = fx.allocated("a.txt");

        app.delete_now();
        finish_deleting(&mut app);

        assert!(app.confirm.is_none(), "ctrl+d must not open a modal");
        assert!(!fx.path("a.txt").exists(), "a.txt should be gone");
        assert_eq!(
            app.status.as_deref(),
            Some(
                format!(
                    "deleted 1 item, {} freed",
                    crate::ui::format::human_bytes(expected)
                )
                .as_str()
            )
        );
    }

    #[test]
    fn ctrl_d_takes_the_marked_set_when_there_is_one() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        mark_all(&mut app, &["a.txt", "sub"]);

        app.delete_now();
        finish_deleting(&mut app);

        assert!(!fx.path("a.txt").exists());
        assert!(!fx.path("sub").exists());
        assert!(
            app.marked.is_empty(),
            "deleted items must leave the mark set"
        );
    }

    #[test]
    fn ctrl_d_leaves_an_open_modal_alone() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('d'));
        app.delete_now();
        finish_deleting(&mut app);

        assert!(app.confirm.is_some(), "the modal should still be up");
        assert!(
            fx.path("a.txt").exists(),
            "the modal's own confirmation must be the only way through it"
        );
    }

    /// Park a deletion in flight so the states around one can be tested without
    /// racing a real removal. Returns the gate that lets the worker finish.
    fn stall_a_deletion(app: &mut App, targets: Vec<Doomed>, finished: usize) -> Arc<AtomicUsize> {
        let gate = Arc::new(AtomicUsize::new(0));
        let held = Arc::clone(&gate);
        let count = targets.len();
        let job = std::thread::spawn(move || {
            while held.load(Ordering::Acquire) == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            (0..count).map(|_| Ok(())).collect()
        });
        app.removing = Some(Removing {
            job,
            targets,
            done: Arc::new(AtomicUsize::new(finished)),
            started: Instant::now(),
        });
        gate
    }

    /// The two targets at the fixture root, largest first, as a batch would be.
    fn doomed_pair(app: &App) -> Vec<Doomed> {
        app.rows()
            .iter()
            .take(2)
            .map(|row| Doomed {
                node: row.id,
                path: app.state.path_of(row.id),
                bytes: row.bytes,
            })
            .collect()
    }

    #[test]
    fn a_deletion_does_not_hold_up_the_interface() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let targets = doomed_pair(&app);

        let gate = stall_a_deletion(&mut app, targets, 0);

        // The frame loop keeps going: ticking while the worker is busy must
        // neither block nor settle anything.
        for _ in 0..5 {
            app.tick();
        }
        assert!(app.is_deleting(), "the worker is still going");
        assert!(
            app.removed.is_empty(),
            "nothing is accounted for until it is"
        );

        gate.store(1, Ordering::Release);
        finish_deleting(&mut app);

        assert_eq!(app.removed.len(), 2, "settled once the worker landed");
    }

    #[test]
    fn a_deletion_in_flight_says_how_far_it_has_got() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let targets = doomed_pair(&app);
        let first = targets[0].bytes;

        let gate = stall_a_deletion(&mut app, targets, 1);

        let progress = app.removal_progress().expect("a deletion is in flight");
        assert!(
            progress.ends_with(&format!(
                "deleting 1/2 · {} freed",
                crate::ui::format::human_bytes(first)
            )),
            "the count and the bytes both describe what is already gone: {progress}"
        );
        assert!(
            !progress.starts_with("deleting"),
            "something has to move while a long deletion runs: {progress}"
        );

        gate.store(1, Ordering::Release);
        finish_deleting(&mut app);
        assert!(
            app.removal_progress().is_none(),
            "and the line goes once it is done"
        );
    }

    #[test]
    fn a_single_target_is_named_rather_than_counted() {
        // "0/1" for the whole minute a build directory takes says nothing.
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let one = doomed_pair(&app).remove(0);
        let bytes = one.bytes;
        let name = app.name_of(one.node).to_string();
        let gate = stall_a_deletion(&mut app, vec![one], 0);

        let progress = app.removal_progress().expect("a deletion is in flight");

        assert!(
            progress.contains(&name) && progress.contains(&crate::ui::format::human_bytes(bytes)),
            "expected the name and its weight: {progress}"
        );
        assert!(!progress.contains("0/1"), "{progress}");

        gate.store(1, Ordering::Release);
        finish_deleting(&mut app);
    }

    #[test]
    fn a_second_deletion_is_refused_while_one_is_running() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let targets = doomed_pair(&app);
        let gate = stall_a_deletion(&mut app, targets, 0);

        app.on_key(KeyCode::Char('d'));
        assert!(app.confirm.is_none(), "no second batch may be armed");
        assert_eq!(
            app.status.as_deref(),
            Some("already deleting — wait for it to finish"),
            "and the keystroke is answered rather than swallowed"
        );

        app.delete_now();
        assert!(app.confirm.is_none(), "ctrl+d is refused on the same terms");

        gate.store(1, Ordering::Release);
        finish_deleting(&mut app);
    }

    #[test]
    fn a_rescan_is_refused_while_a_deletion_is_running() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let root_before = app.state.root;
        let targets = doomed_pair(&app);
        let gate = stall_a_deletion(&mut app, targets, 0);

        // A rescan would replace the arena the worker's nodes belong to, and
        // waiting for it on this thread is the freeze the worker exists to
        // avoid.
        app.on_key(KeyCode::Char('r'));

        assert_eq!(app.state.root, root_before, "the tree must not be replaced");
        assert!(app.is_deleting());
        assert_eq!(
            app.status.as_deref(),
            Some("already deleting — wait for it to finish")
        );

        gate.store(1, Ordering::Release);
        finish_deleting(&mut app);
    }

    #[test]
    fn confirming_a_batch_deletes_every_item_and_reports_the_total() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        mark_all(&mut app, &["a.txt", "sub"]);
        let expected = fx.allocated("a.txt")
            + fx.allocated("sub/c.txt")
            + fx.allocated("sub/hard1.txt")
            + fx.allocated("sub/sparse.bin");

        app.on_key(KeyCode::Char('d'));
        for c in "delete".chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter);
        finish_deleting(&mut app);

        assert!(!fx.path("a.txt").exists(), "a.txt should be gone");
        assert!(!fx.path("sub").exists(), "sub should be gone");
        assert_eq!(
            app.status.as_deref(),
            Some(
                format!(
                    "deleted 2 items, {} freed",
                    crate::ui::format::human_bytes(expected)
                )
                .as_str()
            )
        );
    }

    #[test]
    fn deleting_discounts_the_bytes_from_the_directory_total() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let before = app.state.arena.get(app.state.root).total();
        // Measured before the file goes, since afterwards there is nothing to stat.
        let doomed = fx.allocated("a.txt");

        app.on_key(KeyCode::Char('d'));
        for c in Confirm::REQUIRED.chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter);
        finish_deleting(&mut app);

        let after = app.state.arena.get(app.state.root).total();
        assert_eq!(
            before - after,
            doomed,
            "the tree must be right immediately, not after a rescan"
        );
    }

    #[test]
    fn a_deleted_file_leaves_the_biggest_files_list() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        // Read through the app's copy, not the scan's list: the pane draws the
        // copy, so that is where a deleted file has to stop appearing.
        let listed = |app: &App| -> Vec<PathBuf> {
            app.biggest().iter().map(|(_, path)| path.clone()).collect()
        };
        assert!(
            listed(&app).contains(&fx.path("a.txt")),
            "a.txt is the biggest file in the fixture"
        );

        app.on_key(KeyCode::Char('d'));
        for c in Confirm::REQUIRED.chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter);
        finish_deleting(&mut app);

        assert!(
            !listed(&app).contains(&fx.path("a.txt")),
            "a deleted file is not one of the biggest files on the disk"
        );
    }

    #[test]
    fn the_biggest_files_list_is_only_re_read_when_the_scan_has_touched_it() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let version = app.state.stats.top.version();

        // A refresh with nothing offered since must not go near the lock the
        // workers use, and must leave the list it already has alone.
        let before = app.biggest().to_vec();
        app.refresh_biggest();

        assert_eq!(app.biggest(), before.as_slice());
        assert_eq!(
            app.state.stats.top.version(),
            version,
            "reading the list must not itself count as a change"
        );

        app.state
            .stats
            .top
            .offer(9_000_000, fx.path("newcomer.bin"));
        app.refresh_biggest();

        assert!(
            app.biggest()
                .iter()
                .any(|(_, path)| path == &fx.path("newcomer.bin")),
            "a file offered since the last look has to appear: {:?}",
            app.biggest()
        );
    }

    #[test]
    fn a_settled_listing_is_built_once_however_often_it_is_asked_for() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let _ = app.rows().len();
        let built = app.rows_built();
        assert!(built > 0, "asking for it once has to have built it");

        // What every frame asks for: the renderer draws the listing, the tick
        // re-seats the window against it, and a cursor key measures it.
        for _ in 0..5 {
            let _ = app.rows().len();
            app.tick();
            app.on_key(KeyCode::Down);
            app.on_key(KeyCode::Up);
        }

        assert_eq!(
            app.rows_built(),
            built,
            "the tree has not moved, so one build covers all of those frames"
        );

        // A mark changes what a row says about itself, so this one has to.
        app.on_key(KeyCode::Char(' '));
        let _ = app.rows().len();

        assert!(
            app.rows_built() > built,
            "a marked entry has to reach the listing"
        );
    }

    #[test]
    fn the_listing_follows_a_scan_that_is_still_adding_bytes() {
        let fx = Fixture::build();
        let app = app_over(&fx);
        let smallest = *app.rows().last().unwrap();
        assert!(smallest.bytes < app.rows()[0].bytes);

        // Stand in for a worker rolling bytes up while the pane is open. The
        // cached listing has to notice, both in the figure and in the order.
        app.state.arena.add_to_ancestors(smallest.id, 9_000_000);

        assert_eq!(
            app.rows()[0].id,
            smallest.id,
            "the entry that just grew is now the largest: {:?}",
            app.rows().iter().map(|row| row.bytes).collect::<Vec<_>>()
        );
        assert!(app.rows()[0].bytes >= 9_000_000);
    }

    #[test]
    fn a_deleted_item_leaves_the_list_and_the_marked_set() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        mark_all(&mut app, &["a.txt"]);

        app.on_key(KeyCode::Char('d'));
        for c in Confirm::REQUIRED.chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter);
        finish_deleting(&mut app);

        assert!(!names(&app).contains(&"a.txt".to_string()));
        assert!(app.marked.is_empty());
    }

    #[test]
    fn escape_dismisses_the_modal_without_deleting() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('d'));
        app.on_key(KeyCode::Esc);

        assert!(app.confirm.is_none());
        assert!(fx.path("a.txt").exists(), "escape must not delete anything");
    }

    #[test]
    fn confirming_an_unarmed_modal_does_not_delete() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('d'));
        app.on_key(KeyCode::Enter);

        assert!(fx.path("a.txt").exists());
        assert!(app.confirm.is_some(), "the modal stays open until armed");
    }

    #[test]
    fn a_protected_target_is_refused_before_any_modal_opens() {
        // `/bin` is on the denylist, exists everywhere, and is readable.
        let state = scan_blocking(std::path::Path::new("/bin"), 2).unwrap();
        let mut app = App::new(state);

        app.on_key(KeyCode::Char('d'));

        assert!(
            app.confirm.is_none(),
            "no modal for a path we will never delete"
        );
        let status = app.status.clone().unwrap_or_default();
        assert!(
            status.contains("protected"),
            "expected a refusal, got {status:?}"
        );
    }

    /// Wait for a rescan to finish, then let the app react to it.
    fn settle(app: &mut App) {
        while !app.state.is_finished() {
            std::thread::sleep(Duration::from_millis(2));
        }
        app.tick();
    }

    #[test]
    fn rescan_notices_a_file_that_appeared_since_the_last_walk() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        std::fs::write(fx.path("arrived-later.bin"), vec![0u8; 50_000]).unwrap();
        assert!(!names(&app).contains(&"arrived-later.bin".to_string()));

        app.on_key(KeyCode::Char('r'));
        settle(&mut app);

        assert!(
            names(&app).contains(&"arrived-later.bin".to_string()),
            "the tree should reflect the disk, not the last walk: {:?}",
            names(&app)
        );
    }

    #[test]
    fn rescan_returns_to_the_directory_you_were_looking_at() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let sub = app.state.child_named(app.state.root, "sub").unwrap();
        app.cwd = sub;

        app.on_key(KeyCode::Char('r'));
        settle(&mut app);

        assert!(!app.at_root(), "a rescan should not lose your place");
        assert_eq!(&*app.state.arena.get(app.cwd).name, "sub");
    }

    #[test]
    fn rescan_gives_up_on_a_directory_that_is_no_longer_there() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        let sub = app.state.child_named(app.state.root, "sub").unwrap();
        app.cwd = sub;
        std::fs::remove_dir_all(fx.path("sub")).unwrap();

        app.on_key(KeyCode::Char('r'));
        settle(&mut app);

        assert!(app.at_root(), "nowhere to return to, so stay at the top");
    }

    #[test]
    fn rescan_drops_marks_belonging_to_the_old_tree() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char(' '));
        assert_eq!(app.marked.len(), 1);

        app.on_key(KeyCode::Char('r'));
        settle(&mut app);

        assert!(
            app.marked.is_empty(),
            "node ids from the previous walk would point at the wrong entries"
        );
    }

    /// A tree the shipped table recognises, rooted at a fake home.
    fn reclaimable_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let pip = dir.path().join("Library/Caches/pip");
        std::fs::create_dir_all(&pip).unwrap();
        std::fs::write(pip.join("wheel.bin"), vec![0u8; 60_000]).unwrap();

        let vms = dir
            .path()
            .join("Library/Containers/com.docker.docker/Data/vms");
        std::fs::create_dir_all(&vms).unwrap();
        std::fs::write(vms.join("disk.raw"), vec![0u8; 30_000]).unwrap();
        dir
    }

    /// Point the app's home at the fixture rather than the real one.
    fn app_over_home(dir: &tempfile::TempDir) -> App {
        let home = dir.path().canonicalize().unwrap();
        let mut app = App::new(scan_blocking(&home, 2).unwrap());
        app.home = home;
        app
    }

    /// Open the reclaim view and wait for the off-thread match to land.
    fn open_reclaim(app: &mut App) {
        app.on_key(KeyCode::Char('c'));
        while app.matching {
            app.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_view_appears_before_the_match_runs() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);

        app.on_key(KeyCode::Char('c'));

        // This is the frame that gets drawn: the pane is up, the walk has not
        // started, and the user is told so instead of watching a frozen tree.
        assert_eq!(app.view, View::Reclaim);
        assert!(app.matching);
        assert!(app.found.is_empty());

        while app.matching {
            app.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!app.found.is_empty());
    }

    #[test]
    fn sizes_are_re_read_from_the_tree_rather_than_frozen_at_open() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        let pip = app.found[0].nodes[0];

        // Stand in for a scan still adding bytes underneath the match.
        app.state.arena.add_to_ancestors(pip, 5_000_000);
        app.tick();

        assert!(
            app.found.iter().any(|hit| hit.bytes >= 5_000_000),
            "the view must follow the tree, not a snapshot: {:?}",
            app.found.iter().map(|h| h.bytes).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_re_rank_keeps_the_cursor_on_the_same_recipe() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        app.on_key(KeyCode::Down);
        let under_cursor = app.selected_found().unwrap().recipe.name;

        // Make the second entry the largest, forcing a reorder.
        let docker = app.found[1].nodes[0];
        app.state.arena.add_to_ancestors(docker, 9_000_000);
        app.tick();

        assert_eq!(app.selected_found().unwrap().recipe.name, under_cursor);
        assert_eq!(app.found_selected, 0, "it should have moved to the top");
    }

    #[test]
    fn the_reclaim_view_lists_what_it_recognises_largest_first() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);

        open_reclaim(&mut app);

        assert_eq!(app.view, View::Reclaim);
        let names: Vec<&str> = app.found.iter().map(|hit| hit.recipe.name).collect();
        assert_eq!(names, vec!["pip cache", "Docker virtual disk"]);
    }

    #[test]
    fn marking_a_recipe_marks_everything_it_claims() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);

        app.on_key(KeyCode::Char(' '));

        let pip = &app.found[0];
        assert!(pip.nodes.iter().all(|id| app.marked.contains(id)));
        assert_eq!(app.marked_bytes(), pip.bytes);
    }

    #[test]
    fn a_marked_recipe_carries_its_own_count_rather_than_being_asked_per_row() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        assert!(!app.selected_found().unwrap().all_marked());

        app.on_key(KeyCode::Char(' '));

        // What the pane's bullet reads, on the frame drawn straight after the
        // keypress — before the tick that would otherwise notice.
        assert!(
            app.selected_found().unwrap().all_marked(),
            "the recipe under the cursor was just marked in full"
        );

        app.tick();
        assert!(
            app.selected_found().unwrap().all_marked(),
            "a refresh recomputes the count; it must not lose it"
        );

        app.on_key(KeyCode::Char(' '));
        assert!(!app.selected_found().unwrap().all_marked());
    }

    #[test]
    fn a_settled_reclaim_list_is_left_alone_between_frames() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        app.tick();

        // Scribble on the figure a refresh would recompute. With the walk
        // finished and nothing marked since, the next frame has to leave it
        // alone — which is the point: arriving at the same answer means walking
        // every matched node, and `node_modules` matches thousands.
        app.found[0].bytes = 123_456;
        app.tick();

        assert_eq!(
            app.found[0].bytes, 123_456,
            "nothing changed, so nothing should have been re-read"
        );

        // Something the refresh does read, and it has to catch up at once.
        app.state.arena.add_to_ancestors(app.found[0].nodes[0], 1);
        app.tick();

        assert_ne!(
            app.found[0].bytes, 123_456,
            "a tree that moved must be re-read"
        );
    }

    #[test]
    fn a_recipe_that_needs_a_command_refuses_to_be_marked_for_deletion() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        app.on_key(KeyCode::Down); // Docker's virtual disk

        app.on_key(KeyCode::Char(' '));

        assert!(
            app.marked.is_empty(),
            "deleting this breaks Docker, so it must not join a delete batch"
        );
        let status = app.status.clone().unwrap_or_default();
        assert!(status.contains("not a deletion"), "got {status:?}");
        assert!(status.contains("resize disk image"), "got {status:?}");
    }

    #[test]
    fn marking_a_recipe_twice_unmarks_it() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);

        app.on_key(KeyCode::Char(' '));
        app.on_key(KeyCode::Char(' '));

        assert!(app.marked.is_empty());
    }

    #[test]
    fn entering_a_recipe_puts_the_cursor_on_what_it_found() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);

        app.on_key(KeyCode::Enter);

        assert_eq!(app.view, View::Tree);
        assert_eq!(
            app.selected_row()
                .map(|row| app.name_of(row.id).to_string()),
            Some("pip".to_string())
        );
    }

    #[test]
    fn deleting_in_the_reclaim_view_never_targets_the_tree_cursor() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        assert!(
            app.marked.is_empty(),
            "nothing marked, as when `d` is a slip"
        );

        app.on_key(KeyCode::Char('d'));

        // The tree's cursor sits on the largest entry in the scan root. With
        // the reclaim pane focused, `d` must mean the recipe under *this*
        // pane's cursor, never that one.
        let targets: Vec<String> = app
            .confirm
            .iter()
            .flat_map(|c| c.targets.iter())
            .map(|t| t.path.display().to_string())
            .collect();
        assert!(
            targets.iter().all(|path| path.ends_with("/pip")),
            "expected the selected recipe, got {targets:?}"
        );
    }

    #[test]
    fn deleting_a_command_only_recipe_refuses_instead_of_retargeting() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        app.on_key(KeyCode::Down); // Docker's virtual disk

        app.on_key(KeyCode::Char('d'));

        assert!(
            app.confirm.is_none(),
            "no modal for something we must not delete"
        );
        let status = app.status.clone().unwrap_or_default();
        assert!(status.contains("not a deletion"), "got {status:?}");
    }

    #[test]
    fn the_reclaim_view_forgets_what_it_just_deleted() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        let before = app.reclaimable_bytes();
        app.found_selected = app
            .found
            .iter()
            .position(|hit| hit.recipe.name == "pip cache")
            .expect("pip cache should match");

        app.on_key(KeyCode::Char(' '));
        app.on_key(KeyCode::Char('d'));
        for c in Confirm::REQUIRED.chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter);
        finish_deleting(&mut app);
        app.tick();

        assert!(
            app.found.iter().all(|hit| hit.recipe.name != "pip cache"),
            "a recipe whose files are gone has nothing left to offer: {:?}",
            app.found
                .iter()
                .map(|hit| (hit.recipe.name, hit.bytes))
                .collect::<Vec<_>>()
        );
        assert!(
            app.reclaimable_bytes() < before,
            "the headline total must fall by what was reclaimed: {} vs {before}",
            app.reclaimable_bytes()
        );
    }

    #[test]
    fn one_last_match_runs_against_the_finished_tree_and_then_stops() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        assert!(app.state.is_finished(), "scan_blocking waits for the walk");

        assert!(
            app.rematch_due(),
            "no match has seen the completed tree yet, so one is owed"
        );

        open_reclaim(&mut app);

        assert!(
            !app.rematch_due(),
            "one look at a tree that cannot change any more is enough"
        );
    }

    #[test]
    fn escape_leaves_the_reclaim_view() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);

        app.on_key(KeyCode::Esc);

        assert_eq!(app.view, View::Tree);
    }

    #[test]
    fn a_status_message_hands_the_footer_back_when_it_has_had_its_time() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('d'));
        app.on_key(KeyCode::Esc);
        assert_eq!(app.status.as_deref(), Some("cancelled"));

        app.tick();
        assert_eq!(
            app.status.as_deref(),
            Some("cancelled"),
            "a message has to last long enough to be read"
        );

        app.expire_status(Instant::now() + STATUS_TTL);

        assert!(
            app.status.is_none(),
            "the key reference has to come back, or it is gone for the session"
        );
    }

    #[test]
    fn a_fresh_message_gets_its_own_full_time() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        app.on_key(KeyCode::Char('d'));
        app.on_key(KeyCode::Esc);
        let almost_gone = Instant::now() + STATUS_TTL - Duration::from_millis(1);

        // Something else to say, said just before the first message lapses.
        app.on_key(KeyCode::Char('q'));
        app.set_status("nothing selected");
        app.expire_status(almost_gone);

        assert_eq!(
            app.status.as_deref(),
            Some("nothing selected"),
            "the clock restarts with each message rather than running once"
        );
    }

    #[test]
    fn the_focused_path_in_the_tree_is_the_row_under_the_cursor() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        assert_eq!(app.selected_path(), Some(fx.path("a.txt")));

        let sub = app.state.child_named(app.state.root, "sub").unwrap();
        let at_sub = app.rows().iter().position(|row| row.id == sub).unwrap();
        app.selected = at_sub;
        assert_eq!(app.selected_path(), Some(fx.path("sub")));
    }

    #[test]
    fn the_focused_path_follows_the_pane_with_the_keyboard() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        let in_the_tree = app.selected_path().expect("the tree has a cursor");

        open_reclaim(&mut app);

        let in_the_list = app.selected_path().expect("so does the reclaim list");
        assert_ne!(
            in_the_list, in_the_tree,
            "copying while the reclaim list is focused must not hand back the tree's row"
        );
        assert!(
            in_the_list.ends_with("pip"),
            "expected the selected recipe's example, got {in_the_list:?}"
        );
    }

    #[test]
    fn quitting_sets_the_flag() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('q'));

        assert!(app.should_quit);
    }
}
