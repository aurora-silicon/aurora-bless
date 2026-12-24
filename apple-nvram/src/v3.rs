use std::{
    borrow::Cow,
    fmt::{Display, Formatter},
    ops::ControlFlow,
};

use crate::{Error, VarType};

// https://github.com/apple-oss-distributions/xnu/blob/main/iokit/Kernel/IONVRAMV3Handler.cpp#L630

const VARIABLE_STORE_SIGNATURE: &[u8; 4] = b"3VVN";
const VARIABLE_STORE_VERSION: u8 = 0x1;
const VARIABLE_DATA: u16 = 0x55AA;

const PARTITION_SIZE: usize = 0x10000;
const STORE_HEADER_SIZE: usize = 24;
const VAR_HEADER_SIZE: usize = 36;
/// Bytes of `VARIABLE_STORE_SIGNATURE` and `VARIABLE_DATA`. A reader ignores a bank or a record without them.
const STORE_MARK: usize = 4;
const VAR_MARK: usize = 2;
const VAR_ADDED: u8 = 0x7F;
const VAR_IN_DELETED_TRANSITION: u8 = 0xFE;
const VAR_DELETED: u8 = 0xFD;

const APPLE_COMMON_VARIABLE_GUID: &[u8; 16] = &[
    0x7C, 0x43, 0x61, 0x10, 0xAB, 0x2A, 0x4B, 0xBB, 0xA8, 0x80, 0xFE, 0x41, 0x99, 0x5C, 0x9F, 0x82,
];
const APPLE_SYSTEM_VARIABLE_GUID: &[u8; 16] = &[
    0x40, 0xA0, 0xDD, 0xD2, 0x77, 0xF8, 0x43, 0x92, 0xB4, 0xA3, 0x1E, 0x73, 0x04, 0x20, 0x65, 0x16,
];

#[derive(Debug, Default, Clone)]
enum Slot<T> {
    Valid(T),
    Invalid,
    #[default]
    Empty,
}

impl<T> Slot<T> {
    pub const fn as_ref(&self) -> Slot<&T> {
        match self {
            Slot::Valid(v) => Slot::Valid(v),
            Slot::Invalid => Slot::Invalid,
            Slot::Empty => Slot::Empty,
        }
    }

    pub fn as_mut(&mut self) -> Slot<&mut T> {
        match self {
            Slot::Valid(v) => Slot::Valid(v),
            Slot::Invalid => Slot::Invalid,
            Slot::Empty => Slot::Empty,
        }
    }

    pub fn unwrap(self) -> T {
        match self {
            Slot::Valid(v) => v,
            Slot::Invalid => panic!("called `Slot::unwrap()` on an `Invalid` value"),
            Slot::Empty => panic!("called `Slot::unwrap()` on an `Empty` value"),
        }
    }

    pub fn empty(&self) -> bool {
        match self {
            Slot::Empty => true,
            _ => false,
        }
    }
}

/// Write `data`, its first `mark` bytes last and only if the rest reads back right.
/// No reader looks at the rest without them, so a write that is cut short changes nothing.
fn write_marked(
    w: &mut dyn crate::NvramWriter,
    offset: usize,
    data: &[u8],
    mark: usize,
) -> std::io::Result<()> {
    let rest = (offset + mark) as u32;
    w.write_all(rest, &data[mark..])?;
    w.verify(rest, &data[mark..])?;
    w.write_all(offset as u32, &data[..mark])
}

#[derive(Debug)]
pub struct Nvram<'a> {
    partitions: Vec<Slot<Partition<'a>>>,
    active: usize,
}

impl<'a> Nvram<'a> {
    pub fn parse(nvr: &'a [u8]) -> crate::Result<Nvram<'a>> {
        let partition_count = nvr.len() / PARTITION_SIZE;
        let mut partitions = vec![Default::default(); partition_count];
        let mut active = 0;
        let mut max_gen = 0;
        let mut valid_partitions = 0;

        for i in 0..partition_count {
            let offset = i * PARTITION_SIZE;
            if offset >= nvr.len() {
                break;
            }
            match Partition::parse(&nvr[offset..offset + PARTITION_SIZE]) {
                Ok(p) => {
                    let p_gen = p.generation();
                    if valid_partitions == 0 || p_gen > max_gen {
                        active = i;
                        max_gen = p_gen;
                    }
                    partitions[i] = Slot::Valid(p);
                    valid_partitions += 1;
                }
                Err(V3Error::Empty) => {
                    partitions[i] = Slot::Empty;
                }
                Err(_) => {
                    partitions[i] = Slot::Invalid;
                }
            }
        }

        if valid_partitions == 0 {
            return Err(Error::ParseError);
        }

        Ok(Nvram { partitions, active })
    }

    fn partitions(&self) -> impl Iterator<Item = &Partition<'a>> {
        self.partitions.iter().filter_map(|x| match x {
            Slot::Valid(p) => Some(p),
            Slot::Invalid => None,
            Slot::Empty => None,
        })
    }

    fn active_part(&self) -> &Partition<'a> {
        self.partitions[self.active].as_ref().unwrap()
    }

    #[cfg(test)]
    fn active_part_mut(&mut self) -> &mut Partition<'a> {
        self.partitions[self.active].as_mut().unwrap()
    }
}

impl<'a> crate::Nvram<'a> for Nvram<'a> {
    fn serialize(&self) -> crate::Result<Vec<u8>> {
        let mut v = Vec::with_capacity(self.partitions.len() * PARTITION_SIZE);
        for p in self.partitions() {
            p.serialize(&mut v)?;
        }
        Ok(v)
    }

    fn prepare_for_write(&mut self) {
        // nop
    }

    fn partitions(&self) -> Box<dyn Iterator<Item = &dyn crate::Partition<'a>> + '_> {
        Box::new(self.partitions().map(|p| p as &dyn crate::Partition<'a>))
    }

    fn active_part_mut(&mut self) -> &mut dyn crate::Partition<'a> {
        self.partitions[self.active].as_mut().unwrap()
    }

    fn apply(&mut self, w: &mut dyn crate::NvramWriter) -> crate::Result<()> {
        let ap = self.active_part();
        // there aren't really any sections in v3 but the store header still
        // specifies limits for maximum combined size of each kind of variable
        if ap.system_used() > ap.system_size() {
            return Err(Error::SectionTooBig);
        }
        if ap.common_used() > ap.common_size() {
            return Err(Error::SectionTooBig);
        }

        // if total size is too big, copy added variables to the next bank
        if ap.total_used() <= ap.usable_size() {
            let offset = self.active * PARTITION_SIZE;
            let used = ap.total_used();
            let mut data = Vec::with_capacity(ap.header.size());
            ap.serialize(&mut data)?;
            // New records first, then the state of those they replace: a value
            // is there at any time, also if the write is cut short.
            let (stored, added) = data[..used].split_at(ap.stored_end);
            if !added.is_empty() {
                write_marked(w, offset + stored.len(), added, VAR_MARK)
                    .map_err(Error::ApplyError)?;
            }
            w.write_all(offset as u32, stored)
                .map_err(Error::ApplyError)?;
            self.partitions[self.active].as_mut().unwrap().stored_end = used;
        } else {
            // must only clone 0x7F variables to the next partition
            let cloned = ap.clone_active()?;
            // we could still have too many active variables: check against the
            // declared store size before erasing the target bank or mutating state
            if cloned.total_used() > cloned.header.size() {
                return Err(Error::SectionTooBig);
            }
            let new_active = (self.active + 1) % self.partitions.len();
            let offset = new_active * PARTITION_SIZE;
            let mut data = Vec::with_capacity(cloned.header.size());
            cloned.serialize(&mut data)?;
            if !self.partitions[new_active].empty() {
                w.erase_if_needed(offset as u32, PARTITION_SIZE)
                    .map_err(Error::ApplyError)?;
            }
            write_marked(w, offset, &data, STORE_MARK).map_err(Error::ApplyError)?;
            self.partitions[new_active] = Slot::Valid(cloned);
            self.active = new_active;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Partition<'a> {
    pub header: StoreHeader<'a>,
    pub values: Vec<Variable<'a>>,
    empty_region_end: usize,
    /// End of the records that the bank already holds.
    stored_end: usize,
}

#[derive(Debug)]
enum V3Error {
    ParseError,
    Empty,
}

type Result<T> = std::result::Result<T, V3Error>;

impl<'a> Partition<'a> {
    fn parse(nvr: &'a [u8]) -> Result<Partition<'a>> {
        if let Ok(header) = StoreHeader::parse(nvr) {
            // Restrict every record to the declared store, even if the backing
            // bank contains more bytes.
            let nvr = &nvr[..header.size()];
            let mut offset = STORE_HEADER_SIZE;
            let mut values: Vec<Variable> = Vec::new();
            // one byte past the last 0xFF or the end of partition
            let mut empty_region_end = header.size();
            let mut stored_end = offset;

            while offset + VAR_HEADER_SIZE < header.size() {
                let mut empty = true;
                for i in 0..VAR_HEADER_SIZE {
                    if nvr[offset + i] != 0 && nvr[offset + i] != 0xFF {
                        empty = false;
                        break;
                    }
                }
                if empty {
                    // check where exactly the erased 0xFF space ends, including
                    // the header slot itself so zero-filled bytes force rollover
                    while offset < header.size() {
                        if nvr[offset] != 0xFF {
                            empty_region_end = offset;
                            break;
                        }
                        offset += 1
                    }
                    break;
                }

                let Ok(v_header) = VarHeader::parse(&nvr[offset..]) else {
                    // if there's no valid header, just end here and return values parsed so far
                    // we also know there is no space for adding any new or updated variables
                    empty_region_end = offset;
                    break;
                };

                let k_begin = offset + VAR_HEADER_SIZE;
                let k_end = k_begin + v_header.name_size as usize;
                let key = &nvr[k_begin..k_end - 1];

                let v_begin = k_end;
                let v_end = v_begin + v_header.data_size as usize;
                let value = &nvr[v_begin..v_end];

                // A record with a bad name or a value that does not match its CRC stays in the list,
                // so that it keeps its place when the bank is written again,
                // but it does not count: see `Variable::live`. XNU skips only
                // that record too. Turning down the whole bank would leave us
                // reading and writing an older one that nothing else uses.
                let v = Variable {
                    header: v_header,
                    key: Cow::Borrowed(key),
                    key_end: nvr[k_end - 1],
                    value: Cow::Borrowed(value),
                };

                // A write that was cut short can leave two valid records of a
                // variable. The newer one counts, as in macOS. A damaged one doesn't.
                if v.live() {
                    for old in &mut values {
                        if old.live() && old.key == v.key && old.header.guid == v.header.guid {
                            old.header.state &= VAR_DELETED & VAR_IN_DELETED_TRANSITION;
                        }
                    }
                }

                offset += v.size();
                stored_end = offset;
                values.push(v);
            }

            Ok(Partition {
                header,
                values,
                empty_region_end,
                stored_end,
            })
        } else {
            match nvr.iter().copied().try_for_each(|v| match v {
                0xFF => ControlFlow::Continue(()),
                _ => ControlFlow::Break(()),
            }) {
                ControlFlow::Continue(_) => Err(V3Error::Empty),
                ControlFlow::Break(_) => Err(V3Error::ParseError),
            }
        }
    }

    fn generation(&self) -> u32 {
        self.header.generation
    }

    fn entries<'b, 'c>(
        &'b mut self,
        key: &'c [u8],
        typ: VarType,
    ) -> impl Iterator<Item = &'b mut Variable<'a>>
    where
        'a: 'b,
        'c: 'b,
    {
        self.values
            .iter_mut()
            .filter(move |e| e.key == key && e.typ() == typ)
    }

    fn entries_added<'b, 'c>(
        &'b mut self,
        key: &'c [u8],
        typ: VarType,
    ) -> impl Iterator<Item = &'b mut Variable<'a>>
    where
        'a: 'b,
        'c: 'b,
    {
        self.entries(key, typ)
            .filter(|v| v.header.state == VAR_ADDED)
    }

    // total size of store header + all variables including the inactive duplicates
    fn total_used(&self) -> usize {
        STORE_HEADER_SIZE + self.values.iter().fold(0, |acc, v| acc + v.size())
    }

    // size of active system variables
    fn system_used(&self) -> usize {
        self.values
            .iter()
            .filter(|&v| v.live() && v.header.guid == APPLE_SYSTEM_VARIABLE_GUID)
            .fold(0, |acc, v| acc + v.size())
    }

    // size of active common variables
    fn common_used(&self) -> usize {
        self.values
            .iter()
            .filter(|&v| v.live() && v.header.guid == APPLE_COMMON_VARIABLE_GUID)
            .fold(0, |acc, v| acc + v.size())
    }

    fn system_size(&self) -> usize {
        self.header.system_size as usize
    }

    fn common_size(&self) -> usize {
        self.header.common_size as usize
    }

    // total usable size, usually equal to partition size
    // unless there are any non-0xFF bytes after last valid variable
    fn usable_size(&self) -> usize {
        self.empty_region_end
    }

    fn serialize(&self, v: &mut Vec<u8>) -> crate::Result<()> {
        if self.total_used() > self.header.size() {
            return Err(Error::SectionTooBig);
        }
        let start_size = v.len();
        self.header.serialize(v);
        // Here we actually want to iterate over all versions of variables so we use the struct field directly.
        for var in &self.values {
            var.serialize(v);
        }
        let my_size = v.len() - start_size;
        debug_assert_eq!(my_size, self.total_used());

        let pad = self
            .header
            .size()
            .checked_sub(my_size)
            .ok_or(Error::SectionTooBig)?;
        v.resize(v.len() + pad, 0xFF);
        Ok(())
    }

    fn variables(&self) -> impl Iterator<Item = &Variable<'a>> {
        self.values.iter().filter(|v| v.live())
    }

    fn clone_active(&self) -> crate::Result<Partition<'a>> {
        let mut header = self.header.clone();
        header.generation = header.generation.checked_add(1).ok_or_else(|| {
            Error::ApplyError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "NVRAM v3 generation counter reached u32::MAX; refusing rollover",
            ))
        })?;
        let values: Vec<_> = self.variables().cloned().collect();
        Ok(Partition {
            header,
            stored_end: STORE_HEADER_SIZE + values.iter().map(Variable::size).sum::<usize>(),
            values,
            empty_region_end: self.header.size(),
        })
    }
}

impl<'a> crate::Partition<'a> for Partition<'a> {
    fn get_variable(&self, key: &[u8], typ: VarType) -> Option<&dyn crate::Variable<'a>> {
        self.values.iter().find_map(|e| {
            if e.key == key && e.typ() == typ && e.live() {
                Some(e as &dyn crate::Variable<'a>)
            } else {
                None
            }
        })
    }

    fn insert_variable(&mut self, key: &[u8], value: Cow<'a, [u8]>, typ: VarType) {
        // invalidate any previous variable instances
        for var in self.entries_added(key, typ) {
            var.header.state = var.header.state & VAR_DELETED & VAR_IN_DELETED_TRANSITION;
        }

        let guid = match typ {
            VarType::Common => APPLE_COMMON_VARIABLE_GUID,
            VarType::System => APPLE_SYSTEM_VARIABLE_GUID,
        };
        let var = Variable {
            header: VarHeader {
                state: VAR_ADDED,
                attrs: 0,
                name_size: (key.len() + 1) as u32,
                data_size: value.len() as u32,
                guid,
                crc: crc32fast::hash(&value),
            },
            key: Cow::Owned(key.into()),
            key_end: 0,
            value,
        };
        self.values.push(var);
    }

    fn remove_variable(&mut self, key: &[u8], typ: VarType) {
        // invalidate all previous variable instances
        for var in self.entries_added(key, typ) {
            var.header.state = var.header.state & VAR_DELETED & VAR_IN_DELETED_TRANSITION;
        }
    }

    fn variables(&self) -> Box<dyn Iterator<Item = &dyn crate::Variable<'a>> + '_> {
        Box::new(self.variables().map(|e| e as &dyn crate::Variable<'a>))
    }

    fn damaged(&self) -> Vec<String> {
        self.values
            .iter()
            .filter(|v| v.header.state == VAR_ADDED && !v.live())
            .filter(|v| crate::Partition::get_variable(self, &v.key, v.typ()).is_none())
            .map(|v| format!("{}:{}", v.typ(), String::from_utf8_lossy(&v.key)))
            .collect()
    }
}

impl Display for Partition<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "size: {}, total_used: {}, system_used: {}, common_used: {}, generation: 0x{:02x}, state: 0x{:02x}, flags: 0x{:02x}, count: {}",
            self.header.size,
            self.total_used(),
            self.system_used(),
            self.common_used(),
            self.generation(),
            self.header.state,
            self.header.flags,
            self.values.len()
        )
    }
}

#[derive(Debug, Clone)]
pub struct StoreHeader<'a> {
    pub name: &'a [u8],
    pub size: u32,
    pub generation: u32,
    pub state: u8,
    pub flags: u8,
    pub version: u8,
    pub system_size: u32,
    pub common_size: u32,
}

impl<'a> StoreHeader<'a> {
    fn parse(nvr: &[u8]) -> Result<StoreHeader<'_>> {
        Self::parse_with_limit(nvr, nvr.len())
    }

    fn parse_with_limit(nvr: &[u8], limit: usize) -> Result<StoreHeader<'_>> {
        if nvr.len() < STORE_HEADER_SIZE {
            return Err(V3Error::ParseError);
        }
        let name = &nvr[..4];
        let size = u32::from_le_bytes(nvr[4..8].try_into().unwrap());
        let generation = u32::from_le_bytes(nvr[8..12].try_into().unwrap());
        let state = nvr[12];
        let flags = nvr[13];
        let version = nvr[14];
        let system_size = u32::from_le_bytes(nvr[16..20].try_into().unwrap());
        let common_size = u32::from_le_bytes(nvr[20..24].try_into().unwrap());

        if (size as usize) < STORE_HEADER_SIZE || size as usize > limit {
            return Err(V3Error::ParseError);
        }
        if name != VARIABLE_STORE_SIGNATURE {
            return Err(V3Error::ParseError);
        }
        if version != VARIABLE_STORE_VERSION {
            return Err(V3Error::ParseError);
        }

        Ok(StoreHeader {
            name,
            size,
            generation,
            state,
            flags,
            version,
            system_size,
            common_size,
        })
    }

    fn serialize(&self, v: &mut Vec<u8>) {
        v.extend_from_slice(VARIABLE_STORE_SIGNATURE);
        v.extend_from_slice(&self.size.to_le_bytes());
        v.extend_from_slice(&self.generation.to_le_bytes());
        v.push(self.state);
        v.push(self.flags);
        v.push(self.version);
        v.push(0); // reserved
        v.extend_from_slice(&self.system_size.to_le_bytes());
        v.extend_from_slice(&self.common_size.to_le_bytes());
    }

    fn size(&self) -> usize {
        self.size as usize
    }
}

#[derive(Debug, Default, Clone)]
pub struct Variable<'a> {
    pub header: VarHeader<'a>,
    pub key: Cow<'a, [u8]>,
    /// The byte after `key`: NUL, unless the record is damaged.
    key_end: u8,
    pub value: Cow<'a, [u8]>,
}

impl<'a> Variable<'a> {
    fn size(&self) -> usize {
        VAR_HEADER_SIZE
            .saturating_add(self.header.name_size as usize)
            .saturating_add(self.header.data_size as usize)
    }

    /// The record is in use, and its name and value are intact.
    fn live(&self) -> bool {
        self.header.state == VAR_ADDED
            && self.key_end == 0
            && !self.key.contains(&0)
            && crc32fast::hash(&self.value) == self.header.crc
    }

    fn typ(&self) -> VarType {
        if self.header.guid == APPLE_SYSTEM_VARIABLE_GUID {
            return VarType::System;
        }
        VarType::Common
    }

    fn serialize(&self, v: &mut Vec<u8>) {
        self.header.serialize(v);
        v.extend_from_slice(&self.key);
        v.push(self.key_end);
        v.extend_from_slice(&self.value);
    }
}

impl<'a> crate::Variable<'a> for Variable<'a> {
    fn value(&self) -> Cow<'a, [u8]> {
        self.value.clone()
    }
}

impl Display for Variable<'_> {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        let key = String::from_utf8_lossy(&self.key);
        let mut value = String::new();
        for c in self.value.iter().copied() {
            if (c as char).is_ascii() && !(c as char).is_ascii_control() {
                value.push(c as char);
            } else {
                value.push_str(&format!("%{c:02x}"));
            }
        }

        write!(f, "{}:{}={}", self.typ(), key, value)
    }
}

#[derive(Debug, Default, Clone)]
pub struct VarHeader<'a> {
    pub state: u8,
    pub attrs: u32,
    pub name_size: u32,
    pub data_size: u32,
    pub guid: &'a [u8],
    pub crc: u32,
}

impl<'a> VarHeader<'a> {
    fn parse(nvr: &[u8]) -> Result<VarHeader<'_>> {
        if nvr.len() < VAR_HEADER_SIZE {
            return Err(V3Error::ParseError);
        }
        let start_id = u16::from_le_bytes(nvr[..2].try_into().unwrap());
        if start_id != VARIABLE_DATA {
            return Err(V3Error::ParseError);
        }
        let state = nvr[2];
        let attrs = u32::from_le_bytes(nvr[4..8].try_into().unwrap());
        let name_size = u32::from_le_bytes(nvr[8..12].try_into().unwrap());
        let data_size = u32::from_le_bytes(nvr[12..16].try_into().unwrap());
        let guid = &nvr[16..32];
        let crc = u32::from_le_bytes(nvr[32..36].try_into().unwrap());

        let record_size = (name_size as usize)
            .checked_add(data_size as usize)
            .and_then(|size| size.checked_add(VAR_HEADER_SIZE))
            .ok_or(V3Error::ParseError)?;
        if name_size == 0 || record_size > nvr.len() {
            return Err(V3Error::ParseError);
        }

        Ok(VarHeader {
            state,
            attrs,
            name_size,
            data_size,
            guid,
            crc,
        })
    }

    fn serialize(&self, v: &mut Vec<u8>) {
        v.extend_from_slice(&VARIABLE_DATA.to_le_bytes());
        v.push(self.state);
        v.push(0); // reserved
        v.extend_from_slice(&self.attrs.to_le_bytes());
        v.extend_from_slice(&self.name_size.to_le_bytes());
        v.extend_from_slice(&self.data_size.to_le_bytes());
        v.extend_from_slice(self.guid);
        v.extend_from_slice(&self.crc.to_le_bytes());
    }
}


const READ_CHUNK_SIZE: usize = 4096;

/// Read only the active v3 partition from a seekable NVRAM image or MTD device.
///
/// Scans each 64 KiB bank's 24-byte `StoreHeader`, tries valid banks in
/// descending generation order (lowest index breaks ties, matching
/// `Nvram::parse`), and streams only the used prefix of the winning bank in
/// 4 KiB chunks, stopping at the first empty or invalid variable header.
/// Returns a single 64 KiB `Vec<u8>` (with unread trailing space padded to
/// `0xFF`) that `nvram_parse()` parses identically for read-only lookups.
pub(crate) fn read_active_partition<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    total_len: u64,
) -> std::io::Result<Option<Vec<u8>>> {
    if total_len < PARTITION_SIZE as u64 || total_len % PARTITION_SIZE as u64 != 0 {
        return Ok(None);
    }
    let bank_count = (total_len / PARTITION_SIZE as u64) as usize;
    let mut candidates: Vec<(u32, usize, usize)> = Vec::new();
    let mut hdr_buf = [0u8; STORE_HEADER_SIZE];

    for idx in 0..bank_count {
        r.seek(std::io::SeekFrom::Start((idx * PARTITION_SIZE) as u64))?;
        r.read_exact(&mut hdr_buf)?;
        if let Ok(hdr) = StoreHeader::parse_with_limit(&hdr_buf, PARTITION_SIZE) {
            candidates.push((hdr.generation, idx, hdr.size()));
        }
    }

    if candidates.is_empty() {
        return Ok(None);
    }

    // Match Nvram::parse: highest generation wins; earlier bank index breaks ties.
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    for &(_gen, idx, store_size) in &candidates {
        let mut buf = vec![0xFFu8; PARTITION_SIZE];
        let mut loaded = 0usize;
        r.seek(std::io::SeekFrom::Start((idx * PARTITION_SIZE) as u64))?;

        let read_to = |r: &mut R, buf: &mut [u8], loaded: &mut usize, need: usize| -> std::io::Result<()> {
            while *loaded < need {
                let step = READ_CHUNK_SIZE.min(store_size - *loaded);
                r.read_exact(&mut buf[*loaded..*loaded + step])?;
                *loaded += step;
            }
            Ok(())
        };

        read_to(r, &mut buf, &mut loaded, STORE_HEADER_SIZE)?;

        let mut offset = STORE_HEADER_SIZE;

        while offset + VAR_HEADER_SIZE < store_size {
            read_to(r, &mut buf, &mut loaded, offset + VAR_HEADER_SIZE)?;
            let mut empty = true;
            for i in 0..VAR_HEADER_SIZE {
                if buf[offset + i] != 0 && buf[offset + i] != 0xFF {
                    empty = false;
                    break;
                }
            }
            if empty {
                break;
            }

            let var_size = {
                let Ok(v_header) = VarHeader::parse(&buf[offset..store_size]) else {
                    break;
                };
                VAR_HEADER_SIZE + v_header.name_size as usize + v_header.data_size as usize
            };
            read_to(r, &mut buf, &mut loaded, offset + var_size)?;
            offset += var_size;
        }

        if Partition::parse(&buf).is_ok() {
            return Ok(Some(buf));
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Nvram as NvramT, NvramWriter, Partition};

    struct TestNvram {
        data: Vec<u8>,
        erase_count: usize,
        fail_erase: bool,
        /// Bytes to program until the power goes.
        power: usize,
        /// This byte can't be programmed.
        stuck: Option<usize>,
    }

    impl TestNvram {
        fn new(data: Vec<u8>) -> TestNvram {
            Self {
                data,
                erase_count: 0,
                fail_erase: false,
                power: usize::MAX,
                stuck: None,
            }
        }

        fn get_data(&self) -> &[u8] {
            &self.data
        }
    }

    impl NvramWriter for TestNvram {
        fn erase_if_needed(&mut self, offset: u32, size: usize) -> std::io::Result<()> {
            if self.fail_erase {
                return Err(std::io::Error::from_raw_os_error(13));
            }
            for b in self.data.iter_mut().skip(offset as usize).take(size) {
                *b = 0xFF;
            }
            self.erase_count += 1;
            Ok(())
        }

        fn write_all(&mut self, offset: u32, buf: &[u8]) -> std::io::Result<()> {
            for (i, s) in (offset as usize..).zip(buf.iter().copied()) {
                if s == 0xFF {
                    continue;
                }
                self.power = self.power.checked_sub(1).ok_or(std::io::ErrorKind::Other)?;
                if self.stuck != Some(i) {
                    self.data[i] &= s;
                }
            }
            Ok(())
        }

        fn verify(&mut self, offset: u32, buf: &[u8]) -> std::io::Result<()> {
            match self.data[offset as usize..].starts_with(buf) {
                true => Ok(()),
                false => Err(std::io::ErrorKind::InvalidData.into()),
            }
        }
    }

    #[rustfmt::skip]
    fn store_header() -> &'static [u8] {
        &[
            0x33, 0x56, 0x56, 0x4e, 0x00, 0x00, 0x01, 0x00,
            0x01, 0x00, 0x00, 0x00, 0xfe, 0x5a, 0x01, 0x00,
            0x00, 0x40, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00,
        ]
    }

    fn empty_nvram(bank_count: usize) -> Vec<u8> {
        let mut data = vec![0xFF; PARTITION_SIZE * bank_count];
        data[0..STORE_HEADER_SIZE].copy_from_slice(store_header());
        data
    }

    #[test]
    fn test_store_bounds() {
        for size in [
            0,
            (STORE_HEADER_SIZE - 1) as u32,
            PARTITION_SIZE as u32 + 1,
            u32::MAX,
        ] {
            let mut data = empty_nvram(1);
            data[4..8].copy_from_slice(&size.to_le_bytes());
            assert!(Nvram::parse(&data).is_err());
        }
        for len in 0..STORE_HEADER_SIZE {
            assert!(StoreHeader::parse(&store_header()[..len]).is_err());
            assert!(super::Partition::parse(&store_header()[..len]).is_err());
        }
    }

    #[test]
    fn test_record_bounds() {
        let mut record = vec![0; VAR_HEADER_SIZE];
        record[..2].copy_from_slice(&VARIABLE_DATA.to_le_bytes());
        // Zero-length names cannot have a terminating NUL.
        assert!(VarHeader::parse(&record).is_err());
        for (name, value) in [(1u32, 0u32), (u32::MAX, 1), (1, u32::MAX)] {
            record[8..12].copy_from_slice(&name.to_le_bytes());
            record[12..16].copy_from_slice(&value.to_le_bytes());
            assert!(VarHeader::parse(&record).is_err());
        }
        for len in 0..VAR_HEADER_SIZE {
            assert!(VarHeader::parse(&record[..len]).is_err());
        }
    }

    #[test]
    fn test_corrupt_newer_bank_is_skipped() -> crate::Result<()> {
        let mut data = empty_nvram(29);
        let newer = 8 * PARTITION_SIZE;
        data[newer..newer + STORE_HEADER_SIZE].copy_from_slice(store_header());
        data[newer + 8..newer + 12].copy_from_slice(&100u32.to_le_bytes());
        data[newer + 4..newer + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        let nv = Nvram::parse(&data)?;
        assert_eq!(nv.active, 0);
        assert!(matches!(nv.partitions[8], Slot::Invalid));
        Ok(())
    }

    #[test]
    fn test_generation_zero_after_invalid_bank() -> crate::Result<()> {
        let mut data = vec![0xff; 2 * PARTITION_SIZE];
        data[PARTITION_SIZE..PARTITION_SIZE + STORE_HEADER_SIZE].copy_from_slice(store_header());
        data[PARTITION_SIZE + 8..PARTITION_SIZE + 12].copy_from_slice(&0u32.to_le_bytes());
        let nv = Nvram::parse(&data)?;
        assert_eq!(nv.active, 1);
        assert_eq!(nv.active_part().header.generation, 0);
        Ok(())
    }

    #[test]
    fn test_record_may_not_cross_declared_store() -> crate::Result<()> {
        let mut data = empty_nvram(1);
        let end = STORE_HEADER_SIZE + VAR_HEADER_SIZE + 1;
        data[4..8].copy_from_slice(&(end as u32).to_le_bytes());
        data[STORE_HEADER_SIZE..STORE_HEADER_SIZE + 2]
            .copy_from_slice(&VARIABLE_DATA.to_le_bytes());
        data[STORE_HEADER_SIZE + 8..STORE_HEADER_SIZE + 12].copy_from_slice(&1u32.to_le_bytes());
        data[STORE_HEADER_SIZE + 12..STORE_HEADER_SIZE + 16].copy_from_slice(&10u32.to_le_bytes());
        let nv = Nvram::parse(&data)?;
        assert!(nv.active_part().values.is_empty());
        assert_eq!(nv.active_part().usable_size(), STORE_HEADER_SIZE);
        Ok(())
    }

    #[test]
    fn test_twenty_nine_banks() -> crate::Result<()> {
        let data = empty_nvram(29);
        let nv = Nvram::parse(&data)?;

        assert_eq!(nv.partitions.len(), 29);
        assert!(matches!(nv.partitions[0], Slot::Valid(_)));
        assert!(matches!(nv.partitions[28], Slot::Empty));
        Ok(())
    }

    #[test]
    fn test_insert_variable() -> crate::Result<()> {
        let mut nvr = TestNvram::new(empty_nvram(2));
        let data = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&data)?;

        assert!(matches!(nv.partitions[0], Slot::Valid(_)));
        assert!(matches!(nv.partitions[1], Slot::Empty));

        nv.active_part_mut().insert_variable(
            b"test-variable",
            Cow::Borrowed(b"test-value"),
            VarType::Common,
        );

        // write changes
        nv.apply(&mut nvr)?;
        assert_eq!(nvr.erase_count, 0);

        // try to parse again
        let data_after = nvr.get_data().to_owned();
        let mut nv_after = Nvram::parse(&data_after)?;

        let test_var = nv_after
            .active_part()
            .get_variable(b"test-variable", VarType::Common)
            .unwrap();

        assert_eq!(test_var.value(), Cow::Borrowed(b"test-value"));

        let test_var_entries: Vec<_> = nv_after
            .active_part_mut()
            .entries(b"test-variable", VarType::Common)
            .collect();

        assert_eq!(test_var_entries.len(), 1);
        assert_eq!(test_var_entries[0].header.state, VAR_ADDED);

        // update variable
        nv_after.active_part_mut().insert_variable(
            b"test-variable",
            Cow::Borrowed(b"test-value2"),
            VarType::Common,
        );

        // write changes
        nv_after.apply(&mut nvr)?;
        assert_eq!(nvr.erase_count, 0);

        // try to parse again
        let data_after2 = nvr.get_data().to_owned();
        let mut nv_after2 = Nvram::parse(&data_after2)?;

        let test_var2 = nv_after2
            .active_part()
            .get_variable(b"test-variable", VarType::Common)
            .unwrap();

        assert_eq!(test_var2.value(), Cow::Borrowed(b"test-value2"));

        let test_var2_entries: Vec<_> = nv_after2
            .active_part_mut()
            .entries(b"test-variable", VarType::Common)
            .collect();

        assert_eq!(test_var2_entries.len(), 2);
        assert_eq!(
            test_var2_entries[0].header.state,
            VAR_ADDED & VAR_DELETED & VAR_IN_DELETED_TRANSITION
        );
        assert_eq!(test_var2_entries[1].header.state, VAR_ADDED);

        Ok(())
    }

    #[test]
    fn test_erase_failure_is_an_error() -> crate::Result<()> {
        let mut nvr = TestNvram::new(empty_nvram(2));
        // A used second bank must be erased before the move to it.
        nvr.data[0x10000..0x10007].copy_from_slice(b"garbage");
        let data = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&data)?;
        let (sys, common) = (vec![b'.'; 8192], vec![b'.'; 24576]);
        nv.active_part_mut()
            .insert_variable(b"v", Cow::Borrowed(&sys), VarType::System);
        nv.active_part_mut()
            .insert_variable(b"v", Cow::Borrowed(&common), VarType::Common);
        nv.apply(&mut nvr)?;

        let before = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&before)?;
        let (sys, common) = (vec![b'.'; 9000], vec![b'.'; 25000]);
        nv.active_part_mut()
            .insert_variable(b"v", Cow::Borrowed(&sys), VarType::System);
        nv.active_part_mut()
            .insert_variable(b"v", Cow::Borrowed(&common), VarType::Common);
        nvr.fail_erase = true;
        match nv.apply(&mut nvr) {
            Err(Error::ApplyError(e)) => assert_eq!(e.raw_os_error(), Some(13)),
            Err(e) => panic!("unexpected error {:?}", e),
            Ok(()) => panic!("apply succeeded although the erase failed"),
        }
        // Nothing was written after the failed erase.
        assert_eq!(nvr.get_data(), &before[..]);
        Ok(())
    }

    #[test]
    fn test_write_to_next_bank() -> crate::Result<()> {
        let mut nvr = TestNvram::new(empty_nvram(2));
        // write something to the second bank to force nvram erase later
        nvr.data[0x10000..0x10007].copy_from_slice(b"garbage");

        let data = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&data)?;

        assert!(matches!(nv.partitions[0], Slot::Valid(_)));
        assert!(matches!(nv.partitions[1], Slot::Invalid));

        let orig_sys_val = vec![b'.'; 8192];
        nv.active_part_mut().insert_variable(
            b"test-large-variable",
            Cow::Borrowed(&orig_sys_val),
            VarType::System,
        );

        let orig_common_val = vec![b'.'; 24576];
        nv.active_part_mut().insert_variable(
            b"test-large-variable",
            Cow::Borrowed(&orig_common_val),
            VarType::Common,
        );

        // write changes
        nv.apply(&mut nvr)?;
        assert_eq!(nvr.erase_count, 0);
        assert_eq!(nv.active, 0);

        // try to parse again
        let data_after = nvr.get_data().to_owned();
        let mut nv_after = Nvram::parse(&data_after)?;
        assert_eq!(nv_after.active_part().header.generation, 1);

        assert!(matches!(nv_after.partitions[0], Slot::Valid(_)));
        assert!(matches!(nv_after.partitions[1], Slot::Invalid));

        // update variable
        let updated_sys_val = vec![b'.'; 9000];
        nv_after.active_part_mut().insert_variable(
            b"test-large-variable",
            Cow::Borrowed(&updated_sys_val),
            VarType::System,
        );

        let updated_common_val = vec![b'.'; 25000];
        nv_after.active_part_mut().insert_variable(
            b"test-large-variable",
            Cow::Borrowed(&updated_common_val),
            VarType::Common,
        );

        assert_eq!(nv_after.active_part().values.len(), 4);

        // write changes
        nv_after.apply(&mut nvr)?;
        assert_eq!(nvr.erase_count, 1);
        assert_eq!(nv_after.active, 1);
        assert_eq!(nv_after.active_part().values.len(), 2);

        // try to parse again
        let data_after2 = nvr.get_data().to_owned();
        let nv_after2 = Nvram::parse(&data_after2)?;
        assert_eq!(nv_after2.active, 1);
        assert_eq!(nv_after2.active_part().values.len(), 2);
        assert_eq!(nv_after2.active_part().header.generation, 2);

        assert!(matches!(nv_after2.partitions[0], Slot::Valid(_)));
        assert!(matches!(nv_after2.partitions[1], Slot::Valid(_)));

        let test_sys_var2 = nv_after2
            .active_part()
            .get_variable(b"test-large-variable", VarType::System)
            .unwrap();

        let test_common_var2 = nv_after2
            .active_part()
            .get_variable(b"test-large-variable", VarType::Common)
            .unwrap();

        assert_eq!(test_sys_var2.value(), Cow::Borrowed(&updated_sys_val));
        assert_eq!(test_common_var2.value(), Cow::Borrowed(&updated_common_val));

        let test_old_sys_var = nv_after2.partitions[0]
            .as_ref()
            .unwrap()
            .get_variable(b"test-large-variable", VarType::System)
            .unwrap();

        let test_old_common_var = nv_after2.partitions[0]
            .as_ref()
            .unwrap()
            .get_variable(b"test-large-variable", VarType::Common)
            .unwrap();

        assert_eq!(test_old_sys_var.value(), Cow::Borrowed(&orig_sys_val));
        assert_eq!(test_old_common_var.value(), Cow::Borrowed(&orig_common_val));

        Ok(())
    }

    #[test]
    fn test_insert_with_low_space() -> crate::Result<()> {
        let mut nvr = TestNvram::new(empty_nvram(2));
        // this will shrink usable size to 100 bytes
        nvr.data[STORE_HEADER_SIZE + 100] = 0x42;

        let data = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&data)?;

        assert!(matches!(nv.partitions[0], Slot::Valid(_)));
        assert!(matches!(nv.partitions[1], Slot::Empty));

        nv.active_part_mut().insert_variable(
            b"test-variable",
            Cow::Borrowed(b"test-value"),
            VarType::Common,
        );

        // write changes
        nv.apply(&mut nvr)?;
        assert_eq!(nvr.erase_count, 0);
        assert_eq!(nv.active, 0);

        // try to parse again
        let data_after = nvr.get_data().to_owned();
        let mut nv_after = Nvram::parse(&data_after)?;

        let test_var = nv_after
            .active_part()
            .get_variable(b"test-variable", VarType::Common)
            .unwrap();

        assert_eq!(test_var.value(), Cow::Borrowed(b"test-value"));

        let test_var_entries: Vec<_> = nv_after
            .active_part_mut()
            .entries(b"test-variable", VarType::Common)
            .collect();

        assert_eq!(test_var_entries.len(), 1);
        assert_eq!(test_var_entries[0].header.state, VAR_ADDED);

        // update variable
        nv_after.active_part_mut().insert_variable(
            b"test-variable",
            Cow::Borrowed(b"test-value2"),
            VarType::Common,
        );

        // write changes
        nv_after.apply(&mut nvr)?;
        assert_eq!(nvr.erase_count, 0);
        assert_eq!(nv_after.active, 1);

        Ok(())
    }

    #[test]
    fn test_rollover_section_too_big_does_not_erase_next_bank() -> crate::Result<()> {
        let mut nvr = TestNvram::new(empty_nvram(2));
        nvr.data[PARTITION_SIZE..PARTITION_SIZE + 13].copy_from_slice(b"previous-bank");
        let before = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&before)?;

        // Each section fits within its own quota (0x4000 + 0xc000 == PARTITION_SIZE),
        // so adding the 24-byte store header overflows the bank on rollover.
        let sys_val = vec![b's'; 0x4000 - VAR_HEADER_SIZE - 2];
        let com_val = vec![b'c'; 0xc000 - VAR_HEADER_SIZE - 2];
        nv.active_part_mut()
            .insert_variable(b"s", Cow::Borrowed(&sys_val), VarType::System);
        nv.active_part_mut()
            .insert_variable(b"c", Cow::Borrowed(&com_val), VarType::Common);

        assert!(matches!(nv.apply(&mut nvr), Err(Error::SectionTooBig)));
        assert_eq!(nvr.erase_count, 0);
        assert_eq!(nvr.get_data(), &before[..]);
        assert_eq!(nv.active, 0);
        Ok(())
    }

    #[test]
    fn test_rollover_respects_declared_store_size() -> crate::Result<()> {
        let mut data = empty_nvram(2);
        // Declared store size smaller than PARTITION_SIZE, with common quota matching it.
        data[4..8].copy_from_slice(&0x2000u32.to_le_bytes());
        data[16..20].copy_from_slice(&0x1000u32.to_le_bytes());
        data[20..24].copy_from_slice(&0x2000u32.to_le_bytes());
        data[PARTITION_SIZE..PARTITION_SIZE + 13].copy_from_slice(b"previous-bank");

        let mut nvr = TestNvram::new(data);
        let before = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&before)?;

        // Fits in common_size (0x2000) and PARTITION_SIZE (0x10000), but exceeds
        // the declared store size (0x2000) once the 24-byte store header is included.
        let com_val = vec![b'c'; 0x2000 - VAR_HEADER_SIZE - 2];
        nv.active_part_mut()
            .insert_variable(b"c", Cow::Borrowed(&com_val), VarType::Common);

        assert!(matches!(nv.apply(&mut nvr), Err(Error::SectionTooBig)));
        assert_eq!(nvr.erase_count, 0);
        assert_eq!(nvr.get_data(), &before[..]);
        assert_eq!(nv.active, 0);
        Ok(())
    }

    #[test]
    fn test_zero_padded_tail_rolls_over_instead_of_overwriting_zeros() -> crate::Result<()> {
        let mut nvr = TestNvram::new(empty_nvram(2));
        let data = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&data)?;
        nv.active_part_mut()
            .insert_variable(b"first", Cow::Borrowed(b"val1"), VarType::Common);
        nv.apply(&mut nvr)?;

        // Zero-fill one variable header slot right after the existing variable,
        // leaving 0xFF after it. NOR writes cannot turn 0x00 bits back into 1s.
        let end = nv.active_part().total_used();
        for b in &mut nvr.data[end..end + VAR_HEADER_SIZE] {
            *b = 0x00;
        }

        let after_zero = nvr.get_data().to_owned();
        let mut nv2 = Nvram::parse(&after_zero)?;
        nv2.active_part_mut()
            .insert_variable(b"second", Cow::Borrowed(b"val2"), VarType::Common);
        nv2.apply(&mut nvr)?;

        assert_eq!(nv2.active, 1);
        let reparsed_data = nvr.get_data().to_owned();
        let nv3 = Nvram::parse(&reparsed_data)?;
        assert_eq!(nv3.active, 1);
        assert_eq!(
            nv3.active_part()
                .get_variable(b"first", VarType::Common)
                .map(|v| v.value()),
            Some(Cow::Borrowed(&b"val1"[..]))
        );
        assert_eq!(
            nv3.active_part()
                .get_variable(b"second", VarType::Common)
                .map(|v| v.value()),
            Some(Cow::Borrowed(&b"val2"[..]))
        );
        Ok(())
    }

    #[test]
    fn test_serialize_multi_bank_roundtrip() -> crate::Result<()> {
        let mut data = empty_nvram(2);
        data[PARTITION_SIZE..PARTITION_SIZE + STORE_HEADER_SIZE].copy_from_slice(store_header());
        data[PARTITION_SIZE + 8..PARTITION_SIZE + 12].copy_from_slice(&2u32.to_le_bytes());
        let nv = Nvram::parse(&data)?;
        let out = nv.serialize()?;
        assert_eq!(out.len(), 2 * PARTITION_SIZE);
        let reparsed = Nvram::parse(&out)?;
        assert_eq!(reparsed.active, 1);
        Ok(())
    }

    #[test]
    fn test_serialize_oversized_returns_section_too_big() -> crate::Result<()> {
        let data = empty_nvram(1);
        let mut nv = Nvram::parse(&data)?;
        let big = vec![b'x'; PARTITION_SIZE];
        nv.active_part_mut()
            .insert_variable(b"huge", Cow::Owned(big), VarType::Common);
        assert!(matches!(nv.serialize(), Err(Error::SectionTooBig)));
        Ok(())
    }

    #[test]
    fn test_variable_name_requires_single_trailing_nul() {
        // A name without its trailing NUL must not be read as a shorter one.
        let mut data = empty_nvram(1);
        let value = b"ok";
        let crc = crc32fast::hash(value);
        let off = STORE_HEADER_SIZE;
        data[off..off + 2].copy_from_slice(&VARIABLE_DATA.to_le_bytes());
        data[off + 2] = VAR_ADDED;
        data[off + 8..off + 12].copy_from_slice(&4u32.to_le_bytes());
        data[off + 12..off + 16].copy_from_slice(&(value.len() as u32).to_le_bytes());
        data[off + 16..off + 32].copy_from_slice(APPLE_COMMON_VARIABLE_GUID);
        data[off + 32..off + 36].copy_from_slice(&crc.to_le_bytes());
        data[off + 36..off + 40].copy_from_slice(b"abcd"); // missing NUL
        data[off + 40..off + 42].copy_from_slice(value);
        assert_eq!(common_value(&data, b"abc"), None);
        assert_eq!(common_value(&data, b"abcd"), None);
        // The record keeps its name when the bank is written again.
        let again = Nvram::parse(&data).unwrap().serialize().unwrap();
        assert_eq!(again[off + 36..off + 40], *b"abcd");

        // A NUL inside the name makes the record bad too.
        data[off + 36..off + 40].copy_from_slice(b"a\0c\0");
        assert_eq!(common_value(&data, b"a"), None);
        assert_eq!(common_value(&data, b"a\0c"), None);
    }

    #[test]
    fn test_generation_overflow_refuses_rollover_without_touching_nor() -> crate::Result<()> {
        struct RecordingWriter {
            data: Vec<u8>,
            erased: bool,
            written: bool,
        }
        impl NvramWriter for RecordingWriter {
            fn erase_if_needed(&mut self, offset: u32, size: usize) -> std::io::Result<()> {
                self.erased = true;
                self.data[offset as usize..offset as usize + size].fill(0xff);
                Ok(())
            }
            fn write_all(&mut self, offset: u32, buf: &[u8]) -> std::io::Result<()> {
                self.written = true;
                self.data[offset as usize..offset as usize + buf.len()].copy_from_slice(buf);
                Ok(())
            }
            fn verify(&mut self, offset: u32, buf: &[u8]) -> std::io::Result<()> {
                match self.data[offset as usize..].starts_with(buf) {
                    true => Ok(()),
                    false => Err(std::io::ErrorKind::InvalidData.into()),
                }
            }
        }

        let mut data = empty_nvram(2);
        data[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        // Place a non-0xFF sentinel near the start of bank 0 so inserting a
        // variable forces a bank rollover to bank 1.
        data[STORE_HEADER_SIZE + 8] = 0x00;
        let orig = data.clone();
        let mut nv = Nvram::parse(&data)?;
        nv.active_part_mut()
            .insert_variable(b"boot-test", Cow::Borrowed(b"val"), VarType::Common);

        let mut writer = RecordingWriter {
            data: orig.clone(),
            erased: false,
            written: false,
        };
        let err = nv
            .apply(&mut writer)
            .expect_err("u32::MAX generation rollover must fail instead of wrapping to 0");
        assert!(matches!(err, Error::ApplyError(_)), "{err:?}");
        assert!(!writer.erased, "NOR must not be erased on generation overflow");
        assert!(!writer.written, "NOR must not be written on generation overflow");
        assert_eq!(writer.data, orig);
        let reparsed = Nvram::parse(&writer.data)?;
        assert_eq!(reparsed.active, 0);
        assert_eq!(reparsed.active_part().generation(), u32::MAX);
        Ok(())
    }

    fn common_value(data: &[u8], key: &[u8]) -> Option<Vec<u8>> {
        let nv = Nvram::parse(data).unwrap();
        let v = nv.active_part().get_variable(key, VarType::Common);
        v.map(|v| v.value().into_owned())
    }

    /// Change "a" and add "new" in a store that also has "b", with `power` bytes left.
    fn change(start: &[u8], power: usize, stuck: Option<usize>) -> (Vec<u8>, bool) {
        let mut nvr = TestNvram::new(start.to_owned());
        (nvr.power, nvr.stuck) = (power, stuck);
        let mut nv = Nvram::parse(start).unwrap();
        for (k, v) in [(b"a".as_slice(), b"after!".as_slice()), (b"new", b"1")] {
            nv.active_part_mut()
                .insert_variable(k, Cow::Borrowed(v), VarType::Common);
        }
        let done = nv.apply(&mut nvr).is_ok();
        (nvr.data, done)
    }

    /// One store with room for the change, one that has to go to the next bank.
    fn stores() -> [Vec<u8>; 2] {
        [0, PARTITION_SIZE - 300].map(|fill| {
            let mut nvr = TestNvram::new(empty_nvram(2));
            let empty = nvr.data.clone();
            let mut nv = Nvram::parse(&empty).unwrap();
            // Replaced twice, so that it takes room but isn't copied to the next bank.
            let fill = vec![b'x'; fill / 2];
            for (k, v) in [
                (b"a".as_slice(), b"before".as_slice()),
                (b"b", b"kept"),
                (b"fill", &fill),
                (b"fill", &fill),
                (b"fill", b""),
            ] {
                nv.active_part_mut()
                    .insert_variable(k, Cow::Borrowed(v), VarType::Common);
                nv.apply(&mut nvr).unwrap();
            }
            assert_eq!(nv.active, 0);
            nvr.data
        })
    }

    #[test]
    fn test_interrupted_write_loses_nothing() {
        for (start, active) in stores().iter().zip([0, 1]) {
            let mut seen = [0; 2];
            for power in 0.. {
                let (data, done) = change(start, power, None);
                assert!(!done || Nvram::parse(&data).unwrap().active == active);
                assert_eq!(common_value(&data, b"b").as_deref(), Some(&b"kept"[..]), "{power}");
                match (common_value(&data, b"a").as_deref(), common_value(&data, b"new")) {
                    (Some(b"before"), None) if !done => seen[0] += 1,
                    (Some(b"after!"), Some(_)) => seen[1] += 1,
                    v => panic!("{v:?} after {power} bytes"),
                }
                // The next write works, whatever this one left behind.
                let (data, _) = change(&data, usize::MAX, None);
                assert_eq!(common_value(&data, b"a").as_deref(), Some(&b"after!"[..]));
                if done {
                    break;
                }
            }
            assert!(seen[0] > 50 && seen[1] > 0, "{seen:?}");
        }
    }

    #[test]
    fn test_damaged_newer_record_does_not_hide_the_older() {
        let mut data = change(&stores()[0], usize::MAX, None).0;
        let state = |data: &[u8], v: &[u8]| {
            let at = data.windows(v.len()).position(|w| w == v).unwrap();
            at - b"a\0".len() - VAR_HEADER_SIZE + 2
        };
        // Both records valid, as after a cut, and the newer one damaged.
        let old = state(&data, b"before");
        data[old] = VAR_ADDED;
        assert_eq!(common_value(&data, b"a").as_deref(), Some(&b"after!"[..]));
        let at = data.windows(6).position(|w| w == b"after!").unwrap();
        data[at] ^= 1;
        assert_eq!(common_value(&data, b"a").as_deref(), Some(&b"before"[..]));
        // A write of another variable leaves it so.
        let mut nvr = TestNvram::new(data.clone());
        let mut nv = Nvram::parse(&data).unwrap();
        nv.active_part_mut()
            .insert_variable(b"c", Cow::Borrowed(b"1"), VarType::Common);
        nv.apply(&mut nvr).unwrap();
        assert_eq!(nvr.data[old], VAR_ADDED);
        assert_eq!(common_value(&nvr.data, b"a").as_deref(), Some(&b"before"[..]));
    }

    #[test]
    fn test_flash_error_keeps_the_old_value() {
        for (start, bank) in stores().iter().zip([0, 1]) {
            let good = change(start, usize::MAX, None).0;
            let at = good.windows(6).rposition(|w| w == b"after!").unwrap();
            assert_eq!(at / PARTITION_SIZE, bank);
            let (data, done) = change(start, usize::MAX, Some(at));
            assert!(!done);
            assert_eq!(common_value(&data, b"a").as_deref(), Some(&b"before"[..]));
            assert_eq!(common_value(&data, b"b").as_deref(), Some(&b"kept"[..]));
        }
    }
    struct CountingReader {
        inner: std::io::Cursor<Vec<u8>>,
        bytes_read: usize,
    }

    impl CountingReader {
        fn new(data: Vec<u8>) -> Self {
            Self {
                inner: std::io::Cursor::new(data),
                bytes_read: 0,
            }
        }
    }

    impl std::io::Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.bytes_read += n;
            Ok(n)
        }
    }

    impl std::io::Seek for CountingReader {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    fn make_v3_bank(generation: u32, key: &[u8], val: &[u8]) -> Vec<u8> {
        let mut p = super::Partition {
            header: StoreHeader {
                name: VARIABLE_STORE_SIGNATURE,
                size: PARTITION_SIZE as u32,
                generation,
                state: 0xFE,
                flags: 0xFF,
                version: VARIABLE_STORE_VERSION,
                system_size: 0x4000,
                common_size: 0xC000,
            },
            values: Vec::new(),
            empty_region_end: PARTITION_SIZE,
            stored_end: STORE_HEADER_SIZE,
        };
        crate::Partition::insert_variable(&mut p, key, Cow::Borrowed(val), VarType::System);
        let mut out = Vec::with_capacity(PARTITION_SIZE);
        p.serialize(&mut out).unwrap();
        out
    }

    #[test]
    fn read_active_partition_reads_small_subset_of_1mib_v3() {
        let mut img = vec![0xFFu8; 16 * PARTITION_SIZE];
        let old_bank = make_v3_bank(10, b"backlight-nits", b"0x00500000");
        let new_bank = make_v3_bank(11, b"backlight-nits", b"0x01a90000");
        img[2 * PARTITION_SIZE..3 * PARTITION_SIZE].copy_from_slice(&old_bank);
        img[7 * PARTITION_SIZE..8 * PARTITION_SIZE].copy_from_slice(&new_bank);

        let mut reader = CountingReader::new(img.clone());
        let active = crate::read_active_image(&mut reader).unwrap();
        // 16 * 24B headers (384B) + 1 * 4096B chunk = 4480B (vs 1,048,576B full read!)
        assert!(reader.bytes_read <= 8192, "read too many bytes: {}", reader.bytes_read);

        let mut fast_nv = crate::nvram_parse(&active).unwrap();
        let mut full_nv = crate::nvram_parse(&img).unwrap();
        assert_eq!(
            fast_nv.active_part_mut().get_variable(b"backlight-nits", VarType::System).unwrap().value(),
            full_nv.active_part_mut().get_variable(b"backlight-nits", VarType::System).unwrap().value()
        );
    }

    /// Two banks; the newer one ends in a record that a power cut tore, and
    /// `state` says whether that record was still in use.
    fn banks_with_a_torn_record(state: u8) -> Vec<u8> {
        let old = make_v3_bank(5, b"boot-volume", b"old");
        let mut new = make_v3_bank(6, b"boot-volume", b"new");
        let torn = STORE_HEADER_SIZE + VAR_HEADER_SIZE + b"boot-volume\0new".len();
        let mut record = Vec::new();
        VarHeader {
            state,
            attrs: 0,
            name_size: b"torn\0".len() as u32,
            data_size: 8,
            guid: APPLE_SYSTEM_VARIABLE_GUID,
            crc: crc32fast::hash(b"complete"),
        }
        .serialize(&mut record);
        record.extend_from_slice(b"torn\0comp\xff\xff\xff\xff");
        new[torn..torn + record.len()].copy_from_slice(&record);
        [old, new].concat()
    }

    fn value<'a>(nv: &mut dyn crate::Nvram<'a>, key: &[u8]) -> Option<Vec<u8>> {
        nv.active_part_mut()
            .get_variable(key, VarType::System)
            .map(|v| v.value().into_owned())
    }

    #[test]
    fn a_torn_record_does_not_hide_the_newest_bank() -> crate::Result<()> {
        for state in [VAR_ADDED, VAR_ADDED & VAR_DELETED & VAR_IN_DELETED_TRANSITION] {
            let mut nvr = TestNvram::new(banks_with_a_torn_record(state));
            let before = nvr.get_data().to_owned();

            let mut nv = crate::nvram_parse(&before)?;
            assert_eq!(value(&mut *nv, b"boot-volume").as_deref(), Some(&b"new"[..]));
            assert_eq!(value(&mut *nv, b"torn"), None);
            let mut reader = CountingReader::new(before.clone());
            let active = crate::read_active_image(&mut reader).unwrap();
            let mut fast = crate::nvram_parse(&active)?;
            assert_eq!(value(&mut *fast, b"boot-volume").as_deref(), Some(&b"new"[..]));
            assert_eq!(value(&mut *fast, b"torn"), None);

            // A change goes to the bank everything else reads, after the torn
            // record, which keeps its bytes.
            nv.active_part_mut().insert_variable(
                b"boot-volume",
                Cow::Borrowed(b"changed"),
                VarType::System,
            );
            nv.apply(&mut nvr)?;
            assert_eq!(nvr.erase_count, 0);
            let after = nvr.get_data().to_owned();
            assert_eq!(after[..PARTITION_SIZE], before[..PARTITION_SIZE]);
            let torn = PARTITION_SIZE
                + STORE_HEADER_SIZE
                + VAR_HEADER_SIZE
                + b"boot-volume\0new".len();
            let end = torn + VAR_HEADER_SIZE + b"torn\0complete".len();
            assert_eq!(after[torn..end], before[torn..end]);
            let mut nv = crate::nvram_parse(&after)?;
            assert_eq!(value(&mut *nv, b"boot-volume").as_deref(), Some(&b"changed"[..]));
        }
        Ok(())
    }

    #[test]
    fn a_torn_record_is_left_behind_at_rollover() -> crate::Result<()> {
        let mut nvr = TestNvram::new(banks_with_a_torn_record(VAR_ADDED));
        let data = nvr.get_data().to_owned();
        let mut nv = Nvram::parse(&data)?;
        assert_eq!(nv.active, 1);
        // Too much for what is left of the bank, but not for a fresh one.
        for fill in [b'a', b'b'] {
            nv.active_part_mut().insert_variable(
                b"big",
                Cow::Owned(vec![fill; 40_000]),
                VarType::Common,
            );
        }
        nv.apply(&mut nvr)?;
        let after = nvr.get_data().to_owned();
        let nv = Nvram::parse(&after)?;
        assert_eq!(nv.active, 0);
        assert_eq!(nv.active_part().header.generation, 7);
        let keys: Vec<_> = nv.active_part().values.iter().map(|v| v.key.to_vec()).collect();
        assert_eq!(keys, [b"boot-volume".to_vec(), b"big".to_vec()]);
        Ok(())
    }

    /// A writer that puts a record down in one go, as others do, can lose power after any byte.
    #[test]
    fn an_append_cut_anywhere_keeps_the_newest_bank() -> crate::Result<()> {
        let old = make_v3_bank(5, b"boot-volume", b"old");
        let new = make_v3_bank(6, b"boot-volume", b"new");
        let end = STORE_HEADER_SIZE + VAR_HEADER_SIZE + b"boot-volume\0new".len();
        let nits = b"0x01a90000";
        let mut record = Vec::new();
        VarHeader {
            state: VAR_ADDED,
            attrs: 0,
            name_size: b"backlight-nits\0".len() as u32,
            data_size: nits.len() as u32,
            guid: APPLE_SYSTEM_VARIABLE_GUID,
            crc: crc32fast::hash(nits),
        }
        .serialize(&mut record);
        record.extend_from_slice(b"backlight-nits\0");
        record.extend_from_slice(nits);
        assert_eq!(record.len(), 61);

        for cut in 0..=record.len() {
            let mut data = [old.clone(), new.clone()].concat();
            let at = PARTITION_SIZE + end;
            data[at..at + cut].copy_from_slice(&record[..cut]);
            let whole = (cut == record.len()).then(|| nits.to_vec());

            let mut nv = Nvram::parse(&data)?;
            assert_eq!(nv.active, 1, "cut after {cut}");
            assert_eq!(value(&mut nv, b"backlight-nits"), whole, "cut after {cut}");
            let fast = crate::read_active_image(&mut std::io::Cursor::new(data.clone())).unwrap();
            assert_eq!(value(&mut Nvram::parse(&fast)?, b"boot-volume").unwrap(), b"new");

            // The next write loses nothing, in this bank or in the next one.
            crate::Nvram::active_part_mut(&mut nv).insert_variable(
                b"other",
                Cow::Borrowed(b"1"),
                VarType::System,
            );
            let mut nvr = TestNvram::new(data.clone());
            nv.apply(&mut nvr)?;
            let mut nv = Nvram::parse(&nvr.data)?;
            assert_eq!(value(&mut nv, b"boot-volume").unwrap(), b"new", "cut after {cut}");
            assert_eq!(value(&mut nv, b"other").unwrap(), b"1", "cut after {cut}");
            assert_eq!(value(&mut nv, b"backlight-nits"), whole, "cut after {cut}");
            if nv.active == 1 {
                assert_eq!(nvr.data[at..at + cut], record[..cut], "cut after {cut}");
            }
        }
        Ok(())
    }
}
