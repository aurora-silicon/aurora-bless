// SPDX-License-Identifier: MIT
use std::{
    borrow::Cow,
    fmt::{Debug, Display, Formatter},
};

pub mod mtd;
pub mod window;

pub mod v1v2;
pub mod v3;

fn chrp_checksum_add(lhs: u8, rhs: u8) -> u8 {
    let (out, carry) = lhs.overflowing_add(rhs);
    if carry {
        out + 1
    } else {
        out
    }
}

fn slice_rstrip<'a, T: PartialEq<T>>(mut ts: &'a [T], t: &T) -> &'a [T] {
    while let Some(last) = ts.last() {
        if last == t {
            ts = ts.split_last().unwrap().1;
        } else {
            break;
        }
    }
    ts
}

fn slice_find<T: PartialEq<T>>(ts: &[T], t: &T) -> Option<usize> {
    let mut ret = None;
    for (i, v) in ts.iter().enumerate() {
        if v == t {
            ret = Some(i);
            break;
        }
    }
    ret
}

#[derive(Debug)]
pub enum Error {
    ParseError,
    SectionTooBig,
    ApplyError(std::io::Error),
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, PartialEq)]
pub enum VarType {
    Common,
    System,
}

impl Display for VarType {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            &VarType::Common => write!(f, "common"),
            &VarType::System => write!(f, "system"),
        }
    }
}


/// Read the minimal bytes needed for read-only parsing of an NVRAM image or
/// MTD device. For v3 NVRAM this scans only the 24-byte bank headers and reads
/// the used prefix of the active bank instead of the full 1 MiB device; for
/// v1/v2 or non-seekable streams it falls back to reading the whole input.
pub fn read_active_image<R: std::io::Read + std::io::Seek>(r: &mut R) -> std::io::Result<Vec<u8>> {
    if let Ok(total_len) = r.seek(std::io::SeekFrom::End(0)) {
        if let Some(active) = v3::read_active_partition(r, total_len)? {
            return Ok(active);
        }
        let _ = r.seek(std::io::SeekFrom::Start(0));
    }
    let mut data = Vec::new();
    r.read_to_end(&mut data)?;
    Ok(data)
}

/// Open `path` read-only and read only the active NVRAM image bytes needed for
/// read-only variable lookups.
pub fn read_active_image_path(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    read_active_image(&mut file)
}

pub fn nvram_parse<'a>(nvr: &'a [u8]) -> Result<Box<dyn Nvram<'a> + 'a>> {
    match (v3::Nvram::parse(nvr), v1v2::Nvram::parse(nvr)) {
        (Ok(nvram_v3), Err(_)) => Ok(Box::new(nvram_v3)),
        (Err(_), Ok(nvram_v1v2)) => Ok(Box::new(nvram_v1v2)),
        _ => Err(Error::ParseError),
    }
}

pub trait NvramWriter {
    fn erase_if_needed(&mut self, offset: u32, size: usize) -> std::io::Result<()>;
    fn write_all(&mut self, offset: u32, buf: &[u8]) -> std::io::Result<()>;
    /// Read back what was written and fail if it is not `buf`.
    fn verify(&mut self, offset: u32, buf: &[u8]) -> std::io::Result<()>;
}

pub trait Nvram<'a> {
    fn prepare_for_write(&mut self);
    fn active_part_mut(&mut self) -> &mut dyn Partition<'a>;
    fn partitions(&self) -> Box<dyn Iterator<Item = &dyn Partition<'a>> + '_>;
    fn serialize(&self) -> Result<Vec<u8>>;
    fn apply(&mut self, w: &mut dyn NvramWriter) -> Result<()>;
}

pub trait Partition<'a>: Display {
    fn variables(&self) -> Box<dyn Iterator<Item = &dyn Variable<'a>> + '_>;
    fn get_variable(&self, key: &[u8], typ: VarType) -> Option<&dyn Variable<'a>>;
    fn insert_variable(&mut self, key: &[u8], value: Cow<'a, [u8]>, typ: VarType);
    fn remove_variable(&mut self, key: &[u8], typ: VarType);
    /// Variables that are in use but whose value does not match its checksum.
    /// They count as not set. Formats without such a checksum have none.
    fn damaged(&self) -> Vec<String> {
        Vec::new()
    }
}

pub trait Variable<'a>: Display {
    fn value(&self) -> Cow<'a, [u8]>;
}
