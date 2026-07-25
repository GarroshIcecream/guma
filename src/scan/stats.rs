//! Counters, hardlink deduplication, and the global biggest-files list.

use std::collections::BinaryHeap;
use std::path::PathBuf;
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
}

impl TopFiles {
    pub fn new(cap: usize) -> TopFiles {
        TopFiles {
            cap,
            heap: Mutex::new(BinaryHeap::new()),
            threshold: AtomicU64::new(0),
        }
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
        // Only meaningful once full: until then nothing should be rejected.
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
    fn threshold_rejects_files_that_could_not_make_the_cut() {
        let top = TopFiles::new(2);
        top.offer(100, PathBuf::from("/big"));
        top.offer(200, PathBuf::from("/bigger"));

        assert!(!top.would_accept(50), "smaller than the smallest kept file");
        assert!(top.would_accept(150), "larger than the smallest kept file");
    }
}
