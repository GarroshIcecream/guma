//! Handing a path to the rest of the system.
//!
//! Finding the 14 GB directory is only half the job: the next thing anyone
//! wants is to look at it, or paste its path into a shell. Both are one
//! subprocess, and neither has a portable equivalent worth abstracting over —
//! `pbcopy` and `open(1)` are macOS, like the rest of this tool.
//!
//! Every path is normalised through [`crate::fs::paths::strip_data_volume`]
//! first, so a scan rooted at the data volume yields `/Users/you/…` rather
//! than the `/System/Volumes/Data/Users/you/…` the walk actually used. The
//! second form names the same file, but nobody wants it on their clipboard.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The everyday name for a path the scanner produced.
pub fn display_path(path: &Path) -> PathBuf {
    crate::fs::paths::strip_data_volume(path.to_path_buf())
}

/// Put `path` on the clipboard, returning what was copied.
pub fn copy_to_clipboard(path: &Path) -> Result<PathBuf, String> {
    let shown = display_path(path);
    let bytes = shown.as_os_str().as_encoded_bytes().to_vec();

    let mut child = Command::new("pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not run pbcopy: {e}"))?;

    // Taken rather than borrowed so the pipe closes before the wait below;
    // pbcopy does not exit until its stdin reaches EOF, so holding the handle
    // open here would deadlock.
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "pbcopy took no stdin".to_string())?;
    let written = stdin.write_all(&bytes).and_then(|()| stdin.flush());
    drop(stdin);

    let status = child
        .wait()
        .map_err(|e| format!("pbcopy did not finish: {e}"))?;
    written.map_err(|e| format!("could not write to pbcopy: {e}"))?;
    if !status.success() {
        return Err(format!("pbcopy failed ({status})"));
    }
    Ok(shown)
}

/// Show `path` in the Finder, selected in its enclosing folder.
///
/// `-R` reveals rather than opens: for a directory, opening it would descend
/// into it and lose the context of where it sits, and for a 15 GB disk image
/// opening it would mount the thing.
pub fn reveal_in_finder(path: &Path) -> Result<PathBuf, String> {
    let shown = display_path(path);
    let status = Command::new("open")
        .arg("-R")
        .arg(&shown)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("could not run open: {e}"))?;
    if !status.success() {
        return Err(format!("Finder would not show it ({status})"));
    }
    Ok(shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_data_volume_path_is_shown_by_its_everyday_name() {
        assert_eq!(
            display_path(Path::new("/System/Volumes/Data/Users/adam/Library")),
            PathBuf::from("/Users/adam/Library"),
            "nobody wants the firmlink prefix on their clipboard"
        );
    }

    #[test]
    fn an_ordinary_path_is_handed_over_unchanged() {
        assert_eq!(
            display_path(Path::new("/opt/homebrew/Cellar")),
            PathBuf::from("/opt/homebrew/Cellar")
        );
    }

    // Neither `pbcopy` nor `open -R` is exercised here on purpose: one would
    // wipe whatever the person running the tests had on their clipboard, and
    // the other would raise a Finder window in the middle of a test run. The
    // logic worth testing is the path normalisation above; what is left is one
    // subprocess spawn each.
}
