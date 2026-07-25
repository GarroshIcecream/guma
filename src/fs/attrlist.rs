//! Bulk directory enumeration via macOS `getattrlistbulk(2)`.
//!
//! The portable `opendir`/`readdir`/`lstat` approach costs `1 + N` syscalls per
//! directory. `getattrlistbulk(2)` returns many entries per syscall, each packed
//! with exactly the attributes we ask for, so a directory of 1000 entries costs
//! a handful of syscalls instead of 1001.
//!
//! This is the only module in the crate containing `unsafe` code.

use std::ffi::{CString, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// `ATTR_CMN_ERROR` from `<sys/attr.h>`; the `libc` crate does not export it.
const ATTR_CMN_ERROR: libc::attrgroup_t = 0x2000_0000;

// `fsobj_type_t` values from `<sys/vnode.h>`.
const VREG: u32 = 1;
const VDIR: u32 = 2;
const VLNK: u32 = 5;

/// Attributes requested for every entry, in `<sys/attr.h>` bit order.
const COMMON_ATTRS: libc::attrgroup_t = libc::ATTR_CMN_RETURNED_ATTRS
    | libc::ATTR_CMN_NAME
    | libc::ATTR_CMN_DEVID
    | libc::ATTR_CMN_OBJTYPE
    | libc::ATTR_CMN_MODTIME
    | libc::ATTR_CMN_FILEID
    | ATTR_CMN_ERROR;
const FILE_ATTRS: libc::attrgroup_t = libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_ALLOCSIZE;

/// Size of the reply buffer handed to the kernel. Large enough that typical
/// directories are drained in one or two syscalls.
pub const BUF_SIZE: usize = 64 * 1024;

/// A reply buffer for [`BulkDir::open`], allocated once per worker.
///
/// The buffer is borrowed rather than owned because a scan opens one `BulkDir`
/// per directory: owning it meant allocating and zeroing 64 KB half a million
/// times on a whole-volume walk.
pub fn buffer() -> Vec<u8> {
    vec![0u8; BUF_SIZE]
}

/// What kind of filesystem object an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File,
    Symlink,
    Other,
}

/// One directory entry, with the attributes the scanner needs.
#[derive(Debug, Clone)]
pub struct Entry {
    /// Owned once here and moved into the tree, never cloned.
    pub name: Box<str>,
    pub kind: EntryKind,
    /// Bytes actually allocated on disk. Correct for sparse files, unlike `st_size`.
    pub alloc_size: u64,
    pub file_id: u64,
    pub dev_id: i32,
    pub link_count: u32,
    /// Last modification, as Unix seconds. Zero when the filesystem withheld it.
    pub modified: i64,
    /// Per-entry error reported by the filesystem, if any.
    pub error: Option<i32>,
}

/// A streaming iterator over a directory's entries.
pub struct BulkDir<'buf> {
    fd: OwnedFd,
    buf: &'buf mut [u8],
    /// Byte offset of the next undecoded entry within `buf`.
    cursor: usize,
    /// Entries still undecoded in the current buffer.
    remaining: usize,
    /// Set once the kernel reports the directory is exhausted.
    finished: bool,
}

impl<'buf> BulkDir<'buf> {
    /// Open `path` for enumeration, decoding into `buf`.
    pub fn open(path: &Path, buf: &'buf mut [u8]) -> io::Result<BulkDir<'buf>> {
        let cpath = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;

        // SAFETY: `cpath` is a valid NUL-terminated C string that outlives the call.
        let raw = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(BulkDir {
            // SAFETY: `raw` is a fresh, valid fd that we now solely own.
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
            buf,
            cursor: 0,
            remaining: 0,
            finished: false,
        })
    }

    fn attr_list() -> libc::attrlist {
        let mut list: libc::attrlist = unsafe { std::mem::zeroed() };
        list.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        list.commonattr = COMMON_ATTRS;
        list.fileattr = FILE_ATTRS;
        list
    }

    /// Refill `buf` from the kernel. Returns false once the directory is drained.
    fn fill(&mut self) -> io::Result<bool> {
        let mut list = Self::attr_list();

        // SAFETY: `list` and `buf` are live, correctly sized, and exclusively
        // borrowed for the duration of the call; `fd` is an open directory.
        let count = unsafe {
            libc::getattrlistbulk(
                self.fd.as_raw_fd(),
                &mut list as *mut libc::attrlist as *mut c_void,
                self.buf.as_mut_ptr() as *mut c_void,
                self.buf.len(),
                // PACK_INVAL_ATTRS makes the kernel emit every requested
                // attribute even when it does not apply (file attributes on a
                // directory, for instance), zero-filled. Without it the packed
                // layout would vary per entry and could not be decoded by
                // fixed offsets.
                libc::FSOPT_PACK_INVAL_ATTRS as u64,
            )
        };

        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        self.cursor = 0;
        self.remaining = count as usize;
        if count == 0 {
            self.finished = true;
        }
        Ok(count > 0)
    }
}

impl Iterator for BulkDir<'_> {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            if self.finished {
                return None;
            }
            match self.fill() {
                // `fill` only reports true when it produced at least one entry.
                Ok(true) => {}
                Ok(false) => return None,
                Err(e) => {
                    self.finished = true;
                    return Some(Err(e));
                }
            }
        }

        let start = self.cursor;
        let entry_len = match u32_at(self.buf, start) {
            Some(len) if len as usize >= 4 && start + len as usize <= self.buf.len() => {
                len as usize
            }
            _ => {
                self.finished = true;
                self.remaining = 0;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "getattrlistbulk returned a malformed entry length",
                )));
            }
        };

        self.cursor = start + entry_len;
        self.remaining -= 1;

        Some(Ok(decode_entry(&self.buf[start..start + entry_len])))
    }
}

/// Decode one packed entry. `bytes` starts at the entry's length field.
///
/// Fields appear in `<sys/attr.h>` bit order, except that the two "special"
/// attributes come first: `ATTR_CMN_RETURNED_ATTRS`, then `ATTR_CMN_ERROR`.
/// Because we pass `FSOPT_PACK_INVAL_ATTRS`, every attribute we requested
/// occupies space regardless of whether it applies, so the layout is fixed and
/// we advance by each field's size in turn.
///
/// Note that `ATTR_CMN_FILEID` and `ATTR_FILE_ALLOCSIZE` land on 4-byte but not
/// 8-byte boundaries, so the 64-bit reads must be unaligned.
fn decode_entry(bytes: &[u8]) -> Entry {
    let mut off = 4; // skip the entry length field

    // ATTR_CMN_RETURNED_ATTRS: an attribute_set_t of five bitmaps.
    let returned_common = u32_at(bytes, off).unwrap_or(0);
    off += std::mem::size_of::<libc::attribute_set_t>();

    // ATTR_CMN_ERROR: u32 errno, zero when the entry is fine.
    let raw_error = u32_at(bytes, off).unwrap_or(0);
    off += std::mem::size_of::<u32>();

    // ATTR_CMN_NAME: an attrreference_t pointing at a NUL-terminated string.
    let name = read_name(bytes, off);
    off += std::mem::size_of::<libc::attrreference_t>();

    // ATTR_CMN_DEVID: dev_t.
    let dev_id = u32_at(bytes, off).unwrap_or(0) as i32;
    off += std::mem::size_of::<libc::dev_t>();

    // ATTR_CMN_OBJTYPE: fsobj_type_t.
    let kind = match u32_at(bytes, off).unwrap_or(0) {
        VDIR => EntryKind::Dir,
        VREG => EntryKind::File,
        VLNK => EntryKind::Symlink,
        _ => EntryKind::Other,
    };
    off += std::mem::size_of::<u32>();

    // ATTR_CMN_MODTIME: struct timespec. Only the seconds are useful here.
    let modified = u64_at(bytes, off).unwrap_or(0) as i64;
    off += std::mem::size_of::<libc::timespec>();

    // ATTR_CMN_FILEID: u64.
    let file_id = u64_at(bytes, off).unwrap_or(0);
    off += std::mem::size_of::<u64>();

    // ATTR_FILE_LINKCOUNT: u32.
    let link_count = u32_at(bytes, off).unwrap_or(0);
    off += std::mem::size_of::<u32>();

    // ATTR_FILE_ALLOCSIZE: off_t.
    let alloc_size = u64_at(bytes, off).unwrap_or(0);

    // An entry the filesystem could not stat reports only its name and error;
    // the zero-filled remainder must not be mistaken for real data.
    let error = if raw_error != 0 {
        Some(raw_error as i32)
    } else {
        None
    };

    // If the kernel did not actually supply the type, we cannot trust `kind`.
    let kind = if returned_common & libc::ATTR_CMN_OBJTYPE != 0 {
        kind
    } else {
        EntryKind::Other
    };

    Entry {
        name,
        kind,
        alloc_size,
        file_id,
        dev_id,
        link_count,
        modified,
        error,
    }
}

/// Read the string an `attrreference_t` at `off` points to.
///
/// `attr_dataoffset` is relative to the reference's own address, and
/// `attr_length` counts the trailing NUL.
fn read_name(bytes: &[u8], off: usize) -> Box<str> {
    let empty = || Box::<str>::from("");
    let Some(data_off) = i32_at(bytes, off) else {
        return empty();
    };
    let Some(len) = u32_at(bytes, off + 4) else {
        return empty();
    };
    let Some(start) = off.checked_add_signed(data_off as isize) else {
        return empty();
    };
    let end = start.saturating_add(len as usize);
    if len == 0 || end > bytes.len() {
        return empty();
    }
    let raw = &bytes[start..end];
    let raw = raw.split(|&b| b == 0).next().unwrap_or(raw);
    // `Box::from(&str)` allocates exactly the name's length. Going through
    // `String` first left spare capacity and cost a reallocation per entry.
    match std::str::from_utf8(raw) {
        Ok(name) => Box::from(name),
        Err(_) => String::from_utf8_lossy(raw).into_owned().into_boxed_str(),
    }
}

pub(crate) fn u32_at(bytes: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    if end > bytes.len() {
        return None;
    }
    // SAFETY: bounds checked above; `read_unaligned` tolerates any alignment.
    Some(unsafe { std::ptr::read_unaligned(bytes[off..].as_ptr() as *const u32) })
}

fn i32_at(bytes: &[u8], off: usize) -> Option<i32> {
    u32_at(bytes, off).map(|v| v as i32)
}

pub(crate) fn u64_at(bytes: &[u8], off: usize) -> Option<u64> {
    let end = off.checked_add(8)?;
    if end > bytes.len() {
        return None;
    }
    // SAFETY: bounds checked above; `read_unaligned` tolerates any alignment.
    Some(unsafe { std::ptr::read_unaligned(bytes[off..].as_ptr() as *const u64) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_a_regular_file_with_its_allocated_size() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), vec![b'x'; 5000]).unwrap();

        let mut buf = buffer();
        let entries: Vec<Entry> = BulkDir::open(dir.path(), &mut buf)
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(&*entry.name, "hello.txt");
        assert_eq!(entry.kind, EntryKind::File);
        assert!(
            entry.alloc_size >= 5000,
            "allocated size {} should cover the 5000 bytes written",
            entry.alloc_size
        );
        assert_eq!(entry.link_count, 1);
        assert_eq!(entry.error, None);
    }

    #[test]
    fn reports_when_an_entry_was_last_modified() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("fresh.txt"), b"just written").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let mut buf = buffer();
        let entry = BulkDir::open(dir.path(), &mut buf)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();

        assert!(
            (entry.modified - now).abs() < 60,
            "modification time {} is not near now ({now})",
            entry.modified
        );
    }
}
