//! Work-stealing directory traversal.
//!
//! Directories are the unit of work. Each worker pops a directory, drains it
//! with [`BulkDir`], accumulates its files' bytes locally, and pushes any
//! subdirectories onto its own deque. Idle workers steal from their peers.

use std::collections::HashSet;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_deque::{Injector, Stealer, Worker as Deque};

use crate::fs::attrlist::{self, BulkDir, Entry, EntryKind};
use crate::scan::arena::{Arena, Node, NodeFlags, NodeId};
use crate::scan::stats::Stats;

/// How many biggest files to retain globally.
const TOP_FILES: usize = 200;

/// Filesystems that hang or are meaningless to walk. `/net` and `/home` are
/// autofs mounts; touching them can block the scanner for minutes.
pub const SKIP_PATHS: &[&str] = &["/net", "/home", "/dev", "/Volumes"];

/// Shared, live-updating state produced by a scan.
pub struct ScanState {
    pub arena: Arena,
    pub stats: Stats,
    pub root: NodeId,
    pub root_path: PathBuf,
    finished: AtomicBool,
    /// Set to abandon the walk. Workers check it between directories, so a
    /// rescan does not leave the previous scan's threads running.
    cancelled: AtomicBool,
    /// When the scan began. The scan owns its own clock so that callers cannot
    /// keep a finished scan's timer ticking.
    started: Instant,
    /// Nanoseconds the scan took, published when it finishes. Zero until then.
    duration_nanos: AtomicU64,
}

impl ScanState {
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Ask the workers to stop. They finish the directory in hand and exit, so
    /// the totals stay consistent — just incomplete.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn was_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Resolve a path relative to the scan root into a node, as far as the scan
    /// has got. Returns `None` until every component exists.
    pub fn find(&self, relative: &Path) -> Option<NodeId> {
        let mut node = self.root;
        for part in relative.components() {
            let name = part.as_os_str().to_str()?;
            node = self.child_named(node, name)?;
        }
        Some(node)
    }

    /// How long the scan has run, frozen once it completes.
    pub fn elapsed(&self) -> Duration {
        match self.duration_nanos.load(Ordering::Acquire) {
            0 => self.started.elapsed(),
            nanos => Duration::from_nanos(nanos),
        }
    }

    /// Total allocated bytes discovered beneath (and including) the root.
    pub fn total_bytes(&self) -> u64 {
        self.arena.get(self.root).total()
    }

    /// Reconstruct a node's absolute path by walking to the root.
    pub fn path_of(&self, id: NodeId) -> PathBuf {
        let mut parts = Vec::new();
        let mut cur = Some(id);
        while let Some(node_id) = cur {
            let node = self.arena.get(node_id);
            if node.parent.is_none() {
                break;
            }
            parts.push(node.name.to_string());
            cur = node.parent;
        }
        let mut path = self.root_path.clone();
        for part in parts.iter().rev() {
            path.push(part);
        }
        path
    }

    /// Find a direct child by name. Primarily useful for tests and navigation.
    pub fn child_named(&self, parent: NodeId, name: &str) -> Option<NodeId> {
        self.arena
            .get(parent)
            .children()
            .iter()
            .copied()
            .find(|id| &*self.arena.get(*id).name == name)
    }
}

/// Walk `root` to completion using `workers` threads.
pub fn scan_blocking(root: &Path, workers: usize) -> io::Result<Arc<ScanState>> {
    let (state, handle) = spawn_scan(root, workers)?;
    handle.join().expect("scan threads panicked");
    Ok(state)
}

/// One directory waiting to be enumerated.
struct Task {
    id: NodeId,
    path: PathBuf,
}

/// Everything the workers share for the duration of a scan.
struct Pool {
    state: Arc<ScanState>,
    injector: Injector<Task>,
    stealers: OnceLock<Vec<Stealer<Task>>>,
    /// Directories queued or in flight. The scan is over when this hits zero.
    pending: AtomicUsize,
    /// Device of the scan root; entries elsewhere are noted but not descended.
    root_dev: u64,
    /// Mount points below the root, which the walk must not step onto.
    ///
    /// `st_dev` cannot be used for this on macOS: the system and data volumes
    /// are firmlinked and report the same device, so a walk from `/` descends
    /// into `/System/Volumes/Data` and counts every user file a second time.
    /// Scanning `/System/Volumes` measured 353 GB before this.
    mounts: HashSet<PathBuf>,
}

/// Start a scan in the background. The returned state fills in live.
pub fn spawn_scan(root: &Path, workers: usize) -> io::Result<(Arc<ScanState>, JoinHandle<()>)> {
    let root_path = root.canonicalize()?;
    let meta = std::fs::symlink_metadata(&root_path)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a directory", root_path.display()),
        ));
    }

    let arena = Arena::new();
    let root_id = arena.push(Node {
        name: root_path.to_string_lossy().into_owned().into_boxed_str(),
        parent: None,
        kind: EntryKind::Dir,
        own_bytes: 0,
        total_bytes: AtomicU64::new(0),
        newest: AtomicI64::new(0),
        flags: NodeFlags::default(),
        denied: AtomicBool::new(false),
        detached: AtomicBool::new(false),
        children: OnceLock::new(),
    });

    let state = Arc::new(ScanState {
        arena,
        stats: Stats::new(TOP_FILES),
        root: root_id,
        root_path: root_path.clone(),
        finished: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),
        started: Instant::now(),
        duration_nanos: AtomicU64::new(0),
    });

    let pool = Arc::new(Pool {
        state: Arc::clone(&state),
        injector: Injector::new(),
        stealers: OnceLock::new(),
        pending: AtomicUsize::new(1),
        root_dev: meta.dev(),
        mounts: crate::fs::volume::mount_points()
            .into_iter()
            // The root is allowed to be a mount; that is the usual case.
            .filter(|mount| mount != &root_path)
            .collect(),
    });
    pool.injector.push(Task {
        id: root_id,
        path: root_path,
    });

    let worker_count = workers.max(1);
    let handle = std::thread::Builder::new()
        .name("guma-scan".into())
        .spawn(move || run_pool(pool, worker_count))?;

    Ok((state, handle))
}

/// Create the deques, run the workers to exhaustion, then mark the scan done.
fn run_pool(pool: Arc<Pool>, worker_count: usize) {
    let deques: Vec<Deque<Task>> = (0..worker_count).map(|_| Deque::new_lifo()).collect();
    if pool
        .stealers
        .set(deques.iter().map(|d| d.stealer()).collect())
        .is_err()
    {
        unreachable!("stealers are published exactly once, before any worker starts");
    }

    std::thread::scope(|scope| {
        for deque in deques {
            let pool = Arc::clone(&pool);
            scope.spawn(move || work(&pool, deque));
        }
    });

    // Publish the duration before the finished flag, so a reader that sees
    // "finished" never reads a zero clock and falls back to a live timer.
    let nanos = pool
        .state
        .started
        .elapsed()
        .as_nanos()
        .min(u64::MAX as u128) as u64;
    pool.state
        .duration_nanos
        .store(nanos.max(1), Ordering::Release);
    pool.state.finished.store(true, Ordering::Release);
}

/// Worker loop: drain local work, steal when idle, exit when nothing is left.
fn work(pool: &Pool, deque: Deque<Task>) {
    let stealers = pool.stealers.get().expect("stealers published");
    let mut idle_spins = 0u32;
    // One reply buffer and one child list for this worker's whole lifetime.
    // Allocating either per directory dominated the walk.
    let mut buf = attrlist::buffer();
    let mut children: Vec<NodeId> = Vec::with_capacity(256);

    loop {
        if pool.state.was_cancelled() {
            return;
        }
        match find_task(&deque, &pool.injector, stealers) {
            Some(task) => {
                idle_spins = 0;
                enumerate(pool, task, &deque, &mut buf, &mut children);
                pool.pending.fetch_sub(1, Ordering::AcqRel);
            }
            None => {
                if pool.pending.load(Ordering::Acquire) == 0 {
                    return;
                }
                // Work exists but is held by another worker mid-enumeration.
                // Spin briefly, then back off so we do not burn a core waiting
                // on one slow directory at the tail of the scan.
                idle_spins += 1;
                if idle_spins < 64 {
                    std::hint::spin_loop();
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            }
        }
    }
}

fn find_task(
    local: &Deque<Task>,
    global: &Injector<Task>,
    stealers: &[Stealer<Task>],
) -> Option<Task> {
    local.pop().or_else(|| {
        std::iter::repeat_with(|| {
            global
                .steal_batch_and_pop(local)
                .or_else(|| stealers.iter().map(|s| s.steal()).collect())
        })
        .find(|s| !s.is_retry())
        .and_then(|s| s.success())
    })
}

/// Enumerate one directory: record its entries, queue its subdirectories, and
/// roll its files' bytes up the ancestor chain.
fn enumerate(
    pool: &Pool,
    task: Task,
    local: &Deque<Task>,
    buf: &mut [u8],
    children: &mut Vec<NodeId>,
) {
    let state = &pool.state;
    state.stats.dirs.fetch_add(1, Ordering::Relaxed);

    let dir = match BulkDir::open(&task.path, buf) {
        Ok(dir) => dir,
        Err(_) => {
            // A directory we cannot read must be visible as such. Counting it
            // as zero would make the totals quietly wrong.
            state
                .arena
                .get(task.id)
                .denied
                .store(true, Ordering::Relaxed);
            state.stats.denied.fetch_add(1, Ordering::Relaxed);
            let _ = state.arena.get(task.id).children.set(Box::new([]));
            return;
        }
    };

    children.clear();
    let mut own_sum = 0u64;
    // Counted locally and published once. A `fetch_add` per file would put
    // every worker on the same cache line a million times over.
    let mut file_count = 0u64;
    let mut newest = 0i64;

    for item in dir {
        let entry = match item {
            Ok(entry) => entry,
            Err(_) => {
                state
                    .arena
                    .get(task.id)
                    .denied
                    .store(true, Ordering::Relaxed);
                state.stats.denied.fetch_add(1, Ordering::Relaxed);
                break;
            }
        };

        if entry.error.is_some() {
            state.stats.errors.fetch_add(1, Ordering::Relaxed);
        }

        let is_dir = entry.kind == EntryKind::Dir;
        if !is_dir {
            file_count += 1;
        }
        newest = newest.max(entry.modified);

        // Building a path costs an allocation, so only do it for the entries
        // that actually need one: directories we will queue, and the handful
        // of files large enough to reach the biggest-files list.
        let wants_path =
            is_dir || (entry.alloc_size > 0 && state.stats.top.would_accept(entry.alloc_size));
        let child_path = wants_path.then(|| task.path.join(&*entry.name));

        let descend = is_dir
            && entry.dev_id as u64 == pool.root_dev
            && !is_skipped(child_path.as_ref())
            && !child_path
                .as_ref()
                .is_some_and(|path| pool.mounts.contains(path));

        let (child_id, bytes) = record(pool, task.id, entry, child_path.as_deref());
        children.push(child_id);
        own_sum += bytes;

        if descend {
            pool.pending.fetch_add(1, Ordering::AcqRel);
            local.push(Task {
                id: child_id,
                // `wants_path` is always true for a directory.
                path: child_path.expect("directories always build a path"),
            });
        }
    }

    if file_count > 0 {
        state.stats.files.fetch_add(file_count, Ordering::Relaxed);
    }
    // Copied out of the reused scratch vector at its exact final length, which
    // costs one allocation per directory instead of one per growth step.
    let _ = state
        .arena
        .get(task.id)
        .children
        .set(Box::from(&children[..]));
    state.arena.add_to_ancestors(task.id, own_sum);
    state.arena.bump_newest(task.id, newest);
}

/// Create the arena node for one entry and return the bytes it contributes.
///
/// Directories contribute nothing here — their content is rolled up when they
/// are themselves enumerated. A repeat sighting of a hardlinked inode also
/// contributes nothing, so the same blocks are never counted twice.
fn record(pool: &Pool, parent: NodeId, entry: Entry, path: Option<&Path>) -> (NodeId, u64) {
    let state = &pool.state;
    let mut flags = NodeFlags::default();
    let mut bytes = entry.alloc_size;

    if entry.kind == EntryKind::Dir {
        bytes = 0;
        if entry.dev_id as u64 != pool.root_dev {
            flags.other_device = true;
            state.stats.other_device.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        if entry.link_count > 1 {
            flags.hardlink = true;
            if !state.stats.links.claim(entry.file_id) {
                state
                    .stats
                    .hardlinks_skipped
                    .fetch_add(1, Ordering::Relaxed);
                bytes = 0;
            }
        }
        if let Some(path) = path
            && bytes > 0
            && state.stats.top.would_accept(bytes)
        {
            state.stats.top.offer(bytes, path.to_path_buf());
        }
    }

    let id = state.arena.push(Node {
        name: entry.name,
        parent: Some(parent),
        kind: entry.kind,
        own_bytes: bytes,
        total_bytes: AtomicU64::new(bytes),
        newest: AtomicI64::new(entry.modified),
        flags,
        denied: AtomicBool::new(false),
        detached: AtomicBool::new(false),
        children: OnceLock::new(),
    });

    (id, bytes)
}

fn is_skipped(path: Option<&PathBuf>) -> bool {
    let Some(path) = path else { return false };
    SKIP_PATHS.iter().any(|skip| path == Path::new(skip))
}

/// Default worker count: one thread per core.
///
/// Measured on an 8-core M2 over ~1.08M entries in `~/Library`. Oversubscribing
/// was worth it before the per-entry allocations came out of the hot loop; once
/// the walk stopped allocating a `PathBuf` and a name per entry, extra threads
/// only added scheduling noise:
///
/// | workers | wall clock        |
/// |---------|-------------------|
/// | 1       | 26.5s             |
/// | 6       | 7.0–8.3s          |
/// | 8       | 6.3–6.7s (best)   |
/// | 12      | 6.3–8.6s          |
/// | 16      | 6.8–8.3s          |
pub fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::attrlist::EntryKind;
    use crate::testutil::{Fixture, SPARSE_APPARENT_LEN, running_as_root};

    fn scan_fixture(fx: &Fixture) -> Arc<ScanState> {
        scan_blocking(fx.root(), 4).unwrap()
    }

    #[test]
    fn totals_exactly_the_unique_allocated_bytes() {
        let fx = Fixture::build();
        let state = scan_fixture(&fx);

        assert_eq!(state.total_bytes(), fx.expected_total_bytes());
    }

    #[test]
    fn counts_a_hardlinked_inode_only_once() {
        let fx = Fixture::build();
        let state = scan_fixture(&fx);

        assert_eq!(
            state.stats.hardlinks_skipped.load(Ordering::Relaxed),
            1,
            "hard2.txt duplicates hard1.txt and must be skipped"
        );
    }

    #[test]
    fn reports_allocated_not_apparent_size_for_a_sparse_file() {
        let fx = Fixture::build();
        let state = scan_fixture(&fx);

        let sub = state.child_named(state.root, "sub").unwrap();
        let sparse = state.child_named(sub, "sparse.bin").unwrap();
        let allocated = state.arena.get(sparse).own_bytes;

        assert!(
            allocated < SPARSE_APPARENT_LEN / 1024,
            "sparse file reported {allocated} bytes against an apparent {SPARSE_APPARENT_LEN}"
        );
    }

    #[test]
    fn does_not_follow_a_symlink_to_a_directory() {
        let fx = Fixture::build();
        let state = scan_fixture(&fx);

        let link = state.child_named(state.root, "link_to_sub").unwrap();
        let node = state.arena.get(link);

        assert_eq!(node.kind, EntryKind::Symlink);
        assert!(
            node.children().is_empty(),
            "the symlink's target must not be traversed through it"
        );
    }

    #[test]
    fn reports_an_unreadable_directory_instead_of_silently_counting_zero() {
        if running_as_root() {
            return;
        }
        let fx = Fixture::build();
        let state = scan_fixture(&fx);

        assert_eq!(state.stats.denied.load(Ordering::Relaxed), 1);

        let locked = state.child_named(state.root, "locked").unwrap();
        assert!(state.arena.get(locked).is_denied());
    }

    #[test]
    fn the_clock_stops_when_the_scan_finishes() {
        let fx = Fixture::build();
        let state = scan_fixture(&fx);
        assert!(state.is_finished());

        let at_finish = state.elapsed();
        std::thread::sleep(Duration::from_millis(60));

        assert_eq!(
            state.elapsed(),
            at_finish,
            "a finished scan must not keep counting"
        );
    }

    #[test]
    fn the_clock_runs_while_the_scan_is_in_flight() {
        let fx = Fixture::build();
        let (state, handle) = spawn_scan(fx.root(), 1).unwrap();
        // Whether we observe it mid-flight or after, elapsed must be positive
        // and must never exceed the wall time of the whole operation.
        let outer = Instant::now();
        handle.join().unwrap();
        let wall = outer.elapsed();

        assert!(state.elapsed() > Duration::ZERO);
        assert!(
            state.elapsed() <= wall + Duration::from_millis(50),
            "elapsed {:?} exceeds wall time {:?}",
            state.elapsed(),
            wall
        );
    }

    #[test]
    fn a_cancelled_scan_shuts_its_threads_down_and_reports_why() {
        let fx = Fixture::build();
        let (state, handle) = spawn_scan(fx.root(), 4).unwrap();
        state.cancel();

        // Joining is the assertion: a worker that ignored the flag would spin.
        handle.join().expect("workers should exit");

        assert!(state.was_cancelled());
        assert!(state.is_finished(), "a stopped scan is not a running one");
    }

    #[test]
    fn find_resolves_a_path_relative_to_the_scan_root() {
        let fx = Fixture::build();
        let state = scan_fixture(&fx);

        let sub = state.find(std::path::Path::new("sub")).unwrap();
        assert_eq!(&*state.arena.get(sub).name, "sub");

        let nested = state.find(std::path::Path::new("sub/c.txt")).unwrap();
        assert_eq!(&*state.arena.get(nested).name, "c.txt");

        assert_eq!(state.find(std::path::Path::new("")), Some(state.root));
        assert!(state.find(std::path::Path::new("sub/nope")).is_none());
    }

    #[test]
    fn a_scan_does_not_wander_onto_another_volume() {
        // /System/Volumes holds nothing but mount points -- Data, Preboot, VM,
        // Update, Recovery. A directory entry for a mount point belongs to the
        // *parent's* filesystem, so checking the entry's device says "same
        // volume, go ahead" and the walk falls straight into the data volume.
        // Scanning / that way counted every user file twice: once through the
        // firmlinks and once through /System/Volumes/Data.
        let mounts = std::path::Path::new("/System/Volumes");
        if !mounts.is_dir() {
            return;
        }
        let state = scan_blocking(mounts, 4).unwrap();

        assert!(
            state.total_bytes() < 1_000_000_000,
            "wandered onto another volume: {} bytes",
            state.total_bytes()
        );
    }

    #[test]
    fn terminates_on_a_symlink_loop() {
        let fx = Fixture::build();
        // Completing at all is the assertion; a followed loop would hang.
        let state = scan_fixture(&fx);
        assert!(state.is_finished());
    }

    #[test]
    fn produces_the_same_total_regardless_of_worker_count() {
        let fx = Fixture::build();
        let single = scan_blocking(fx.root(), 1).unwrap().total_bytes();
        let many = scan_blocking(fx.root(), 8).unwrap().total_bytes();

        assert_eq!(single, many);
        assert_eq!(single, fx.expected_total_bytes());
    }

    #[test]
    fn ranks_the_biggest_files_globally() {
        let fx = Fixture::build();
        let state = scan_fixture(&fx);

        let top = state.stats.top.snapshot();
        assert!(!top.is_empty());
        let biggest = &top[0];
        assert_eq!(biggest.1, fx.path("a.txt"));
    }
}
