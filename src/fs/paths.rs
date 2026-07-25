//! Path shapes peculiar to macOS.

use std::path::{Path, PathBuf};

/// The data volume's mount point.
pub const DATA_VOLUME: &str = "/System/Volumes/Data";

/// Rewrite a data-volume path to the name the rest of the system uses.
///
/// A scan rooted at `/System/Volumes/Data` produces paths that all begin with
/// `/System`, which is both wrong for display and, for the deletion guard,
/// indistinguishable from the sealed system volume.
///
/// Plain prefix removal is exact here, not an approximation: in
/// `/usr/share/firmlinks` every link is its target with a leading slash, so
/// `/System/Volumes/Data/x` and `/x` always name the same file. It also leaves
/// `/System/Volumes/Data/System/Library/Caches` inside `/System`, where it
/// belongs, rather than promoting it out.
pub fn strip_data_volume(path: PathBuf) -> PathBuf {
    match path.strip_prefix(DATA_VOLUME) {
        Ok(rest) if rest.as_os_str().is_empty() => PathBuf::from("/"),
        Ok(rest) => Path::new("/").join(rest),
        Err(_) => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_data_volume_path_becomes_its_everyday_name() {
        assert_eq!(
            strip_data_volume(PathBuf::from("/System/Volumes/Data/Users/adam")),
            PathBuf::from("/Users/adam")
        );
    }

    #[test]
    fn the_mount_itself_becomes_the_root() {
        assert_eq!(
            strip_data_volume(PathBuf::from("/System/Volumes/Data")),
            PathBuf::from("/")
        );
    }

    #[test]
    fn firmlinked_system_paths_stay_inside_system() {
        assert_eq!(
            strip_data_volume(PathBuf::from("/System/Volumes/Data/System/Library/Caches")),
            PathBuf::from("/System/Library/Caches")
        );
    }

    #[test]
    fn an_ordinary_path_is_left_alone() {
        assert_eq!(
            strip_data_volume(PathBuf::from("/Users/adam")),
            PathBuf::from("/Users/adam")
        );
    }
}
