//! Where a file's data is stored (FIEMAP) and sharing identical data
//! between files (FIDEDUPERANGE). Neither needs root. Struct layouts follow
//! `linux/fiemap.h` and `linux/fs.h`.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

// `libc::Ioctl` is `c_ulong` on glibc but `c_int` on musl (static builds).
const fn iowr(ty: u8, nr: u8, size: usize) -> libc::Ioctl {
    ((3u64 << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | nr as u64) as libc::Ioctl
}

const FS_IOC_FIEMAP: libc::Ioctl = iowr(b'f', 11, 32);
const FIDEDUPERANGE: libc::Ioctl = iowr(0x94, 54, 24);

/// The kernel can't say where this data is (yet).
const FIEMAP_EXTENT_UNKNOWN: u32 = 0x2;
/// Written but not yet given a place on disk.
const FIEMAP_EXTENT_DELALLOC: u32 = 0x4;
const FIEMAP_EXTENT_ENCODED: u32 = 0x8;
/// Stored inside the file's metadata, not in its own extent.
const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x200;
const FIEMAP_EXTENT_LAST: u32 = 0x1;

/// One stretch of a file and where it's stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Extent {
    /// Offset in the file.
    pub logical: u64,
    /// Address on the filesystem; only comparable within one filesystem.
    /// `None` when it has no address of its own (inline, not yet written).
    pub physical: Option<u64>,
    pub length: u64,
    /// Stored compressed (or otherwise encoded): `physical` is where the
    /// whole stored extent starts, which several parts may share.
    pub encoded: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FiemapExtent {
    fe_logical: u64,
    fe_physical: u64,
    fe_length: u64,
    fe_reserved64: [u64; 2],
    fe_flags: u32,
    fe_reserved: [u32; 3],
}

const BATCH: usize = 256;

#[repr(C)]
struct Fiemap {
    fm_start: u64,
    fm_length: u64,
    fm_flags: u32,
    fm_mapped_extents: u32,
    fm_extent_count: u32,
    fm_reserved: u32,
    fm_extents: [FiemapExtent; BATCH],
}

/// Every extent of the open file `fd`, in file order. Fails on filesystems
/// that can't tell (tmpfs, network filesystems).
pub fn extents(fd: BorrowedFd) -> io::Result<Vec<Extent>> {
    let mut out = Vec::new();
    let mut map = Box::new(Fiemap {
        fm_start: 0,
        fm_length: u64::MAX,
        fm_flags: 0,
        fm_mapped_extents: 0,
        fm_extent_count: BATCH as u32,
        fm_reserved: 0,
        fm_extents: [FiemapExtent::default(); BATCH],
    });
    let mut start = 0u64;
    loop {
        map.fm_start = start;
        map.fm_length = u64::MAX - start;
        map.fm_mapped_extents = 0;
        if unsafe { libc::ioctl(fd.as_raw_fd(), FS_IOC_FIEMAP, &mut *map) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = (map.fm_mapped_extents as usize).min(BATCH);
        if n == 0 {
            return Ok(out);
        }
        let mut last = false;
        for e in &map.fm_extents[..n] {
            let unplaced =
                FIEMAP_EXTENT_UNKNOWN | FIEMAP_EXTENT_DELALLOC | FIEMAP_EXTENT_DATA_INLINE;
            out.push(Extent {
                logical: e.fe_logical,
                physical: (e.fe_flags & unplaced == 0).then_some(e.fe_physical),
                length: e.fe_length,
                encoded: e.fe_flags & FIEMAP_EXTENT_ENCODED != 0,
            });
            last |= e.fe_flags & FIEMAP_EXTENT_LAST != 0;
        }
        let end = map.fm_extents[n - 1].fe_logical + map.fm_extents[n - 1].fe_length;
        if last || end <= start {
            return Ok(out);
        }
        start = end;
    }
}

#[repr(C)]
struct DedupeRange {
    src_offset: u64,
    src_length: u64,
    dest_count: u16,
    reserved1: u16,
    reserved2: u32,
    info: [DedupeRangeInfo; 1],
}

#[repr(C)]
#[derive(Default)]
struct DedupeRangeInfo {
    dest_fd: i64,
    dest_offset: u64,
    bytes_deduped: u64,
    status: i32,
    reserved: u32,
}

const FILE_DEDUPE_RANGE_DIFFERS: i32 = 1;
/// btrfs handles at most this much per request (and quietly does less).
const DEDUPE_CHUNK: u64 = 16 << 20;

/// What became of one dedupe request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deduped {
    /// The whole file now shares its data with the source.
    Done,
    /// The contents differ from `at` on: from there on nothing changed.
    Differs { at: u64 },
}

/// Make the first `len` bytes of `dest` share the storage of `src`. The
/// kernel compares both byte for byte (with both locked) and only shares
/// what is identical, so no data can change or be lost.
pub fn dedupe(src: BorrowedFd, dest: BorrowedFd, len: u64) -> io::Result<Deduped> {
    let mut off = 0;
    while off < len {
        let mut r = DedupeRange {
            src_offset: off,
            src_length: (len - off).min(DEDUPE_CHUNK),
            dest_count: 1,
            reserved1: 0,
            reserved2: 0,
            info: [DedupeRangeInfo {
                dest_fd: i64::from(dest.as_raw_fd()),
                dest_offset: off,
                ..Default::default()
            }],
        };
        if unsafe { libc::ioctl(src.as_raw_fd(), FIDEDUPERANGE, &mut r) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let info = &r.info[0];
        if info.status == FILE_DEDUPE_RANGE_DIFFERS {
            return Ok(Deduped::Differs { at: off });
        }
        if info.status < 0 {
            return Err(io::Error::from_raw_os_error(-info.status));
        }
        if info.bytes_deduped == 0 {
            return Err(io::Error::other("the filesystem stopped sharing data"));
        }
        off += info.bytes_deduped;
    }
    Ok(Deduped::Done)
}

/// Total length of the union of `(start, length)` ranges.
pub fn union_len(ranges: &mut [(u64, u64)]) -> u64 {
    ranges.sort_unstable();
    let mut total = 0;
    let mut cur: Option<(u64, u64)> = None;
    for &(s, l) in ranges.iter() {
        let e = s.saturating_add(l);
        match cur {
            Some((cs, ce)) if s <= ce => cur = Some((cs, ce.max(e))),
            _ => {
                if let Some((cs, ce)) = cur {
                    total += ce - cs;
                }
                cur = Some((s, e));
            }
        }
    }
    total + cur.map_or(0, |(s, e)| e - s)
}
