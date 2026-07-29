//! Volume capacity, so the header can put a scan in context.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub mount: PathBuf,
    /// Size of the APFS container, which sibling volumes share.
    pub total_bytes: u64,
    /// Space this volume alone occupies.
    pub used_bytes: u64,
    /// Space available to this user, excluding the container reserve.
    pub free_bytes: u64,
    /// Space occupied by every volume in this volume group.
    ///
    /// This is the figure the Storage pane shows. A Mac's boot disk is one
    /// APFS container holding a sealed system volume and a data volume, so
    /// neither one alone accounts for what the user sees.
    pub container_used_bytes: u64,
}

impl Volume {
    /// Free space as the Storage pane computes it: capacity minus what the
    /// volume group occupies. Larger than [`Volume::free_bytes`], which
    /// excludes blocks the container holds in reserve.
    pub fn container_free_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.container_used_bytes)
    }
}

/// `ATTR_VOL_SIZE` from `<sys/attr.h>`; the `libc` crate does not export it.
const ATTR_VOL_SIZE: libc::attrgroup_t = 0x0000_0004;

/// Capacity of the volume containing `path`.
///
/// `statfs` is not enough on APFS: every volume in a container reports the
/// container's block counts, so `/` and `/System/Volumes/Data` come back
/// identical and neither tells you what that volume actually occupies. The
/// per-volume figure lives in `ATTR_VOL_SPACEUSED`, which is what `df` reports.
pub fn for_path(path: &Path) -> io::Result<Volume> {
    let (mount, device) = mount_of(path)?;
    let record = volume_record(&mount)?;

    Ok(Volume {
        total_bytes: record.size,
        free_bytes: record.available,
        used_bytes: record.used,
        container_used_bytes: volume_group_used(&device).unwrap_or(record.used),
        mount,
    })
}

/// The four space figures APFS reports for one volume.
struct Record {
    size: u64,
    used: u64,
    available: u64,
}

/// Query one mount point for its space attributes.
fn volume_record(mount: &Path) -> io::Result<Record> {
    let cmount = CString::new(mount.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;

    let mut list: libc::attrlist = unsafe { std::mem::zeroed() };
    list.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    // ATTR_VOL_INFO is a marker carrying no data of its own; it tells the
    // kernel the rest of this group are volume attributes.
    list.volattr = libc::ATTR_VOL_INFO
        | ATTR_VOL_SIZE
        | libc::ATTR_VOL_SPACEFREE
        | libc::ATTR_VOL_SPACEAVAIL
        | libc::ATTR_VOL_SPACEUSED;

    // Four `off_t`s plus the leading length word, with room to spare.
    let mut buf = [0u8; 64];

    // SAFETY: `list` and `buf` are live and exclusively borrowed for the call,
    // and `cmount` is a valid NUL-terminated string that outlives it.
    let rc = unsafe {
        libc::getattrlist(
            cmount.as_ptr(),
            &mut list as *mut libc::attrlist as *mut std::ffi::c_void,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            buf.len(),
            // `FSOPT_PACK_INVAL_ATTRS` is rejected with EINVAL for volume
            // attributes, unlike the directory case. Every attribute requested
            // here is supported by APFS, so the packed layout is fixed anyway.
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    // Verified against a real reply: a 36-byte record holding the length word
    // then four `off_t`s — size, free, available, used — on 4-byte boundaries,
    // so the 64-bit reads are unaligned.
    let read = |offset: usize| crate::fs::attrlist::u64_at(&buf, offset).unwrap_or(0);
    Ok(Record {
        size: read(4),
        available: read(20),
        used: read(28),
    })
}

/// Volumes macOS keeps inside the boot container that the Storage pane does
/// not count. Including them overstates usage by roughly 10 GB.
const HELPER_MOUNTS: &[&str] = &[
    "/System/Volumes/Preboot",
    "/System/Volumes/VM",
    "/System/Volumes/Update",
    "/System/Volumes/Recovery",
    "/System/Volumes/iSCPreboot",
    "/System/Volumes/xarts",
    "/System/Volumes/Hardware",
];

/// Total space occupied by every volume in `device`'s volume group.
///
/// A Mac's boot disk is one APFS container holding a sealed system volume and
/// a data volume, plus helper volumes. The Storage pane's "used" figure is the
/// first two summed, which is why neither `statfs` nor a single volume's
/// `ATTR_VOL_SPACEUSED` ever matches it.
fn volume_group_used(device: &str) -> Option<u64> {
    let prefix = container_prefix(device)?;

    let mut total = 0u64;
    for mount in group_mounts(&prefix)? {
        if let Ok(record) = volume_record(&mount) {
            total += record.used;
        }
    }
    (total > 0).then_some(total)
}

/// The volume group's mount points, as last enumerated.
struct Group {
    /// The container these were collected for, so a query about a different
    /// disk is never answered from this one.
    prefix: String,
    mounts: Vec<PathBuf>,
    read_at: Instant,
}

/// How long the container's list of volumes is trusted before it is enumerated
/// again.
///
/// What changes every second is the figures, not which volumes they are summed
/// over: a Mac's boot container holds the same system and data volume from boot
/// to shutdown. Re-reading the mount table for every refresh cost a `getfsstat`
/// and a `String` per mounted filesystem on the thread that draws frames, to
/// arrive at the same four paths each time. Mounting something into the
/// container is rare, and when it happens the total simply catches up.
const GROUP_TTL: Duration = Duration::from_secs(30);

static GROUP: Mutex<Option<Group>> = Mutex::new(None);

/// Every volume in the container `prefix` names, minus the helpers.
///
/// Cached for [`GROUP_TTL`]; see there for why that is safe.
fn group_mounts(prefix: &str) -> Option<Vec<PathBuf>> {
    let mut cached = GROUP.lock().ok()?;
    if let Some(group) = cached.as_ref()
        && group.prefix == prefix
        && group.read_at.elapsed() < GROUP_TTL
    {
        return Some(group.mounts.clone());
    }

    let mounts: Vec<PathBuf> = mounted_filesystems()?
        .iter()
        .filter(|mount| c_str(&mount.f_mntfromname).starts_with(prefix))
        .map(|mount| c_str(&mount.f_mntonname))
        .filter(|path| !HELPER_MOUNTS.contains(&path.as_str()))
        .map(PathBuf::from)
        .collect();

    *cached = Some(Group {
        prefix: prefix.to_string(),
        mounts: mounts.clone(),
        read_at: Instant::now(),
    });
    Some(mounts)
}

/// Where every filesystem is mounted.
///
/// Needed because `st_dev` cannot be used to tell macOS volumes apart: the
/// firmlinked system and data volumes deliberately report the *same* device, so
/// a walk from `/` will happily descend into `/System/Volumes/Data` and count
/// the whole disk a second time. The mount table is the only thing that knows.
pub fn mount_points() -> Vec<PathBuf> {
    mounted_filesystems()
        .unwrap_or_default()
        .iter()
        .map(|mount| PathBuf::from(c_str(&mount.f_mntonname)))
        .collect()
}

/// Every mounted filesystem, into a buffer we own.
///
/// Deliberately not `getmntinfo(3)`: that returns a pointer to a single static
/// array, so two threads iterating it at once read each other's results. This
/// is called from the render loop while the scan threads are running, and the
/// race showed up immediately as tests reporting one volume's usage as the
/// whole group's.
fn mounted_filesystems() -> Option<Vec<libc::statfs>> {
    // SAFETY: a null buffer with zero size is the documented way to ask
    // `getfsstat` for the current count without writing anything.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return None;
    }

    // Room to spare in case a filesystem is mounted between the two calls.
    let capacity = count as usize + 8;
    let mut buffer: Vec<libc::statfs> = Vec::with_capacity(capacity);
    let size = (capacity * std::mem::size_of::<libc::statfs>()) as libc::c_int;

    // SAFETY: `buffer` has room for `capacity` records and `size` describes
    // exactly that much space.
    let filled = unsafe { libc::getfsstat(buffer.as_mut_ptr(), size, libc::MNT_NOWAIT) };
    if filled <= 0 {
        return None;
    }
    let filled = (filled as usize).min(capacity);
    // SAFETY: the kernel initialised `filled` records, which is within capacity.
    unsafe { buffer.set_len(filled) };
    Some(buffer)
}

/// `/dev/disk3s1` and `/dev/disk3s3s1` both belong to container `/dev/disk3s`.
///
/// Matching on the trailing `s` keeps `/dev/disk30s1` out of `/dev/disk3`'s
/// group, which a plain prefix comparison would not.
fn container_prefix(device: &str) -> Option<String> {
    let rest = device.strip_prefix("/dev/disk")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then(|| format!("/dev/disk{digits}s"))
}

fn c_str(raw: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = raw
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The mount point and device of the volume containing `path`.
///
/// Volume attributes may only be requested for a volume's root directory, so
/// an arbitrary path has to be resolved to its mount first.
fn mount_of(path: &Path) -> io::Result<(PathBuf, String)> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;

    // SAFETY: `buf` is a correctly sized, exclusively borrowed `statfs`, and
    // `cpath` is a valid NUL-terminated string that outlives the call.
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut buf) } != 0 {
        return Err(io::Error::last_os_error());
    }

    Ok((
        PathBuf::from(c_str(&buf.f_mntonname)),
        c_str(&buf.f_mntfromname),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_capacity_for_the_boot_volume() {
        let volume = for_path(Path::new("/")).unwrap();

        assert!(volume.total_bytes > 0, "a real volume has a size");
        assert!(
            volume.free_bytes <= volume.total_bytes,
            "free {} exceeds total {}",
            volume.free_bytes,
            volume.total_bytes
        );
        assert_eq!(volume.mount, Path::new("/"));
    }

    #[test]
    fn a_path_inside_a_volume_reports_that_volume_not_the_path() {
        let root = for_path(Path::new("/")).unwrap();
        let nested = for_path(Path::new("/usr/lib")).unwrap();

        assert_eq!(nested.total_bytes, root.total_bytes);
    }

    #[test]
    fn a_missing_path_is_an_error_rather_than_a_zeroed_volume() {
        assert!(for_path(Path::new("/no/such/place/at/all")).is_err());
    }

    /// `df`'s Used column for one mount, in bytes.
    fn df_used(mount: &str) -> u64 {
        let output = std::process::Command::new("df")
            .args(["-k", mount])
            .output()
            .expect("df should run");
        let text = String::from_utf8_lossy(&output.stdout);
        let fields: Vec<&str> = text.lines().nth(1).unwrap().split_whitespace().collect();
        fields[2].parse::<u64>().unwrap() * 1024
    }

    #[test]
    fn container_usage_covers_the_whole_volume_group() {
        let volume = for_path(Path::new("/")).unwrap();

        // The boot volume group is the sealed system volume plus the data
        // volume. Helper volumes (Preboot, VM, Update, Recovery) live in the
        // same container but are not part of what the Storage pane counts.
        let expected = df_used("/") + df_used("/System/Volumes/Data");

        let difference = volume.container_used_bytes.abs_diff(expected);
        assert!(
            difference < expected / 100,
            "container usage {} differs from system + data ({}) by more than 1%",
            volume.container_used_bytes,
            expected
        );
    }

    #[test]
    fn container_usage_exceeds_any_single_volume_but_fits_the_container() {
        let volume = for_path(Path::new("/")).unwrap();

        assert!(volume.container_used_bytes > volume.used_bytes);
        assert!(volume.container_used_bytes < volume.total_bytes);
    }

    #[test]
    fn storage_pane_arithmetic_holds() {
        let volume = for_path(Path::new("/")).unwrap();

        assert_eq!(
            volume.container_used_bytes + volume.container_free_bytes(),
            volume.total_bytes,
            "the Storage pane shows used + free = capacity"
        );
    }

    #[test]
    fn the_volume_group_is_the_container_minus_its_helpers() {
        let (_, device) = mount_of(Path::new("/")).unwrap();
        let prefix = container_prefix(&device).unwrap();

        let first = group_mounts(&prefix).unwrap();
        // The second call is answered from the cache; it has to describe the
        // same disk, or the figures would jump between refreshes.
        let second = group_mounts(&prefix).unwrap();

        assert_eq!(first, second);
        assert!(first.contains(&PathBuf::from("/")), "got {first:?}");
        assert!(
            first.contains(&PathBuf::from("/System/Volumes/Data")),
            "the data volume is half of what the Storage pane counts: {first:?}"
        );
        assert!(
            !first.contains(&PathBuf::from("/System/Volumes/Preboot")),
            "helper volumes share the container but are not part of the group: {first:?}"
        );
    }

    #[test]
    fn the_mount_table_knows_the_volumes_stat_cannot_tell_apart() {
        let mounts = mount_points();

        assert!(mounts.contains(&PathBuf::from("/")));
        assert!(
            mounts.contains(&PathBuf::from("/System/Volumes/Data")),
            "the data volume is a mount even though it shares / device"
        );
    }

    #[test]
    fn used_space_agrees_with_df() {
        // APFS keeps blocks that are neither in use nor available to this user,
        // so `total - available` overstates what is actually occupied. `df` is
        // an independent oracle for the right number.
        let volume = for_path(Path::new("/")).unwrap();

        let output = std::process::Command::new("df")
            .args(["-k", "/"])
            .output()
            .expect("df should run");
        let text = String::from_utf8_lossy(&output.stdout);
        let fields: Vec<&str> = text.lines().nth(1).unwrap().split_whitespace().collect();
        let df_used_bytes: u64 = fields[2].parse::<u64>().unwrap() * 1024;

        let difference = volume.used_bytes.abs_diff(df_used_bytes);
        assert!(
            difference < df_used_bytes / 100,
            "used {} differs from df's {} by more than 1%",
            volume.used_bytes,
            df_used_bytes
        );
    }
}
