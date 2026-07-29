//! Counters, hardlink deduplication, and the global biggest-files list.

use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Number of shards in the hardlink set. Sized so that the rare `nlink > 1`
/// lookups almost never collide on the same lock.
const LINK_SHARDS: usize = 64;

/// Remembers which multiply-linked inodes have already been counted.
///
/// Consulted only for entries reporting `nlink > 1`, which on a typical volume
/// is a tiny fraction of files, so these locks stay essentially uncontended.
pub struct LinkSet {
    shards: Vec<Mutex<std::collections::HashSet<u64>>>,
}

impl LinkSet {
    pub fn new() -> LinkSet {
        LinkSet {
            shards: (0..LINK_SHARDS)
                .map(|_| Mutex::new(Default::default()))
                .collect(),
        }
    }

    /// Record `file_id`, returning true the first time it is seen and false
    /// afterwards. False means the caller must not count those bytes again.
    pub fn claim(&self, file_id: u64) -> bool {
        let shard = &self.shards[file_id as usize % LINK_SHARDS];
        shard.lock().unwrap().insert(file_id)
    }
}

impl Default for LinkSet {
    fn default() -> Self {
        LinkSet::new()
    }
}

/// The N largest files seen anywhere in the scan.
pub struct TopFiles {
    cap: usize,
    /// Min-heap: the smallest kept entry is at the top, ready to be evicted.
    heap: Mutex<BinaryHeap<std::cmp::Reverse<(u64, PathBuf)>>>,
    /// Size of the smallest kept entry once the heap is full, so workers can
    /// reject the overwhelming majority of files without taking the lock or
    /// building a `PathBuf`.
    threshold: AtomicU64,
    /// Bumped whenever the kept set is touched, so a reader can tell that
    /// nothing has changed without taking the lock to find out.
    ///
    /// The interface redraws this list thirty times a second and it holds a few
    /// hundred paths: cloning and re-sorting them per frame put the render
    /// thread in direct contention with every worker offering a file. Once the
    /// scan finishes the version stops moving and the drawing stops looking.
    version: AtomicU64,
}

impl TopFiles {
    pub fn new(cap: usize) -> TopFiles {
        TopFiles {
            cap,
            heap: Mutex::new(BinaryHeap::new()),
            threshold: AtomicU64::new(0),
            version: AtomicU64::new(0),
        }
    }

    /// How many times the kept set has been touched. Lock-free, so it is safe
    /// to consult every frame; see [`Self::snapshot`] for what to do with it.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Cheap lock-free pre-check. Only build a path when this returns true.
    pub fn would_accept(&self, bytes: u64) -> bool {
        bytes > self.threshold.load(Ordering::Relaxed)
    }

    pub fn offer(&self, bytes: u64, path: PathBuf) {
        let mut heap = self.heap.lock().unwrap();
        heap.push(std::cmp::Reverse((bytes, path)));
        while heap.len() > self.cap {
            heap.pop();
        }
        self.republish_threshold(&heap);
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Drop every kept file at or beneath `prefix`.
    ///
    /// This list is built from paths rather than tree nodes, so discounting a
    /// deletion from the tree does not reach it: without being told, the pane
    /// goes on presenting files that have been deleted as the biggest things
    /// on the disk. Compared component-wise, so `/doomed` does not take
    /// `/doomed-elsewhere` with it.
    pub fn forget_under(&self, prefix: &Path) {
        let mut heap = self.heap.lock().unwrap();
        let kept: BinaryHeap<std::cmp::Reverse<(u64, PathBuf)>> = heap
            .drain()
            .filter(|entry| !entry.0.1.starts_with(prefix))
            .collect();
        *heap = kept;
        // Removing entries leaves the list short, so the floor has to come back
        // down or the freed slots would reject everything offered for them.
        self.republish_threshold(&heap);
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Publish the smallest kept size, which is what [`Self::would_accept`]
    /// screens against. Only meaningful once full: until then nothing should be
    /// rejected.
    fn republish_threshold(&self, heap: &BinaryHeap<std::cmp::Reverse<(u64, PathBuf)>>) {
        let floor = if heap.len() >= self.cap {
            heap.peek().map(|smallest| smallest.0.0).unwrap_or(0)
        } else {
            0
        };
        self.threshold.store(floor, Ordering::Relaxed);
    }

    /// The kept files, largest first.
    pub fn snapshot(&self) -> Vec<(u64, PathBuf)> {
        let heap = self.heap.lock().unwrap();
        let mut out: Vec<(u64, PathBuf)> = heap.iter().map(|r| r.0.clone()).collect();
        out.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
        out
    }
}

pub struct Stats {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    /// Directories that could not be opened or read.
    pub denied: AtomicU64,
    /// Entries the filesystem reported an error for.
    pub errors: AtomicU64,
    /// Additional links to already-counted inodes, whose bytes were skipped.
    pub hardlinks_skipped: AtomicU64,
    /// Entries skipped because they live on another device.
    pub other_device: AtomicU64,
    pub links: LinkSet,
    pub top: TopFiles,
}

impl Stats {
    pub fn new(top_capacity: usize) -> Stats {
        Stats {
            files: AtomicU64::new(0),
            dirs: AtomicU64::new(0),
            denied: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            hardlinks_skipped: AtomicU64::new(0),
            other_device: AtomicU64::new(0),
            links: LinkSet::new(),
            top: TopFiles::new(top_capacity),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_an_inode_only_once() {
        let links = LinkSet::new();
        assert!(links.claim(42), "first sighting must be counted");
        assert!(!links.claim(42), "second sighting must be skipped");
        assert!(links.claim(43), "a different inode is unaffected");
    }

    #[test]
    fn exactly_one_thread_claims_a_contested_inode() {
        let links = LinkSet::new();
        let winners = AtomicU64::new(0);

        std::thread::scope(|s| {
            for _ in 0..16 {
                s.spawn(|| {
                    if links.claim(7) {
                        winners.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });

        assert_eq!(winners.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn keeps_only_the_largest_files() {
        let top = TopFiles::new(3);
        for bytes in [10u64, 50, 20, 90, 30] {
            top.offer(bytes, PathBuf::from(format!("/f{bytes}")));
        }

        let kept: Vec<u64> = top.snapshot().into_iter().map(|(b, _)| b).collect();
        assert_eq!(kept, vec![90, 50, 30]);
    }

    #[test]
    fn forgets_everything_under_a_deleted_directory() {
        let top = TopFiles::new(4);
        top.offer(100, PathBuf::from("/a/keep.bin"));
        top.offer(200, PathBuf::from("/doomed/big.bin"));
        top.offer(300, PathBuf::from("/doomed/nested/bigger.bin"));
        // Shares a textual prefix but not a path one; must survive.
        top.offer(400, PathBuf::from("/doomed-elsewhere/biggest.bin"));

        top.forget_under(Path::new("/doomed"));

        let kept: Vec<PathBuf> = top.snapshot().into_iter().map(|(_, path)| path).collect();
        assert_eq!(
            kept,
            vec![
                PathBuf::from("/doomed-elsewhere/biggest.bin"),
                PathBuf::from("/a/keep.bin"),
            ]
        );
    }

    #[test]
    fn forgetting_one_file_names_it_exactly() {
        let top = TopFiles::new(4);
        top.offer(100, PathBuf::from("/a/one.bin"));
        top.offer(200, PathBuf::from("/a/two.bin"));

        top.forget_under(Path::new("/a/two.bin"));

        let kept: Vec<PathBuf> = top.snapshot().into_iter().map(|(_, path)| path).collect();
        assert_eq!(kept, vec![PathBuf::from("/a/one.bin")]);
    }

    #[test]
    fn forgetting_reopens_the_list_to_smaller_files() {
        let top = TopFiles::new(2);
        top.offer(100, PathBuf::from("/big.bin"));
        top.offer(200, PathBuf::from("/bigger.bin"));
        assert!(!top.would_accept(50), "full, so 50 cannot make the cut");

        top.forget_under(Path::new("/bigger.bin"));

        assert!(
            top.would_accept(50),
            "a freed slot must be offered to the next file that comes along"
        );
    }

    #[test]
    fn threshold_rejects_files_that_could_not_make_the_cut() {
        let top = TopFiles::new(2);
        top.offer(100, PathBuf::from("/big"));
        top.offer(200, PathBuf::from("/bigger"));

        assert!(!top.would_accept(50), "smaller than the smallest kept file");
        assert!(top.would_accept(150), "larger than the smallest kept file");
    }
}
