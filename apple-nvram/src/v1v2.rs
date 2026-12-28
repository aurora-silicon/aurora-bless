use std::{
    borrow::Cow,
    collections::HashMap,
    fmt::{Debug, Display, Formatter},
};

use crate::{chrp_checksum_add, slice_find, slice_rstrip, Error, Result, VarType};

pub struct UnescapeVal<I> {
    inner: I,
    esc_out: u8,
    remaining: u8,
}

impl<I> UnescapeVal<I>
where
    I: Iterator<Item = u8>,
{
    pub fn new(inner: I) -> Self {
        Self {
            inner,
            esc_out: 0,
            remaining: 0,
        }
    }
}

impl<I> Iterator for UnescapeVal<I>
where
    I: Iterator<Item = u8>,
{
    type Item = u8;
    fn next(&mut self) -> Option<u8> {
        if self.remaining != 0 {
            self.remaining -= 1;
            return Some(self.esc_out);
        }
        while let Some(n) = self.inner.next() {
            if n != 0xFF {
                return Some(n);
            }
            let count = self.inner.next()?;
            let run = count & 0x7F;
            if run == 0 {
                continue;
            }
            self.esc_out = if count & 0x80 == 0 { 0 } else { 0xFF };
            self.remaining = run - 1;
            return Some(self.esc_out);
        }
        None
    }
}

fn escape_val(val: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(val.len());
    let mut i = 0;
    while i < val.len() {
        let b = val[i];
        if b == 0x00 || b == 0xFF {
            let mut run = 1usize;
            while i + run < val.len() && val[i + run] == b && run < 0x7F {
                run += 1;
            }
            out.push(0xFF);
            out.push(if b == 0x00 {
                run as u8
            } else {
                0x80 | (run as u8)
            });
            i += run;
        } else {
            out.push(b);
            i += 1;
        }
    }
    out
}

#[derive(Clone)]
pub struct CHRPHeader<'a> {
    pub name: &'a [u8],
    pub size: u16,
    pub signature: u8,
}

impl Debug for CHRPHeader<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CHRPHeader")
            .field("name", &String::from_utf8_lossy(self.name).into_owned())
            .field("size", &self.size)
            .field("signature", &self.signature)
            .finish()
    }
}

impl CHRPHeader<'_> {
    pub fn parse(nvr: &[u8]) -> Result<CHRPHeader<'_>> {
        if nvr.len() < 16 {
            return Err(Error::ParseError);
        }
        let signature = nvr[0];
        let cksum = nvr[1];
        let size = u16::from_le_bytes(nvr[2..4].try_into().unwrap());
        let name = slice_rstrip(&nvr[4..16], &0);
        let cand = CHRPHeader {
            name,
            size,
            signature,
        };
        if cand.checksum() != cksum {
            return Err(Error::ParseError);
        }
        Ok(cand)
    }
    fn checksum(&self) -> u8 {
        let mut cksum = 0;
        for &u in self.name {
            cksum = chrp_checksum_add(cksum, u);
        }
        cksum = chrp_checksum_add(cksum, self.signature);
        cksum = chrp_checksum_add(cksum, (self.size & 0xFF) as u8);
        chrp_checksum_add(cksum, (self.size >> 8) as u8)
    }

    pub fn serialize(&self, v: &mut Vec<u8>) {
        v.push(self.signature);
        v.push(self.checksum());
        v.extend_from_slice(&self.size.to_le_bytes());
        v.extend_from_slice(self.name);
        for _ in 0..(12 - self.name.len()) {
            v.push(0);
        }
    }
}

#[derive(Clone)]
pub struct Variable<'a> {
    pub key: Cow<'a, [u8]>,
    pub value: Cow<'a, [u8]>,
    pub typ: VarType,
}

impl<'a> crate::Variable<'a> for Variable<'a> {
    fn value(&self) -> Cow<'a, [u8]> {
        Cow::Owned(UnescapeVal::new(self.value.iter().copied()).collect())
    }
}

impl Display for Variable<'_> {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        let key = String::from_utf8_lossy(&self.key);
        let mut value = String::new();
        for c in UnescapeVal::new(self.value.iter().copied()) {
            if (c as char).is_ascii() && !(c as char).is_ascii_control() {
                value.push(c as char);
            } else {
                value.push_str(&format!("%{c:02x}"));
            }
        }

        let value: String = value.chars().take(128).collect();
        write!(f, "{}:{}={}", self.typ, key, value)
    }
}

#[derive(Clone)]
pub struct Section<'a> {
    pub header: CHRPHeader<'a>,
    pub values: HashMap<Cow<'a, [u8]>, Variable<'a>>,
}

impl Section<'_> {
    pub fn parse(mut nvr: &[u8]) -> Result<Section<'_>> {
        let header = CHRPHeader::parse(nvr)?;
        let size = header.size as usize * 16;
        if size < 16 || size > nvr.len() {
            return Err(Error::ParseError);
        }
        nvr = &nvr[16..size];
        let mut values = HashMap::new();
        loop {
            let zero = slice_find(nvr, &0);
            if zero.is_none() {
                break;
            }
            let zero = zero.unwrap();
            let cand = &nvr[..zero];
            let eq = slice_find(cand, &b'=');
            if eq.is_none() {
                break;
            }
            let eq = eq.unwrap();
            let key = &cand[..eq];
            let typ = if header.name == b"common" {
                VarType::Common
            } else {
                VarType::System
            };
            values.insert(
                Cow::Borrowed(key),
                Variable {
                    key: Cow::Borrowed(key),
                    value: Cow::Borrowed(&cand[(eq + 1)..]),
                    typ,
                },
            );
            nvr = &nvr[(zero + 1)..]
        }
        Ok(Section { header, values })
    }
    fn size_bytes(&self) -> usize {
        self.header.size as usize * 16
    }
    pub fn serialize(&self, v: &mut Vec<u8>) -> Result<()> {
        let start_size = v.len();
        self.header.serialize(v);
        for val in self.values.values() {
            v.extend_from_slice(&val.key);
            v.push(b'=');
            v.extend_from_slice(&val.value);
            v.push(0);
        }
        let my_size = v.len() - start_size;
        if my_size > self.size_bytes() {
            return Err(Error::SectionTooBig);
        }
        for _ in 0..(self.size_bytes() - my_size) {
            v.push(0);
        }
        Ok(())
    }
}

struct SectionDebug<'a, 'b>(&'a Section<'b>);
impl Debug for SectionDebug<'_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut m = f.debug_map();
        for v in self.0.values.values() {
            m.entry(
                &String::from_utf8_lossy(&v.key).into_owned(),
                &String::from_utf8_lossy(
                    &UnescapeVal::new(v.value.iter().copied()).collect::<Vec<_>>(),
                )
                .into_owned(),
            );
        }
        m.finish()
    }
}

impl Debug for Section<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Section")
            .field("header", &self.header)
            .field("values", &SectionDebug(self))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct Partition<'a> {
    pub header: CHRPHeader<'a>,
    pub generation: u32,
    pub common: Section<'a>,
    pub system: Section<'a>,
}

impl<'a> Partition<'a> {
    pub fn parse(nvr: &[u8]) -> Result<Partition<'_>> {
        let header = CHRPHeader::parse(nvr)?;
        if header.name != b"nvram" || nvr.len() < 32 {
            return Err(Error::ParseError);
        }
        let adler = u32::from_le_bytes(nvr[16..20].try_into().unwrap());
        let generation = u32::from_le_bytes(nvr[20..24].try_into().unwrap());
        let sec1 = Section::parse(&nvr[32..])?;
        let sec2_start = 32 + sec1.size_bytes();
        let sec2 = Section::parse(nvr.get(sec2_start..).ok_or(Error::ParseError)?)?;
        let end = sec2_start + sec2.size_bytes();
        let calc_adler = adler32::adler32(nvr.get(20..end).ok_or(Error::ParseError)?).unwrap();
        if adler != calc_adler {
            return Err(Error::ParseError);
        }
        let mut com = None;
        let mut sys = None;
        if sec1.header.name == b"common" {
            com = Some(sec1);
        } else if sec1.header.name == b"system" {
            sys = Some(sec1);
        }
        if sec2.header.name == b"common" {
            com = Some(sec2);
        } else if sec2.header.name == b"system" {
            sys = Some(sec2);
        }
        if com.is_none() || sys.is_none() {
            return Err(Error::ParseError);
        }
        Ok(Partition {
            header,
            generation,
            common: com.unwrap(),
            system: sys.unwrap(),
        })
    }
    fn size_bytes(&self) -> usize {
        32 + self.common.size_bytes() + self.system.size_bytes()
    }
    pub fn serialize(&self, v: &mut Vec<u8>) -> Result<()> {
        self.header.serialize(v);
        v.extend_from_slice(&[0; 4]);
        let adler_start = v.len();
        v.extend_from_slice(&self.generation.to_le_bytes());
        v.extend_from_slice(&[0; 8]);
        self.common.serialize(v)?;
        self.system.serialize(v)?;
        let adler_end = v.len();
        let adler = adler32::adler32(&v[adler_start..adler_end]).unwrap();
        v[(adler_start - 4)..adler_start].copy_from_slice(&adler.to_le_bytes());
        Ok(())
    }

    pub fn variables(&self) -> impl Iterator<Item = &Variable<'a>> {
        self.common
            .values
            .values()
            .chain(self.system.values.values())
    }
}

impl<'a> crate::Partition<'a> for Partition<'a> {
    fn get_variable(&self, key: &[u8], typ: VarType) -> Option<&dyn crate::Variable<'a>> {
        match typ {
            VarType::Common => self
                .common
                .values
                .get(key)
                .map(|v| v as &dyn crate::Variable),
            VarType::System => self
                .system
                .values
                .get(key)
                .map(|v| v as &dyn crate::Variable),
        }
    }

    fn insert_variable(&mut self, key: &[u8], value: Cow<'a, [u8]>, typ: VarType) {
        let value = if value.iter().any(|&b| b == 0x00 || b == 0xFF) {
            Cow::Owned(escape_val(&value))
        } else {
            value
        };
        match typ {
            VarType::Common => &mut self.common,
            VarType::System => &mut self.system,
        }
        .values
        .insert(
            Cow::Owned(key.into()),
            Variable {
                key: Cow::Owned(key.into()),
                value,
                typ,
            },
        );
    }

    fn remove_variable(&mut self, key: &[u8], typ: VarType) {
        match typ {
            VarType::Common => &mut self.common,
            VarType::System => &mut self.system,
        }
        .values
        .remove(key);
    }

    fn variables(&self) -> Box<dyn Iterator<Item = &dyn crate::Variable<'a>> + '_> {
        Box::new(self.variables().map(|e| e as &dyn crate::Variable<'a>))
    }
}

impl Display for Partition<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "size: {}, generation: {}, count: {}",
            self.header.size,
            self.generation,
            self.common.values.len() + self.system.values.len(),
        )
    }
}

#[derive(Debug)]
pub struct Nvram<'a> {
    pub partitions: [Partition<'a>; 2],
    pub active: usize,
    generation_overflow: bool,
}

impl<'a> Nvram<'a> {
    pub fn parse(nvr: &[u8]) -> Result<Nvram<'_>> {
        let p1;
        let p2;
        let second = match nvr.get(0x10000..) {
            Some(bank) => Partition::parse(bank),
            None => Err(Error::ParseError),
        };
        match (Partition::parse(nvr), second) {
            (Err(err), Err(_)) => return Err(err),
            (Ok(p1r), Err(_)) => {
                p1 = p1r;
                p2 = p1.clone();
            }
            (Err(_), Ok(p2r)) => {
                p2 = p2r;
                p1 = p2.clone();
            }
            (Ok(p1r), Ok(p2r)) => {
                p1 = p1r;
                p2 = p2r;
            }
        }
        let active = if p1.generation > p2.generation { 0 } else { 1 };
        let partitions = [p1, p2];
        Ok(Nvram {
            partitions,
            active,
            generation_overflow: false,
        })
    }

    pub fn partitions(&self) -> impl Iterator<Item = &Partition<'a>> {
        self.partitions.iter()
    }
}

impl<'a> crate::Nvram<'a> for Nvram<'a> {
    fn serialize(&self) -> Result<Vec<u8>> {
        if self.generation_overflow {
            return Err(Error::ApplyError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "NVRAM v1/v2 generation counter reached u32::MAX; refusing rollover",
            )));
        }
        let mut v = Vec::with_capacity(self.partitions[0].size_bytes() * 2);
        self.partitions[0].serialize(&mut v)?;
        self.partitions[1].serialize(&mut v)?;
        Ok(v)
    }
    fn prepare_for_write(&mut self) {
        let inactive = 1 - self.active;
        match self.partitions[self.active].generation.checked_add(1) {
            Some(next_gen) => {
                self.partitions[inactive] = self.partitions[self.active].clone();
                self.partitions[inactive].generation = next_gen;
                self.active = inactive;
                self.generation_overflow = false;
            }
            None => {
                self.generation_overflow = true;
            }
        }
    }
    // fn active_part(&self) -> &Partition<'a> {
    //     &self.partitions[self.active]
    // }
    fn active_part_mut(&mut self) -> &mut dyn crate::Partition<'a> {
        &mut self.partitions[self.active] as &mut dyn crate::Partition<'a>
    }

    fn partitions(&self) -> Box<dyn Iterator<Item = &dyn crate::Partition<'a>> + '_> {
        Box::new(self.partitions().map(|e| e as &dyn crate::Partition<'a>))
    }

    fn apply(&mut self, w: &mut dyn crate::NvramWriter) -> Result<()> {
        let data = self.serialize()?;
        w.erase_if_needed(0, data.len())
            .map_err(|e| Error::ApplyError(e))?;
        w.write_all(0, &data).map_err(|e| Error::ApplyError(e))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &'static [u8], size_units: u16, out: &mut Vec<u8>) {
        CHRPHeader {
            name,
            size: size_units,
            signature: 0x70,
        }
        .serialize(out);
    }

    // One CHRP "nvram" partition: 32-byte header, then a "common" and a
    // "system" section of two 16-byte units each.
    fn partition(generation: u32) -> Vec<u8> {
        let mut v = Vec::new();
        header(b"nvram", 6, &mut v);
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&generation.to_le_bytes());
        v.extend_from_slice(&[0; 8]);
        for (name, var) in [(&b"common"[..], &b"a=b"[..]), (&b"system"[..], &b"c=d"[..])] {
            let start = v.len();
            header(name, 2, &mut v);
            v.extend_from_slice(var);
            v.resize(start + 32, 0);
        }
        let adler = adler32::adler32(&v[20..]).unwrap();
        v[16..20].copy_from_slice(&adler.to_le_bytes());
        v
    }

    fn bank(generation: u32) -> Vec<u8> {
        let mut v = partition(generation);
        v.resize(0x10000, 0xFF);
        v
    }

    #[test]
    fn test_short_input_is_an_error() {
        let full = bank(1);
        for len in 0..96 {
            assert!(Partition::parse(&full[..len]).is_err(), "len {len}");
            assert!(Nvram::parse(&full[..len]).is_err(), "len {len}");
            assert!(crate::nvram_parse(&full[..len]).is_err(), "len {len}");
        }
    }

    #[test]
    fn test_single_bank_inputs() {
        // A lone 64 KiB bank: no second v1/v2 bank to read.
        assert!(Nvram::parse(&bank(1)).is_ok());
        assert!(Nvram::parse(&vec![0xFF; 0x10000]).is_err());
        assert!(Nvram::parse(&vec![0; 0x10000]).is_err());
    }

    #[test]
    fn test_truncated_second_bank() {
        let mut data = bank(1);
        let second = partition(2);
        for len in 0..second.len() {
            let mut d = data.clone();
            d.extend_from_slice(&second[..len]);
            let nv = Nvram::parse(&d).unwrap();
            assert_eq!(nv.partitions[nv.active].generation, 1, "len {len}");
        }
        data.extend_from_slice(&bank(2));
        let nv = Nvram::parse(&data).unwrap();
        assert_eq!(nv.partitions[nv.active].generation, 2);
    }

    #[test]
    fn test_section_size_past_end() {
        let mut p = partition(1);
        // common claims 0x1000 units: sec2 would start past the input.
        let mut h = Vec::new();
        header(b"common", 0x1000, &mut h);
        p[32..48].copy_from_slice(&h);
        assert!(Section::parse(&p[32..]).is_err());
        assert!(Partition::parse(&p).is_err());
    }

    #[test]
    fn test_section_zero_size_rejected() {
        let mut v = Vec::new();
        header(b"nvram", 4, &mut v);
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&[0; 8]);
        header(b"common", 0, &mut v);
        let start = v.len();
        header(b"system", 2, &mut v);
        v.extend_from_slice(b"c=d");
        v.resize(start + 32, 0);
        let adler = adler32::adler32(&v[20..]).unwrap();
        v[16..20].copy_from_slice(&adler.to_le_bytes());

        assert!(Section::parse(&v[32..]).is_err());
        assert!(Partition::parse(&v).is_err());
    }

    #[test]
    fn test_section_parse_clamps_to_declared_size() {
        // Fill sec1 completely (no trailing NUL padding inside its 16-byte
        // payload) and follow it immediately with sec2 whose CHRP header
        // contains '=' (0x3d, from size = 0x3d units). Section::parse must
        // stop at sec1's declared size instead of parsing sec2's header.
        let mut buf = Vec::new();
        header(b"common", 2, &mut buf);
        buf.extend_from_slice(b"a=b\0xxxxxxxxxxxx");
        assert_eq!(buf.len(), 32);
        header(b"system", 0x3d, &mut buf);
        buf.resize(32 + 0x3d * 16, 0);

        let sec1 = Section::parse(&buf).unwrap();
        assert_eq!(sec1.values.len(), 1);
        assert!(sec1.values.contains_key(&b"a"[..]));
    }

    #[test]
    fn test_unescape_zero_run_and_truncated_escape() {
        let out: Vec<u8> = UnescapeVal::new([0xFF, 0x00, b'x'].into_iter()).collect();
        assert_eq!(out, b"x");
        let out: Vec<u8> = UnescapeVal::new([0xFF, 0x80, b'y'].into_iter()).collect();
        assert_eq!(out, b"y");
        let out: Vec<u8> = UnescapeVal::new([0xFF, 0x80].into_iter()).collect();
        assert!(out.is_empty());
        let out: Vec<u8> = UnescapeVal::new([0xFF].into_iter()).collect();
        assert!(out.is_empty());
    }

    #[test]
    fn test_insert_variable_escapes_nul_and_ff_roundtrip() {
        use crate::Partition as _;

        // Build a partition with 40-unit (640-byte) common and system sections.
        let mut raw = Vec::new();
        header(b"nvram", 82, &mut raw);
        raw.extend_from_slice(&[0; 4]);
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&[0; 8]);
        for (name, var) in [(&b"common"[..], &b"a=b"[..]), (&b"system"[..], &b"c=d"[..])] {
            let start = raw.len();
            header(name, 40, &mut raw);
            raw.extend_from_slice(var);
            raw.resize(start + 40 * 16, 0);
        }
        let adler = adler32::adler32(&raw[20..]).unwrap();
        raw[16..20].copy_from_slice(&adler.to_le_bytes());

        let mut part = Partition::parse(&raw).unwrap();
        let mut payload = Vec::new();
        payload.extend_from_slice(b"\x00abc\xff\xff");
        payload.extend_from_slice(&[0x00; 130]);
        payload.extend_from_slice(&[0xFF; 130]);
        payload.extend_from_slice(b"end\x00");

        part.insert_variable(b"bin", Cow::Owned(payload.clone()), VarType::Common);
        part.insert_variable(b"empty", Cow::Borrowed(b""), VarType::Common);
        part.insert_variable(b"keep", Cow::Borrowed(b"alive"), VarType::Common);

        // Reading back immediately before serialization must match.
        assert_eq!(
            part.get_variable(b"bin", VarType::Common)
                .unwrap()
                .value()
                .as_ref(),
            payload.as_slice()
        );

        let mut serialized = Vec::new();
        part.serialize(&mut serialized).unwrap();

        let reparsed = Partition::parse(&serialized).unwrap();
        assert_eq!(
            reparsed
                .get_variable(b"bin", VarType::Common)
                .unwrap()
                .value()
                .as_ref(),
            payload.as_slice()
        );
        assert_eq!(
            reparsed
                .get_variable(b"empty", VarType::Common)
                .unwrap()
                .value()
                .as_ref(),
            b""
        );
        assert_eq!(
            reparsed
                .get_variable(b"a", VarType::Common)
                .unwrap()
                .value()
                .as_ref(),
            b"b"
        );
        assert_eq!(
            reparsed
                .get_variable(b"keep", VarType::Common)
                .unwrap()
                .value()
                .as_ref(),
            b"alive"
        );
        assert_eq!(
            reparsed
                .get_variable(b"c", VarType::System)
                .unwrap()
                .value()
                .as_ref(),
            b"d"
        );
    }

    #[test]
    fn test_prepare_for_write_rejects_u32_max_generation_without_touching_nor() {
        struct RecordingWriter {
            data: Vec<u8>,
            erased: bool,
            written: bool,
        }
        impl crate::NvramWriter for RecordingWriter {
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

        let mut data = bank(u32::MAX);
        data.extend_from_slice(&bank(1));
        let orig = data.clone();
        let mut nv = Nvram::parse(&data).unwrap();
        crate::Nvram::prepare_for_write(&mut nv);
        crate::Nvram::active_part_mut(&mut nv).insert_variable(
            b"new",
            Cow::Borrowed(b"val"),
            VarType::Common,
        );

        let mut writer = RecordingWriter {
            data: orig.clone(),
            erased: false,
            written: false,
        };
        let err = crate::Nvram::apply(&mut nv, &mut writer)
            .expect_err("u32::MAX generation rollover must fail instead of wrapping to 0");
        assert!(matches!(err, Error::ApplyError(_)), "{err:?}");
        assert!(!writer.erased, "NOR must not be erased on generation overflow");
        assert!(!writer.written, "NOR must not be written on generation overflow");
        assert_eq!(writer.data, orig);
        let reparsed = Nvram::parse(&writer.data).unwrap();
        assert_eq!(reparsed.partitions[reparsed.active].generation, u32::MAX);
        assert!(crate::Partition::get_variable(
            &reparsed.partitions[reparsed.active],
            b"new",
            VarType::Common
        )
        .is_none());
    }
}
