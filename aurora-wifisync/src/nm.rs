// SPDX-License-Identifier: MIT
//! NetworkManager keyfiles for the networks saved in macOS.
//!
//! Each network gets `aurora-macos-<ssid in hex>.nmconnection` in NM's
//! system-connections directory (root, 0600, as NM requires). A network
//! the user already set up on Linux (any other keyfile with the same SSID)
//! is left alone. A file written before only gets its key refreshed, so
//! settings changed on Linux (autoconnect, IP, priority) are kept.
//!
//! Imported profiles autoconnect below every profile made on Linux
//! (NetworkManager's default priority is 0), so whenever NetworkManager
//! autoconnects with both in range it picks the user's own network, not one
//! macOS happened to join once.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use crate::parse::{Network, Secret};

pub const PREFIX: &str = "aurora-macos-";

/// `autoconnect-priority` of an imported network: below the default 0 of
/// every profile made on Linux.
pub const PRIORITY: i32 = -10;
/// The network macOS was last on (`current-network`): still below the
/// profiles made on Linux, but tried before the other imported networks.
pub const CURRENT_PRIORITY: i32 = -5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Added,
    Updated,
    Unchanged,
    /// A profile made on Linux has this SSID.
    KeptLinuxProfile,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn file_name(ssid: &[u8]) -> String {
    format!("{PREFIX}{}.nmconnection", hex(ssid))
}

/// The SSID as a keyfile value: plain text when it is safe as one, else the
/// byte list form NM also reads (`72;111;109;101;`).
pub fn ssid_value(ssid: &[u8]) -> String {
    let plain = !ssid.is_empty()
        && ssid.iter().all(|&c| (0x21..0x7f).contains(&c) && c != b';' && c != b'\\' && c != b'#');
    if plain {
        String::from_utf8(ssid.to_vec()).unwrap()
    } else {
        ssid.iter().map(|b| format!("{b};")).collect()
    }
}

fn keyfile_unescape(v: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len());
    let mut bytes = v.as_bytes().iter().copied();
    while let Some(b) = bytes.next() {
        if b == b'\\' {
            match bytes.next() {
                Some(b's') => out.push(b' '),
                Some(b'n') => out.push(b'\n'),
                Some(b'r') => out.push(b'\r'),
                Some(b't') => out.push(b'\t'),
                Some(b'\\') => out.push(b'\\'),
                Some(other) => {
                    out.push(b'\\');
                    out.push(other);
                }
                None => out.push(b'\\'),
            }
        } else {
            out.push(b);
        }
    }
    out
}

fn parse_ssid_value(v: &str) -> Vec<u8> {
    let list: Option<Vec<u8>> = v
        .strip_suffix(';')
        .filter(|s| !s.is_empty())
        .and_then(|s| s.split(';').map(|p| p.trim().parse::<u8>().ok()).collect());
    list.unwrap_or_else(|| keyfile_unescape(v))
}

/// A stable UUID (RFC 4122 layout, random version) from the SSID, so the
/// same network gets the same connection on every sync.
pub fn uuid(ssid: &[u8]) -> String {
    let fnv = |seed: u64| {
        ssid.iter().fold(seed, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
    };
    let (a, b) = (fnv(0xcbf29ce484222325), fnv(0x84222325cbf29ce4));
    let mut u = [0u8; 16];
    u[..8].copy_from_slice(&a.to_be_bytes());
    u[8..].copy_from_slice(&b.to_be_bytes());
    u[6] = (u[6] & 0x0f) | 0x40;
    u[8] = (u[8] & 0x3f) | 0x80;
    let h = hex(&u);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn keyfile_escape_id(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut leading = true;
    for c in s.chars() {
        match c {
            '\\' => {
                out.push_str("\\\\");
                leading = false;
            }
            '\t' => {
                out.push_str("\\t");
                leading = false;
            }
            ' ' | '\n' | '\r' => {
                if leading {
                    out.push_str("\\s");
                } else {
                    out.push(' ');
                }
            }
            _ => {
                out.push(c);
                leading = false;
            }
        }
    }
    out
}

pub fn render(net: &Network, priority: i32) -> String {
    let mut s = format!(
        "[connection]\nid={}\nuuid={}\ntype=wifi\nautoconnect-priority={priority}\n\n[wifi]\nmode=infrastructure\nssid={}\n\n",
        keyfile_escape_id(&net.ssid_lossy()),
        uuid(&net.ssid),
        ssid_value(&net.ssid)
    );
    if let Some(psk) = &net.psk {
        s += &format!("[wifi-security]\nkey-mgmt=wpa-psk\npsk={}\n\n", psk_value(psk));
    }
    s += "[ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n";
    s
}

/// The keyfile value of the key: the passphrase with the keyfile escapes
/// for backslash, spaces, and control characters, or a 256-bit key as 64 hex digits.
fn psk_value(s: &Secret) -> String {
    match s {
        Secret::Passphrase(p) => {
            let mut out = String::with_capacity(p.len());
            for c in p.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    ' ' => out.push_str("\\s"),
                    '\t' => out.push_str("\\t"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    _ => out.push(c),
                }
            }
            out
        }
        Secret::Psk(k) => hex(k),
    }
}

/// The `[wifi] ssid` of a keyfile, if it is a Wi-Fi profile.
fn keyfile_ssid(text: &str) -> Option<Vec<u8>> {
    let mut group = "";
    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            group = trimmed;
        } else if group == "[wifi]" {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "ssid" {
                    return Some(parse_ssid_value(v.trim_start()));
                }
            }
        }
    }
    None
}

/// The SSIDs of the Wi-Fi profiles in `dir` that this tool did not write.
pub fn linux_ssids(dir: &Path) -> io::Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        if name.to_string_lossy().starts_with(PREFIX) || !e.file_type()?.is_file() {
            continue;
        }
        if let Some(s) = fs::read_to_string(e.path()).ok().as_deref().and_then(keyfile_ssid) {
            out.push(s);
        }
    }
    Ok(out)
}

/// Replaces the key of a file written earlier, keeping everything else.
/// If the network became open (`net.psk == None`), drops any stale
/// `[wifi-security]` section while preserving other Linux-side edits.
/// If it became secured, adds that section. A section without a `psk` is the
/// user's: NetworkManager leaves the key out of the file when it is kept in
/// the keyring or asked for every time.
fn refresh_key(text: &str, net: &Network) -> String {
    let Some(psk) = &net.psk else {
        let mut group = "";
        let mut had_security = false;
        let mut out: Vec<&str> = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                group = trimmed;
                if group == "[wifi-security]" {
                    had_security = true;
                    continue;
                }
            }
            if group == "[wifi-security]" {
                continue;
            }
            out.push(line);
        }
        if !had_security {
            return text.to_string();
        }
        while out.last().is_some_and(|l| l.trim().is_empty()) {
            out.pop();
        }
        return if out.is_empty() { String::new() } else { out.join("\n") + "\n" };
    };
    let want = format!("psk={}", psk_value(psk));
    let mut group = "";
    let mut had_security = false;
    let mut found = false;
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            group = trimmed;
            had_security |= group == "[wifi-security]";
        }
        if group == "[wifi-security]"
            && trimmed.split_once('=').is_some_and(|(k, _)| k.trim() == "psk")
        {
            out.push(want.clone());
            found = true;
        } else {
            out.push(line.to_string());
        }
    }
    if !had_security {
        out.extend(["", "[wifi-security]", "key-mgmt=wpa-psk", &want].map(str::to_string));
    } else if !found {
        return text.to_string();
    }
    out.join("\n") + "\n"
}

/// Adds `autoconnect-priority` to the `[connection]` group of a file that has
/// none (written before imported networks had a priority). A priority that is
/// there already, ours or the user's, is kept.
fn ensure_priority(text: &str, priority: i32) -> String {
    let mut group = "";
    let mut end = None;
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            group = trimmed;
            continue;
        }
        if group == "[connection]" {
            if trimmed.split_once('=').is_some_and(|(k, _)| k.trim() == "autoconnect-priority") {
                return text.to_string();
            }
            if !trimmed.is_empty() {
                end = Some(i);
            }
        }
    }
    let Some(end) = end else { return text.to_string() };
    let mut out: Vec<String> = text.lines().map(str::to_string).collect();
    out.insert(end + 1, format!("autoconnect-priority={priority}"));
    out.join("\n") + "\n"
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_extension("aurora-wifisync.tmp");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    let res = f
        .write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .and_then(|()| {
            drop(f);
            fs::rename(&tmp, path)
        });
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn sync_network(dir: &Path, net: &Network, linux: &[Vec<u8>], priority: i32) -> io::Result<Outcome> {
    if linux.iter().any(|s| s == &net.ssid) {
        return Ok(Outcome::KeptLinuxProfile);
    }
    let path: PathBuf = dir.join(file_name(&net.ssid));
    match fs::read_to_string(&path) {
        Ok(old) => {
            let new = refresh_key(&old, net);
            if new == old {
                return Ok(Outcome::Unchanged);
            }
            write_atomic(&path, &new)?;
            Ok(Outcome::Updated)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            write_atomic(&path, &render(net, priority))?;
            Ok(Outcome::Added)
        }
        Err(e) => Err(e),
    }
}

/// Gives every file this tool wrote that has no `autoconnect-priority`
/// (written before imported networks had one) the imported networks'
/// priority: `CURRENT_PRIORITY` for a network in `last`, the one macOS was
/// last on, and `PRIORITY` for the rest. It goes by the files, not by what
/// NVRAM lists, because `sync_network` never rewrites the file of a network
/// macOS no longer lists or of one that now has a profile made on Linux, and
/// without a priority such a file stays level with the user's own profiles.
/// The caller runs this once: a file NetworkManager wrote for a profile the
/// user set to priority 0 has no priority either. Returns the names of the
/// files changed.
pub fn add_missing_priorities(dir: &Path, last: &[Vec<u8>]) -> io::Result<Vec<String>> {
    let mut changed = Vec::new();
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with(PREFIX) || !name.ends_with(".nmconnection") || !e.file_type()?.is_file() {
            continue;
        }
        let Ok(old) = fs::read_to_string(e.path()) else { continue };
        let current = keyfile_ssid(&old).is_some_and(|ssid| last.contains(&ssid));
        let new = ensure_priority(&old, if current { CURRENT_PRIORITY } else { PRIORITY });
        if new != old {
            write_atomic(&e.path(), &new)?;
            changed.push(name);
        }
    }
    Ok(changed)
}

/// Updates `autoconnect-priority` in `[connection]` when it still holds one of
/// this tool's own priorities (`PRIORITY` or `CURRENT_PRIORITY`). Any priority
/// chosen on Linux (including an omitted line for NetworkManager's default 0)
/// is left alone.
fn refresh_priority(text: &str, priority: i32) -> String {
    let mut group = "";
    let mut changed = false;
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            group = trimmed;
        } else if group == "[connection]" {
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == "autoconnect-priority" {
                    if let Ok(cur) = v.trim().parse::<i32>() {
                        if (cur == PRIORITY || cur == CURRENT_PRIORITY) && cur != priority {
                            out.push(format!("autoconnect-priority={priority}"));
                            changed = true;
                            continue;
                        }
                    }
                }
            }
        }
        out.push(line.to_string());
    }
    if !changed {
        return text.to_string();
    }
    out.join("\n") + "\n"
}

fn is_valid_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Which key of each network was last imported from macOS: a line
/// `<ssid in hex> <fingerprint>` per network. NVRAM keeps an old key until
/// macOS runs again, so only this tells a new key in macOS from one that was
/// corrected on Linux.
#[derive(Default)]
pub struct ImportedKeys {
    entries: BTreeMap<String, String>,
    changed: bool,
}

impl ImportedKeys {
    pub fn load(path: &Path) -> io::Result<ImportedKeys> {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut entries = BTreeMap::new();
        for line in text.lines() {
            let Some((ssid, fp)) = line.split_once(' ') else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed imported-keys entry",
                ));
            };
            if !is_valid_hex(ssid)
                || ssid.len() % 2 != 0
                || !is_valid_hex(fp)
                || (fp.len() != 64 && fp.len() != 16)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed imported-keys entry",
                ));
            }
            entries.insert(ssid.to_owned(), fp.to_owned());
        }
        Ok(ImportedKeys {
            entries,
            changed: false,
        })
    }

    /// Writes the file (0600, in a 0700 state directory) if a sync changed
    /// anything.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if !self.changed {
            return Ok(());
        }
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let text: String = self
            .entries
            .iter()
            .map(|(k, v)| format!("{k} {v}\n"))
            .collect();
        write_atomic(path, &text)
    }
}

/// FIPS 180-4 SHA-256 without external dependencies.
fn sha256(data: &[u8]) -> [u8; 32] {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block_start in (0..msg.len()).step_by(64) {
        let block = &msg[block_start..block_start + 64];
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *slot =
                u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, val) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(val);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// A domain-separated SHA-256 fingerprint of the key macOS has for a network,
/// bound to its SSID so that the key itself is not stored a second time and
/// identical passphrases on different SSIDs do not share a digest.
fn fingerprint(net: &Network) -> String {
    let key = net
        .psk
        .as_ref()
        .map_or("open".into(), |psk| format!("psk={}", psk_value(psk)));
    let mut input = Vec::with_capacity(28 + net.ssid.len() + key.len());
    input.extend_from_slice(b"aurora-wifisync-v1\0");
    input.extend_from_slice(&(net.ssid.len() as u64).to_be_bytes());
    input.extend_from_slice(&net.ssid);
    input.push(0);
    input.extend_from_slice(key.as_bytes());
    hex(&sha256(&input))
}

/// [`sync_network`], but a profile whose key macOS has not changed since the
/// last import keeps its current key (so a password corrected on Linux stays)
/// while still applying non-key updates such as `autoconnect-priority`.
pub fn sync_new_key(
    dir: &Path,
    net: &Network,
    linux: &[Vec<u8>],
    priority: i32,
    keys: &mut ImportedKeys,
) -> io::Result<Outcome> {
    if linux.iter().any(|s| s == &net.ssid) {
        return Ok(Outcome::KeptLinuxProfile);
    }
    let (ssid, key) = (hex(&net.ssid), fingerprint(net));
    let known = keys.entries.get(&ssid) == Some(&key);
    let path = dir.join(file_name(&net.ssid));
    let outcome = if known {
        match fs::read_to_string(&path) {
            Ok(old) => {
                let new = refresh_priority(&old, priority);
                if new == old {
                    Outcome::Unchanged
                } else {
                    write_atomic(&path, &new)?;
                    Outcome::Updated
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                sync_network(dir, net, linux, priority)?
            }
            Err(e) => return Err(e),
        }
    } else {
        match sync_network(dir, net, linux, priority)? {
            Outcome::Added => Outcome::Added,
            Outcome::KeptLinuxProfile => Outcome::KeptLinuxProfile,
            key_outcome => {
                let old = fs::read_to_string(&path)?;
                let new = refresh_priority(&old, priority);
                if new == old {
                    key_outcome
                } else {
                    write_atomic(&path, &new)?;
                    Outcome::Updated
                }
            }
        }
    };
    if outcome != Outcome::KeptLinuxProfile && !known {
        keys.entries.insert(ssid, key);
        keys.changed = true;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            let d = std::env::temp_dir().join(format!("aurora-wifisync-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Scratch(d)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn home() -> Network {
        Network { ssid: b"Home".to_vec(), psk: Some(Secret::Passphrase("correct horse".into())) }
    }

    #[test]
    fn ssid_forms() {
        assert_eq!(ssid_value(b"Home"), "Home");
        assert_eq!(ssid_value(b"My Net"), "77;121;32;78;101;116;");
        assert_eq!(parse_ssid_value("77;121;32;78;101;116;"), b"My Net");
        assert_eq!(parse_ssid_value("Home"), b"Home");
    }

    #[test]
    fn uuid_is_stable_and_well_formed() {
        let u = uuid(b"Home");
        assert_eq!(u, uuid(b"Home"));
        assert_ne!(u, uuid(b"Cafe"));
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }

    #[test]
    fn new_network_gets_a_private_keyfile() {
        let s = Scratch::new("new");
        assert_eq!(sync_network(&s.0, &home(), &[], PRIORITY).unwrap(), Outcome::Added);
        let p = s.0.join(file_name(b"Home"));
        let t = fs::read_to_string(&p).unwrap();
        assert!(t.contains("type=wifi\n") && t.contains("ssid=Home\n"), "{t}");
        assert!(t.contains("key-mgmt=wpa-psk\npsk=correct\\shorse\n"), "{t}");
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(sync_network(&s.0, &home(), &[], PRIORITY).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn open_network_has_no_security_group() {
        let t = render(&Network { ssid: b"Cafe".to_vec(), psk: None }, PRIORITY);
        assert!(!t.contains("wifi-security"), "{t}");
    }

    #[test]
    fn linux_profile_with_the_same_ssid_wins() {
        let s = Scratch::new("linux");
        fs::write(s.0.join("Home.nmconnection"), "[connection]\nid=Home\n[wifi]\nssid=Home\n").unwrap();
        let linux = linux_ssids(&s.0).unwrap();
        assert_eq!(sync_network(&s.0, &home(), &linux, PRIORITY).unwrap(), Outcome::KeptLinuxProfile);
        assert!(!s.0.join(file_name(b"Home")).exists());
    }

    #[test]
    fn new_macos_key_keeps_linux_edits() {
        let s = Scratch::new("refresh");
        sync_network(&s.0, &home(), &[], PRIORITY).unwrap();
        let p = s.0.join(file_name(b"Home"));
        let edited = fs::read_to_string(&p).unwrap().replace("autoconnect-priority=-10\n", "autoconnect-priority=5\n");
        fs::write(&p, &edited).unwrap();
        let newkey = Network { psk: Some(Secret::Psk([0x22; 32])), ..home() };
        assert_eq!(sync_network(&s.0, &newkey, &[], PRIORITY).unwrap(), Outcome::Updated);
        let t = fs::read_to_string(&p).unwrap();
        assert!(t.contains("autoconnect-priority=5\n") && t.contains(&format!("psk={}\n", "22".repeat(32))), "{t}");
        // Our own files are not mistaken for Linux profiles.
        assert!(linux_ssids(&s.0).unwrap().is_empty());
    }

    #[test]
    fn render_escapes_backslashes_tabs_and_leading_spaces_in_id() {
        let net = Network {
            ssid: b" Lab\\Test\t1".to_vec(),
            psk: Some(Secret::Passphrase("p\\a\tb".into())),
        };
        let t = render(&net, PRIORITY);
        assert!(t.contains("id=\\sLab\\\\Test\\t1\n"), "{t}");
        assert!(t.contains("psk=p\\\\a\\tb\n"), "{t}");
    }

    #[test]
    fn refresh_removes_wifi_security_when_network_becomes_open() {
        let s = Scratch::new("to-open");
        sync_network(&s.0, &home(), &[], PRIORITY).unwrap();
        let p = s.0.join(file_name(b"Home"));
        let edited = fs::read_to_string(&p)
            .unwrap()
            .replace("autoconnect-priority=-10\n", "autoconnect-priority=5\n");
        fs::write(&p, &edited).unwrap();
        let open = Network { ssid: b"Home".to_vec(), psk: None };
        assert_eq!(sync_network(&s.0, &open, &[], PRIORITY).unwrap(), Outcome::Updated);
        let t = fs::read_to_string(&p).unwrap();
        assert!(!t.contains("[wifi-security]"), "{t}");
        assert!(!t.contains("psk="), "{t}");
        assert!(t.contains("autoconnect-priority=5\n"), "{t}");
        assert_eq!(sync_network(&s.0, &open, &[], PRIORITY).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn a_password_moved_out_of_the_file_on_linux_stays_out() {
        let s = Scratch::new("keyring");
        let p = s.0.join(file_name(b"Home"));
        // What NetworkManager writes for a password kept in the user's keyring
        // (psk-flags=1) or asked for every time (2): the flags and no psk.
        for flags in ["psk-flags=1\n", "psk-flags=2\n"] {
            let edited = render(&home(), PRIORITY)
                .replace("autoconnect-priority=-10\n", "autoconnect-priority=5\n")
                .replace("key-mgmt=wpa-psk\npsk=correct\\shorse\n", &format!("key-mgmt=sae\n{flags}"))
                .replace("[ipv4]\nmethod=auto\n", "[ipv4]\naddress1=192.0.2.7/24\nmethod=manual\n");
            assert!(edited.contains("key-mgmt=sae\npsk-flags=") && edited.contains("192.0.2.7"), "{edited}");
            fs::write(&p, &edited).unwrap();
            assert_eq!(sync_network(&s.0, &home(), &[], PRIORITY).unwrap(), Outcome::Unchanged);
            assert_eq!(fs::read_to_string(&p).unwrap(), edited);
        }
    }

    #[test]
    fn an_open_network_that_gets_a_password_keeps_linux_edits() {
        let s = Scratch::new("to-secured");
        let open = Network { ssid: b"Home".to_vec(), psk: None };
        let p = s.0.join(file_name(b"Home"));
        let edited = render(&open, PRIORITY).replace("autoconnect-priority=-10\n", "autoconnect=false\n");
        fs::write(&p, &edited).unwrap();
        assert_eq!(sync_network(&s.0, &home(), &[], PRIORITY).unwrap(), Outcome::Updated);
        let t = fs::read_to_string(&p).unwrap();
        assert_eq!(t, edited + "\n[wifi-security]\nkey-mgmt=wpa-psk\npsk=correct\\shorse\n");
        assert_eq!(sync_network(&s.0, &home(), &[], PRIORITY).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn linux_profile_with_escaped_or_spaced_ssid_wins() {
        let s = Scratch::new("linux-escaped");
        fs::write(
            s.0.join("Lab.nmconnection"),
            "[connection]\nid=Lab\n[wifi]\nssid = Lab\\\\Test\\s1\n",
        )
        .unwrap();
        let linux = linux_ssids(&s.0).unwrap();
        let net = Network { ssid: b"Lab\\Test 1".to_vec(), psk: None };
        assert_eq!(sync_network(&s.0, &net, &linux, PRIORITY).unwrap(), Outcome::KeptLinuxProfile);
    }

    #[test]
    fn write_atomic_cleans_up_temp_file_on_rename_error() {
        let s = Scratch::new("atomic-err");
        let target_dir = s.0.join("existing.nmconnection");
        fs::create_dir(&target_dir).unwrap();
        assert!(write_atomic(&target_dir, "psk=supersecret\n").is_err());
        assert!(!target_dir.with_extension("aurora-wifisync.tmp").exists());
    }

    #[test]
    fn imported_networks_autoconnect_below_linux_profiles() {
        let s = Scratch::new("priority");
        assert_eq!(sync_network(&s.0, &home(), &[], PRIORITY).unwrap(), Outcome::Added);
        let t = fs::read_to_string(s.0.join(file_name(b"Home"))).unwrap();
        assert!(t.starts_with("[connection]\n") && t.contains("type=wifi\nautoconnect-priority=-10\n\n[wifi]"), "{t}");
        let cafe = Network { ssid: b"Cafe".to_vec(), psk: None };
        assert_eq!(sync_network(&s.0, &cafe, &[], CURRENT_PRIORITY).unwrap(), Outcome::Added);
        let t = fs::read_to_string(s.0.join(file_name(b"Cafe"))).unwrap();
        assert!(t.contains("autoconnect-priority=-5\n"), "{t}");
        // NetworkManager's default for a profile made on Linux is 0.
        assert!(PRIORITY < CURRENT_PRIORITY && CURRENT_PRIORITY < 0);
    }

    #[test]
    fn a_file_from_an_older_version_gets_the_lower_priority_once() {
        let s = Scratch::new("migrate");
        let p = s.0.join(file_name(b"Home"));
        let old = render(&home(), PRIORITY).replace("autoconnect-priority=-10\n", "");
        fs::write(&p, &old).unwrap();
        assert_eq!(add_missing_priorities(&s.0, &[]).unwrap(), vec![file_name(b"Home")]);
        let t = fs::read_to_string(&p).unwrap();
        assert_eq!(t, render(&home(), PRIORITY), "{t}");
        assert!(add_missing_priorities(&s.0, &[]).unwrap().is_empty());
        // The network macOS was last on is tried before the other imported ones.
        fs::write(&p, &old).unwrap();
        assert_eq!(add_missing_priorities(&s.0, &[b"Home".to_vec()]).unwrap(), vec![file_name(b"Home")]);
        assert_eq!(fs::read_to_string(&p).unwrap(), render(&home(), CURRENT_PRIORITY));
    }

    #[test]
    fn an_old_file_shadowed_by_a_linux_profile_gets_the_lower_priority() {
        let s = Scratch::new("shadowed");
        let p = s.0.join(file_name(b"Home"));
        fs::write(&p, render(&home(), PRIORITY).replace("autoconnect-priority=-10\n", "")).unwrap();
        let mine = "[connection]\nid=Home\ntype=wifi\n\n[wifi]\nssid=Home\n";
        fs::write(s.0.join("Home.nmconnection"), mine).unwrap();
        let linux = linux_ssids(&s.0).unwrap();
        assert_eq!(sync_network(&s.0, &home(), &linux, PRIORITY).unwrap(), Outcome::KeptLinuxProfile);
        assert_eq!(add_missing_priorities(&s.0, &[]).unwrap(), vec![file_name(b"Home")]);
        assert_eq!(fs::read_to_string(&p).unwrap(), render(&home(), PRIORITY));
        assert_eq!(fs::read_to_string(s.0.join("Home.nmconnection")).unwrap(), mine);
    }

    #[test]
    fn a_priority_set_on_linux_is_kept() {
        let s = Scratch::new("user-priority");
        let p = s.0.join(file_name(b"Home"));
        for set in ["autoconnect-priority=20\n", "autoconnect-priority = 0\n"] {
            let edited = render(&home(), PRIORITY).replace("autoconnect-priority=-10\n", set);
            fs::write(&p, &edited).unwrap();
            assert!(add_missing_priorities(&s.0, &[b"Home".to_vec()]).unwrap().is_empty());
            assert_eq!(fs::read_to_string(&p).unwrap(), edited);
        }
    }

    #[test]
    fn syncing_a_network_keeps_a_priority_set_to_zero_on_linux() {
        let s = Scratch::new("zero");
        let p = s.0.join(file_name(b"Home"));
        // NetworkManager leaves its default 0 out of the file it writes.
        let zero = render(&home(), PRIORITY).replace("autoconnect-priority=-10\n", "");
        fs::write(&p, &zero).unwrap();
        assert_eq!(sync_network(&s.0, &home(), &[], PRIORITY).unwrap(), Outcome::Unchanged);
        assert_eq!(fs::read_to_string(&p).unwrap(), zero);
    }

    #[test]
    fn the_priority_goes_into_the_connection_group_only() {
        let text = "[connection]\nid=Home\ntype=wifi\n\n[wifi]\nssid=Home\nautoconnect-priority=3\n";
        let t = ensure_priority(text, PRIORITY);
        assert_eq!(t, "[connection]\nid=Home\ntype=wifi\nautoconnect-priority=-10\n\n[wifi]\nssid=Home\nautoconnect-priority=3\n");
        assert_eq!(ensure_priority("[wifi]\nssid=Home\n", PRIORITY), "[wifi]\nssid=Home\n");
    }

    #[test]
    fn files_for_networks_macos_no_longer_lists_get_the_lower_priority() {
        let s = Scratch::new("remaining");
        let gone = Network { ssid: b"Cafe".to_vec(), psk: None };
        let old_gone = render(&gone, PRIORITY).replace("autoconnect-priority=-10\n", "");
        fs::write(s.0.join(file_name(b"Cafe")), &old_gone).unwrap();
        let set_on_linux = render(&Network { ssid: b"Lab".to_vec(), psk: None }, PRIORITY)
            .replace("autoconnect-priority=-10\n", "autoconnect-priority=100\n");
        fs::write(s.0.join(file_name(b"Lab")), &set_on_linux).unwrap();
        fs::write(s.0.join("Mine.nmconnection"), "[connection]\nid=Mine\ntype=wifi\n\n[wifi]\nssid=Mine\n").unwrap();
        // Home is still in NVRAM: sync_network wrote it at -5.
        sync_network(&s.0, &home(), &[], CURRENT_PRIORITY).unwrap();
        let home_file = fs::read_to_string(s.0.join(file_name(b"Home"))).unwrap();
        assert_eq!(add_missing_priorities(&s.0, &[b"Home".to_vec()]).unwrap(), vec![file_name(b"Cafe")]);
        assert_eq!(fs::read_to_string(s.0.join(file_name(b"Cafe"))).unwrap(), render(&gone, PRIORITY));
        assert_eq!(fs::read_to_string(s.0.join(file_name(b"Lab"))).unwrap(), set_on_linux);
        assert_eq!(fs::read_to_string(s.0.join(file_name(b"Home"))).unwrap(), home_file);
        assert!(!fs::read_to_string(s.0.join("Mine.nmconnection")).unwrap().contains("priority"));
        assert!(add_missing_priorities(&s.0, &[b"Home".to_vec()]).unwrap().is_empty());
    }

    #[test]
    fn known_key_still_updates_imported_priority_without_clobbering_password() {
        let s = Scratch::new("known-priority");
        let cafe = Network {
            ssid: b"Cafe".to_vec(),
            psk: Some(Secret::Passphrase("cafe-pass".into())),
        };
        let mut keys = ImportedKeys::default();
        assert_eq!(
            sync_new_key(&s.0, &home(), &[], PRIORITY, &mut keys).unwrap(),
            Outcome::Added
        );
        assert_eq!(
            sync_new_key(&s.0, &cafe, &[], CURRENT_PRIORITY, &mut keys).unwrap(),
            Outcome::Added
        );

        // User corrects Home's password on Linux.
        let home_path = s.0.join(file_name(b"Home"));
        let edited = fs::read_to_string(&home_path)
            .unwrap()
            .replace("psk=correct\\shorse\n", "psk=linux-corrected\n");
        fs::write(&home_path, &edited).unwrap();

        // macOS switches current-network from Cafe to Home without changing keys.
        assert_eq!(
            sync_new_key(&s.0, &home(), &[], CURRENT_PRIORITY, &mut keys).unwrap(),
            Outcome::Updated
        );
        assert_eq!(
            sync_new_key(&s.0, &cafe, &[], PRIORITY, &mut keys).unwrap(),
            Outcome::Updated
        );

        let home_text = fs::read_to_string(&home_path).unwrap();
        assert!(
            home_text.contains("autoconnect-priority=-5\n"),
            "{home_text}"
        );
        assert!(home_text.contains("psk=linux-corrected\n"), "{home_text}");
        let cafe_text = fs::read_to_string(s.0.join(file_name(b"Cafe"))).unwrap();
        assert!(
            cafe_text.contains("autoconnect-priority=-10\n"),
            "{cafe_text}"
        );
        assert!(cafe_text.contains("psk=cafe-pass\n"), "{cafe_text}");

        // Second sync with same state is a no-op.
        assert_eq!(
            sync_new_key(&s.0, &home(), &[], CURRENT_PRIORITY, &mut keys).unwrap(),
            Outcome::Unchanged
        );
        assert_eq!(
            sync_new_key(&s.0, &cafe, &[], PRIORITY, &mut keys).unwrap(),
            Outcome::Unchanged
        );

        // User-chosen priorities on Linux (explicit or omitted default 0) stay untouched.
        for custom in ["autoconnect-priority=5\n", ""] {
            let custom_text = home_text.replace("autoconnect-priority=-5\n", custom);
            fs::write(&home_path, &custom_text).unwrap();
            assert_eq!(
                sync_new_key(&s.0, &home(), &[], PRIORITY, &mut keys).unwrap(),
                Outcome::Unchanged
            );
            assert_eq!(fs::read_to_string(&home_path).unwrap(), custom_text);
        }
    }

    #[test]
    fn imported_keys_load_rejects_corrupt_and_non_utf8_files() {
        let s = Scratch::new("keys-corrupt");
        let missing = s.0.join("missing");
        assert!(ImportedKeys::load(&missing).unwrap().entries.is_empty());

        let non_utf8 = s.0.join("non-utf8");
        fs::write(&non_utf8, [0xff, 0xfe]).unwrap();
        assert!(ImportedKeys::load(&non_utf8).is_err());

        for bad in [
            "not-a-valid-line\n",
            "zz deadbeef\n",
            "43616665 nothex\n",
            "43616665 1234\n",
        ] {
            let p = s.0.join("bad");
            fs::write(&p, bad).unwrap();
            assert!(
                ImportedKeys::load(&p).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn imported_keys_save_creates_state_dir_with_mode_0700() {
        let s = Scratch::new("state-dir-mode");
        let state_dir = s.0.join("nested/state");
        let keys_path = state_dir.join("imported-keys");
        let mut keys = ImportedKeys::default();
        assert_eq!(
            sync_new_key(&s.0, &home(), &[], PRIORITY, &mut keys).unwrap(),
            Outcome::Added
        );
        keys.save(&keys_path).unwrap();
        assert_eq!(
            fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&keys_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            )),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
    }

    #[test]
    fn fingerprint_is_domain_separated_sha256() {
        let home_fp = fingerprint(&home());
        assert_eq!(
            home_fp.len(),
            64,
            "expected 64-hex-char SHA-256, got {home_fp}"
        );
        assert!(
            home_fp
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{home_fp}"
        );
        assert_ne!(home_fp, hex(&sha256(b"psk=correct\\shorse")));
        let same_psk_other_ssid = Network {
            ssid: b"Cafe".to_vec(),
            psk: Some(Secret::Passphrase("correct horse".into())),
        };
        assert_ne!(home_fp, fingerprint(&same_psk_other_ssid));
        let other_psk = Network {
            ssid: b"Home".to_vec(),
            psk: Some(Secret::Passphrase("other horse".into())),
        };
        assert_ne!(home_fp, fingerprint(&other_psk));
        let open = Network {
            ssid: b"Home".to_vec(),
            psk: None,
        };
        assert_ne!(home_fp, fingerprint(&open));
    }
}
