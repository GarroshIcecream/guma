//! Known reclaimable locations.
//!
//! Ranking directories by size tells you *where* the space went. It does not
//! tell you whether taking it back is safe, and for several of the biggest
//! offenders on a developer's Mac it is not: deleting Docker's VM image leaves
//! Docker broken, and emptying Homebrew's cache by hand leaves its bookkeeping
//! stale. So each recipe carries how to reclaim it, and refuses to pretend that
//! everything is a deletion.

use std::path::{Path, PathBuf};

use crate::fs::attrlist::EntryKind;
use crate::scan::arena::NodeId;
use crate::scan::engine::ScanState;

/// How to get the space back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reclaim {
    /// Safe to delete outright; whatever owns it will rebuild it.
    Delete,
    /// Deleting this by hand breaks something. Run this instead.
    Command(&'static str),
}

/// What a recipe looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// One specific location. A leading `~/` means the user's home.
    Path(&'static str),
    /// Every directory with this name, anywhere in the tree. Nested hits are
    /// not counted twice — the outermost one owns the bytes.
    AnyDirNamed(&'static str),
}

/// An extra condition a wildcard match has to satisfy.
///
/// `target`, `build` and `dist` were kept out of the table because a false
/// positive costs someone their work. Excluding them was the wrong fix: a
/// `target` beside a `Cargo.toml` is unambiguously Rust build output, and on a
/// Rust developer's Mac it is routinely the largest directory on the disk. The
/// name alone is ambiguous; the name together with its context is not.
///
/// Three shapes because the evidence lives in three different places: beside
/// the match for build directories, inside it for virtualenvs, and in the
/// parent's name for `vendor/bundle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Qualifier {
    /// One of these names sits in the same directory as the match.
    Beside(&'static [&'static str]),
    /// One of these names sits inside the match.
    Holding(&'static [&'static str]),
    /// The directory holding the match has this name.
    Under(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct Recipe {
    pub name: &'static str,
    pub target: Target,
    pub reclaim: Reclaim,
    /// Why this is safe, or what the catch is. Shown next to the size.
    pub note: &'static str,
    /// Only offer this recipe when this path also exists. Used for the Intel
    /// Homebrew prefix, which is only dead weight on an Apple Silicon machine.
    pub only_if: Option<&'static str>,
    /// What else has to be true of a wildcard match before it is offered.
    pub requires: Option<Qualifier>,
}

const fn recipe(
    name: &'static str,
    target: Target,
    reclaim: Reclaim,
    note: &'static str,
) -> Recipe {
    Recipe {
        name,
        target,
        reclaim,
        note,
        only_if: None,
        requires: None,
    }
}

/// A wildcard recipe that only applies where its context says so.
const fn qualified(
    name: &'static str,
    directory: &'static str,
    requires: Qualifier,
    reclaim: Reclaim,
    note: &'static str,
) -> Recipe {
    Recipe {
        requires: Some(requires),
        ..recipe(name, Target::AnyDirNamed(directory), reclaim, note)
    }
}

/// The default table.
///
/// Deliberately conservative on the wildcard entries: a bare directory name
/// only earns a place here when its contents are unambiguously regenerable
/// whatever project it belongs to. `target`, `build`, `.venv`, `Pods` and
/// `bundle` do not clear that bar on their own, so they carry a [`Qualifier`]
/// instead of being left out — see that type for why exclusion was the wrong
/// call. `dist` is still absent: nothing reliably distinguishes a build
/// directory from a checked-in one, so there is no context to qualify it with.
pub const RECIPES: &[Recipe] = &[
    recipe(
        "Homebrew downloads",
        Target::Path("~/Library/Caches/Homebrew"),
        Reclaim::Command("brew cleanup -s"),
        "downloaded bottles and casks; brew re-fetches on demand",
    ),
    recipe(
        "leftover macOS installer",
        Target::Path("/macOS Install Data"),
        Reclaim::Delete,
        "an interrupted or completed OS update nobody removed",
    ),
    recipe(
        "Docker virtual disk",
        Target::Path("~/Library/Containers/com.docker.docker/Data/vms"),
        Reclaim::Command("Docker Desktop → Settings → Resources → resize disk image"),
        "grows and never shrinks; deleting it destroys your containers",
    ),
    recipe(
        "ollama models",
        Target::Path("~/.ollama/models"),
        Reclaim::Command("ollama list, then ollama rm <model>"),
        "removing blobs by hand leaves the manifests dangling",
    ),
    recipe(
        "pip cache",
        Target::Path("~/Library/Caches/pip"),
        Reclaim::Delete,
        "downloaded wheels; pip re-fetches on demand",
    ),
    recipe(
        "Go build cache",
        Target::Path("~/Library/Caches/go-build"),
        Reclaim::Command("go clean -cache"),
        "rebuilt on the next compile",
    ),
    recipe(
        "bun cache",
        Target::Path("~/Library/Caches/bun"),
        Reclaim::Delete,
        "re-fetched on the next install",
    ),
    recipe(
        "Yarn cache",
        Target::Path("~/Library/Caches/Yarn"),
        Reclaim::Delete,
        "re-fetched on the next install",
    ),
    recipe(
        "Playwright browsers",
        Target::Path("~/Library/Caches/ms-playwright"),
        Reclaim::Delete,
        "re-downloaded by playwright install",
    ),
    recipe(
        "Xcode DerivedData",
        Target::Path("~/Library/Developer/Xcode/DerivedData"),
        Reclaim::Delete,
        "build intermediates; Xcode rebuilds them",
    ),
    recipe(
        "old iOS device support",
        Target::Path("~/Library/Developer/Xcode/iOS DeviceSupport"),
        Reclaim::Delete,
        "symbols for devices you may no longer debug",
    ),
    recipe(
        "simulator caches",
        Target::Path("~/Library/Developer/CoreSimulator/Caches"),
        Reclaim::Delete,
        "regenerated by the simulator",
    ),
    recipe(
        "the Trash itself",
        Target::Path("~/.Trash"),
        Reclaim::Command("empty the Trash in Finder"),
        "already-deleted files still occupying the disk",
    ),
    // Content-addressed stores that are *hardlinked into* your projects.
    // Deleting one does not free its bytes — the links in every node_modules
    // and every virtualenv still hold them — and does break those projects.
    // The owner's prune command is the only correct answer.
    recipe(
        "pnpm store",
        Target::Path("~/Library/pnpm/store"),
        Reclaim::Command("pnpm store prune"),
        "hardlinked into every node_modules; deleting it breaks them",
    ),
    recipe(
        "uv cache",
        Target::Path("~/.cache/uv"),
        Reclaim::Command("uv cache clean"),
        "hardlinked into your virtualenvs; deleting it breaks them",
    ),
    recipe(
        "npm cache",
        Target::Path("~/.npm/_cacache"),
        Reclaim::Command("npm cache clean --force"),
        "npm keeps an index beside it that hand-deletion leaves stale",
    ),
    recipe(
        "rustup toolchains",
        Target::Path("~/.rustup/toolchains"),
        Reclaim::Command("rustup toolchain list, then rustup toolchain uninstall <name>"),
        "removing one by hand leaves rustup's bookkeeping wrong",
    ),
    recipe(
        "iOS device backups",
        Target::Path("~/Library/Application Support/MobileSync/Backup"),
        Reclaim::Command("Finder → your device → Manage Backups"),
        "the only copy of a phone; nothing regenerates these",
    ),
    recipe(
        "Xcode archives",
        Target::Path("~/Library/Developer/Xcode/Archives"),
        Reclaim::Command("Xcode → Window → Organizer, delete what you no longer ship"),
        "holds the dSYMs that symbolicate crashes from released builds",
    ),
    recipe(
        "unavailable simulators",
        Target::Path("~/Library/Developer/CoreSimulator/Devices"),
        Reclaim::Command("xcrun simctl delete unavailable"),
        "runtimes you have uninstalled still have their devices on disk",
    ),
    // Re-downloaded on demand. Slow to lose, safe to lose.
    recipe(
        "Gradle caches",
        Target::Path("~/.gradle/caches"),
        Reclaim::Delete,
        "re-downloaded on the next build",
    ),
    recipe(
        "Maven repository",
        Target::Path("~/.m2/repository"),
        Reclaim::Delete,
        "re-downloaded on the next build",
    ),
    recipe(
        "cargo registry",
        Target::Path("~/.cargo/registry"),
        Reclaim::Delete,
        "sources and .crate files; cargo re-fetches them",
    ),
    recipe(
        "deno cache",
        Target::Path("~/Library/Caches/deno"),
        Reclaim::Delete,
        "re-fetched on the next run",
    ),
    recipe(
        "JetBrains caches",
        Target::Path("~/Library/Caches/JetBrains"),
        Reclaim::Delete,
        "indexes and shared caches; the IDE rebuilds them",
    ),
    recipe(
        "user logs",
        Target::Path("~/Library/Logs"),
        Reclaim::Delete,
        "diagnostic logs nothing is reading",
    ),
    recipe(
        "system-wide caches",
        Target::Path("/Library/Caches"),
        Reclaim::Delete,
        "shared caches; needs admin rights, and apps rebuild them",
    ),
    recipe(
        "sleep image",
        Target::Path("/private/var/vm/sleepimage"),
        Reclaim::Command("sudo rm /private/var/vm/sleepimage"),
        "as large as your RAM; macOS writes it again on the next sleep",
    ),
    Recipe {
        only_if: Some("/opt/homebrew"),
        ..recipe(
            "Intel Homebrew prefix",
            Target::Path("/usr/local"),
            Reclaim::Command("check it is unused, then remove it"),
            "a second Homebrew for a CPU this Mac does not have",
        )
    },
    recipe(
        "node_modules",
        Target::AnyDirNamed("node_modules"),
        Reclaim::Delete,
        "restored by npm/pnpm/yarn install",
    ),
    recipe(
        "Next.js build output",
        Target::AnyDirNamed(".next"),
        Reclaim::Delete,
        "rebuilt by the next build",
    ),
    recipe(
        "Python bytecode",
        Target::AnyDirNamed("__pycache__"),
        Reclaim::Delete,
        "regenerated on import",
    ),
    recipe(
        "test and lint caches",
        Target::AnyDirNamed(".pytest_cache"),
        Reclaim::Delete,
        "regenerated on the next run",
    ),
    recipe(
        "mypy cache",
        Target::AnyDirNamed(".mypy_cache"),
        Reclaim::Delete,
        "regenerated on the next run",
    ),
    recipe(
        "ruff cache",
        Target::AnyDirNamed(".ruff_cache"),
        Reclaim::Delete,
        "regenerated on the next run",
    ),
    recipe(
        "turbo cache",
        Target::AnyDirNamed(".turbo"),
        Reclaim::Delete,
        "regenerated on the next build",
    ),
    recipe(
        "parcel cache",
        Target::AnyDirNamed(".parcel-cache"),
        Reclaim::Delete,
        "regenerated on the next build",
    ),
    recipe(
        "tox environments",
        Target::AnyDirNamed(".tox"),
        Reclaim::Delete,
        "rebuilt on the next tox run",
    ),
    recipe(
        "terraform plugins",
        Target::AnyDirNamed(".terraform"),
        Reclaim::Delete,
        "restored by terraform init",
    ),
    recipe(
        "Dart build output",
        Target::AnyDirNamed(".dart_tool"),
        Reclaim::Delete,
        "regenerated by the next build",
    ),
    recipe(
        "SvelteKit build output",
        Target::AnyDirNamed(".svelte-kit"),
        Reclaim::Delete,
        "rebuilt by the next build",
    ),
    recipe(
        "Nuxt build output",
        Target::AnyDirNamed(".nuxt"),
        Reclaim::Delete,
        "rebuilt by the next build",
    ),
    recipe(
        "Angular cache",
        Target::AnyDirNamed(".angular"),
        Reclaim::Delete,
        "regenerated by the next build",
    ),
    // Ambiguous names, made safe by their context. See [`Qualifier`].
    qualified(
        "Rust build output",
        "target",
        Qualifier::Beside(&["Cargo.toml"]),
        Reclaim::Delete,
        "cargo rebuilds it; only the next build is a slow one",
    ),
    qualified(
        "Gradle build output",
        "build",
        Qualifier::Beside(&["build.gradle", "build.gradle.kts", "settings.gradle"]),
        Reclaim::Delete,
        "rebuilt by the next gradle build",
    ),
    qualified(
        "Python virtualenv",
        ".venv",
        Qualifier::Holding(&["pyvenv.cfg"]),
        Reclaim::Delete,
        "recreate with python -m venv, then reinstall",
    ),
    qualified(
        "CocoaPods",
        "Pods",
        Qualifier::Beside(&["Podfile"]),
        Reclaim::Delete,
        "restored by pod install",
    ),
    qualified(
        "bundler gems",
        "bundle",
        Qualifier::Under("vendor"),
        Reclaim::Delete,
        "restored by bundle install",
    ),
];

/// A recipe that found something.
#[derive(Debug, Clone)]
pub struct Found {
    pub recipe: Recipe,
    /// Every node this recipe claims. One for a path, many for a wildcard.
    pub nodes: Vec<NodeId>,
    /// Shown to the user: the single path, or the shallowest of many.
    pub example: PathBuf,
    pub bytes: u64,
    /// How many of [`Self::nodes`] are in the interface's marked set.
    ///
    /// Kept as a count rather than asked of the set per row: `node_modules` on
    /// a working machine matches a couple of thousand directories, and the
    /// renderer needs to know whether the whole recipe is marked for every row
    /// it draws, thirty times a second. The matcher leaves it at zero; the app
    /// owns it from then on.
    pub marked: usize,
}

impl Found {
    pub fn count(&self) -> usize {
        self.nodes.len()
    }

    /// Whether every node this recipe claims is marked — what the row's bullet
    /// means.
    pub fn all_marked(&self) -> bool {
        !self.nodes.is_empty() && self.marked == self.nodes.len()
    }
}

/// The user's home directory, for expanding `~`.
pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Every recipe with something to show for it, largest first.
pub fn find(state: &ScanState, recipes: &[Recipe], home: &Path) -> Vec<Found> {
    let root = crate::fs::paths::strip_data_volume(state.root_path.clone());
    let mut found: Vec<Found> = Vec::new();

    let mut wildcards: Vec<(&'static str, Recipe)> = Vec::new();
    for recipe in recipes {
        if let Some(required) = recipe.only_if
            && !Path::new(required).exists()
        {
            continue;
        }
        match recipe.target {
            Target::Path(pattern) => {
                if let Some(hit) = match_path(state, *recipe, pattern, home, &root) {
                    found.push(hit);
                }
            }
            Target::AnyDirNamed(name) => wildcards.push((name, *recipe)),
        }
    }
    found.extend(match_named(state, &wildcards));

    found.sort_by_key(|hit| std::cmp::Reverse(hit.bytes));
    found
}

fn match_path(
    state: &ScanState,
    recipe: Recipe,
    pattern: &str,
    home: &Path,
    root: &Path,
) -> Option<Found> {
    let absolute = match pattern.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(pattern),
    };
    // The scan root may be the data volume mount, in which case its paths carry
    // a `/System/Volumes/Data` prefix that the recipe's does not.
    let relative = absolute.strip_prefix(root).ok()?;
    let node = state.find(relative)?;
    if is_gone(state, node) {
        return None;
    }
    let bytes = state.arena.get(node).total();
    (bytes > 0).then(|| Found {
        recipe,
        nodes: vec![node],
        example: absolute,
        bytes,
        marked: 0,
    })
}

/// Collect every directory matching any wildcard recipe, in a single walk.
///
/// One pass rather than one per name: on a whole-volume scan the tree holds
/// millions of nodes, and walking it once per pattern is the difference between
/// imperceptible and a visible stall.
///
/// A hit is not descended into. That matters: a `node_modules` nested inside
/// another one is already inside its parent's total, and counting both would
/// double it.
fn match_named(state: &ScanState, wildcards: &[(&'static str, Recipe)]) -> Vec<Found> {
    if wildcards.is_empty() {
        return Vec::new();
    }
    // Millions of nodes are tested against every pattern, so compare a length
    // and a first byte before touching the string. Almost every node fails on
    // one of those two and never reaches a full comparison.
    let keys: Vec<(usize, u8)> = wildcards
        .iter()
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, _)| (name.len(), name.as_bytes()[0]))
        .collect();
    if keys.len() != wildcards.len() {
        return Vec::new();
    }

    let mut hits: Vec<Vec<NodeId>> = vec![Vec::new(); wildcards.len()];
    let mut stack = vec![state.root];

    while let Some(id) = stack.pop() {
        // The root has an empty name and no pattern is empty, so indexing
        // byte zero below is safe for every node the walk reaches.
        let node = state.arena.get(id);
        // Already deleted. Its bytes came off every ancestor's total when it
        // was detached, and nothing below it survives either — so pruning here
        // covers both the hit itself and anything that used to live inside it.
        if node.is_detached() {
            continue;
        }
        let name = node.name.as_bytes();
        // `AnyDirNamed` means what it says. A regular file called
        // `node_modules` is somebody's data, not a package tree, and nothing
        // regenerates it — so it must never reach a delete batch.
        let matched = (node.kind == EntryKind::Dir)
            .then(|| {
                keys.iter().enumerate().find_map(|(index, (len, first))| {
                    (name.len() == *len
                        && name[0] == *first
                        && name == wildcards[index].0.as_bytes())
                    .then_some(index)
                })
            })
            .flatten();
        // A name match whose context does not back it up is an ordinary
        // directory: not a hit, and one the walk must carry on into, or a
        // `node_modules` under some project's unqualified `build` would be
        // missed along with it.
        let hit = matched.filter(|index| satisfies(state, id, wildcards[*index].1.requires));
        match hit {
            Some(index) => hits[index].push(id),
            None => stack.extend(node.children().iter().copied()),
        }
    }

    hits.into_iter()
        .zip(wildcards)
        .filter_map(|(nodes, (_, recipe))| {
            let bytes: u64 = nodes.iter().map(|id| state.arena.get(*id).total()).sum();
            if nodes.is_empty() || bytes == 0 {
                return None;
            }
            // Pick the shallowest hit by counting parents, then build the path
            // once. Building one per candidate meant 20-odd thousand PathBufs
            // for a pattern like __pycache__.
            let shallowest = nodes
                .iter()
                .copied()
                .min_by_key(|id| depth(state, *id))
                .unwrap_or(nodes[0]);
            Some(Found {
                recipe: *recipe,
                nodes,
                example: state.path_of(shallowest),
                bytes,
                marked: 0,
            })
        })
        .collect()
}

/// Whether `node`'s surroundings back up what its name claims.
///
/// [`Qualifier::Beside`] and [`Qualifier::Under`] read the parent, which the
/// walk has necessarily already enumerated — it is how it reached this node —
/// so they are exact even mid-scan. [`Qualifier::Holding`] reads the match's own
/// children, which a running scan may not have filled in yet, so a `.venv` can
/// be missed by an early match and picked up by a later one. That is what the
/// rematch on completion is for.
fn satisfies(state: &ScanState, node: NodeId, requires: Option<Qualifier>) -> bool {
    let Some(requires) = requires else {
        return true;
    };
    let entry = state.arena.get(node);
    match requires {
        Qualifier::Beside(names) => entry
            .parent
            .is_some_and(|parent| holds_any(state, parent, names)),
        Qualifier::Holding(names) => holds_any(state, node, names),
        Qualifier::Under(name) => entry
            .parent
            .is_some_and(|parent| &*state.arena.get(parent).name == name),
    }
}

/// Whether `dir` has a child going by any of `names`.
fn holds_any(state: &ScanState, dir: NodeId, names: &[&str]) -> bool {
    state
        .arena
        .get(dir)
        .children()
        .iter()
        .any(|id| names.contains(&&*state.arena.get(*id).name))
}

/// Whether `node` or anything above it has been deleted this session.
///
/// Checked for the fixed-path recipes, which reach a node directly rather than
/// walking down to it and so cannot be pruned on the way past.
fn is_gone(state: &ScanState, node: NodeId) -> bool {
    let mut cursor = Some(node);
    while let Some(id) = cursor {
        let node = state.arena.get(id);
        if node.is_detached() {
            return true;
        }
        cursor = node.parent;
    }
    false
}

/// How many levels below the scan root a node sits. Allocates nothing.
fn depth(state: &ScanState, node: NodeId) -> usize {
    let mut levels = 0;
    let mut cursor = state.arena.get(node).parent;
    while let Some(id) = cursor {
        levels += 1;
        cursor = state.arena.get(id).parent;
    }
    levels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::engine::scan_blocking;

    /// A tree shaped like the locations the real table looks for.
    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        let pip = home.join("Library/Caches/pip");
        std::fs::create_dir_all(&pip).unwrap();
        std::fs::write(pip.join("wheel.bin"), vec![0u8; 40_000]).unwrap();

        let modules = home.join("project/node_modules");
        std::fs::create_dir_all(modules.join("left")).unwrap();
        std::fs::write(modules.join("left/index.js"), vec![0u8; 8_000]).unwrap();
        // A nested node_modules, which must not be counted a second time.
        std::fs::create_dir_all(modules.join("left/node_modules")).unwrap();
        std::fs::write(modules.join("left/node_modules/dep.js"), vec![0u8; 4_000]).unwrap();

        let other = home.join("other/node_modules");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("a.js"), vec![0u8; 4_000]).unwrap();

        std::fs::create_dir_all(home.join("empty/.next")).unwrap();

        // A *file* with a directory recipe's name. Nothing about it is
        // regenerable and it must not join a delete batch.
        std::fs::create_dir_all(home.join("decoy")).unwrap();
        std::fs::write(home.join("decoy/node_modules"), vec![0u8; 16_000]).unwrap();

        dir
    }

    /// Ambiguous directory names, each paired with a case that looks identical
    /// until you read its surroundings. Kept apart from [`tree`] so the counts
    /// asserted over there stay local to what that tree holds.
    fn qualified_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        // `target` beside a Cargo.toml is Rust build output.
        let cargo = home.join("rust");
        std::fs::create_dir_all(cargo.join("target/debug")).unwrap();
        std::fs::write(cargo.join("Cargo.toml"), b"[package]").unwrap();
        std::fs::write(cargo.join("target/debug/big.o"), vec![0u8; 32_000]).unwrap();

        // `target` with nothing to vouch for it is somebody's data.
        let ambiguous = home.join("archery");
        std::fs::create_dir_all(ambiguous.join("target")).unwrap();
        std::fs::write(ambiguous.join("target/scores.csv"), vec![0u8; 20_000]).unwrap();
        // ...and the walk still has to go through it to find what is inside.
        std::fs::create_dir_all(ambiguous.join("target/node_modules")).unwrap();
        std::fs::write(
            ambiguous.join("target/node_modules/dep.js"),
            vec![0u8; 6_000],
        )
        .unwrap();

        // A virtualenv is known by the file it holds, not by a sibling.
        let venv = home.join("py/.venv");
        std::fs::create_dir_all(venv.join("lib")).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), b"home = /usr/bin").unwrap();
        std::fs::write(venv.join("lib/site.so"), vec![0u8; 24_000]).unwrap();

        // A `.venv` that is not one.
        std::fs::create_dir_all(home.join("notpy/.venv")).unwrap();
        std::fs::write(home.join("notpy/.venv/notes.txt"), vec![0u8; 12_000]).unwrap();
        dir
    }

    const TABLE: &[Recipe] = &[
        recipe(
            "pip cache",
            Target::Path("~/Library/Caches/pip"),
            Reclaim::Delete,
            "re-fetched",
        ),
        recipe(
            "node_modules",
            Target::AnyDirNamed("node_modules"),
            Reclaim::Delete,
            "reinstalled",
        ),
        recipe(
            "Next.js build output",
            Target::AnyDirNamed(".next"),
            Reclaim::Delete,
            "rebuilt",
        ),
        recipe(
            "absent thing",
            Target::Path("~/Library/Caches/nothing-here"),
            Reclaim::Delete,
            "n/a",
        ),
        qualified(
            "Rust build output",
            "target",
            Qualifier::Beside(&["Cargo.toml"]),
            Reclaim::Delete,
            "rebuilt",
        ),
        qualified(
            "Python virtualenv",
            ".venv",
            Qualifier::Holding(&["pyvenv.cfg"]),
            Reclaim::Delete,
            "recreate it",
        ),
    ];

    fn found_named<'a>(hits: &'a [Found], name: &str) -> Option<&'a Found> {
        hits.iter().find(|hit| hit.recipe.name == name)
    }

    #[test]
    fn finds_a_known_cache_by_path() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);

        let pip = found_named(&hits, "pip cache").expect("pip cache should match");
        assert!(pip.bytes >= 40_000, "got {}", pip.bytes);
        assert_eq!(pip.count(), 1);
    }

    #[test]
    fn a_recipe_with_nothing_to_show_is_omitted() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);

        assert!(found_named(&hits, "absent thing").is_none());
    }

    #[test]
    fn an_empty_directory_is_not_worth_offering() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);

        assert!(
            found_named(&hits, "Next.js build output").is_none(),
            "nothing to reclaim from an empty .next"
        );
    }

    #[test]
    fn a_wildcard_gathers_every_match_into_one_entry() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);
        let modules = found_named(&hits, "node_modules").unwrap();

        assert_eq!(
            modules.count(),
            2,
            "the two outermost node_modules, not the nested one"
        );
    }

    #[test]
    fn a_file_that_happens_to_share_a_recipe_name_is_not_a_match() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);
        let modules = found_named(&hits, "node_modules").unwrap();

        let decoy = state
            .find(std::path::Path::new("decoy/node_modules"))
            .unwrap();
        assert!(
            !modules.nodes.contains(&decoy),
            "a regular file named node_modules is not a node_modules"
        );
        assert_eq!(modules.count(), 2, "still just the two real ones");
    }

    #[test]
    fn a_nested_match_is_not_counted_twice() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);
        let modules = found_named(&hits, "node_modules").unwrap();

        let outer = state
            .find(std::path::Path::new("project/node_modules"))
            .unwrap();
        let other = state
            .find(std::path::Path::new("other/node_modules"))
            .unwrap();
        let expected = state.arena.get(outer).total() + state.arena.get(other).total();

        assert_eq!(
            modules.bytes, expected,
            "the nested node_modules is already inside its parent's total"
        );
    }

    #[test]
    fn a_detached_directory_is_no_longer_offered() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();
        let outer = state
            .find(std::path::Path::new("project/node_modules"))
            .unwrap();
        // What deleting does to the tree. The bytes are already off every
        // ancestor's total; offering them again would be offering nothing.
        state.arena.detach(outer);

        let hits = find(&state, TABLE, &home);
        let modules = found_named(&hits, "node_modules").expect("the other one remains");

        assert!(!modules.nodes.contains(&outer), "already deleted");
        assert_eq!(modules.count(), 1);
    }

    #[test]
    fn a_match_inside_a_detached_directory_is_no_longer_offered() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();
        let project = state.find(std::path::Path::new("project")).unwrap();
        let inside = state
            .find(std::path::Path::new("project/node_modules"))
            .unwrap();
        // Deleting a directory takes everything under it, so a recipe must not
        // keep offering what used to live inside.
        state.arena.detach(project);

        let hits = find(&state, TABLE, &home);
        let modules = found_named(&hits, "node_modules").expect("the other one remains");

        assert!(!modules.nodes.contains(&inside));
        assert_eq!(modules.count(), 1);
    }

    #[test]
    fn a_build_directory_is_offered_only_where_its_context_vouches_for_it() {
        let dir = qualified_tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);
        let rust = found_named(&hits, "Rust build output").expect("target beside a Cargo.toml");

        let real = state.find(std::path::Path::new("rust/target")).unwrap();
        let ambiguous = state.find(std::path::Path::new("archery/target")).unwrap();
        assert_eq!(
            rust.nodes,
            vec![real],
            "only the one a Cargo.toml vouches for"
        );
        assert!(
            !rust.nodes.contains(&ambiguous),
            "a `target` full of somebody's data is not build output"
        );
    }

    #[test]
    fn an_unqualified_match_is_still_walked_through() {
        let dir = qualified_tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);
        let modules = found_named(&hits, "node_modules").unwrap();

        let buried = state
            .find(std::path::Path::new("archery/target/node_modules"))
            .unwrap();
        assert!(
            modules.nodes.contains(&buried),
            "rejecting `target` must not hide what is inside it: {:?}",
            modules.nodes
        );
    }

    #[test]
    fn a_virtualenv_is_recognised_by_what_it_holds() {
        let dir = qualified_tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);
        let venv = found_named(&hits, "Python virtualenv").expect(".venv with a pyvenv.cfg");

        let real = state.find(std::path::Path::new("py/.venv")).unwrap();
        let impostor = state.find(std::path::Path::new("notpy/.venv")).unwrap();
        assert_eq!(venv.nodes, vec![real]);
        assert!(
            !venv.nodes.contains(&impostor),
            "a directory called .venv without a pyvenv.cfg is not a virtualenv"
        );
    }

    #[test]
    fn the_shipped_table_qualifies_every_ambiguous_directory_name() {
        // The names that were left out of the table entirely for fear of a false
        // positive. Each is only safe with its context, so each must carry one.
        for name in ["target", "build", ".venv", "Pods", "bundle"] {
            let recipe = RECIPES
                .iter()
                .find(|recipe| recipe.target == Target::AnyDirNamed(name))
                .unwrap_or_else(|| panic!("no recipe for {name}"));
            assert!(
                recipe.requires.is_some(),
                "{name} is ambiguous on its own and must be qualified"
            );
        }
    }

    #[test]
    fn results_are_ordered_by_what_they_would_free() {
        let dir = tree();
        let home = dir.path().canonicalize().unwrap();
        let state = scan_blocking(&home, 2).unwrap();

        let hits = find(&state, TABLE, &home);
        let sizes: Vec<u64> = hits.iter().map(|hit| hit.bytes).collect();
        let mut sorted = sizes.clone();
        sorted.sort_by_key(|b| std::cmp::Reverse(*b));

        assert_eq!(sizes, sorted);
    }

    #[test]
    fn the_shipped_table_distinguishes_safe_deletions_from_owned_ones() {
        // The whole point of the table: some of the biggest offenders must not
        // be deleted, and saying so is the feature.
        let docker = RECIPES
            .iter()
            .find(|r| r.name == "Docker virtual disk")
            .unwrap();
        assert!(matches!(docker.reclaim, Reclaim::Command(_)));

        let pip = RECIPES.iter().find(|r| r.name == "pip cache").unwrap();
        assert_eq!(pip.reclaim, Reclaim::Delete);
    }

    /// Every recipe in the shipped table, by name.
    fn shipped(name: &str) -> &'static Recipe {
        RECIPES
            .iter()
            .find(|recipe| recipe.name == name)
            .unwrap_or_else(|| panic!("no recipe named {name}"))
    }

    #[test]
    fn a_store_that_is_hardlinked_into_your_projects_is_never_a_deletion() {
        // pnpm and uv do not copy packages into a project, they hardlink them.
        // Deleting the store therefore frees nothing — every link still holds
        // those blocks — and breaks every node_modules and virtualenv pointing
        // at it. Offering `d` here would be actively harmful.
        for name in ["pnpm store", "uv cache"] {
            assert!(
                matches!(shipped(name).reclaim, Reclaim::Command(_)),
                "{name} must not be offered as a deletion"
            );
        }
    }

    #[test]
    fn nothing_irreplaceable_is_offered_as_a_deletion() {
        // A phone backup and a shipped build's dSYMs are not caches: nothing
        // regenerates them, so the only safe answer is the owner's own tool.
        for name in [
            "iOS device backups",
            "Xcode archives",
            "unavailable simulators",
            "rustup toolchains",
            "npm cache",
        ] {
            assert!(
                matches!(shipped(name).reclaim, Reclaim::Command(_)),
                "{name} must not be offered as a deletion"
            );
        }
    }

    #[test]
    fn every_recipe_name_is_unique() {
        // The reclaim view keys its cursor on the recipe name across a re-rank,
        // so two rows sharing one would make the cursor jump between them.
        let mut names: Vec<&str> = RECIPES.iter().map(|recipe| recipe.name).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "duplicate recipe name in the table");
    }

    #[test]
    fn every_recipe_explains_itself() {
        for recipe in RECIPES {
            assert!(
                !recipe.note.is_empty(),
                "{} has no note, and the note is what makes the size actionable",
                recipe.name
            );
        }
    }

    #[test]
    fn a_conditional_recipe_stays_hidden_when_its_condition_fails() {
        let intel = RECIPES
            .iter()
            .find(|r| r.name == "Intel Homebrew prefix")
            .unwrap();
        assert_eq!(intel.only_if, Some("/opt/homebrew"));
    }
}
