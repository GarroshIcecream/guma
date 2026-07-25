//! Guarded deletion.
//!
//! Three independent guards stand between a keypress and a lost file:
//!
//! 1. Nothing is ever `unlink`ed — items go to the Trash and stay recoverable.
//! 2. A denylist hard-refuses paths that macOS needs to boot.
//! 3. The caller must have collected a typed confirmation (enforced by the UI).
//!
//! Only the first two live here. The third is [`crate::ui::confirm`].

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
/// this wall rather than the Trash.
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

/// Decide whether `path` may be trashed. Returns the resolved path on success.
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

/// Move `path` to the Trash after checking it against the denylist.
///
/// Deliberately routed through `NSFileManager` rather than `unlink`, so a
/// mistake is one Finder "Put Back" away from being undone.
pub fn move_to_trash(path: &Path) -> Result<PathBuf, String> {
    let resolved = check_deletable(path).map_err(|refusal| refusal.to_string())?;
    ::trash::delete(&resolved).map_err(|e| format!("could not trash: {e}"))?;
    Ok(resolved)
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
        // wall rather than the Trash.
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
    fn trashing_removes_the_item_from_its_original_location() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("expendable.txt");
        std::fs::write(&victim, b"delete me").unwrap();

        move_to_trash(&victim).expect("trashing an ordinary temp file should succeed");

        assert!(
            !victim.exists(),
            "the file should no longer be at its original path"
        );
    }

    #[test]
    fn trashing_through_a_data_volume_path_removes_the_real_file() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("expendable.txt");
        std::fs::write(&victim, b"delete me").unwrap();
        let canonical = victim.canonicalize().unwrap();

        let via_data_volume =
            PathBuf::from("/System/Volumes/Data").join(canonical.strip_prefix("/").unwrap());

        move_to_trash(&via_data_volume).expect("the normalised path must still name the file");

        assert!(!canonical.exists());
    }

    #[test]
    fn trashing_a_protected_path_fails_without_touching_it() {
        let result = move_to_trash(Path::new("/usr/bin/env"));

        assert!(result.is_err());
        assert!(
            Path::new("/usr/bin/env").exists(),
            "the guard must run before any filesystem action"
        );
    }
}
