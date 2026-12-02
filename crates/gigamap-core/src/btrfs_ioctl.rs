//! Thin wrappers over the btrfs ioctls the sampler needs. All require root
//! (CAP_SYS_ADMIN). Struct layouts follow `linux/btrfs.h`.

use std::collections::HashMap;
use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::PathBuf;

const MAGIC: u64 = 0x94;

// `libc::Ioctl` is `c_ulong` on glibc but `c_int` on musl (static builds);
// the cast keeps the same 32 bits either way.
const fn iowr(nr: u64, size: usize) -> libc::Ioctl {
    ((3u64 << 30) | ((size as u64) << 16) | (MAGIC << 8) | nr) as libc::Ioctl
}

const TREE_SEARCH: libc::Ioctl = iowr(17, 4096);
const INO_LOOKUP: libc::Ioctl = iowr(18, 4096);
const INO_PATHS: libc::Ioctl = iowr(35, 56);
const LOGICAL_INO_V2: libc::Ioctl = iowr(59, 56);

pub const ROOT_TREE: u64 = 1;
pub const CHUNK_TREE: u64 = 3;
pub const FS_TREE: u64 = 5;
pub const FIRST_FREE_OBJECTID: u64 = 256;
pub const LAST_FREE_OBJECTID: u64 = -256i64 as u64;

pub const ROOT_TREE_DIR_OBJECTID: u64 = 6;

pub const DIR_ITEM_KEY: u32 = 84;
pub const ROOT_ITEM_KEY: u32 = 132;
pub const ROOT_BACKREF_KEY: u32 = 144;
pub const CHUNK_ITEM_KEY: u32 = 228;

pub const BLOCK_GROUP_DATA: u64 = 1;
pub const BLOCK_GROUP_SYSTEM: u64 = 2;
pub const BLOCK_GROUP_METADATA: u64 = 4;

pub const ROOT_SUBVOL_RDONLY: u64 = 1;

fn check(ret: libc::c_int) -> io::Result<()> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SearchKey {
    tree_id: u64,
    min_objectid: u64,
    max_objectid: u64,
    min_offset: u64,
    max_offset: u64,
    min_transid: u64,
    max_transid: u64,
    min_type: u32,
    max_type: u32,
    nr_items: u32,
    unused: u32,
    unused1: u64,
    unused2: u64,
    unused3: u64,
    unused4: u64,
}

const SEARCH_BUF: usize = 4096 - std::mem::size_of::<SearchKey>();

#[repr(C)]
struct SearchArgs {
    key: SearchKey,
    buf: [u8; SEARCH_BUF],
}

pub struct Item<'a> {
    pub objectid: u64,
    pub item_type: u32,
    pub offset: u64,
    pub data: &'a [u8],
}

fn rd_u64(b: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
}

fn rd_u32(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}

/// Iterate tree items with keys between (min_objectid, item_type, 0) and
/// (max_objectid, item_type, MAX), calling `f` for items of `item_type`.
pub fn tree_search(
    fd: BorrowedFd,
    tree_id: u64,
    min_objectid: u64,
    max_objectid: u64,
    item_type: u32,
    mut f: impl FnMut(&Item),
) -> io::Result<()> {
    let mut key = SearchKey {
        tree_id,
        min_objectid,
        max_objectid,
        min_offset: 0,
        max_offset: u64::MAX,
        min_transid: 0,
        max_transid: u64::MAX,
        min_type: item_type,
        max_type: item_type,
        ..Default::default()
    };
    let mut args = Box::new(SearchArgs {
        key,
        buf: [0; SEARCH_BUF],
    });
    loop {
        key.nr_items = 4096;
        args.key = key;
        check(unsafe { libc::ioctl(fd.as_raw_fd(), TREE_SEARCH, &mut *args) })?;
        let n = args.key.nr_items;
        if n == 0 {
            return Ok(());
        }
        let mut pos = 0;
        let mut last = (0, 0, 0);
        for _ in 0..n {
            let b = &args.buf;
            let objectid = rd_u64(b, pos + 8);
            let offset = rd_u64(b, pos + 16);
            let ty = rd_u32(b, pos + 24);
            let len = rd_u32(b, pos + 28) as usize;
            pos += 32;
            if ty == item_type {
                f(&Item {
                    objectid,
                    item_type: ty,
                    offset,
                    data: &b[pos..pos + len],
                });
            }
            pos += len;
            last = (objectid, ty, offset);
        }
        // Keys are compared as (objectid, type, offset) tuples: continue
        // right after the last one returned.
        let (o, t, off) = last;
        let next = if off < u64::MAX {
            (o, t, off + 1)
        } else if t < u32::from(u8::MAX) {
            (o, t + 1, 0)
        } else if o < u64::MAX {
            (o + 1, 0, 0)
        } else {
            return Ok(());
        };
        if (next.0, next.1) > (max_objectid, item_type) {
            return Ok(());
        }
        (key.min_objectid, key.min_type, key.min_offset) = next;
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Chunk {
    pub logical: u64,
    pub length: u64,
    pub flags: u64,
}

pub fn chunks(fd: BorrowedFd) -> io::Result<Vec<Chunk>> {
    let mut out = Vec::new();
    tree_search(fd, CHUNK_TREE, 256, 256, CHUNK_ITEM_KEY, |it| {
        out.push(Chunk {
            logical: it.offset,
            length: rd_u64(it.data, 0),
            flags: rd_u64(it.data, 24),
        });
    })?;
    Ok(out)
}

/// Ids of all subvolumes (excluding the top-level, id 5).
pub fn subvolume_ids(fd: BorrowedFd) -> io::Result<Vec<u64>> {
    let mut ids = Vec::new();
    tree_search(
        fd,
        ROOT_TREE,
        FIRST_FREE_OBJECTID,
        LAST_FREE_OBJECTID,
        ROOT_ITEM_KEY,
        |it| {
            if ids.last() != Some(&it.objectid) {
                ids.push(it.objectid);
            }
        },
    )?;
    Ok(ids)
}

/// Parent subvolume id, containing directory inode and name of a subvolume.
pub fn root_backref(fd: BorrowedFd, id: u64) -> io::Result<Option<(u64, u64, String)>> {
    let mut found = None;
    tree_search(fd, ROOT_TREE, id, id, ROOT_BACKREF_KEY, |it| {
        if found.is_none() && it.data.len() >= 18 {
            let dirid = rd_u64(it.data, 0);
            let name_len = u16::from_ne_bytes([it.data[16], it.data[17]]) as usize;
            let name = String::from_utf8_lossy(&it.data[18..18 + name_len]).into_owned();
            found = Some((it.offset, dirid, name));
        }
    })?;
    Ok(found)
}

/// What the root tree records about one subvolume.
#[derive(Debug, Clone)]
pub struct RootInfo {
    pub id: u64,
    pub flags: u64,
    pub uuid: [u8; 16],
    /// Set when the subvolume was made as a snapshot of another one.
    pub parent_uuid: [u8; 16],
    /// Set when it was received with `btrfs receive` (backups).
    pub received_uuid: [u8; 16],
    /// Creation time, seconds since the Unix epoch.
    pub otime: Option<i64>,
}

/// Root items of all subvolumes (excluding the top level).
pub fn root_items(fd: BorrowedFd) -> io::Result<Vec<RootInfo>> {
    let mut out: Vec<RootInfo> = Vec::new();
    tree_search(
        fd,
        ROOT_TREE,
        FIRST_FREE_OBJECTID,
        LAST_FREE_OBJECTID,
        ROOT_ITEM_KEY,
        |it| {
            let d = it.data;
            if out.last().is_some_and(|r| r.id == it.objectid) || d.len() < 216 {
                return;
            }
            // The uuid/time fields only exist in the newer, longer item and
            // are only valid when generation_v2 matches generation.
            let v2 = d.len() >= 351 && rd_u64(d, 239) == rd_u64(d, 160);
            let uuid = |at: usize| -> [u8; 16] {
                if v2 {
                    d[at..at + 16].try_into().unwrap()
                } else {
                    [0; 16]
                }
            };
            out.push(RootInfo {
                id: it.objectid,
                flags: rd_u64(d, 208),
                uuid: uuid(247),
                parent_uuid: uuid(263),
                received_uuid: uuid(279),
                otime: v2.then(|| rd_u64(d, 339) as i64).filter(|t| *t > 0),
            });
        },
    )?;
    Ok(out)
}

/// The subvolume mounted when no `subvol=` option is given (what boots,
/// on systems that roll back by switching it).
pub fn default_subvolume(fd: BorrowedFd) -> io::Result<u64> {
    let mut id = FS_TREE;
    tree_search(
        fd,
        ROOT_TREE,
        ROOT_TREE_DIR_OBJECTID,
        ROOT_TREE_DIR_OBJECTID,
        DIR_ITEM_KEY,
        |it| {
            let d = it.data;
            if d.len() >= 30 {
                let name_len = u16::from_ne_bytes([d[27], d[28]]) as usize;
                if d.get(30..30 + name_len) == Some(b"default".as_slice()) {
                    id = rd_u64(d, 0);
                }
            }
        },
    )?;
    Ok(id)
}

/// Path from the top level of each subvolume in `ids` that has one
/// (subvolumes queued for deletion don't). Includes the top level as `/`.
pub fn subvolume_paths(fd: BorrowedFd, ids: &[u64]) -> HashMap<u64, PathBuf> {
    fn path_of(
        fd: BorrowedFd,
        id: u64,
        paths: &mut HashMap<u64, Option<PathBuf>>,
        depth: u32,
    ) -> Option<PathBuf> {
        if let Some(p) = paths.get(&id) {
            return p.clone();
        }
        let p = (|| {
            if depth > 64 {
                return None;
            }
            let (parent, dirid, name) = root_backref(fd, id).ok()??;
            let parent_path = path_of(fd, parent, paths, depth + 1)?;
            let dir = ino_lookup(fd, parent, dirid).ok()?;
            Some(parent_path.join(dir).join(name))
        })();
        paths.insert(id, p.clone());
        p
    }
    let mut paths = HashMap::from([(FS_TREE, Some(PathBuf::from("/")))]);
    for &id in ids {
        path_of(fd, id, &mut paths, 0);
    }
    paths
        .into_iter()
        .filter_map(|(id, p)| Some((id, p?)))
        .collect()
}

#[repr(C)]
struct InoLookupArgs {
    treeid: u64,
    objectid: u64,
    name: [u8; 4080],
}

/// Path of directory `objectid` inside subvolume `treeid`, relative to that
/// subvolume's root (empty for the root itself).
pub fn ino_lookup(fd: BorrowedFd, treeid: u64, objectid: u64) -> io::Result<PathBuf> {
    let mut args = Box::new(InoLookupArgs {
        treeid,
        objectid,
        name: [0; 4080],
    });
    check(unsafe { libc::ioctl(fd.as_raw_fd(), INO_LOOKUP, &mut *args) })?;
    let s = CStr::from_bytes_until_nul(&args.name)
        .map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(PathBuf::from(s.trim_end_matches('/')))
}

/// Id of the subvolume `fd` is in. Works without root.
pub fn subvolume_id_of(fd: BorrowedFd) -> io::Result<u64> {
    let mut args = Box::new(InoLookupArgs {
        treeid: 0,
        objectid: FIRST_FREE_OBJECTID,
        name: [0; 4080],
    });
    check(unsafe { libc::ioctl(fd.as_raw_fd(), INO_LOOKUP, &mut *args) })?;
    Ok(args.treeid)
}

#[repr(C)]
struct LogicalInoArgs {
    logical: u64,
    size: u64,
    reserved: [u64; 3],
    flags: u64,
    inodes: u64,
}

#[repr(C)]
struct InoPathArgs {
    inum: u64,
    size: u64,
    reserved: [u64; 4],
    fspath: u64,
}

const IGNORE_OFFSET: u64 = 1;

/// Reusable buffers for the per-sample ioctls.
pub struct Buffers {
    logical: Vec<u64>,
    paths: Vec<u64>,
}

impl Default for Buffers {
    fn default() -> Self {
        Self {
            logical: vec![0; 64 * 1024 / 8],
            paths: vec![0; 16 * 1024 / 8],
        }
    }
}

/// A file extent reference: (inode, subvolume).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ref {
    pub inum: u64,
    pub root: u64,
}

/// Every (inode, subvolume) referencing the extent at `logical`. Empty if
/// the address is unused space inside a chunk. `truncated` is set if the
/// extent had more references than fit.
pub fn logical_ino(
    fd: BorrowedFd,
    logical: u64,
    bufs: &mut Buffers,
    out: &mut Vec<Ref>,
) -> io::Result<bool> {
    out.clear();
    loop {
        let size = bufs.logical.len() * 8;
        let mut args = LogicalInoArgs {
            logical,
            size: size as u64,
            reserved: [0; 3],
            flags: IGNORE_OFFSET,
            inodes: bufs.logical.as_mut_ptr() as u64,
        };
        let ret = unsafe { libc::ioctl(fd.as_raw_fd(), LOGICAL_INO_V2, &mut args) };
        if ret < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ENOENT) => Ok(false),
                _ => Err(e),
            };
        }
        let head = bufs.logical[0].to_ne_bytes();
        let bytes_missing = u32::from_ne_bytes(head[4..8].try_into().unwrap());
        let elem_cnt = u32::from_ne_bytes(bufs.logical[1].to_ne_bytes()[0..4].try_into().unwrap());
        if bytes_missing > 0 && size < 16 * 1024 * 1024 {
            let grow = (size + bytes_missing as usize)
                .next_power_of_two()
                .min(16 * 1024 * 1024);
            bufs.logical.resize(grow / 8, 0);
            continue;
        }
        let vals = &bufs.logical[2..2 + elem_cnt as usize];
        for t in vals.chunks_exact(3) {
            out.push(Ref {
                inum: t[0],
                root: t[2],
            });
        }
        return Ok(bytes_missing > 0);
    }
}

/// Paths of inode `inum` relative to the subvolume `fd` is in (several if
/// hard-linked).
pub fn ino_paths(fd: BorrowedFd, inum: u64, bufs: &mut Buffers) -> io::Result<Vec<PathBuf>> {
    let size = bufs.paths.len() * 8;
    let mut args = InoPathArgs {
        inum,
        size: size as u64,
        reserved: [0; 4],
        fspath: bufs.paths.as_mut_ptr() as u64,
    };
    check(unsafe { libc::ioctl(fd.as_raw_fd(), INO_PATHS, &mut args) })?;
    let elem_cnt =
        u32::from_ne_bytes(bufs.paths[1].to_ne_bytes()[0..4].try_into().unwrap()) as usize;
    // val[i] is a byte offset from the start of val[] to a NUL-terminated path.
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(bufs.paths.as_ptr().cast::<u8>(), size) };
    let base = 16;
    let mut out = Vec::with_capacity(elem_cnt);
    for i in 0..elem_cnt {
        let off = bufs.paths[2 + i] as usize;
        if let Some(s) = bytes
            .get(base + off..)
            .and_then(|b| CStr::from_bytes_until_nul(b).ok())
        {
            out.push(PathBuf::from(s.to_string_lossy().into_owned()));
        }
    }
    Ok(out)
}

const SUBVOL_GETFLAGS: libc::Ioctl =
    ((2u64 << 30) | (8u64 << 16) | (MAGIC << 8) | 25) as libc::Ioctl;

/// Whether the subvolume `fd` is the root of is read-only. Works without root.
pub fn subvolume_read_only(fd: BorrowedFd) -> io::Result<bool> {
    let mut flags = 0u64;
    check(unsafe { libc::ioctl(fd.as_raw_fd(), SUBVOL_GETFLAGS, &mut flags) })?;
    // The ioctl's flag bit differs from the root item's.
    const SUBVOL_RDONLY: u64 = 1 << 1;
    Ok(flags & SUBVOL_RDONLY != 0)
}

pub const EXTENT_TREE: u64 = 2;
/// Holds the block group items instead of the extent tree when the
/// filesystem has the `block_group_tree` feature.
pub const BLOCK_GROUP_TREE: u64 = 11;
pub const BLOCK_GROUP_ITEM_KEY: u32 = 192;

/// Bytes in use inside the chunk at `logical` with this `length`, from its
/// block group item in `tree` ([`EXTENT_TREE`] or [`BLOCK_GROUP_TREE`]).
pub fn block_group_used(
    fd: BorrowedFd,
    tree: u64,
    logical: u64,
    length: u64,
) -> io::Result<Option<u64>> {
    let mut used = None;
    tree_search(fd, tree, logical, logical, BLOCK_GROUP_ITEM_KEY, |it| {
        if it.offset == length && it.data.len() >= 8 {
            used = Some(rd_u64(it.data, 0));
        }
    })?;
    Ok(used)
}

/// Chunks a running balance expects to move, has looked at, and has moved.
#[derive(Debug, Clone, Copy, Default)]
pub struct BalanceStat {
    pub expected: u64,
    pub considered: u64,
    pub completed: u64,
}

// _IOR(0x94, 34, struct btrfs_ioctl_balance_args): 1024 bytes.
const BALANCE_PROGRESS: libc::Ioctl =
    ((2u64 << 30) | (1024u64 << 16) | (MAGIC << 8) | 34) as libc::Ioctl;

/// Progress of the balance running on the filesystem `fd` is on, or `None`
/// when none is running.
pub fn balance_progress(fd: BorrowedFd) -> io::Result<Option<BalanceStat>> {
    // flags, state, then data/meta/sys filter args (136 bytes each), then
    // the progress counters at byte 424.
    let mut args = [0u64; 128];
    let ret = unsafe { libc::ioctl(fd.as_raw_fd(), BALANCE_PROGRESS, args.as_mut_ptr()) };
    if ret < 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENOTCONN) => Ok(None),
            _ => Err(e),
        };
    }
    Ok(Some(BalanceStat {
        expected: args[53],
        considered: args[54],
        completed: args[55],
    }))
}
