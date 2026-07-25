//! Application state and key dispatch.
//!
//! Kept free of rendering and of terminal I/O so that every interaction is
//! testable by pressing keys and inspecting state.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

/// Which pane has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Tree,
    /// Known reclaimable locations, matched against the scan.
    Reclaim,
}

/// One line in the tree pane.
#[derive(Debug, Clone)]
pub struct Row {
    pub id: NodeId,
    pub name: String,
    pub bytes: u64,
    pub kind: EntryKind,
    pub denied: bool,
    pub marked: bool,
    /// Newest modification anywhere beneath this entry, as Unix seconds.
    pub modified: i64,
}

/// One item queued for deletion.
#[derive(Debug, Clone)]
pub struct Doomed {
    pub node: NodeId,
    pub path: PathBuf,
    pub bytes: u64,
}

/// The typed-confirmation modal.
#[derive(Debug, Clone)]
pub struct Confirm {
    pub targets: Vec<Doomed>,
    /// Marked items the denylist refused, listed so their absence is explained.
    pub skipped: Vec<String>,
    /// The exact text the user must type.
    pub required: String,
    pub typed: String,
}

impl Confirm {
    /// Deletion stays disabled until the required text has been typed in full.
    pub fn is_armed(&self) -> bool {
        self.typed == self.required
    }

    pub fn bytes(&self) -> u64 {
        self.targets.iter().map(|item| item.bytes).sum()
    }
}

pub struct App {
    pub state: Arc<ScanState>,
    pub cwd: NodeId,
    pub selected: usize,
    pub sort: Sort,
    pub filter: String,
    pub editing_filter: bool,
    pub marked: BTreeSet<NodeId>,
    pub confirm: Option<Confirm>,
    pub status: Option<String>,
    pub should_quit: bool,
    /// Nodes trashed this session, hidden from the tree.
    pub removed: BTreeSet<NodeId>,
    /// Cached disk capacity. Querying it costs a `getfsstat` plus a
    /// `getattrlist` per volume, which is not worth paying thirty times a
    /// second; it does need refreshing, since trashing something changes it.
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
    /// The running scan, so a rescan can stop it before starting another.
    scan: Option<std::thread::JoinHandle<()>>,
    workers: usize,
    /// Where the cursor was before a rescan. A fresh scan has not reached that
    /// directory yet, so the walk back down happens on later frames.
    pending_cwd: Option<PathBuf>,
}

/// How stale the capacity figures are allowed to get.
const VOLUME_REFRESH: Duration = Duration::from_secs(1);

/// How often to look for new recipe matches while a scan is still running.
const REMATCH_INTERVAL: Duration = Duration::from_millis(750);

impl App {
    pub fn new(state: Arc<ScanState>) -> App {
        let cwd = state.root;
        let cwd_path = state.root_path.clone();
        App {
            state,
            cwd,
            selected: 0,
            sort: Sort::Size,
            filter: String::new(),
            editing_filter: false,
            marked: BTreeSet::new(),
            confirm: None,
            status: None,
            should_quit: false,
            removed: BTreeSet::new(),
            volume: volume::for_path(&cwd_path).ok(),
            volume_read_at: Instant::now(),
            home: recipes::home(),
            min_size: 0,
            view: View::Tree,
            found: Vec::new(),
            found_selected: 0,
            matching: false,
            found_matched_at: Instant::now(),
            matcher: None,
            last_match_cost: Duration::ZERO,
            scan: None,
            workers: engine::default_workers(),
            pending_cwd: None,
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
    }

    /// Throw away the tree and walk it again.
    ///
    /// Deleting keeps the totals honest on its own, but nothing else does:
    /// anything that changed on disk behind the tool's back — a build that ran,
    /// a download that finished — is invisible until the tree is rebuilt.
    fn rescan(&mut self) {
        let here = self.state.path_of(self.cwd);
        let root = self.state.root_path.clone();
        self.shutdown();

        match engine::spawn_scan(&root, self.workers) {
            Ok((state, scan)) => {
                let returning = here.strip_prefix(&root).ok().map(Path::to_path_buf);
                self.state = state;
                self.scan = Some(scan);
                self.cwd = self.state.root;
                self.selected = 0;
                self.filter.clear();
                self.editing_filter = false;
                self.marked.clear();
                self.removed.clear();
                self.confirm = None;
                self.pending_cwd = returning.filter(|p| !p.as_os_str().is_empty());
                self.status = Some("rescanning".into());
            }
            Err(why) => self.status = Some(format!("rescan failed: {why}")),
        }
    }

    /// Refresh anything that goes stale on a timer. Called once per frame.
    pub fn tick(&mut self) {
        if self.volume_read_at.elapsed() >= VOLUME_REFRESH {
            self.volume = volume::for_path(&self.state.root_path).ok();
            self.volume_read_at = Instant::now();
        }
        self.follow_pending_cwd();

        if self.view == View::Reclaim {
            self.collect_match();
            // Cheap enough to do every frame: under a millisecond even with
            // twenty thousand matched nodes.
            self.refresh_found();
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
            self.selected = 0;
            self.pending_cwd = None;
        } else if self.state.is_finished() {
            self.pending_cwd = None;
        }
    }

    /// The visible children of the current directory, filtered and sorted.
    pub fn rows(&self) -> Vec<Row> {
        let needle = self.filter.to_lowercase();
        let mut rows: Vec<Row> = self
            .state
            .arena
            .get(self.cwd)
            .children()
            .iter()
            .copied()
            .filter(|id| !self.removed.contains(id))
            .map(|id| {
                let node = self.state.arena.get(id);
                Row {
                    id,
                    name: node.name.to_string(),
                    bytes: node.total(),
                    kind: node.kind,
                    denied: node.is_denied(),
                    marked: self.marked.contains(&id),
                    modified: node.modified(),
                }
            })
            .filter(|row| row.bytes >= self.min_size)
            .filter(|row| needle.is_empty() || row.name.to_lowercase().contains(&needle))
            .collect();

        match self.sort {
            // Ties broken by name so the order never flickers between frames
            // while the scan is still adding bytes.
            Sort::Size => {
                rows.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)))
            }
            Sort::Name => rows.sort_by(|a, b| a.name.cmp(&b.name)),
            // Oldest first, and entries with no usable time last rather than
            // pretending they date from 1970.
            Sort::Age => rows.sort_by_key(|row| {
                (
                    row.modified <= 0,
                    row.modified,
                    std::cmp::Reverse(row.bytes),
                )
            }),
        }
        rows
    }

    pub fn selected_row(&self) -> Option<Row> {
        self.rows().into_iter().nth(self.selected)
    }

    /// Total size of the marked set, so a batch can be weighed before it is
    /// confirmed rather than only inside the modal.
    pub fn marked_bytes(&self) -> u64 {
        self.marked
            .iter()
            .filter(|id| !self.removed.contains(id))
            .map(|id| self.state.arena.get(*id).total())
            .sum()
    }

    pub fn at_root(&self) -> bool {
        self.cwd == self.state.root
    }

    pub fn on_key(&mut self, key: KeyCode) {
        if self.confirm.is_some() {
            self.on_key_confirm(key);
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
        self.status = None;
    }

    /// Start a match on its own thread. The interface keeps drawing meanwhile.
    fn spawn_match(&mut self) {
        let state = Arc::clone(&self.state);
        let home = self.home.clone();
        self.found_matched_at = Instant::now();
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
        self.restore_found_cursor(was);
        if self.found.is_empty() && self.state.is_finished() {
            self.status = Some("nothing recognised here".into());
        }
    }

    /// Whether to look again for locations the last match could not see.
    ///
    /// Backed off to a few times its own cost, so on a tree where matching is
    /// expensive the matcher never takes a meaningful share of the cores the
    /// scan is using.
    fn rematch_due(&self) -> bool {
        if self.state.is_finished() {
            return false;
        }
        let interval = REMATCH_INTERVAL.max(self.last_match_cost * 4);
        self.found_matched_at.elapsed() >= interval
    }

    /// Re-read every match's size from the tree and re-rank them.
    ///
    /// Sizes have to be read live: the totals a match was built from keep
    /// growing while the scan runs, so a figure captured when the view opened
    /// is already wrong a second later.
    fn refresh_found(&mut self) {
        let was = self.selected_found().map(|hit| hit.recipe.name);
        for hit in &mut self.found {
            hit.bytes = hit
                .nodes
                .iter()
                .map(|id| self.state.arena.get(*id).total())
                .sum();
        }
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

    /// Total the recipes would return, whether by trashing or by command.
    pub fn reclaimable_bytes(&self) -> u64 {
        self.found.iter().map(|hit| hit.bytes).sum()
    }

    fn on_key_reclaim(&mut self, key: KeyCode) {
        match key {
            KeyCode::Down | KeyCode::Char('j') => {
                let last = self.found.len().saturating_sub(1);
                self.found_selected = (self.found_selected + 1).min(last);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.found_selected = self.found_selected.saturating_sub(1)
            }
            KeyCode::Char(' ') | KeyCode::Char('m') => self.mark_found(),
            KeyCode::Enter | KeyCode::Right => self.jump_to_found(),
            KeyCode::Esc | KeyCode::Char('c') => self.view = View::Tree,
            KeyCode::Char('d') => self.start_delete(),
            KeyCode::Char('r') => {
                self.view = View::Tree;
                self.rescan();
            }
            KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    /// Mark everything a recipe claims — but only when trashing is the answer.
    fn mark_found(&mut self) {
        let Some(hit) = self.selected_found().cloned() else {
            return;
        };
        match hit.recipe.reclaim {
            Reclaim::Command(command) => {
                // Marking would invite `d`, and `d` is the wrong move here.
                self.status = Some(format!("not a deletion — run: {command}"));
            }
            Reclaim::Trash => {
                let already = hit.nodes.iter().all(|id| self.marked.contains(id));
                for node in &hit.nodes {
                    if already {
                        self.marked.remove(node);
                    } else {
                        self.marked.insert(*node);
                    }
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
        self.selected = self
            .rows()
            .iter()
            .position(|row| row.id == node)
            .unwrap_or(0);
    }

    fn on_key_confirm(&mut self, key: KeyCode) {
        match key {
            KeyCode::Esc => {
                self.confirm = None;
                self.status = Some("cancelled".into());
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
                self.selected = 0;
            }
            KeyCode::Enter => self.editing_filter = false,
            KeyCode::Backspace => {
                self.filter.pop();
                self.selected = 0;
            }
            KeyCode::Char(c) => {
                self.filter.push(c);
                self.selected = 0;
            }
            _ => {}
        }
    }

    fn on_key_navigate(&mut self, key: KeyCode) {
        match key {
            KeyCode::Down | KeyCode::Char('j') => {
                let last = self.rows().len().saturating_sub(1);
                self.selected = (self.selected + 1).min(last);
            }
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Enter | KeyCode::Right => self.descend(),
            KeyCode::Backspace | KeyCode::Left => self.ascend(),
            KeyCode::Char('s') => {
                self.sort = self.sort.next();
                self.selected = 0;
            }
            KeyCode::Char('/') => {
                self.editing_filter = true;
                self.filter.clear();
                self.selected = 0;
            }
            // Space is the mark key; `m` stays bound for anyone used to it.
            // Both only reach here in navigation mode, so a space still types
            // a space while filtering or confirming.
            KeyCode::Char(' ') | KeyCode::Char('m') => self.toggle_mark(),
            KeyCode::Char('d') => self.start_delete(),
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
        self.selected = 0;
        self.filter.clear();
    }

    fn ascend(&mut self) {
        let Some(parent) = self.state.arena.get(self.cwd).parent else {
            return;
        };
        let leaving = self.cwd;
        self.cwd = parent;
        self.filter.clear();
        // Land on the directory we just came out of rather than at the top.
        self.selected = self
            .rows()
            .iter()
            .position(|row| row.id == leaving)
            .unwrap_or(0);
    }

    fn toggle_mark(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if !self.marked.remove(&row.id) {
            self.marked.insert(row.id);
        }
    }

    /// The word a bulk deletion must be confirmed with.
    ///
    /// A single item asks for its own name, which is the strongest guard
    /// available and is right there on screen. A batch cannot ask for twenty
    /// names, so it asks for a word nobody types by accident; the count and the
    /// total sit above the box, which is what actually needs checking.
    const BULK_CONFIRMATION: &'static str = "delete";

    /// Marked items if there are any, otherwise whatever the cursor is on.
    /// What `d` acts on: the marked set, or failing that whatever the *focused
    /// pane's* cursor is on.
    ///
    /// The pane matters. Reading the tree's cursor while the reclaim list is
    /// focused meant an unmarked `d` in that list offered to trash the largest
    /// entry in the scan root — every user's home directory.
    fn deletion_candidates(&self) -> Vec<NodeId> {
        if !self.marked.is_empty() {
            return self.marked.iter().copied().collect();
        }
        match self.view {
            View::Tree => self.selected_row().map(|row| row.id).into_iter().collect(),
            // Only ever the recipe under the cursor, and only when trashing is
            // what that recipe calls for.
            View::Reclaim => match self.selected_found() {
                Some(hit) if hit.recipe.reclaim == Reclaim::Trash => hit.nodes.clone(),
                _ => Vec::new(),
            },
        }
    }

    /// Refuse protected targets outright rather than opening a modal that could
    /// never be confirmed.
    fn start_delete(&mut self) {
        let candidates = self.deletion_candidates();
        if candidates.is_empty() {
            // In the reclaim list an empty candidate set usually means the
            // recipe under the cursor is one we must not trash. Say which.
            self.status = Some(match self.selected_found().map(|hit| hit.recipe.reclaim) {
                Some(Reclaim::Command(command)) if self.view == View::Reclaim => {
                    format!("not a deletion — run: {command}")
                }
                _ => "nothing selected".to_string(),
            });
            return;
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
            self.status = refusal.map(|why| why.to_string());
            return;
        }

        targets.sort_by_key(|item| std::cmp::Reverse(item.bytes));
        let required = if targets.len() == 1 {
            self.state.arena.get(targets[0].node).name.to_string()
        } else {
            Self::BULK_CONFIRMATION.to_string()
        };

        self.status = None;
        self.confirm = Some(Confirm {
            targets,
            skipped,
            required,
            typed: String::new(),
        });
    }

    fn execute_delete(&mut self) {
        let armed = self.confirm.as_ref().is_some_and(Confirm::is_armed);
        if !armed {
            self.status = Some("type it exactly to confirm".into());
            return;
        }
        let Some(confirm) = self.confirm.take() else {
            return;
        };

        let attempted = confirm.targets.len();
        let mut freed = 0u64;
        let mut trashed = 0usize;
        let mut last_error = None;

        for item in &confirm.targets {
            match crate::actions::move_to_trash(&item.path) {
                Ok(_) => {
                    // Discount the subtree from its ancestors so every total up
                    // the tree stays right without waiting for a rescan.
                    freed += self.state.arena.detach(item.node);
                    self.removed.insert(item.node);
                    self.marked.remove(&item.node);
                    trashed += 1;
                }
                Err(why) => last_error = Some(why),
            }
        }

        let size = crate::ui::format::human_bytes(freed);
        self.status = Some(match (trashed, attempted - trashed, last_error) {
            (0, _, Some(why)) => why,
            (1, 0, _) => format!("moved 1 item to the Trash, {size} freed"),
            (n, 0, _) => format!("moved {n} items to the Trash, {size} freed"),
            (n, failed, Some(why)) => {
                format!("trashed {n}, {failed} failed ({why}), {size} freed")
            }
            (n, failed, None) => format!("trashed {n}, {failed} failed, {size} freed"),
        });

        let last = self.rows().len().saturating_sub(1);
        self.selected = self.selected.min(last);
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
        app.rows().into_iter().map(|r| r.name).collect()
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
            .find(|r| r.name == "a.txt")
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
    fn delete_opens_a_modal_that_requires_the_name_typed_out() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('d'));

        let confirm = app.confirm.clone().expect("modal should open");
        assert_eq!(confirm.required, "a.txt");
        assert!(!confirm.is_armed(), "an empty box must not be armed");

        for c in "a.tx".chars() {
            app.on_key(KeyCode::Char(c));
        }
        assert!(
            !app.confirm.as_ref().unwrap().is_armed(),
            "a partial name must not arm the delete"
        );

        app.on_key(KeyCode::Char('t'));
        assert!(app.confirm.as_ref().unwrap().is_armed());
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
                .find(|row| row.name == *name)
                .unwrap_or_else(|| panic!("no row named {name}"))
                .id;
            app.marked.insert(id);
        }
    }

    #[test]
    fn a_batch_asks_for_a_word_rather_than_twenty_names() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        mark_all(&mut app, &["a.txt", "sub"]);

        app.on_key(KeyCode::Char('d'));

        let confirm = app.confirm.clone().expect("modal should open");
        assert_eq!(confirm.targets.len(), 2);
        assert_eq!(confirm.required, "delete");
        assert!(!confirm.is_armed());
    }

    #[test]
    fn a_single_selection_still_asks_for_its_own_name() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('d'));

        assert_eq!(app.confirm.unwrap().required, "a.txt");
    }

    #[test]
    fn confirming_a_batch_trashes_every_item_and_reports_the_total() {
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

        assert!(!fx.path("a.txt").exists(), "a.txt should be gone");
        assert!(!fx.path("sub").exists(), "sub should be gone");
        assert_eq!(
            app.status.as_deref(),
            Some(
                format!(
                    "moved 2 items to the Trash, {} freed",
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
        for c in "a.txt".chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter);

        let after = app.state.arena.get(app.state.root).total();
        assert_eq!(
            before - after,
            doomed,
            "the tree must be right immediately, not after a rescan"
        );
    }

    #[test]
    fn a_trashed_item_leaves_the_list_and_the_marked_set() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);
        mark_all(&mut app, &["a.txt"]);

        app.on_key(KeyCode::Char('d'));
        for c in "a.txt".chars() {
            app.on_key(KeyCode::Char(c));
        }
        app.on_key(KeyCode::Enter);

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
    fn a_recipe_that_needs_a_command_refuses_to_be_marked_for_the_trash() {
        let dir = reclaimable_tree();
        let mut app = app_over_home(&dir);
        open_reclaim(&mut app);
        app.on_key(KeyCode::Down); // Docker's virtual disk

        app.on_key(KeyCode::Char(' '));

        assert!(
            app.marked.is_empty(),
            "trashing this breaks Docker, so it must not join a delete batch"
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
            app.selected_row().map(|row| row.name),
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
            "no modal for something we must not trash"
        );
        let status = app.status.clone().unwrap_or_default();
        assert!(status.contains("not a deletion"), "got {status:?}");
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
    fn quitting_sets_the_flag() {
        let fx = Fixture::build();
        let mut app = app_over(&fx);

        app.on_key(KeyCode::Char('q'));

        assert!(app.should_quit);
    }
}
