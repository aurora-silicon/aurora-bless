// SPDX-License-Identifier: MIT
#![allow(dead_code)]
use apple_nvram::{mtd, nvram_parse, window::WriteWindow, VarType};
use gpt::{disk::LogicalBlockSize, GptConfig};
use std::{
    borrow::Cow,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    ops::Deref,
    path::Path,
};
use uuid::Uuid;

struct NxSuperblock([u8; NxSuperblock::SIZE]);

impl NxSuperblock {
    const SIZE: usize = 1408;
    const MAGIC: u32 = 1112758350; //'BSXN'
    const MAX_FILE_SYSTEMS: usize = 100;
    const MIN_BLOCK_SIZE: u32 = 4096;
    const MAX_BLOCK_SIZE: u32 = 65536;
    const XP_DESC_BLOCKS_IS_BTREE: u32 = 0x8000_0000;
    const MAX_XP_DESC_BLOCKS: u32 = 65536;
    fn get_buf(&mut self) -> &mut [u8] {
        &mut self.0
    }
    fn new() -> Self {
        NxSuperblock([0; NxSuperblock::SIZE])
    }
    fn magic(&self) -> u32 {
        u32::from_le_bytes(self.0[32..32 + 4].try_into().unwrap())
    }
    fn block_size(&self) -> u32 {
        u32::from_le_bytes(self.0[36..36 + 4].try_into().unwrap())
    }
    fn xid(&self) -> u64 {
        u64::from_le_bytes(self.0[16..16 + 8].try_into().unwrap())
    }
    fn omap_oid(&self) -> u64 {
        u64::from_le_bytes(self.0[160..160 + 8].try_into().unwrap())
    }
    fn xp_desc_blocks(&self) -> u32 {
        u32::from_le_bytes(self.0[104..104 + 4].try_into().unwrap())
    }
    fn xp_desc_base(&self) -> u64 {
        u64::from_le_bytes(self.0[112..112 + 8].try_into().unwrap())
    }
    fn fs_oid(&self, i: usize) -> u64 {
        let at = 184 + 8 * i;
        u64::from_le_bytes(self.0[at..at + 8].try_into().unwrap())
    }
}

struct OmapPhys<'a>(&'a [u8]);
impl OmapPhys<'_> {
    const SIZE: usize = 88;
    fn tree_oid(&self) -> u64 {
        u64::from_le_bytes(self.0[48..48 + 8].try_into().unwrap())
    }
}

struct NLoc<'a>(&'a [u8]);

impl NLoc<'_> {
    fn off(&self) -> u16 {
        u16::from_le_bytes(self.0[0..2].try_into().unwrap())
    }
    fn len(&self) -> u16 {
        u16::from_le_bytes(self.0[2..2 + 2].try_into().unwrap())
    }
}

struct KVOff<'a>(&'a [u8]);
impl KVOff<'_> {
    const SIZE: usize = 4;
    fn k(&self) -> u16 {
        u16::from_le_bytes(self.0[0..2].try_into().unwrap())
    }
    fn v(&self) -> u16 {
        u16::from_le_bytes(self.0[2..2 + 2].try_into().unwrap())
    }
}

struct OmapKey<'a>(&'a [u8]);
impl OmapKey<'_> {
    const SIZE: usize = 16;
    fn oid(&self) -> u64 {
        u64::from_le_bytes(self.0[0..8].try_into().unwrap())
    }
    fn xid(&self) -> u64 {
        u64::from_le_bytes(self.0[8..8 + 8].try_into().unwrap())
    }
}

struct OmapVal<'a>(&'a [u8]);
impl OmapVal<'_> {
    const SIZE: usize = 16;
    const DELETED: u32 = 0x1;
    fn flags(&self) -> u32 {
        u32::from_le_bytes(self.0[0..4].try_into().unwrap())
    }
    fn size(&self) -> u32 {
        u32::from_le_bytes(self.0[4..4 + 4].try_into().unwrap())
    }
    fn paddr(&self) -> u64 {
        u64::from_le_bytes(self.0[8..8 + 8].try_into().unwrap())
    }
}

struct BTreeInfo;
impl BTreeInfo {
    const SIZE: usize = 40;
}

struct BTreeNodePhys<'a>(&'a [u8]);
impl BTreeNodePhys<'_> {
    const ROOT: u16 = 0x1;
    const FIXED_KV_SIZE: u16 = 0x4;
    const HASHED: u16 = 0x8;
    const SIZE: usize = 56;
    const CHILD_PTR_SIZE: usize = 8;
    const HASHED_CHILD_VAL_SIZE: usize = 72;
    const MAX_DEPTH: usize = 64;
    fn flags(&self) -> u16 {
        u16::from_le_bytes(self.0[32..32 + 2].try_into().unwrap())
    }
    fn level(&self) -> u16 {
        u16::from_le_bytes(self.0[34..34 + 2].try_into().unwrap())
    }
    fn table_space(&self) -> NLoc<'_> {
        NLoc(&self.0[40..])
    }
    fn nkeys(&self) -> u32 {
        u32::from_le_bytes(self.0[36..36 + 4].try_into().unwrap())
    }
}

struct ApfsSuperblock<'a>(&'a [u8]);
impl ApfsSuperblock<'_> {
    const MAGIC: u32 = 0x4253_5041; // 'BSPA' / "APSB"
    fn magic(&self) -> u32 {
        u32::from_le_bytes(self.0[32..32 + 4].try_into().unwrap())
    }
    fn volname(&self) -> &[u8] {
        &self.0[704..704 + 128]
    }
    fn vol_uuid(&self) -> Uuid {
        Uuid::from_slice(&self.0[240..240 + 16]).unwrap()
    }
    fn volume_group_id(&self) -> Uuid {
        Uuid::from_slice(&self.0[1008..1008 + 16]).unwrap()
    }
    fn role(&self) -> u16 {
        u16::from_le_bytes(self.0[964..964 + 2].try_into().unwrap())
    }
}

const VOL_ROLE_SYSTEM: u16 = 1;

fn pread<T: Read + Seek>(file: &mut T, pos: u64, target: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(pos))?;
    file.read_exact(target)
}

fn validate_block_size(block_size: u32) -> io::Result<u32> {
    if block_size.is_power_of_two()
        && (NxSuperblock::MIN_BLOCK_SIZE..=NxSuperblock::MAX_BLOCK_SIZE).contains(&block_size)
    {
        Ok(block_size)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid APFS block size {block_size}"),
        ))
    }
}

fn block_offset(block: u64, block_size: u64) -> io::Result<u64> {
    block.checked_mul(block_size).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "APFS block offset overflow")
    })
}

fn btree_node_layout(cur_node: &BTreeNodePhys) -> Option<(usize, usize, usize, usize)> {
    if cur_node.0.len() < BTreeNodePhys::SIZE {
        return None;
    }
    if cur_node.flags() & BTreeNodePhys::FIXED_KV_SIZE == 0 {
        return None;
    }
    let is_root = cur_node.flags() & BTreeNodePhys::ROOT != 0;
    let val_end = cur_node
        .0
        .len()
        .checked_sub(if is_root { BTreeInfo::SIZE } else { 0 })?;
    let toc_off = BTreeNodePhys::SIZE.checked_add(cur_node.table_space().off() as usize)?;
    let toc_len = cur_node.table_space().len() as usize;
    let key_start = toc_off.checked_add(toc_len)?;
    if key_start > val_end {
        return None;
    }
    let nkeys = cur_node.nkeys() as usize;
    if nkeys > toc_len / KVOff::SIZE {
        return None;
    }
    Some((toc_off, key_start, val_end, nkeys))
}

fn lookup_leaf(cur_node: &BTreeNodePhys, key: u64, max_xid: u64) -> Option<u64> {
    let (toc_off, key_start, val_end, nkeys) = btree_node_layout(cur_node)?;
    if cur_node.level() != 0 {
        return None;
    }
    let mut best: Option<(u64, u32, u64)> = None;
    for i in 0..nkeys {
        let entry_off = toc_off + i * KVOff::SIZE;
        let entry = KVOff(cur_node.0.get(entry_off..entry_off + KVOff::SIZE)?);
        let key_off = key_start.checked_add(entry.k() as usize)?;
        let key_end = key_off.checked_add(OmapKey::SIZE)?;
        if key_end > val_end {
            return None;
        }
        let map_key = OmapKey(cur_node.0.get(key_off..key_end)?);
        let xid = map_key.xid();
        if map_key.oid() == key && xid <= max_xid {
            let val_off = val_end.checked_sub(entry.v() as usize)?;
            let val_end_off = val_off.checked_add(OmapVal::SIZE)?;
            if val_off < key_start || val_end_off > val_end {
                return None;
            }
            let val = OmapVal(cur_node.0.get(val_off..val_end_off)?);
            if best.map_or(true, |(best_xid, _, _)| xid >= best_xid) {
                best = Some((xid, val.flags(), val.paddr()));
            }
        }
    }
    best.and_then(|(_, flags, paddr)| (flags & OmapVal::DELETED == 0).then_some(paddr))
}

fn lookup_internal(cur_node: &BTreeNodePhys, key: u64, max_xid: u64) -> Option<u64> {
    let (toc_off, key_start, val_end, nkeys) = btree_node_layout(cur_node)?;
    if cur_node.level() == 0 {
        return None;
    }
    let val_size = if cur_node.flags() & BTreeNodePhys::HASHED != 0 {
        BTreeNodePhys::HASHED_CHILD_VAL_SIZE
    } else {
        BTreeNodePhys::CHILD_PTR_SIZE
    };
    let mut best: Option<((u64, u64), u64)> = None;
    for i in 0..nkeys {
        let entry_off = toc_off + i * KVOff::SIZE;
        let entry = KVOff(cur_node.0.get(entry_off..entry_off + KVOff::SIZE)?);
        let key_off = key_start.checked_add(entry.k() as usize)?;
        let key_end = key_off.checked_add(OmapKey::SIZE)?;
        if key_end > val_end {
            return None;
        }
        let map_key = OmapKey(cur_node.0.get(key_off..key_end)?);
        let entry_key = (map_key.oid(), map_key.xid());
        if entry_key <= (key, max_xid) {
            let val_off = val_end.checked_sub(entry.v() as usize)?;
            let val_end_off = val_off.checked_add(val_size)?;
            if val_off < key_start || val_end_off > val_end {
                return None;
            }
            let child_paddr = u64::from_le_bytes(
                cur_node
                    .0
                    .get(val_off..val_off + BTreeNodePhys::CHILD_PTR_SIZE)?
                    .try_into()
                    .ok()?,
            );
            if best.map_or(true, |(best_key, _)| entry_key >= best_key) {
                best = Some((entry_key, child_paddr));
            }
        }
    }
    best.map(|(_, child_paddr)| child_paddr)
}

fn lookup(cur_node: &BTreeNodePhys, key: u64) -> Option<u64> {
    lookup_leaf(cur_node, key, u64::MAX)
}

fn lookup_omap<T: Read + Seek>(
    disk: &mut T,
    block_size: u32,
    root_bytes: &[u8],
    key: u64,
    max_xid: u64,
) -> io::Result<Option<u64>> {
    let root = BTreeNodePhys(root_bytes);
    if root.0.len() < BTreeNodePhys::SIZE {
        return Ok(None);
    }
    if root.level() == 0 {
        return Ok(lookup_leaf(&root, key, max_xid));
    }
    let mut cur_level = root.level();
    let Some(mut next_paddr) = lookup_internal(&root, key, max_xid) else {
        return Ok(None);
    };
    let mut buf = vec![0; block_size as usize];
    for _ in 0..BTreeNodePhys::MAX_DEPTH {
        pread(disk, block_offset(next_paddr, block_size as u64)?, &mut buf)?;
        let node = BTreeNodePhys(&buf);
        if node.0.len() < BTreeNodePhys::SIZE
            || node.flags() & BTreeNodePhys::ROOT != 0
            || node.level() >= cur_level
        {
            return Ok(None);
        }
        if node.level() == 0 {
            return Ok(lookup_leaf(&node, key, max_xid));
        }
        cur_level = node.level();
        let Some(child_paddr) = lookup_internal(&node, key, max_xid) else {
            return Ok(None);
        };
        next_paddr = child_paddr;
    }
    Ok(None)
}

fn trim_zeroes(s: &[u8]) -> &[u8] {
    for i in 0..s.len() {
        if s[i] == 0 {
            return &s[..i];
        }
    }
    s
}

/// The volume groups of a container with their volumes, in the order of its
/// volume list: users pick a group by its number, so that must not change
/// from one call to the next.
fn scan_volume<T: Read + Seek>(disk: &mut T) -> io::Result<Vec<(Uuid, Vec<Volume>)>> {
    let mut sb = NxSuperblock::new();
    disk.read_exact(sb.get_buf())?;
    if sb.magic() != NxSuperblock::MAGIC {
        return Ok(Vec::new());
    }
    let block_size_u32 = validate_block_size(sb.block_size())?;
    let block_size = block_size_u32 as u64;
    let xp_desc_blocks = sb.xp_desc_blocks();
    if xp_desc_blocks & NxSuperblock::XP_DESC_BLOCKS_IS_BTREE != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported B-tree checkpoint descriptor area",
        ));
    }
    if xp_desc_blocks > NxSuperblock::MAX_XP_DESC_BLOCKS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("excessive APFS checkpoint descriptor block count {xp_desc_blocks}"),
        ));
    }
    let xp_desc_base = sb.xp_desc_base();
    for i in 0..xp_desc_blocks {
        let mut sbc = NxSuperblock::new();
        let blk = xp_desc_base.checked_add(i as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "APFS checkpoint block overflow")
        })?;
        pread(disk, block_offset(blk, block_size)?, sbc.get_buf())?;
        if sbc.magic() == NxSuperblock::MAGIC && sbc.xid() > sb.xid() {
            if sbc.block_size() != block_size_u32 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "mismatched APFS checkpoint block size",
                ));
            }
            sb = sbc;
        }
    }
    let mut omap_bytes = vec![0; OmapPhys::SIZE];
    pread(disk, block_offset(sb.omap_oid(), block_size)?, &mut omap_bytes)?;
    let omap = OmapPhys(&omap_bytes);
    let mut node_bytes = vec![0; block_size_u32 as usize];
    pread(disk, block_offset(omap.tree_oid(), block_size)?, &mut node_bytes)?;
    let mut vgs_found = Vec::<(Uuid, Vec<Volume>)>::new();
    let mut asb_bytes = vec![0; block_size_u32 as usize];
    for i in 0..NxSuperblock::MAX_FILE_SYSTEMS {
        let fs_id = sb.fs_oid(i);
        if fs_id == 0 {
            continue;
        }
        let Some(vsb) = lookup_omap(disk, block_size_u32, &node_bytes, fs_id, sb.xid())? else {
            continue;
        };
        pread(disk, block_offset(vsb, block_size)?, &mut asb_bytes)?;
        let asb = ApfsSuperblock(&asb_bytes);
        if asb.magic() != ApfsSuperblock::MAGIC || asb.volume_group_id().is_nil() {
            continue;
        }
        if let Ok(name) = std::str::from_utf8(trim_zeroes(asb.volname())) {
            let volume = Volume {
                name: name.to_owned(),
                is_system: asb.role() == VOL_ROLE_SYSTEM,
            };
            let vg_uuid = asb.volume_group_id();
            match vgs_found.iter_mut().find(|(uuid, _)| *uuid == vg_uuid) {
                Some((_, volumes)) => volumes.push(volume),
                None => vgs_found.push((vg_uuid, vec![volume])),
            }
        }
    }
    Ok(vgs_found)
}

#[derive(Debug)]
pub struct Volume {
    pub name: String,
    pub is_system: bool,
}

#[derive(Debug)]
pub struct BootCandidate {
    pub part_uuid: Uuid,
    pub vg_uuid: Uuid,
    pub volumes: Vec<Volume>,
}

fn swap_uuid(u: &Uuid) -> Uuid {
    let (a, b, c, d) = u.as_fields();
    Uuid::from_fields(a.swap_bytes(), b.swap_bytes(), c.swap_bytes(), d)
}

#[derive(Debug)]
pub enum Error {
    Parse,
    SectionTooBig,
    ApplyError(std::io::Error),
    OutOfRange,
    Ambiguous,
    NvramReadError(std::io::Error),
    DiskReadError(std::io::Error),
    VolumeNotFound,
}

impl From<apple_nvram::Error> for Error {
    fn from(e: apple_nvram::Error) -> Self {
        match e {
            apple_nvram::Error::ParseError => Error::Parse,
            apple_nvram::Error::SectionTooBig => Error::SectionTooBig,
            apple_nvram::Error::ApplyError(e) => Error::ApplyError(e),
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

pub fn get_boot_candidates() -> Result<Vec<BootCandidate>> {
    let disk = GptConfig::new()
        .writable(false)
        .logical_block_size(LogicalBlockSize::Lb4096)
        .open("/dev/nvme0n1")
        .map_err(Error::DiskReadError)?;
    let mut cands = Vec::new();
    for (i, v) in disk.partitions() {
        if v.part_type_guid.guid != "7C3457EF-0000-11AA-AA11-00306543ECAC" {
            continue;
        }
        let mut part = File::open(format!("/dev/nvme0n1p{i}")).map_err(Error::DiskReadError)?;
        for (vg_uuid, volumes) in scan_volume(&mut part).unwrap_or_default() {
            cands.push(BootCandidate {
                vg_uuid,
                volumes,
                part_uuid: swap_uuid(&v.part_guid),
            });
        }
    }

    return Ok(cands);
}

const ALT_BOOT_VAR: &'static [u8] = b"alt-boot-volume";

fn parse_boot_volume(raw: &[u8]) -> Result<BootCandidate> {
    let data = std::str::from_utf8(raw).map_err(|_| Error::Parse)?;
    let mut parts = data.split(':');
    let _fs_guid = parts.next().ok_or(Error::Parse)?;
    let part_uuid = parts.next().ok_or(Error::Parse)?;
    let part_vg_uuid = parts.next().ok_or(Error::Parse)?;
    if parts.next().is_some() {
        return Err(Error::Parse);
    }

    Ok(BootCandidate {
        volumes: Vec::new(),
        part_uuid: Uuid::parse_str(part_uuid).map_err(|_| Error::Parse)?,
        vg_uuid: Uuid::parse_str(part_vg_uuid).map_err(|_| Error::Parse)?,
    })
}

pub fn get_boot_volume(device: &str, next: bool) -> Result<BootCandidate> {
    let mut file = OpenOptions::new()
        .read(true)
        .open(device)
        .map_err(Error::NvramReadError)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(Error::NvramReadError)?;
    let mut nv = nvram_parse(&data)?;

    let active = nv.active_part_mut();
    let v;
    if next {
        v = active
            .get_variable(ALT_BOOT_VAR, VarType::System)
            .or(active.get_variable(b"boot-volume", VarType::System))
            .ok_or(Error::Parse);
    } else {
        v = active
            .get_variable(b"boot-volume", VarType::System)
            .ok_or(Error::Parse);
    }
    parse_boot_volume(v?.value().deref())
}

pub fn clear_next_boot(device: &str) -> Result<bool> {
    let mut file = mtd::open_rw(Path::new(device)).map_err(Error::ApplyError)?;
    let _window = WriteWindow::open(&file).map_err(Error::ApplyError)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(Error::ApplyError)?;
    let mut nv = nvram_parse(&data)?;
    nv.prepare_for_write();
    if nv.active_part_mut().get_variable(ALT_BOOT_VAR, VarType::System).is_none() {
        return Ok(false);
    }
    nv.active_part_mut().remove_variable(
        ALT_BOOT_VAR,
        VarType::System,
    );
    nv.apply(&mut file)?;
    Ok(true)
}

pub fn set_boot_volume(device: &str, cand: &BootCandidate, next: bool) -> Result<()> {
    let mut nvram_key: &[u8] = b"boot-volume".as_ref();
    if next {
        nvram_key = ALT_BOOT_VAR.as_ref();
    }

    let boot_str = format!(
        "EF57347C-0000-AA11-AA11-00306543ECAC:{}:{}",
        cand.part_uuid
            .hyphenated()
            .encode_upper(&mut Uuid::encode_buffer()),
        cand.vg_uuid
            .hyphenated()
            .encode_upper(&mut Uuid::encode_buffer())
    );
    let mut file = mtd::open_rw(Path::new(device)).map_err(Error::ApplyError)?;
    let _window = WriteWindow::open(&file).map_err(Error::ApplyError)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(Error::ApplyError)?;
    let mut nv = nvram_parse(&data)?;
    nv.prepare_for_write();
    nv.active_part_mut().insert_variable(
        nvram_key,
        Cow::Owned(boot_str.into_bytes()),
        VarType::System,
    );
    nv.apply(&mut file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const BANK_SIZE: usize = 0x10000;

    fn empty_v3_image() -> Vec<u8> {
        #[rustfmt::skip]
        const HEADER: [u8; 24] = [
            0x33, 0x56, 0x56, 0x4e, 0x00, 0x00, 0x01, 0x00,
            0x01, 0x00, 0x00, 0x00, 0xfe, 0x5a, 0x01, 0x00,
            0x00, 0x40, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00,
        ];
        let mut data = vec![0xff; 2 * BANK_SIZE];
        data[..HEADER.len()].copy_from_slice(&HEADER);
        data
    }

    struct TempNvram(PathBuf);

    impl TempNvram {
        fn with_var(tag: &str, key: &[u8], val: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "aurora-bless-test-{}-{tag}.bin",
                std::process::id()
            ));
            let img = empty_v3_image();
            {
                let mut nv = nvram_parse(&img).unwrap();
                nv.prepare_for_write();
                nv.active_part_mut()
                    .insert_variable(key, Cow::Borrowed(val), VarType::System);
                let mut f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)
                    .unwrap();
                std::io::Write::write_all(&mut f, &img).unwrap();
                f.seek(SeekFrom::Start(0)).unwrap();
                nv.apply(&mut f).unwrap();
            }
            Self(path)
        }

        fn path_str(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }

    impl Drop for TempNvram {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn get_boot_volume_roundtrip_and_next() {
        let part_uuid = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let vg_uuid = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
        let val = format!(
            "EF57347C-0000-AA11-AA11-00306543ECAC:{}:{}",
            part_uuid.hyphenated().encode_upper(&mut Uuid::encode_buffer()),
            vg_uuid.hyphenated().encode_upper(&mut Uuid::encode_buffer())
        );
        let nv = TempNvram::with_var("valid", b"boot-volume", val.as_bytes());
        let got = get_boot_volume(nv.path_str(), false).unwrap();
        assert_eq!(got.part_uuid, part_uuid);
        assert_eq!(got.vg_uuid, vg_uuid);
        let got_next = get_boot_volume(nv.path_str(), true).unwrap();
        assert_eq!(got_next.part_uuid, part_uuid);
        assert_eq!(got_next.vg_uuid, vg_uuid);
    }

    #[test]
    fn get_boot_volume_rejects_malformed_nvram_without_panic() {
        let cases: &[(&str, &[u8])] = &[
            ("non-utf8", &[0xff, 0xfe, 0x80]),
            ("empty", b""),
            ("two-fields", b"EF57347C-0000-AA11-AA11-00306543ECAC:11111111-2222-3333-4444-555555555555"),
            ("four-fields", b"a:11111111-2222-3333-4444-555555555555:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee:extra"),
            ("bad-part-uuid", b"EF57347C-0000-AA11-AA11-00306543ECAC:not-a-uuid:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
            ("bad-vg-uuid", b"EF57347C-0000-AA11-AA11-00306543ECAC:11111111-2222-3333-4444-555555555555:not-a-uuid"),
        ];
        for (name, raw) in cases {
            let nv = TempNvram::with_var(name, b"boot-volume", raw);
            let res = get_boot_volume(nv.path_str(), false);
            assert!(
                matches!(res, Err(Error::Parse)),
                "case {name}: expected Err(Error::Parse), got {res:?}"
            );
        }
    }

    fn write_u16(buf: &mut [u8], off: usize, val: u16) {
        buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u32(buf: &mut [u8], off: usize, val: u32) {
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u64(buf: &mut [u8], off: usize, val: u64) {
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
    }

    fn make_nx_block(
        block_size: u32,
        xid: u64,
        xp_desc_blocks: u32,
        xp_desc_base: u64,
        omap_oid: u64,
        fs_oid0: u64,
    ) -> Vec<u8> {
        let mut blk = vec![0u8; 4096];
        write_u64(&mut blk, 16, xid);
        write_u32(&mut blk, 32, NxSuperblock::MAGIC);
        write_u32(&mut blk, 36, block_size);
        write_u32(&mut blk, 104, xp_desc_blocks);
        write_u64(&mut blk, 112, xp_desc_base);
        write_u64(&mut blk, 160, omap_oid);
        write_u64(&mut blk, 184, fs_oid0);
        blk
    }

    fn make_omap_block(tree_oid: u64) -> Vec<u8> {
        let mut blk = vec![0u8; 4096];
        write_u64(&mut blk, 48, tree_oid);
        blk
    }

    fn make_omap_leaf_node_full(flags: u16, entries: &[(u64, u64, u32, u64)]) -> Vec<u8> {
        let mut blk = vec![0u8; 4096];
        write_u16(&mut blk, 32, flags);
        write_u16(&mut blk, 34, 0);
        write_u32(&mut blk, 36, entries.len() as u32);
        let toc_len = (entries.len() * KVOff::SIZE) as u16;
        write_u16(&mut blk, 40, 0);
        write_u16(&mut blk, 42, toc_len);
        let toc_off = BTreeNodePhys::SIZE;
        let key_start = toc_off + toc_len as usize;
        let is_root = flags & BTreeNodePhys::ROOT != 0;
        let val_end = blk.len() - if is_root { BTreeInfo::SIZE } else { 0 };
        for (i, &(oid, xid, vflags, paddr)) in entries.iter().enumerate() {
            let k_rel = (i * 16) as u16;
            let v_rel = ((i + 1) * 16) as u16;
            write_u16(&mut blk, toc_off + i * KVOff::SIZE, k_rel);
            write_u16(&mut blk, toc_off + i * KVOff::SIZE + 2, v_rel);
            let k_off = key_start + k_rel as usize;
            write_u64(&mut blk, k_off, oid);
            write_u64(&mut blk, k_off + 8, xid);
            let v_off = val_end - v_rel as usize;
            write_u32(&mut blk, v_off, vflags);
            write_u32(&mut blk, v_off + 4, 4096);
            write_u64(&mut blk, v_off + 8, paddr);
        }
        blk
    }

    fn make_omap_internal_node(flags: u16, level: u16, entries: &[(u64, u64, u64)]) -> Vec<u8> {
        let mut blk = vec![0u8; 4096];
        write_u16(&mut blk, 32, flags);
        write_u16(&mut blk, 34, level);
        write_u32(&mut blk, 36, entries.len() as u32);
        let toc_len = (entries.len() * KVOff::SIZE) as u16;
        write_u16(&mut blk, 40, 0);
        write_u16(&mut blk, 42, toc_len);
        let toc_off = BTreeNodePhys::SIZE;
        let key_start = toc_off + toc_len as usize;
        let is_root = flags & BTreeNodePhys::ROOT != 0;
        let val_end = blk.len() - if is_root { BTreeInfo::SIZE } else { 0 };
        for (i, &(oid, xid, child_paddr)) in entries.iter().enumerate() {
            let k_rel = (i * 16) as u16;
            let v_rel = ((i + 1) * 8) as u16;
            write_u16(&mut blk, toc_off + i * KVOff::SIZE, k_rel);
            write_u16(&mut blk, toc_off + i * KVOff::SIZE + 2, v_rel);
            let k_off = key_start + k_rel as usize;
            write_u64(&mut blk, k_off, oid);
            write_u64(&mut blk, k_off + 8, xid);
            let v_off = val_end - v_rel as usize;
            write_u64(&mut blk, v_off, child_paddr);
        }
        blk
    }

    fn make_omap_leaf_node(entries: &[(u64, u64)]) -> Vec<u8> {
        let full: Vec<_> = entries.iter().map(|&(oid, paddr)| (oid, 1, 0, paddr)).collect();
        make_omap_leaf_node_full(BTreeNodePhys::ROOT | BTreeNodePhys::FIXED_KV_SIZE, &full)
    }

    fn make_apfs_sb_block(name: &str, vg_uuid: Uuid, role: u16) -> Vec<u8> {
        let mut blk = vec![0u8; 4096];
        write_u32(&mut blk, 32, 0x4253_5041); // 'APSB'
        blk[240..256].copy_from_slice(Uuid::from_u128(0x1234).as_bytes());
        let nb = name.as_bytes();
        blk[704..704 + nb.len()].copy_from_slice(nb);
        write_u16(&mut blk, 964, role);
        blk[1008..1024].copy_from_slice(vg_uuid.as_bytes());
        blk
    }

    #[test]
    fn scan_volume_handles_valid_image_and_checkpoint_xp_desc_base() {
        let vg_uuid = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
        let mut img = vec![0u8; 8 * 4096];
        // Block 0: primary superblock with xp_desc_base=1, xp_desc_blocks=3, xid=1
        img[0..4096].copy_from_slice(&make_nx_block(4096, 1, 3, 1, 4, 0x400));
        // Block 1: checkpoint xid=2 with a different xp_desc_base=99 (must not shift loop base)
        img[4096..8192].copy_from_slice(&make_nx_block(4096, 2, 3, 99, 4, 0x400));
        // Block 2: newest checkpoint xid=5 pointing to omap at block 5
        img[8192..12288].copy_from_slice(&make_nx_block(4096, 5, 3, 1, 5, 0x400));
        // Block 3: older checkpoint xid=3
        img[12288..16384].copy_from_slice(&make_nx_block(4096, 3, 3, 1, 4, 0x400));
        // Block 5: OMAP pointing to B-tree root at block 6
        img[5 * 4096..6 * 4096].copy_from_slice(&make_omap_block(6));
        // Block 6: OMAP B-tree leaf mapping 0x400 -> block 7
        img[6 * 4096..7 * 4096].copy_from_slice(&make_omap_leaf_node(&[(0x400, 7)]));
        // Block 7: APFS volume superblock
        img[7 * 4096..8 * 4096].copy_from_slice(&make_apfs_sb_block("Macintosh HD", vg_uuid, VOL_ROLE_SYSTEM));

        let mut cursor = io::Cursor::new(img);
        let vgs = scan_volume(&mut cursor).expect("valid APFS image should scan cleanly");
        assert_eq!(vgs.len(), 1);
        assert_eq!(vgs[0].0, vg_uuid);
        let vols = &vgs[0].1;
        assert_eq!(vols.len(), 1);
        assert_eq!(vols[0].name, "Macintosh HD");
        assert!(vols[0].is_system);
    }

    #[test]
    fn scan_volume_rejects_corrupt_block_size_and_overflows() {
        for &bs in &[0u32, 512u32, 5000u32, 131072u32, u32::MAX] {
            let mut img = vec![0u8; 4 * 4096];
            img[0..4096].copy_from_slice(&make_nx_block(bs, 1, 0, 0, 1, 0x400));
            let res = scan_volume(&mut io::Cursor::new(img));
            assert!(res.is_err(), "block_size={bs} should fail cleanly, got {res:?}");
        }

        // Corrupt checkpoint attempting to shrink block_size after block 0 validated
        let mut img = vec![0u8; 4 * 4096];
        img[0..4096].copy_from_slice(&make_nx_block(4096, 1, 1, 1, 2, 0x400));
        img[4096..8192].copy_from_slice(&make_nx_block(512, 9, 1, 1, 2, 0x400));
        img[2 * 4096..3 * 4096].copy_from_slice(&make_omap_block(3));
        img[3 * 4096..4 * 4096].copy_from_slice(&make_omap_leaf_node(&[(0x400, 3)]));
        let res = scan_volume(&mut io::Cursor::new(img));
        assert!(res.is_err(), "mismatched checkpoint block_size should fail cleanly");

        // B-tree checkpoint descriptor flag and excessive xp_desc_blocks
        for &cnt in &[NxSuperblock::XP_DESC_BLOCKS_IS_BTREE | 1, NxSuperblock::MAX_XP_DESC_BLOCKS + 1] {
            let mut img = vec![0u8; 4096];
            img[0..4096].copy_from_slice(&make_nx_block(4096, 1, cnt, 1, 1, 0x400));
            let res = scan_volume(&mut io::Cursor::new(img));
            assert!(res.is_err(), "xp_desc_blocks={cnt:#x} should fail cleanly");
        }

        // Overflowing omap_oid * block_size
        let mut img = vec![0u8; 4096];
        img[0..4096].copy_from_slice(&make_nx_block(4096, 1, 0, 0, u64::MAX / 4096 + 1, 0x400));
        let res = scan_volume(&mut io::Cursor::new(img));
        assert!(res.is_err(), "overflowing omap_oid should fail cleanly");

        // Overflowing xp_desc_base + i
        let mut img = vec![0u8; 4096];
        img[0..4096].copy_from_slice(&make_nx_block(4096, 1, 2, u64::MAX, 1, 0x400));
        let res = scan_volume(&mut io::Cursor::new(img));
        assert!(res.is_err(), "overflowing xp_desc_base should fail cleanly");
    }

    #[test]
    fn lookup_rejects_corrupt_btree_nodes_without_panic() {
        // Node shorter than BTreeNodePhys header
        assert_eq!(lookup(&BTreeNodePhys(&[0u8; 16]), 1), None);

        // Node too small to hold BTreeInfo footer with ROOT flag
        let mut tiny_root = vec![0u8; BTreeNodePhys::SIZE];
        write_u16(&mut tiny_root, 32, BTreeNodePhys::ROOT | BTreeNodePhys::FIXED_KV_SIZE);
        assert_eq!(lookup(&BTreeNodePhys(&tiny_root), 1), None);

        // Non-leaf level (used to hit unimplemented!())
        let mut non_leaf = make_omap_leaf_node(&[(1, 2)]);
        write_u16(&mut non_leaf, 34, 1);
        assert_eq!(lookup(&BTreeNodePhys(&non_leaf), 1), None);

        // Missing FIXED_KV_SIZE flag (used to hit unimplemented!())
        let mut var_kv = make_omap_leaf_node(&[(1, 2)]);
        write_u16(&mut var_kv, 32, BTreeNodePhys::ROOT);
        assert_eq!(lookup(&BTreeNodePhys(&var_kv), 1), None);

        // Huge nkeys exceeding table_space
        let mut bad_nkeys = make_omap_leaf_node(&[(1, 2)]);
        write_u32(&mut bad_nkeys, 36, 10_000);
        assert_eq!(lookup(&BTreeNodePhys(&bad_nkeys), 999), None);

        // Entry key offset past end of node
        let mut bad_k = make_omap_leaf_node(&[(1, 2)]);
        write_u16(&mut bad_k, BTreeNodePhys::SIZE, 0xffff);
        assert_eq!(lookup(&BTreeNodePhys(&bad_k), 1), None);

        // Entry value offset larger than val_end (subtraction underflow)
        let mut bad_v_underflow = make_omap_leaf_node(&[(1, 2)]);
        write_u16(&mut bad_v_underflow, BTreeNodePhys::SIZE + 2, 0xffff);
        assert_eq!(lookup(&BTreeNodePhys(&bad_v_underflow), 1), None);

        // Entry value offset too small for 16-byte OmapVal
        let mut bad_v_short = make_omap_leaf_node(&[(1, 2)]);
        write_u16(&mut bad_v_short, BTreeNodePhys::SIZE + 2, 4);
        assert_eq!(lookup(&BTreeNodePhys(&bad_v_short), 1), None);
    }

    #[test]
    fn scan_volume_traverses_multilevel_omap_btree() {
        let vg_a = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
        let vg_b = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let mut img = vec![0u8; 12 * 4096];
        // Block 0: NX superblock (xid=6) referencing two volumes 0x400 and 0x500
        let mut nx = make_nx_block(4096, 6, 0, 0, 1, 0x400);
        write_u64(&mut nx, 184 + 8, 0x500);
        img[0..4096].copy_from_slice(&nx);
        // Block 1: OMAP -> root node at block 2
        img[4096..8192].copy_from_slice(&make_omap_block(2));
        // Block 2: level-2 root internal node -> level-1 internal nodes at blocks 3 & 4
        img[2 * 4096..3 * 4096].copy_from_slice(&make_omap_internal_node(
            BTreeNodePhys::ROOT | BTreeNodePhys::FIXED_KV_SIZE,
            2,
            &[(0x400, 1, 3), (0x500, 1, 4)],
        ));
        // Block 3: level-1 internal node splitting 0x400 across leaves 5 (xid 1..3) and 6 (xid 5..8)
        img[3 * 4096..4 * 4096].copy_from_slice(&make_omap_internal_node(
            BTreeNodePhys::FIXED_KV_SIZE,
            1,
            &[(0x400, 1, 5), (0x400, 5, 6)],
        ));
        // Block 4: level-1 internal node -> leaf 7 for 0x500
        img[4 * 4096..5 * 4096].copy_from_slice(&make_omap_internal_node(
            BTreeNodePhys::FIXED_KV_SIZE,
            1,
            &[(0x500, 1, 7)],
        ));
        // Block 5: leaf (non-root) older XIDs for 0x400
        img[5 * 4096..6 * 4096].copy_from_slice(&make_omap_leaf_node_full(
            BTreeNodePhys::FIXED_KV_SIZE,
            &[(0x400, 1, 0, 8), (0x400, 3, 0, 8)],
        ));
        // Block 6: leaf (non-root) xid=5 (must win for sb.xid=6) and xid=9 (future, ignored)
        img[6 * 4096..7 * 4096].copy_from_slice(&make_omap_leaf_node_full(
            BTreeNodePhys::FIXED_KV_SIZE,
            &[(0x400, 5, 0, 9), (0x400, 9, 0, 10)],
        ));
        // Block 7: leaf (non-root) for 0x500 -> block 11
        img[7 * 4096..8 * 4096].copy_from_slice(&make_omap_leaf_node_full(
            BTreeNodePhys::FIXED_KV_SIZE,
            &[(0x500, 2, 0, 11)],
        ));
        img[8 * 4096..9 * 4096].copy_from_slice(&make_apfs_sb_block("Old Name", vg_a, VOL_ROLE_SYSTEM));
        img[9 * 4096..10 * 4096].copy_from_slice(&make_apfs_sb_block("Macintosh HD", vg_a, VOL_ROLE_SYSTEM));
        img[10 * 4096..11 * 4096].copy_from_slice(&make_apfs_sb_block("Future Name", vg_a, VOL_ROLE_SYSTEM));
        img[11 * 4096..12 * 4096].copy_from_slice(&make_apfs_sb_block("Second OS", vg_b, VOL_ROLE_SYSTEM));

        let vgs = scan_volume(&mut io::Cursor::new(img)).expect("3-level OMAP should scan cleanly");
        assert_eq!(vgs.len(), 2, "expected both volume groups, got {vgs:?}");
        assert_eq!((vgs[0].0, vgs[0].1[0].name.as_str()), (vg_a, "Macintosh HD"));
        assert_eq!((vgs[1].0, vgs[1].1[0].name.as_str()), (vg_b, "Second OS"));
    }

    #[test]
    fn scan_volume_keeps_the_order_of_the_container() {
        // The numbers in --list-volumes and --set-boot are positions in this list.
        let mut img = vec![0u8; 12 * 4096];
        let mut nx = make_nx_block(4096, 1, 0, 0, 1, 0x400);
        let mut entries = Vec::new();
        for i in 0..9u64 {
            write_u64(&mut nx, 184 + 8 * i as usize, 0x400 + i);
            entries.push((0x400 + i, 3 + i));
            // Volumes 0 and 8 are one group.
            let sb = make_apfs_sb_block(&format!("OS {i}"), Uuid::from_u128(100 - i as u128 % 8), VOL_ROLE_SYSTEM);
            let at = (3 + i as usize) * 4096;
            img[at..at + 4096].copy_from_slice(&sb);
        }
        img[0..4096].copy_from_slice(&nx);
        img[4096..8192].copy_from_slice(&make_omap_block(2));
        img[2 * 4096..3 * 4096].copy_from_slice(&make_omap_leaf_node(&entries));

        let vgs = scan_volume(&mut io::Cursor::new(img)).expect("valid APFS image should scan cleanly");
        let names: Vec<String> = vgs
            .iter()
            .map(|(_, vols)| vols.iter().map(|v| v.name.as_str()).collect::<Vec<_>>().join("+"))
            .collect();
        assert_eq!(names, ["OS 0+OS 8", "OS 1", "OS 2", "OS 3", "OS 4", "OS 5", "OS 6", "OS 7"]);
    }

    #[test]
    fn scan_volume_selects_latest_xid_and_respects_tombstones() {
        let vg_live = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
        let vg_del = Uuid::parse_str("22222222-3333-4444-5555-666666666666").unwrap();
        let mut img = vec![0u8; 8 * 4096];
        let mut nx = make_nx_block(4096, 5, 0, 0, 1, 0x400);
        write_u64(&mut nx, 184 + 8, 0x401);
        img[0..4096].copy_from_slice(&nx);
        img[4096..8192].copy_from_slice(&make_omap_block(2));
        // 0x400: xid 2 (old), xid 5 (current), xid 9 (future)
        // 0x401: xid 2 (live), xid 4 (OMAP_VAL_DELETED tombstone = 0x1)
        img[2 * 4096..3 * 4096].copy_from_slice(&make_omap_leaf_node_full(
            BTreeNodePhys::ROOT | BTreeNodePhys::FIXED_KV_SIZE,
            &[
                (0x400, 2, 0, 3),
                (0x400, 5, 0, 4),
                (0x400, 9, 0, 5),
                (0x401, 2, 0, 6),
                (0x401, 4, 0x1, 0),
            ],
        ));
        img[3 * 4096..4 * 4096].copy_from_slice(&make_apfs_sb_block("Stale", vg_live, VOL_ROLE_SYSTEM));
        img[4 * 4096..5 * 4096].copy_from_slice(&make_apfs_sb_block("Current", vg_live, VOL_ROLE_SYSTEM));
        img[5 * 4096..6 * 4096].copy_from_slice(&make_apfs_sb_block("Future", vg_live, VOL_ROLE_SYSTEM));
        img[6 * 4096..7 * 4096].copy_from_slice(&make_apfs_sb_block("Deleted", vg_del, VOL_ROLE_SYSTEM));

        let vgs = scan_volume(&mut io::Cursor::new(img)).expect("leaf XID scan should succeed");
        assert_eq!(vgs.len(), 1, "deleted volume must not be resurrected: {vgs:?}");
        assert_eq!((vgs[0].0, vgs[0].1[0].name.as_str()), (vg_live, "Current"));
    }

    #[test]
    fn scan_volume_guards_corrupt_cycles_and_bad_asb_magic() {
        let vg = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();

        // Cycle: level-1 root pointing back to itself (non-decreasing level)
        let mut cyclic = vec![0u8; 4 * 4096];
        cyclic[0..4096].copy_from_slice(&make_nx_block(4096, 5, 0, 0, 1, 0x400));
        cyclic[4096..8192].copy_from_slice(&make_omap_block(2));
        cyclic[2 * 4096..3 * 4096].copy_from_slice(&make_omap_internal_node(
            BTreeNodePhys::ROOT | BTreeNodePhys::FIXED_KV_SIZE,
            1,
            &[(0x400, 1, 2)],
        ));
        let vgs = scan_volume(&mut io::Cursor::new(cyclic)).expect("cyclic tree must terminate");
        assert!(vgs.is_empty());

        // Non-root child spuriously marked BTNODE_ROOT must be rejected
        let mut child_root = vec![0u8; 5 * 4096];
        child_root[0..4096].copy_from_slice(&make_nx_block(4096, 5, 0, 0, 1, 0x400));
        child_root[4096..8192].copy_from_slice(&make_omap_block(2));
        child_root[2 * 4096..3 * 4096].copy_from_slice(&make_omap_internal_node(
            BTreeNodePhys::ROOT | BTreeNodePhys::FIXED_KV_SIZE,
            1,
            &[(0x400, 1, 3)],
        ));
        child_root[3 * 4096..4 * 4096].copy_from_slice(&make_omap_leaf_node(&[(0x400, 4)]));
        child_root[4 * 4096..5 * 4096].copy_from_slice(&make_apfs_sb_block("BadChild", vg, VOL_ROLE_SYSTEM));
        let vgs = scan_volume(&mut io::Cursor::new(child_root)).expect("child with ROOT flag must fail cleanly");
        assert!(vgs.is_empty());

        // Corrupt internal node value offset must return None without panic
        let mut bad_internal = make_omap_internal_node(
            BTreeNodePhys::ROOT | BTreeNodePhys::FIXED_KV_SIZE,
            1,
            &[(0x400, 1, 3)],
        );
        write_u16(&mut bad_internal, BTreeNodePhys::SIZE + 2, 4);
        assert_eq!(lookup_internal(&BTreeNodePhys(&bad_internal), 0x400, 5), None);

        // Volume block lacking APSB magic must be ignored instead of parsed as a volume
        let mut bad_magic = vec![0u8; 4 * 4096];
        bad_magic[0..4096].copy_from_slice(&make_nx_block(4096, 5, 0, 0, 1, 0x400));
        bad_magic[4096..8192].copy_from_slice(&make_omap_block(2));
        bad_magic[2 * 4096..3 * 4096].copy_from_slice(&make_omap_leaf_node(&[(0x400, 3)]));
        let mut fake_sb = make_apfs_sb_block("Garbage", vg, VOL_ROLE_SYSTEM);
        write_u32(&mut fake_sb, 32, 0xdead_beef);
        bad_magic[3 * 4096..4 * 4096].copy_from_slice(&fake_sb);
        let vgs = scan_volume(&mut io::Cursor::new(bad_magic)).expect("bad APSB magic should skip");
        assert!(vgs.is_empty(), "non-APSB block should not be treated as a volume: {vgs:?}");
    }
}
