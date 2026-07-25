//! Fixture tree used by the scanner tests.
//!
//! The tree deliberately contains every trap the scanner must survive at once:
//! a sparse file, a hardlink pair, a symlink pointing at a large directory, a
//! symlink loop, and a directory whose permissions have been removed.
//!
//! Expected sizes are measured independently through `std::fs` metadata
//! (`st_blocks * 512`), which is a different code path from `getattrlistbulk`.
//! A bug in the decoder therefore cannot make the oracle agree with it.

#![cfg(test)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

pub struct Fixture {
    dir: tempfile::TempDir,
    /// The scanner canonicalises its root, so `/var/...` becomes
    /// `/private/var/...`. Tests must compare against the same form.
    canonical: PathBuf,
}

/// A sparse file this large must never be counted at its apparent size.
pub const SPARSE_APPARENT_LEN: u64 = 1 << 30; // 1 GiB

impl Fixture {
    /// ```text
    /// root/
    ///   a.txt                100000 bytes, the largest real file in the tree
    ///   link_to_sub -> sub   symlink, must not be followed
    ///   loop_link -> loop_link  symlink loop, must not hang
    ///   locked/              mode 000, contents unreadable
    ///     hidden.bin         8192 bytes, must NOT be counted
    ///   sub/
    ///     sparse.bin         1 GiB apparent, ~0 allocated
    ///     c.txt              1000 bytes
    ///     hard1.txt          2000 bytes
    ///     hard2.txt          hardlink to hard1.txt, must count once
    /// ```
    pub fn build() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(root.join("a.txt"), vec![b'a'; 100_000]).unwrap();

        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();

        let sparse = fs::File::create(sub.join("sparse.bin")).unwrap();
        sparse.set_len(SPARSE_APPARENT_LEN).unwrap();
        drop(sparse);

        fs::write(sub.join("c.txt"), vec![b'c'; 1000]).unwrap();
        fs::write(sub.join("hard1.txt"), vec![b'h'; 2000]).unwrap();
        fs::hard_link(sub.join("hard1.txt"), sub.join("hard2.txt")).unwrap();

        symlink("sub", root.join("link_to_sub")).unwrap();
        symlink("loop_link", root.join("loop_link")).unwrap();

        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("hidden.bin"), vec![b'x'; 8192]).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let canonical = root.canonicalize().unwrap();
        Fixture { dir, canonical }
    }

    pub fn root(&self) -> &Path {
        &self.canonical
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.canonical.join(rel)
    }

    /// Allocated bytes for one path, measured without following symlinks.
    pub fn allocated(&self, rel: &str) -> u64 {
        fs::symlink_metadata(self.path(rel)).unwrap().blocks() * 512
    }

    /// The only correct answer for a scan rooted at [`Fixture::root`].
    ///
    /// Directories contribute nothing (they have no file allocation), the
    /// hardlink is counted once, the symlink targets are not followed, and the
    /// unreadable directory's contents are excluded.
    pub fn expected_total_bytes(&self) -> u64 {
        ["a.txt", "sub/sparse.bin", "sub/c.txt", "sub/hard1.txt"]
            .iter()
            .map(|rel| self.allocated(rel))
            .sum::<u64>()
            + self.allocated("link_to_sub")
            + self.allocated("loop_link")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Restore permissions so the TempDir can clean itself up.
        let _ = fs::set_permissions(
            self.dir.path().join("locked"),
            fs::Permissions::from_mode(0o755),
        );
    }
}

/// Tests that assert on permission denial are meaningless as root.
pub fn running_as_root() -> bool {
    // SAFETY: `geteuid` is always safe; it reads process state and cannot fail.
    unsafe { libc::geteuid() == 0 }
}
