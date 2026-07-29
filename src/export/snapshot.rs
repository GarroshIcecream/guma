//! Saved scans, and the difference between two of them.
//!
//! "What is big" is the question guma answers on its own. "What *got* big" is
//! usually the one actually being asked — a disk that was fine last month is
//! not fine now, and the thing that changed is a far shorter list than the
//! thing that is large. A whole-volume walk takes seconds, so the only missing
//! piece is somewhere to put the previous answer.
//!
//! Directories only, and only those at or above a floor. A file that grew makes
//! its directory grow, so directory granularity still surfaces it while keeping
//! a home-directory snapshot to a few hundred kilobytes instead of tens of
//! megabytes. The floor is recorded in the file so a diff can refuse to compare
//! two snapshots that were not measuring the same thing.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;

use crate::fs::attrlist::EntryKind;
use crate::scan::arena::NodeId;
use crate::scan::engine::ScanState;

/// Smallest directory worth recording, unless told otherwise.
pub const DEFAULT_FLOOR: u64 = 1_000_000;

/// File format version, so a future change can be rejected rather than
/// misparsed.
const FORMAT: u32 = 1;

/// One scan, reduced to what a later comparison needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub root: PathBuf,
    /// Unix seconds when the scan was taken.
    pub taken: i64,
    pub floor: u64,
    /// Directory path relative to the root, against its cumulative bytes.
    pub sizes: BTreeMap<String, u64>,
}

impl Snapshot {
    /// Reduce a finished scan to a snapshot.
    pub fn capture(state: &ScanState, floor: u64, taken: i64) -> Snapshot {
        let mut sizes = BTreeMap::new();
        let mut stack = vec![(state.root, String::new())];

        while let Some((id, path)) = stack.pop() {
            let node = state.arena.get(id);
            if node.is_detached() {
                continue;
            }
            for child in node.children() {
                let child_node = state.arena.get(*child);
                if child_node.kind != EntryKind::Dir || child_node.is_detached() {
                    continue;
                }
                if child_node.total() < floor {
                    continue;
                }
                let mut child_path = path.clone();
                if !child_path.is_empty() {
                    child_path.push('/');
                }
                child_path.push_str(&child_node.name);
                sizes.insert(child_path.clone(), child_node.total());
                stack.push((*child, child_path));
            }
        }

        Snapshot {
            root: state.root_path.clone(),
            taken,
            floor,
            sizes,
        }
    }

    /// Write the snapshot as a header block followed by `bytes<TAB>path` lines.
    ///
    /// Tab-separated because a path may contain almost anything else, including
    /// spaces and commas, but never a tab-and-newline pair that would let a name
    /// forge a record.
    pub fn write<W: Write>(&self, out: &mut W) -> io::Result<()> {
        writeln!(out, "# guma snapshot {FORMAT}")?;
        writeln!(out, "# root\t{}", self.root.display())?;
        writeln!(out, "# taken\t{}", self.taken)?;
        writeln!(out, "# floor\t{}", self.floor)?;
        for (path, bytes) in &self.sizes {
            // A name containing a newline would otherwise split into two
            // records, one of which would not parse.
            if path.contains('\n') || path.contains('\t') {
                continue;
            }
            writeln!(out, "{bytes}\t{path}")?;
        }
        out.flush()
    }

    /// Read back what [`Snapshot::write`] produced.
    pub fn parse(text: &str) -> Result<Snapshot, String> {
        let mut root = PathBuf::new();
        let mut taken = 0i64;
        let mut floor = 0u64;
        let mut sizes = BTreeMap::new();
        let mut seen_header = false;

        for (number, line) in text.lines().enumerate() {
            let where_ = || format!("line {}", number + 1);
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("# guma snapshot ") {
                let version: u32 = rest
                    .trim()
                    .parse()
                    .map_err(|_| format!("{}: unreadable version {rest:?}", where_()))?;
                if version != FORMAT {
                    return Err(format!(
                        "snapshot format {version} was written by a different version of guma"
                    ));
                }
                seen_header = true;
                continue;
            }
            if let Some(rest) = line.strip_prefix("# ") {
                let (key, value) = rest
                    .split_once('\t')
                    .ok_or_else(|| format!("{}: header without a value", where_()))?;
                match key {
                    "root" => root = PathBuf::from(value),
                    "taken" => {
                        taken = value
                            .parse()
                            .map_err(|_| format!("{}: unreadable timestamp", where_()))?
                    }
                    "floor" => {
                        floor = value
                            .parse()
                            .map_err(|_| format!("{}: unreadable floor", where_()))?
                    }
                    // An unknown header from a future minor revision is not a
                    // reason to refuse a file whose records still parse.
                    _ => {}
                }
                continue;
            }
            let (bytes, path) = line
                .split_once('\t')
                .ok_or_else(|| format!("{}: expected 'bytes<TAB>path'", where_()))?;
            let bytes: u64 = bytes
                .parse()
                .map_err(|_| format!("{}: {bytes:?} is not a byte count", where_()))?;
            sizes.insert(path.to_string(), bytes);
        }

        if !seen_header {
            return Err("not a guma snapshot (no header)".to_string());
        }
        Ok(Snapshot {
            root,
            taken,
            floor,
            sizes,
        })
    }
}

/// How one directory differs between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub before: u64,
    pub after: u64,
}

impl Change {
    /// Growth, or shrinkage as a negative.
    pub fn delta(&self) -> i64 {
        self.after as i64 - self.before as i64
    }

    pub fn appeared(&self) -> bool {
        self.before == 0
    }

    pub fn vanished(&self) -> bool {
        self.after == 0
    }
}

/// Every directory whose size changed, biggest movement first.
///
/// Nested directories both report their own change, which is not
/// double-counting: a diff is read to find *where* the space went, and being
/// told both that `carvago` grew by 2 GB and that `carvago/guma/target` grew by
/// 2 GB is what identifies the culprit.
pub fn compare(before: &Snapshot, after: &Snapshot) -> Vec<Change> {
    let mut changes: Vec<Change> = before
        .sizes
        .keys()
        .chain(after.sizes.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter_map(|path| {
            let change = Change {
                path: path.clone(),
                before: before.sizes.get(path).copied().unwrap_or(0),
                after: after.sizes.get(path).copied().unwrap_or(0),
            };
            (change.delta() != 0).then_some(change)
        })
        .collect();

    // Biggest movement in either direction first; ties by path so the order is
    // stable between runs over an unchanged tree.
    changes.sort_by(|a, b| {
        b.delta()
            .abs()
            .cmp(&a.delta().abs())
            .then_with(|| a.path.cmp(&b.path))
    });
    changes
}

/// Why two snapshots cannot meaningfully be compared, if they cannot.
///
/// Returned rather than enforced so the caller can warn and carry on: a diff
/// against a different floor is still informative, it just cannot be trusted at
/// the small end.
pub fn mismatch(before: &Snapshot, after: &Snapshot) -> Option<String> {
    if before.root != after.root {
        return Some(format!(
            "snapshot is of {} but this scan is of {}",
            before.root.display(),
            after.root.display()
        ));
    }
    if before.floor != after.floor {
        return Some(format!(
            "snapshot recorded directories over {} but this scan used {}; \
             small changes will look like appearances",
            crate::ui::format::human_bytes(before.floor),
            crate::ui::format::human_bytes(after.floor)
        ));
    }
    None
}

/// Resolve a node to its path relative to the scan root, for tests and callers
/// that need to line a diff entry back up with the tree.
pub fn relative_path(state: &ScanState, id: NodeId) -> Option<String> {
    let full = state.path_of(id);
    let rest = full.strip_prefix(&state.root_path).ok()?;
    Some(rest.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::engine::scan_blocking;
    use std::path::Path;

    /// A tree with directories on both sides of the default floor.
    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big/inner");
        std::fs::create_dir_all(&big).unwrap();
        std::fs::write(big.join("bulk.bin"), vec![0u8; 2_000_000]).unwrap();

        let small = dir.path().join("small");
        std::fs::create_dir_all(&small).unwrap();
        std::fs::write(small.join("crumb.bin"), vec![0u8; 1_000]).unwrap();
        dir
    }

    fn snapshot_of(root: &Path, floor: u64) -> Snapshot {
        let state = scan_blocking(root, 2).unwrap();
        Snapshot::capture(&state, floor, 1_700_000_000)
    }

    fn of(pairs: &[(&str, u64)]) -> Snapshot {
        Snapshot {
            root: PathBuf::from("/root"),
            taken: 0,
            floor: DEFAULT_FLOOR,
            sizes: pairs
                .iter()
                .map(|(path, bytes)| (path.to_string(), *bytes))
                .collect(),
        }
    }

    #[test]
    fn records_directories_at_or_above_the_floor_and_skips_the_rest() {
        let dir = tree();
        let snapshot = snapshot_of(&dir.path().canonicalize().unwrap(), DEFAULT_FLOOR);

        let paths: Vec<&str> = snapshot.sizes.keys().map(String::as_str).collect();
        assert_eq!(paths, vec!["big", "big/inner"], "nested paths are relative");
        assert!(
            !snapshot.sizes.contains_key("small"),
            "a 1 KB directory is noise in a diff"
        );
    }

    #[test]
    fn records_only_directories_never_the_files_inside_them() {
        let dir = tree();
        let snapshot = snapshot_of(&dir.path().canonicalize().unwrap(), DEFAULT_FLOOR);

        assert!(
            snapshot.sizes.keys().all(|path| !path.ends_with(".bin")),
            "a file that grows shows up as its directory growing: {:?}",
            snapshot.sizes
        );
    }

    #[test]
    fn a_directory_carries_its_whole_subtree() {
        let dir = tree();
        let snapshot = snapshot_of(&dir.path().canonicalize().unwrap(), DEFAULT_FLOOR);

        assert!(snapshot.sizes["big"] >= 2_000_000);
        assert_eq!(
            snapshot.sizes["big"], snapshot.sizes["big/inner"],
            "everything under big lives in inner"
        );
    }

    #[test]
    fn a_lower_floor_takes_in_the_small_directories() {
        let dir = tree();
        let snapshot = snapshot_of(&dir.path().canonicalize().unwrap(), 1);

        assert!(snapshot.sizes.contains_key("small"));
    }

    #[test]
    fn a_snapshot_survives_a_round_trip_through_the_file_format() {
        let dir = tree();
        let root = dir.path().canonicalize().unwrap();
        let original = snapshot_of(&root, DEFAULT_FLOOR);

        let mut written = Vec::new();
        original.write(&mut written).unwrap();
        let parsed = Snapshot::parse(&String::from_utf8(written).unwrap()).unwrap();

        assert_eq!(parsed, original);
    }

    #[test]
    fn a_path_with_a_space_survives_the_tab_separated_format() {
        let dir = tempfile::tempdir().unwrap();
        let awkward = dir.path().join("Application Support/Some Vendor");
        std::fs::create_dir_all(&awkward).unwrap();
        std::fs::write(awkward.join("bulk.bin"), vec![0u8; 2_000_000]).unwrap();

        let original = snapshot_of(&dir.path().canonicalize().unwrap(), DEFAULT_FLOOR);
        let mut written = Vec::new();
        original.write(&mut written).unwrap();
        let parsed = Snapshot::parse(&String::from_utf8(written).unwrap()).unwrap();

        assert!(parsed.sizes.contains_key("Application Support/Some Vendor"));
        assert_eq!(parsed, original);
    }

    #[test]
    fn something_that_is_not_a_snapshot_is_refused_rather_than_read_as_empty() {
        assert!(Snapshot::parse("").is_err());
        assert!(Snapshot::parse("1234\tsome/path").is_err());
        let error = Snapshot::parse("# guma snapshot 99\n").unwrap_err();
        assert!(error.contains("different version"), "{error}");
    }

    #[test]
    fn a_truncated_record_names_the_line_it_could_not_read() {
        let error = Snapshot::parse("# guma snapshot 1\n# root\t/x\nnonsense\n").unwrap_err();
        assert!(error.contains("line 3"), "{error}");
    }

    #[test]
    fn a_diff_ranks_the_biggest_movement_first_in_either_direction() {
        let before = of(&[("a", 1_000), ("b", 9_000), ("c", 5_000)]);
        let after = of(&[("a", 4_000), ("b", 1_000), ("c", 5_000)]);

        let changes = compare(&before, &after);

        let summary: Vec<(&str, i64)> = changes
            .iter()
            .map(|change| (change.path.as_str(), change.delta()))
            .collect();
        assert_eq!(
            summary,
            vec![("b", -8_000), ("a", 3_000)],
            "c did not move and has no business in a diff"
        );
    }

    #[test]
    fn a_diff_distinguishes_appearing_and_vanishing_from_growing() {
        let before = of(&[("gone", 4_000), ("stayed", 1_000)]);
        let after = of(&[("stayed", 2_000), ("arrived", 8_000)]);

        let changes = compare(&before, &after);
        let find = |path: &str| {
            changes
                .iter()
                .find(|change| change.path == path)
                .unwrap_or_else(|| panic!("no change for {path}"))
        };

        assert!(find("arrived").appeared() && !find("arrived").vanished());
        assert!(find("gone").vanished() && !find("gone").appeared());
        let stayed = find("stayed");
        assert!(!stayed.appeared() && !stayed.vanished());
    }

    #[test]
    fn an_unchanged_tree_diffs_to_nothing() {
        let dir = tree();
        let root = dir.path().canonicalize().unwrap();

        let changes = compare(
            &snapshot_of(&root, DEFAULT_FLOOR),
            &snapshot_of(&root, DEFAULT_FLOOR),
        );

        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn a_file_appearing_shows_up_as_its_directory_growing() {
        let dir = tree();
        let root = dir.path().canonicalize().unwrap();
        let before = snapshot_of(&root, DEFAULT_FLOOR);

        std::fs::write(root.join("big/inner/more.bin"), vec![0u8; 3_000_000]).unwrap();
        let after = snapshot_of(&root, DEFAULT_FLOOR);

        let changes = compare(&before, &after);
        assert!(
            changes
                .iter()
                .any(|c| c.path == "big/inner" && c.delta() > 2_900_000),
            "{changes:?}"
        );
        assert!(
            changes.iter().any(|c| c.path == "big"),
            "the parent moved too, which is how you find your way down: {changes:?}"
        );
    }

    #[test]
    fn comparing_snapshots_of_different_roots_is_called_out() {
        let mut other = of(&[]);
        other.root = PathBuf::from("/somewhere/else");

        let complaint = mismatch(&other, &of(&[])).expect("should object");
        assert!(complaint.contains("/somewhere/else"), "{complaint}");
    }

    #[test]
    fn comparing_snapshots_taken_at_different_floors_is_called_out() {
        let mut coarse = of(&[]);
        coarse.floor = 1_000_000_000;

        let complaint = mismatch(&coarse, &of(&[])).expect("should object");
        assert!(complaint.contains("look like appearances"), "{complaint}");
    }

    #[test]
    fn matching_snapshots_raise_no_objection() {
        assert_eq!(mismatch(&of(&[("a", 1)]), &of(&[("a", 2)])), None);
    }

    #[test]
    fn a_deleted_directory_leaves_the_snapshot() {
        let dir = tree();
        let root = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&root, 2).unwrap();
        let doomed = state.child_named(state.root, "big").unwrap();
        state.arena.detach(doomed);

        let snapshot = Snapshot::capture(&state, DEFAULT_FLOOR, 0);

        assert!(snapshot.sizes.is_empty(), "{:?}", snapshot.sizes);
    }
}
