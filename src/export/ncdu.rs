//! Export a scan in ncdu's JSON format.
//!
//! Deliberately somebody else's format rather than one of our own. ncdu's
//! export is already understood by ncdu itself, by `ncdu-export` viewers and by
//! anything that has learnt to read it, so emitting it gets a browsable
//! artefact, a diffable file and a second opinion on the numbers for the cost of
//! a serialiser. A bespoke schema would have got none of that.
//!
//! The shape is `[majorver, minorver, metadata, tree]`, where a directory is an
//! array whose first element describes the directory itself and whose remaining
//! elements are its children — objects for files, nested arrays for
//! subdirectories.
//!
//! **On the two size fields.** ncdu distinguishes `asize`, the apparent length,
//! from `dsize`, the blocks actually occupied. guma only ever asks the
//! filesystem for the second — `ATTR_FILE_ALLOCSIZE`, which is the entire point
//! of preferring it to `du` — so both fields carry the allocated figure here.
//! For everything except sparse files they are equal anyway; for a sparse file
//! ncdu will show its real footprint under both headings rather than the
//! apparent length guma never read.

use std::io::{self, Write};

use crate::fs::attrlist::EntryKind;
use crate::scan::arena::NodeId;
use crate::scan::engine::ScanState;

/// Format version this writer emits.
const MAJOR: u32 = 1;
const MINOR: u32 = 2;

/// Write `state` to `out` as an ncdu export.
///
/// No size filtering: a tree with holes in it would report totals that do not
/// add up, and every consumer of this format computes its own subtotals from
/// what is present. A whole-volume export is correspondingly large.
pub fn write<W: Write>(state: &ScanState, out: &mut W, taken: i64) -> io::Result<()> {
    let root = state.arena.get(state.root);
    write!(
        out,
        "[{MAJOR},{MINOR},{{\"progname\":\"guma\",\"progver\":\"{}\",\"timestamp\":{taken}}},",
        env!("CARGO_PKG_VERSION")
    )?;

    let mut line = String::with_capacity(256);
    write!(out, "[")?;
    entry(state, state.root, &mut line);
    out.write_all(line.as_bytes())?;

    // An explicit stack rather than recursion: depth is bounded in practice but
    // nothing in the format says it has to be, and a stack overflow midway
    // through writing a file is a bad way to find out.
    let mut stack: Vec<Frame<'_>> = vec![Frame::over(root.children())];
    while let Some(frame) = stack.last_mut() {
        let Some(id) = frame.next() else {
            stack.pop();
            write!(out, "]")?;
            continue;
        };
        let node = state.arena.get(id);
        // Deleted this session: its bytes are already off every total above it,
        // so leaving it in would contradict them.
        if node.is_detached() {
            continue;
        }
        out.write_all(b",")?;
        entry(state, id, &mut line);
        if node.kind == EntryKind::Dir {
            out.write_all(b"[")?;
            out.write_all(line.as_bytes())?;
            stack.push(Frame::over(node.children()));
        } else {
            out.write_all(line.as_bytes())?;
        }
    }

    out.write_all(b"]")?;
    out.flush()
}

/// One directory's remaining children.
struct Frame<'a> {
    children: &'a [NodeId],
    next: usize,
}

impl<'a> Frame<'a> {
    fn over(children: &'a [NodeId]) -> Frame<'a> {
        Frame { children, next: 0 }
    }

    fn next(&mut self) -> Option<NodeId> {
        let id = *self.children.get(self.next)?;
        self.next += 1;
        Some(id)
    }
}

/// Render one node's JSON object into `line`, replacing what was there.
fn entry(state: &ScanState, id: NodeId, line: &mut String) {
    let node = state.arena.get(id);
    line.clear();
    line.push_str("{\"name\":\"");
    // The root's stored name is its whole path, which is exactly what ncdu
    // wants at the top of a tree.
    escape(&node.name, line);
    line.push('"');

    // Directories report only what they hold themselves — zero — because ncdu
    // sums the children it is given. Handing it the subtree total would count
    // every descendant twice.
    let own = if node.kind == EntryKind::Dir {
        0
    } else {
        node.own_bytes
    };
    if own > 0 {
        line.push_str(",\"asize\":");
        line.push_str(&own.to_string());
        line.push_str(",\"dsize\":");
        line.push_str(&own.to_string());
    }
    if node.flags.hardlink {
        line.push_str(",\"hlnkc\":true");
    }
    if node.is_denied() {
        line.push_str(",\"read_error\":true");
    }
    if !matches!(node.kind, EntryKind::Dir | EntryKind::File) {
        line.push_str(",\"notreg\":true");
    }
    line.push('}');
}

/// Escape `text` as a JSON string body.
fn escape(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            // Everything below a space has to be escaped, and only a handful
            // have short forms.
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::engine::scan_blocking;

    fn export_of(root: &std::path::Path) -> String {
        let state = scan_blocking(root, 2).unwrap();
        let mut out = Vec::new();
        write(&state, &mut out, 1_700_000_000).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn escapes_the_characters_json_cannot_carry_literally() {
        let mut out = String::new();
        escape("a\"b\\c\nd\te\u{1}f", &mut out);
        assert_eq!(out, "a\\\"b\\\\c\\nd\\te\\u0001f");
    }

    #[test]
    fn a_name_needing_no_escaping_is_left_alone() {
        let mut out = String::new();
        escape("Application Support", &mut out);
        assert_eq!(out, "Application Support");
    }

    #[test]
    fn the_export_opens_with_the_format_header_and_our_version() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0u8; 4096]).unwrap();

        let json = export_of(&dir.path().canonicalize().unwrap());

        assert!(json.starts_with("[1,2,{\"progname\":\"guma\","), "{json}");
        assert!(
            json.contains(&format!("\"progver\":\"{}\"", env!("CARGO_PKG_VERSION"))),
            "{json}"
        );
        assert!(json.contains("\"timestamp\":1700000000"), "{json}");
    }

    #[test]
    fn a_directory_becomes_an_array_led_by_its_own_record() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("inner")).unwrap();
        std::fs::write(dir.path().join("inner/leaf.bin"), vec![0u8; 4096]).unwrap();

        let json = export_of(&dir.path().canonicalize().unwrap());

        assert!(
            json.contains("[{\"name\":\"inner\"},{\"name\":\"leaf.bin\""),
            "a subdirectory is an array whose head describes it: {json}"
        );
    }

    #[test]
    fn a_directory_carries_no_size_of_its_own() {
        // ncdu adds up the children it is handed. A directory that also reported
        // its subtree total would double every byte beneath it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("inner")).unwrap();
        std::fs::write(dir.path().join("inner/leaf.bin"), vec![0u8; 4096]).unwrap();

        let json = export_of(&dir.path().canonicalize().unwrap());

        assert!(
            json.contains("{\"name\":\"inner\"},"),
            "no asize or dsize on the directory: {json}"
        );
    }

    #[test]
    fn a_file_reports_the_blocks_it_occupies_under_both_size_fields() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0u8; 4096]).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let allocated = std::fs::symlink_metadata(root.join("a.bin"))
            .map(|meta| std::os::unix::fs::MetadataExt::blocks(&meta) * 512)
            .unwrap();

        let json = export_of(&root);

        assert!(
            json.contains(&format!("\"asize\":{allocated},\"dsize\":{allocated}")),
            "expected {allocated} bytes: {json}"
        );
    }

    #[test]
    fn a_symlink_is_flagged_as_not_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.bin"), vec![0u8; 4096]).unwrap();
        std::os::unix::fs::symlink("real.bin", dir.path().join("link")).unwrap();

        let json = export_of(&dir.path().canonicalize().unwrap());

        let line = json
            .split("{\"name\":\"link\"")
            .nth(1)
            .unwrap_or_default()
            .split('}')
            .next()
            .unwrap_or_default();
        assert!(line.contains("\"notreg\":true"), "{json}");
    }

    #[test]
    fn brackets_balance_over_a_tree_with_depth_and_breadth() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..4 {
            let nested = dir.path().join(format!("d{i}/deeper/deepest"));
            std::fs::create_dir_all(&nested).unwrap();
            std::fs::write(nested.join("leaf.bin"), vec![0u8; 512]).unwrap();
            std::fs::write(dir.path().join(format!("d{i}/top.bin")), vec![0u8; 512]).unwrap();
        }

        let json = export_of(&dir.path().canonicalize().unwrap());

        let opens = json.matches('[').count();
        let closes = json.matches(']').count();
        assert_eq!(opens, closes, "unbalanced brackets: {json}");
        // 4 directory levels x 4 branches, plus the root array and the outer
        // document array.
        assert_eq!(opens, 4 * 3 + 1 + 1);
    }

    #[test]
    fn a_deleted_subtree_is_left_out_so_the_totals_still_add_up() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("gone")).unwrap();
        std::fs::write(dir.path().join("gone/leaf.bin"), vec![0u8; 4096]).unwrap();
        std::fs::write(dir.path().join("kept.bin"), vec![0u8; 4096]).unwrap();
        let root = dir.path().canonicalize().unwrap();

        let state = scan_blocking(&root, 2).unwrap();
        let doomed = state.child_named(state.root, "gone").unwrap();
        state.arena.detach(doomed);

        let mut out = Vec::new();
        write(&state, &mut out, 0).unwrap();
        let json = String::from_utf8(out).unwrap();

        assert!(!json.contains("gone"), "{json}");
        assert!(json.contains("kept.bin"), "{json}");
    }
}
