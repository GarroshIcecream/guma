# guma

**A parallel disk analyser for macOS, for when "System Data" is 170 GB and About This Mac won't say why.**

<a href="https://github.com/GarroshIcecream/guma/actions/workflows/ci.yml"><img src="https://github.com/GarroshIcecream/guma/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
<a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
<img src="https://img.shields.io/badge/platform-macOS-lightgrey.svg" alt="Platform: macOS">

```
╭ guma · /Users/adam/Library/Caches ─────────────────────────────────────────╮
│● done     424,376 files · 43,564 dirs · 3.9s                               │
│46.2G scanned · volume 361.2G used · 108.9G free                            │
│373.8G of 494.4G used on disk · 120.6G free                                 │
╰────────────────────────────────────────────────────────────────────────────╯
╭ . · by size ↓ ─────────────────────────────────────────────────────────────╮
│▍    11.3G   25%  ▋▋▋▋▋▋▋▋▋▋▋▋▋▋▋▋▋▋    0d  Homebrew/                       │
│      5.3G   11%  ▋▋▋▋▋▋▋▋▎▎▎▎▎▎▎▎▎▎    0d  pip/                            │
│      3.5G    8%  ▋▋▋▋▋▋▎▎▎▎▎▎▎▎▎▎▎▎    0d  com.spotify.client/             │
│      3.3G    7%  ▋▋▋▋▋▎▎▎▎▎▎▎▎▎▎▎▎▎   3mo  Yarn/                           │
│      2.7G    6%  ▋▋▋▋▎▎▎▎▎▎▎▎▎▎▎▎▎▎   8mo  com.docker.docker/              │
╰────────────────────────────────────────────────────────────────────────────╯
 ? keys  ↵ enter  ⌫ up  space mark  d delete  y copy  o finder  s sort
```



## Install

**Homebrew**

```sh
brew tap GarroshIcecream/guma
brew install guma
```

**Cargo**

```sh
cargo install --git https://github.com/GarroshIcecream/guma
```

**From source**

```sh
git clone https://github.com/GarroshIcecream/guma
cd guma
cargo build --release
./target/release/guma
```

Requires macOS and Rust 1.88 or later. There is no Linux or Windows build: the
scanner is built on `getattrlistbulk(2)` and APFS firmlink semantics, neither of
which has a portable equivalent.

## Usage

```sh
guma                        # scan the current directory
guma ~/Library              # scan somewhere specific
guma /System/Volumes/Data   # scan the whole data volume
guma --reclaim              # open straight into reclaimable locations
guma --min-size 100M        # hide the long tail
guma --print --top 30 /opt  # a report, no interface
guma --print --reclaim      # a reclaim report, for a script or a log
guma --json > scan.json     # an ncdu-compatible export
guma --save last-week.snap  # keep this scan to compare against later
guma --diff last-week.snap  # what has grown since that scan
guma --help                 # options, examples and the key reference
```


| Key     |                               |
| ------- | ----------------------------- |
| `?`     | every key, in an overlay      |
| `↵`     | descend into a directory      |
| `⌫`     | go back up                    |
| `j` `k` | down, up (`↓` `↑` also work)  |
| `g` `G` | first row, last row           |
| `pgdn` `pgup` | a paneful at a time     |
| `space` | mark (`m` also works)         |
| `esc`   | clear the filter, then the marks |
| `d`     | delete for good               |
| `ctrl+d`| delete for good, no prompt    |
| `y`     | copy the path to the clipboard|
| `o`     | reveal it in the Finder       |
| `s`     | cycle sort: size → name → age |
| `S`     | reverse the sort              |
| `r`     | rescan                        |
| `c`     | known reclaimable locations   |
| `/`     | filter                        |
| `q`     | quit                          |

`home` and `end` are `g` and `G`; the movement keys mean the same thing in the
reclaim list as they do in the tree. The footer shows as many of these as the
terminal is wide enough to hold, worst-guessable first, and `?` opens the rest.


`d` acts on the marked set when there is one, otherwise on whatever the focused
pane's cursor is on. Every deletion asks you to type `delete`, one item or
twenty; `ctrl+d` deletes the same targets with no prompt at all, for when you
have stopped needing to be asked. Both consult the same denylist, so protected
locations are refused either way. Deleting discounts the freed bytes from every
parent total straight away, so the tree stays honest without a rescan.

Deletion is permanent, and deliberately so: `~/.Trash` is on the same volume, so
moving 18 GB of build output there frees nothing — guma lists the Trash itself as
one of the places your disk went. It also runs on a worker thread, so removing a
`target` directory with two hundred thousand files in it leaves the interface
drawing and the footer counting rather than frozen.

For a whole-volume scan, grant your terminal **Full Disk Access** in System
Settings → Privacy & Security. Without it macOS hides whole subtrees; guma says
so on startup and keeps a live count of denied directories in the header, so a
total that is too low never looks authoritative.

## What changed since last week

"What is big" is the question guma answers on its own. "What *got* big" is
usually the one being asked — a disk that was fine last month is not fine now,
and the thing that changed is a much shorter list than the thing that is large.
A whole-volume walk takes seconds, so the only missing piece is somewhere to put
the previous answer:

```sh
guma --save ~/.guma/monday.snap ~   # on Monday
guma --diff ~/.guma/monday.snap ~   # on Friday
```

```
/Users/adam · 3 changed of 4,182 directories
      +9.0G  carvago/guma/target                           was 3.0G
      +9.0G  carvago/guma                                  was 3.1G
      +2.5G  Library/Caches/ms-playwright                  new
```

Both the directory and its parent are listed, which is not double-counting: it
is how you follow the growth down to whatever caused it. Snapshots record
directories at or above 1 MB (or `--min-size`), which keeps a home directory to a
few hundred kilobytes rather than tens of megabytes — a file that grew shows up
as its directory growing.

`--json` writes the whole tree in **ncdu's** export format rather than one of
guma's own, so anything that already reads ncdu exports can read a guma scan.
One caveat: ncdu distinguishes apparent length from blocks occupied, and guma
only ever asks the filesystem for the second, so both of its size fields carry
the allocated figure. For a sparse file that means ncdu shows its real footprint
under both headings instead of the apparent length guma never read.

## What it does

**Finds what is reclaimable, and how to reclaim it.** `c` matches the tree
against a table of known locations. On the machine this was written for, it
finds 135 GB across 31 places:

```
╭ reclaimable · 135.4G in 31 places ─────────────────────────────────────────╮
│▍    19.3G  Rust build output ×16      safe to delete                        │
│     16.8G  node_modules ×1661         safe to delete                        │
│     13.6G  Python virtualenv ×26      safe to delete                        │
│     12.8G  Intel Homebrew prefix      check it is unused, then remove it   │
│     12.4G  leftover macOS installer   safe to delete                        │
│     11.4G  Homebrew downloads         brew cleanup -s                      │
│     11.0G  Docker virtual disk        Docker Desktop → resize disk image   │
│      6.7G  ollama models              ollama list, then ollama rm <model>  │
│      6.1G  rustup toolchains          rustup toolchain uninstall <name>    │
╰────────────────────────────────────────────────────────────────────────────╯
```

The top three only appear because a directory's *name* is not what identifies
it. `target`, `build`, `.venv`, `Pods` and `vendor/bundle` mean different things
in different projects, so guma requires the context to agree before it will
offer one: a `target` beside a `Cargo.toml` is Rust build output, a `target`
full of somebody's data is not, and a `.venv` has to contain a `pyvenv.cfg`.
The unqualified directory is still walked *through*, so rejecting it never hides
what is inside it.

The right-hand column is the point. Size alone doesn't tell you whether taking
the space back is safe, and for several of the biggest wins it isn't — deleting
Docker's virtual disk destroys your containers. Recipes that need their owner's
command say so and **refuse to be marked for deletion**, so a delete batch can
only ever contain things that are genuinely safe.

**Reports what is really on disk.** Allocated blocks rather than apparent size,
so a sparse 15 GB Docker image counts as what it occupies. Hardlinks count once.
Symlinks are never followed. Directories macOS won't let you read are counted
and shown rather than silently totalled as zero.

**Shows age.** Every row carries how long ago anything beneath it was touched, so
a cache untouched for eight months stands out from one written this morning.

**Deletes carefully, and for real.** No Trash: the bytes are gone, which is the
only way the freed figure it reports can be true. What stands in the way instead
is a denylist that hard-refuses `/System`, `/bin`, `/sbin`, `/usr` (except
`/usr/local`), `/Library/Apple` and `/private/var/db`, refuses to remove
`/Users`, `/Applications`, `/Library`, `/opt` or `/usr/local` wholesale, resolves
`..` and symlinked ancestors before judging a path, unlinks a symlink rather than
following it, and makes you type `delete` before any of it happens.

## Why not `du`

`du` gets three things wrong here, and it's slow.

**It misreports symlinked directories.** Running `du -s` over the children of
`~/Library/Containers` reports about 30 MB against a real 18.5 GB, because
roughly half of those entries are
symlinks into UUID-named directories and `du` doesn't follow symlink arguments.

**It counts sparse files at their apparent size.** guma reads
`ATTR_FILE_ALLOCSIZE` and reports the blocks actually on disk.

**It swallows permission errors.** A directory macOS won't let you read is
counted as zero, so the totals quietly fail to add up.

On an 8-core M2 over roughly 1.17M entries in `$HOME/Library`:


|                      | wall clock |
| -------------------- | ---------- |
| `du -sx ~/Library`   | 26.9s      |
| single-threaded guma | 26.5s      |
| guma                 | **6.7s**   |




## How it works

**Enumeration.** `opendir`/`readdir`/`lstat` costs `1 + N` syscalls per
directory. macOS has `getattrlistbulk(2)`, which returns many entries per
syscall, each packed with exactly the attributes requested — name, type,
allocated size, inode, device, link count, modification time and a per-entry
error field. `src/fs/attrlist.rs` wraps it, and is the only `unsafe` code
outside the volume queries in `src/fs/volume.rs`.

Two things about the packed reply are not obvious from the man page:
`ATTR_CMN_ERROR` is emitted immediately after `ATTR_CMN_RETURNED_ATTRS` rather
than in bit order, and the 64-bit fields land on 4-byte boundaries, so they need
unaligned reads.

**Traversal.** Directories are the unit of work in a `crossbeam-deque`
work-stealing pool. The tree is an append-only arena addressed by `u32` index —
no `Rc`, no `RefCell`, no lock over the shared graph. Sizes propagate up the
ancestor chain once per directory rather than once per file.

**And that is already the ceiling.** A stripped-down walker that issues the same
syscalls and does nothing else runs the same tree in 6.77s against the real
scanner's 6.68s. A scan spends about 11s of system time in 7s of wall clock, so
`getattrlistbulk` on APFS serialises at roughly 1.6 cores no matter how many
threads ask for work — which is why eight beats sixteen. `openat` from a
retained parent descriptor was tried, and is slower.

**Volume boundaries.** `st_dev` cannot be used to tell macOS volumes apart: the
firmlinked system and data volumes deliberately report the *same* device. A walk
from `/` therefore descends into `/System/Volumes/Data` and counts the whole
disk twice — 704 GB instead of 353 GB. guma consults the mount table instead.

**Agreeing with the Storage pane.** Three separate corrections were needed.
`statfs` reports container-wide block counts for every APFS volume, so
per-volume usage has to come from `ATTR_VOL_SPACEUSED`. A Mac's boot disk is one
container holding a sealed system volume *and* a data volume, and Settings adds
both while excluding the ~10 GB of Preboot/VM/Update helpers. And every figure
macOS shows a user is decimal, so reporting GiB made everything look 7% short.

**Colour is not decoration.** An entry's share of its directory drives both its  
percentage and its hue, on Dracula's ordered ramp, so a screen of numbers reads  
as a heat map before you read a word. Bars are drawn to eighth-cell precision —  
at whole-cell resolution an entry occupying a fiftieth of its parent rounds to  
zero and looks identical to an empty directory.

