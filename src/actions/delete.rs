//! Guarded deletion.
//!
//! Deletion here is permanent. The Trash was tried and does not fit the job:
//! it sits on the same volume, so nothing is freed by moving something into it,
//! and reaching it on macOS costs either a Finder Automation prompt or the
//! "Put Back" entry that was the only reason to want it.
//!
//! What stands between a keypress and a lost file instead:
//!
//! 1. A denylist hard-refuses paths that macOS needs to boot, and a second list
//!    refuses the container directories — `/Users`, `/Library`, `/opt` — that a
//!    retargeting bug would otherwise reach.
//! 2. Paths are resolved before judgement, so `..` and a symlinked ancestor
//!    cannot be used to walk into a protected location.
//! 3. The caller must have collected a typed confirmation, enforced by the UI.
//!
//! Only the first two live here. The third is [`crate::ui::app::Confirm`].

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Prefixes that must never be deleted, checked after path normalisation.
///
/// Apple's own applications live under `/System/Applications` on current
/// macOS, so protecting `/System` covers them. Third-party apps in
/// `/Applications` are deliberately left deletable — removing those is a
/// legitimate thing to want.
const PROTECTED: &[&str] = &[
    "/System",
    "/bin",
    "/sbin",
    "/usr",
    "/Library/Apple",
    "/private/var/db",
];

/// Carved out of the `/usr` block: everything a user installs lives here.
const EXEMPT: &[&str] = &["/usr/local"];

/// Directories that are never deleted as a whole.
///
/// Their contents are fair game — removing one application, one Homebrew
/// formula, one user's cache is ordinary work. Removing the directory that
/// holds all of them is not, and a bug that retargets a deletion should hit
/// this wall rather than the filesystem.
const NEVER_WHOLE: &[&str] = &[
    "/",
    "/System/Volumes/Data",
    "/private",
    "/private/var",
    "/Users",
    "/Applications",
    "/Library",
    "/opt",
    "/usr/local",
];

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The path lies inside a protected system location.
    Protected(&'static str),
    /// A directory that is only ever emptied, never removed.
    NeverWhole,
    /// The path could not be resolved, so it could not be judged safe.
    Unresolvable(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Protected(prefix) => {
                write!(f, "refusing: protected system location ({prefix})")
            }
            Refusal::NeverWhole => {
                write!(f, "refusing: this directory is never deleted as a whole")
            }
            Refusal::Unresolvable(why) => write!(f, "refusing: cannot resolve path ({why})"),
        }
    }
}

/// Resolve a path without following a trailing symlink.
///
/// The parent is canonicalised so that `..` and symlinked ancestors cannot be
/// used to reach a protected location, while the final component is left alone
/// so that deleting a symlink removes the link and not its target.
pub fn resolve(path: &Path) -> Result<PathBuf, Refusal> {
    if path.components().next_back() == Some(Component::RootDir) || path.parent().is_none() {
        return Ok(PathBuf::from("/"));
    }
    let parent = path.parent().unwrap_or(Path::new("/"));
    let name = path.file_name();
    let canonical_parent = parent
        .canonicalize()
        .map_err(|e| Refusal::Unresolvable(e.to_string()))?;
    let resolved = match name {
        Some(name) => canonical_parent.join(name),
        None => canonical_parent,
    };
    // A scan rooted at the data volume yields paths starting with /System,
    // which the denylist below would otherwise read as the sealed system volume
    // and refuse — the user's whole home directory included.
    Ok(crate::fs::paths::strip_data_volume(resolved))
}

/// Decide whether `path` may be deleted. Returns the resolved path on success.
pub fn check_deletable(path: &Path) -> Result<PathBuf, Refusal> {
    let resolved = resolve(path)?;

    if NEVER_WHOLE.iter().any(|root| resolved == Path::new(root)) {
        return Err(Refusal::NeverWhole);
    }
    if let Some(home) = std::env::var_os("HOME")
        && resolved == Path::new(&home)
    {
        return Err(Refusal::NeverWhole);
    }

    // The carve-out is checked first so that `/usr/local` survives the `/usr`
    // rule rather than depending on the order of the denylist.
    let exempt = EXEMPT.iter().any(|e| resolved.starts_with(e));
    if !exempt && let Some(prefix) = PROTECTED.iter().find(|p| resolved.starts_with(p)) {
        return Err(Refusal::Protected(prefix));
    }

    Ok(resolved)
}

/// Delete `path` for good, after checking it against the denylist.
///
/// Not the Trash, for two reasons. `~/.Trash` is on the same volume, so moving
/// something there frees nothing — a tool whose whole job is to hand disk space
/// back cannot report bytes it has only relocated. And the macOS Trash is
/// reached either through an `osascript` call to the Finder, which needs
/// Automation permission and blocks on a system dialog, or through
/// `NSFileManager`, which loses "Put Back" anyway. What is left is honest
/// removal, guarded by the denylist above and by a typed confirmation.
///
/// Directories go recursively; a symlink is unlinked rather than followed, so
/// deleting a link never reaches what it points at.
pub fn delete_permanently(path: &Path) -> Result<PathBuf, String> {
    let resolved = check_deletable(path).map_err(|refusal| refusal.to_string())?;

    // symlink_metadata, not metadata: a symlink to a directory must be removed
    // as a link. `remove_dir_all` on one would refuse, and following it would
    // delete a tree the user never pointed at.
    let about = std::fs::symlink_metadata(&resolved)
        .map_err(|why| format!("could not read {}: {why}", display_of(&resolved)))?;

    let outcome = if about.is_dir() {
        std::fs::remove_dir_all(&resolved)
    } else {
        std::fs::remove_file(&resolved)
    };
    outcome.map_err(|why| format!("could not delete {}: {why}", display_of(&resolved)))?;
    Ok(resolved)
}

/// The last component, which is what a one-line error has room for.
fn display_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_every_protected_system_location() {
        for path in [
            "/System/Library/CoreServices",
            "/bin/ls",
            "/sbin/mount",
            "/usr/bin/env",
            "/usr/lib/dyld",
            "/Library/Apple/System",
        ] {
            let result = check_deletable(Path::new(path));
            assert!(
                matches!(result, Err(Refusal::Protected(_))),
                "{path} should be protected, got {result:?}"
            );
        }
    }

    #[test]
    fn permits_user_installed_software_under_usr_local() {
        let result = check_deletable(Path::new("/usr/local/Cellar"));
        assert!(
            !matches!(result, Err(Refusal::Protected(_))),
            "/usr/local is the documented carve-out from /usr, got {result:?}"
        );
    }

    #[test]
    fn refuses_volume_roots() {
        for path in ["/", "/System/Volumes/Data"] {
            assert_eq!(
                check_deletable(Path::new(path)),
                Err(Refusal::NeverWhole),
                "{path} must be refused"
            );
        }
    }

    #[test]
    fn wholesale_deletion_of_a_top_level_tree_is_refused() {
        // Individual things inside these are fair game; the directories
        // themselves never are. A bug that retargets a deletion should hit this
        // wall rather than the filesystem.
        for path in ["/Users", "/Applications", "/Library", "/opt", "/usr/local"] {
            assert_eq!(
                check_deletable(Path::new(path)),
                Err(Refusal::NeverWhole),
                "{path} must never be deletable as a whole"
            );
        }
    }

    #[test]
    fn things_inside_those_trees_are_still_deletable() {
        assert!(
            !matches!(
                check_deletable(Path::new("/opt/homebrew")),
                Err(Refusal::NeverWhole)
            ),
            "the rule is about the directory itself, not its contents"
        );
    }

    #[test]
    fn the_usr_local_carve_out_cannot_be_used_as_a_tunnel_into_usr() {
        // A literal prefix test would see `/usr/local/...`, decide the path is
        // exempt, and wave through a deletion of `/usr/bin/ls`.
        let escape = Path::new("/usr/local/../bin/ls");

        let result = check_deletable(escape);

        assert!(
            matches!(result, Err(Refusal::Protected("/usr"))),
            "`..` must not be a way around the denylist, got {result:?}"
        );
    }

    #[test]
    fn refuses_a_path_whose_parent_does_not_exist_rather_than_guessing() {
        let dir = tempfile::tempdir().unwrap();
        let nowhere = dir.path().join("no/such/parent/file");

        let result = check_deletable(&nowhere);

        assert!(
            matches!(result, Err(Refusal::Unresolvable(_))),
            "{result:?}"
        );
    }

    #[test]
    fn a_data_volume_path_is_not_mistaken_for_the_sealed_system_volume() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("build-output");
        std::fs::create_dir(&target).unwrap();
        let target = target.canonicalize().unwrap();

        // The scanner roots at /System/Volumes/Data, so every path it hands us
        // starts with /System even though these are ordinary user files
        // reached through a firmlink.
        let via_data_volume =
            PathBuf::from("/System/Volumes/Data").join(target.strip_prefix("/").unwrap());

        let resolved = check_deletable(&via_data_volume)
            .expect("an ordinary directory must not be refused as a system location");

        assert_eq!(
            resolved, target,
            "the firmlink prefix should be normalised away"
        );
    }

    #[test]
    fn firmlinked_system_directories_stay_protected_through_the_data_mount() {
        // /System/Volumes/Data/System/Library/Caches is data-volume storage
        // firmlinked into the sealed volume's namespace. Normalising the prefix
        // must not turn it into something deletable.
        let result = check_deletable(Path::new("/System/Volumes/Data/System/Library/Caches"));

        assert!(
            matches!(result, Err(Refusal::Protected("/System"))),
            "{result:?}"
        );
    }

    #[test]
    fn the_data_volume_mount_itself_is_a_volume_root() {
        assert_eq!(
            check_deletable(Path::new("/System/Volumes/Data")),
            Err(Refusal::NeverWhole)
        );
    }

    #[test]
    fn permits_an_ordinary_cache_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("some-cache");
        std::fs::create_dir(&target).unwrap();

        assert!(check_deletable(&target).is_ok());
    }

    #[test]
    fn deleting_removes_the_item_from_its_original_location() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("expendable.txt");
        std::fs::write(&victim, b"delete me").unwrap();

        delete_permanently(&victim).expect("deleting an ordinary temp file should succeed");

        assert!(
            !victim.exists(),
            "the file should no longer be at its original path"
        );
    }

    #[test]
    fn deleting_through_a_data_volume_path_removes_the_real_file() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("expendable.txt");
        std::fs::write(&victim, b"delete me").unwrap();
        let canonical = victim.canonicalize().unwrap();

        let via_data_volume =
            PathBuf::from("/System/Volumes/Data").join(canonical.strip_prefix("/").unwrap());

        delete_permanently(&via_data_volume).expect("the normalised path must still name the file");

        assert!(!canonical.exists());
    }

    #[test]
    fn deleting_a_protected_path_fails_without_touching_it() {
        let result = delete_permanently(Path::new("/usr/bin/env"));

        assert!(result.is_err());
        assert!(
            Path::new("/usr/bin/env").exists(),
            "the guard must run before any filesystem action"
        );
    }

    #[test]
    fn a_directory_goes_with_everything_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        std::fs::write(target.join("debug/deps/lib.rlib"), vec![b'x'; 4096]).unwrap();

        delete_permanently(&target).expect("build output is exactly what this is for");

        assert!(!target.exists(), "the whole tree, not just the empty parts");
    }

    #[test]
    fn a_symlink_is_unlinked_without_reaching_what_it_points_at() {
        // The one case where recursion would be a disaster: the tool must never
        // delete a tree the user did not point at.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("keep.txt"), b"keep me").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        delete_permanently(&link).expect("a symlink is deletable");

        assert!(!link.exists(), "the link is gone");
        assert!(real.join("keep.txt").exists(), "its target is untouched");
    }

    #[test]
    fn a_missing_path_is_reported_rather_than_claimed_as_deleted() {
        let dir = tempfile::tempdir().unwrap();

        let result = delete_permanently(&dir.path().join("never-existed"));

        assert!(result.is_err(), "got {result:?}");
    }
}
