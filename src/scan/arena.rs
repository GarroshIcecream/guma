//! Append-only concurrent node arena.
//!
//! Nodes are addressed by `u32` index rather than pointer, so the tree needs no
//! `Rc`/`RefCell` and no lock over the shared graph. `boxcar::Vec` provides
//! lock-free `&self` push and indexing, and never moves an element once written,
//! so indices stay valid while other workers keep appending.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use crate::fs::attrlist::EntryKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodeFlags {
    /// Allocated far less than its apparent length.
    pub sparse: bool,
    /// Has more than one link; counted at its first occurrence only.
    pub hardlink: bool,
    /// Lives on a different device than the scan root; not descended into.
    pub other_device: bool,
}

/// One entry in the tree.
///
/// Eighty bytes, plus its name's allocation, plus — for a directory — a
/// `Box<[NodeId]>` holding its children. A full data volume comes to some 4.4
/// million entries, which is around 350 MB of nodes alone: affordable for a
/// tool that runs once and exits, but worth knowing before adding a field here,
/// because every byte of it is paid four million times over. Anything that can
/// be derived from the arena on demand belongs in the caller, not in here.
#[derive(Debug)]
pub struct Node {
    pub name: Box<str>,
    pub parent: Option<NodeId>,
    pub kind: EntryKind,
    /// This node's own allocated bytes, excluding descendants.
    pub own_bytes: u64,
    /// This node's bytes plus every descendant discovered so far. Grows during
    /// the scan and is exact once the scan completes.
    pub total_bytes: AtomicU64,
    /// The most recent modification anywhere in this subtree, as Unix seconds.
    ///
    /// A directory is only as stale as its liveliest descendant: a build tree
    /// whose top-level folder was last touched in 2019 is not dead if something
    /// inside it was written this morning.
    pub newest: AtomicI64,
    pub flags: NodeFlags,
    /// A directory we could not read. Unlike the other flags this is only
    /// discovered when a worker tries to open the directory, long after the
    /// node was created, so it needs interior mutability.
    pub denied: AtomicBool,
    /// Already discounted from its ancestors by [`Arena::detach`].
    pub detached: AtomicBool,
    /// Set exactly once, by the single worker that enumerated this directory.
    pub children: OnceLock<Box<[NodeId]>>,
}

impl Node {
    pub fn total(&self) -> u64 {
        self.total_bytes.load(Ordering::Relaxed)
    }

    pub fn modified(&self) -> i64 {
        self.newest.load(Ordering::Relaxed)
    }

    pub fn is_denied(&self) -> bool {
        self.denied.load(Ordering::Relaxed)
    }

    pub fn is_detached(&self) -> bool {
        self.detached.load(Ordering::Relaxed)
    }

    pub fn children(&self) -> &[NodeId] {
        self.children.get().map(|c| &c[..]).unwrap_or(&[])
    }
}

#[derive(Default)]
pub struct Arena {
    nodes: boxcar::Vec<Node>,
}

impl Arena {
    pub fn new() -> Arena {
        Arena::default()
    }

    pub fn len(&self) -> usize {
        self.nodes.count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn push(&self, node: Node) -> NodeId {
        NodeId(self.nodes.push(node) as u32)
    }

    pub fn get(&self, id: NodeId) -> &Node {
        &self.nodes[id.0 as usize]
    }

    /// Record that something in `from`'s subtree was modified at `when`.
    ///
    /// Called once per directory with the newest time among its entries, for
    /// the same reason the byte rollup is batched.
    pub fn bump_newest(&self, from: NodeId, when: i64) {
        if when <= 0 {
            return;
        }
        let mut cursor = Some(from);
        while let Some(id) = cursor {
            let node = self.get(id);
            // Once an ancestor already knows about something newer, everything
            // above it does too, so the walk can stop.
            if node.newest.fetch_max(when, Ordering::AcqRel) >= when {
                return;
            }
            cursor = node.parent;
        }
    }

    /// Discount a deleted subtree from every ancestor's running total.
    ///
    /// Returns the bytes removed. The node itself keeps its total: callers hide
    /// it rather than mutate it, so the figure stays available for the status
    /// line and for an undo that puts the file back.
    pub fn detach(&self, node: NodeId) -> u64 {
        let target = self.get(node);
        // Claiming the flag first makes a second call a no-op, so a repeated
        // key press cannot discount the same bytes twice.
        if target.detached.swap(true, Ordering::AcqRel) {
            return 0;
        }
        let bytes = target.total();
        if bytes == 0 {
            return 0;
        }

        let mut cursor = target.parent;
        while let Some(id) = cursor {
            let ancestor = self.get(id);
            // Saturating, because a scan still in flight can be adding to these
            // totals concurrently and a wrap would be catastrophic on display.
            let _ =
                ancestor
                    .total_bytes
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |total| {
                        Some(total.saturating_sub(bytes))
                    });
            cursor = ancestor.parent;
        }
        bytes
    }

    /// Add `bytes` to `from` and to every one of its ancestors.
    ///
    /// Workers call this once per directory with that directory's summed file
    /// bytes, rather than once per file, so the cost is `depth * directories`
    /// instead of `depth * files`.
    pub fn add_to_ancestors(&self, from: NodeId, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut cursor = Some(from);
        while let Some(id) = cursor {
            let node = self.get(id);
            node.total_bytes.fetch_add(bytes, Ordering::Relaxed);
            cursor = node.parent;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, parent: Option<NodeId>) -> Node {
        Node {
            name: name.into(),
            parent,
            kind: EntryKind::Dir,
            own_bytes: 0,
            total_bytes: AtomicU64::new(0),
            newest: AtomicI64::new(0),
            flags: NodeFlags::default(),
            denied: AtomicBool::new(false),
            detached: AtomicBool::new(false),
            children: OnceLock::new(),
        }
    }

    #[test]
    fn rolls_bytes_into_every_ancestor() {
        let arena = Arena::new();
        let root = arena.push(node("root", None));
        let mid = arena.push(node("mid", Some(root)));
        let leaf = arena.push(node("leaf", Some(mid)));

        arena.add_to_ancestors(leaf, 700);

        assert_eq!(arena.get(leaf).total(), 700);
        assert_eq!(arena.get(mid).total(), 700);
        assert_eq!(arena.get(root).total(), 700);
    }

    #[test]
    fn sibling_contributions_accumulate_rather_than_overwrite() {
        let arena = Arena::new();
        let root = arena.push(node("root", None));
        let left = arena.push(node("left", Some(root)));
        let right = arena.push(node("right", Some(root)));

        arena.add_to_ancestors(left, 300);
        arena.add_to_ancestors(right, 400);

        assert_eq!(arena.get(left).total(), 300);
        assert_eq!(arena.get(right).total(), 400);
        assert_eq!(arena.get(root).total(), 700);
    }

    #[test]
    fn a_directory_is_as_recent_as_its_liveliest_descendant() {
        let arena = Arena::new();
        let root = arena.push(node("root", None));
        let old = arena.push(node("old", Some(root)));
        let fresh = arena.push(node("fresh", Some(root)));

        arena.bump_newest(old, 1_000);
        arena.bump_newest(fresh, 9_000);

        assert_eq!(arena.get(old).modified(), 1_000);
        assert_eq!(arena.get(fresh).modified(), 9_000);
        assert_eq!(arena.get(root).modified(), 9_000, "the newest wins");
    }

    #[test]
    fn an_older_sighting_never_ages_a_directory_backwards() {
        let arena = Arena::new();
        let root = arena.push(node("root", None));
        let leaf = arena.push(node("leaf", Some(root)));

        arena.bump_newest(leaf, 9_000);
        arena.bump_newest(leaf, 1_000);

        assert_eq!(arena.get(root).modified(), 9_000);
    }

    #[test]
    fn an_unknown_time_is_ignored_rather_than_treated_as_1970() {
        let arena = Arena::new();
        let root = arena.push(node("root", None));
        arena.bump_newest(root, 5_000);

        arena.bump_newest(root, 0);

        assert_eq!(arena.get(root).modified(), 5_000);
    }

    #[test]
    fn detaching_a_node_discounts_it_from_every_ancestor() {
        let arena = Arena::new();
        let root = arena.push(node("root", None));
        let mid = arena.push(node("mid", Some(root)));
        let leaf = arena.push(node("leaf", Some(mid)));
        let sibling = arena.push(node("sibling", Some(root)));
        arena.add_to_ancestors(leaf, 700);
        arena.add_to_ancestors(sibling, 300);

        let freed = arena.detach(leaf);

        assert_eq!(freed, 700);
        assert_eq!(arena.get(mid).total(), 0);
        assert_eq!(arena.get(root).total(), 300, "the sibling still counts");
        assert_eq!(
            arena.get(leaf).total(),
            700,
            "the node keeps its own figure for the status line"
        );
    }

    #[test]
    fn detaching_the_same_node_twice_does_not_double_discount() {
        let arena = Arena::new();
        let root = arena.push(node("root", None));
        let leaf = arena.push(node("leaf", Some(root)));
        arena.add_to_ancestors(leaf, 500);

        arena.detach(leaf);
        let second = arena.detach(leaf);

        assert_eq!(second, 0, "already gone");
        assert_eq!(arena.get(root).total(), 0, "not driven negative");
    }

    #[test]
    fn concurrent_rollups_from_many_threads_converge_to_the_exact_total() {
        let arena = Arena::new();
        let root = arena.push(node("root", None));
        let leaves: Vec<NodeId> = (0..64)
            .map(|i| arena.push(node(&format!("leaf{i}"), Some(root))))
            .collect();

        std::thread::scope(|s| {
            for leaf in &leaves {
                s.spawn(|| {
                    for _ in 0..1000 {
                        arena.add_to_ancestors(*leaf, 1);
                    }
                });
            }
        });

        assert_eq!(arena.get(root).total(), 64 * 1000);
        for leaf in &leaves {
            assert_eq!(arena.get(*leaf).total(), 1000);
        }
    }
}
