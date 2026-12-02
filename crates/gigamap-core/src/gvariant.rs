//! Just enough of GVariant's binary format to read ostree's objects
//! (commits and directory listings). See the "GVariant serialisation"
//! section of the GLib docs; only the parts ostree's types need are here.
//!
//! Variable-size values are located through "framing offsets": little-endian
//! integers at the end of their container, whose width depends on the
//! container's total size.

/// One member of a struct: its alignment, and its size if it is fixed.
#[derive(Clone, Copy)]
pub struct Member {
    pub align: usize,
    pub fixed: Option<usize>,
}

/// A variable-size member aligned to 1 (`s`, `ay`, `a(say)`…).
pub const VAR: Member = Member {
    align: 1,
    fixed: None,
};

fn offset_size(len: usize) -> usize {
    match len {
        0..=0xff => 1,
        0x100..=0xffff => 2,
        0x1_0000..=0xffff_ffff => 4,
        _ => 8,
    }
}

fn read_offset(data: &[u8], pos: usize, size: usize) -> Option<usize> {
    let b = data.get(pos..pos + size)?;
    let mut v = 0u64;
    for (i, byte) in b.iter().enumerate() {
        v |= (*byte as u64) << (8 * i);
    }
    usize::try_from(v).ok()
}

fn align_up(pos: usize, align: usize) -> usize {
    pos.div_ceil(align) * align
}

/// Split a serialized struct into its members. `None` if the data is malformed.
pub fn struct_members<'a>(data: &'a [u8], members: &[Member]) -> Option<Vec<&'a [u8]>> {
    let osize = offset_size(data.len());
    // Every variable-size member except the last has a framing offset, stored
    // at the end of the struct in reverse order (the first member's last).
    let n_offsets = members
        .iter()
        .take(members.len().saturating_sub(1))
        .filter(|m| m.fixed.is_none())
        .count();
    let body_end = data.len().checked_sub(n_offsets * osize)?;
    let mut out = Vec::with_capacity(members.len());
    let mut pos = 0;
    let mut used = 0;
    for (i, m) in members.iter().enumerate() {
        pos = align_up(pos, m.align);
        let end = match m.fixed {
            Some(n) => pos + n,
            None if i + 1 == members.len() => body_end,
            None => {
                used += 1;
                read_offset(data, data.len() - used * osize, osize)?
            }
        };
        if pos > end || end > body_end {
            return None;
        }
        out.push(&data[pos..end]);
        pos = end;
    }
    Some(out)
}

/// The elements of an array whose element type has a variable size.
pub fn var_array(data: &[u8], align: usize) -> Option<Vec<&[u8]>> {
    if data.is_empty() {
        return Some(Vec::new());
    }
    let osize = offset_size(data.len());
    let table_start = read_offset(data, data.len().checked_sub(osize)?, osize)?;
    let table = data.get(table_start..)?;
    if table.len() % osize != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(table.len() / osize);
    let mut pos = 0;
    for i in 0..table.len() / osize {
        let end = read_offset(table, i * osize, osize)?;
        pos = align_up(pos, align);
        if pos > end || end > table_start {
            return None;
        }
        out.push(&data[pos..end]);
        pos = end;
    }
    Some(out)
}

/// A serialized `s` (nul-terminated).
pub fn string(data: &[u8]) -> Option<&str> {
    std::str::from_utf8(data.strip_suffix(b"\0")?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_struct_and_array() {
        // a(say) holding ("ab", [1, 2]) and ("c", []), built by hand:
        // element 1: "ab\0" [1,2] + offset 3  → 6 bytes
        // element 2: "c\0" + offset 2         → 3 bytes
        // array: elements, then end offsets 6, 9
        let data = [b'a', b'b', 0, 1, 2, 3, b'c', 0, 2, 6, 9];
        let elems = var_array(&data, 1).unwrap();
        assert_eq!(elems.len(), 2);
        let e0 = struct_members(elems[0], &[VAR, VAR]).unwrap();
        assert_eq!(string(e0[0]), Some("ab"));
        assert_eq!(e0[1], &[1, 2]);
        let e1 = struct_members(elems[1], &[VAR, VAR]).unwrap();
        assert_eq!((string(e1[0]), e1[1].len()), (Some("c"), 0));
    }
}
