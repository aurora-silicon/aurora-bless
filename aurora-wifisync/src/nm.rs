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
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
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

fn render(net: &Network, priority: i32) -> String {
    render_with_mode(net, priority, Mode::Personal)
}

fn render_with_mode(net: &Network, priority: i32, mode: Mode) -> String {
    let mut s = format!(
        "[connection]\nid={}\nuuid={}\ntype=wifi\nautoconnect-priority={priority}\n\n[wifi]\nmode=infrastructure\nssid={}\n\n",
        keyfile_escape_id(&net.ssid_lossy()),
        uuid(&net.ssid),
        ssid_value(&net.ssid)
    );
    if let Some(psk) = &net.psk {
        let method = match mode {
            Mode::Personal => "wpa-psk",
            Mode::Sae => "sae",
        };
        s += &format!("[wifi-security]\nkey-mgmt={method}\npsk={}\n\n", psk_value(psk));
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Personal,
    Sae,
}

// An exact match apart from the password identifies a previous import.
// Linux edits to addresses, priority or security settings must survive.
fn generated_priority(text: &str, net: &Network, secured: bool) -> Option<i32> {
    fn template(text: &str) -> Option<(&str, &str)> {
        let (head, rest) = text.split_once("\npsk=")?;
        let (_, tail) = rest.split_once('\n')?;
        Some((head, tail))
    }
    if !secured {
        let open = Network { ssid: net.ssid.clone(), psk: None };
        return [PRIORITY, CURRENT_PRIORITY].into_iter().find(|&p| text == render(&open, p));
    }
    let old = template(text)?;
    [PRIORITY, CURRENT_PRIORITY]
        .into_iter()
        .find(|&p| template(&render(net, p)) == Some(old))
}

#[cfg(test)]
fn sync_network(dir: &Path, net: &Network, linux: &[Vec<u8>], priority: i32) -> io::Result<Outcome> {
    sync_with_mode(dir, net, linux, priority, Mode::Personal)
}

pub fn sync_with_mode(
    dir: &Path,
    net: &Network,
    linux: &[Vec<u8>],
    priority: i32,
    mode: Mode,
) -> io::Result<Outcome> {
    if linux.iter().any(|s| s == &net.ssid) {
        return Ok(Outcome::KeptLinuxProfile);
    }
    let raw = matches!(&net.psk, Some(Secret::Psk(_)))
        || matches!(&net.psk, Some(Secret::Passphrase(p)) if p.len() == 64);
    let sae = mode == Mode::Sae && net.psk.is_some();
    let path: PathBuf = dir.join(file_name(&net.ssid));
    if sae && raw {
        return Err(io::Error::other("SAE requires a passphrase, skipping raw key"));
    }
    let previous = fs::read_to_string(&path);
    if let (Ok(old), Some(secret)) = (&previous, &net.psk) {
        // Look only at the security group. The SSID itself can contain
        // a group name, and a key in another group is unrelated.
        let mut lines = old.lines().map(str::trim);
        let group = lines.find(|l| matches!(*l, "[wifi-security]" | "[802-11-wireless-security]"));
        if group == Some("[802-11-wireless-security]") {
            // The importer never emits this long form. Leave it to Linux.
            return Ok(Outcome::Unchanged);
        }
        let secured = group.is_some();
        let mut fields = lines
            .take_while(|l| !l.starts_with('['))
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim(), v.trim()));
        let was_sae = fields.clone().any(|pair| pair == ("key-mgmt", "sae"));
        if raw && was_sae {
            return Err(io::Error::other("cannot refresh SAE with a raw key"));
        }
        if (sae || was_sae) && secured && !fields.any(|(k, _)| k == "psk") {
            // The password may be managed by a Linux secret agent.
            return Ok(Outcome::Unchanged);
        }
        if sae {
            if let Some(original) = generated_priority(old, net, secured) {
                write_atomic(&path, &render_with_mode(net, original, mode))?;
                return Ok(Outcome::Updated);
            }
            if !secured {
                // An edited open profile needs only a new security group.
                let new = format!("{old}\n[wifi-security]\nkey-mgmt=sae\npsk={}\n", psk_value(secret));
                write_atomic(&path, &new)?;
                return Ok(Outcome::Updated);
            }
        }
    }
    match previous {
        Ok(old) => {
            let new = refresh_key(&old, net);
            if new == old {
                return Ok(Outcome::Unchanged);
            }
            write_atomic(&path, &new)?;
            Ok(Outcome::Updated)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            write_atomic(&path, &render_with_mode(net, priority, mode))?;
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
    fn sae_only_import_and_upgrade() {
        let s = Scratch::new("sae");
        let net = home();
        let path = s.0.join(file_name(&net.ssid));
        for existing in [false, true] {
            if existing {
                fs::write(&path, render(&net, PRIORITY)).unwrap();
            }
            sync_with_mode(&s.0, &net, &[], PRIORITY, Mode::Sae).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("\nkey-mgmt=sae\n"));
            assert_eq!(sync_network(&s.0, &net, &[], PRIORITY).unwrap(), Outcome::Unchanged);
        }
    }

    #[test]
    fn sae_upgrade_preserves_import_priority_and_refreshes_password() {
        let s = Scratch::new("sae-upgrade");
        let path = s.0.join(file_name(&home().ssid));
        for psk in [None, Some(Secret::Passphrase("synthetic-old".into()))] {
            let old = Network { psk, ..home() };
            fs::write(&path, render(&old, CURRENT_PRIORITY)).unwrap();
            sync_with_mode(&s.0, &home(), &[], PRIORITY, Mode::Sae).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text == render_with_mode(&home(), CURRENT_PRIORITY, Mode::Sae));
        }
    }

    #[test]
    fn edited_open_profile_gains_sae_without_losing_linux_settings() {
        let s = Scratch::new("open-edited");
        for ssid in [b"fixture".as_slice(), b"[wifi-security]"] {
            let net = Network { ssid: ssid.to_vec(), ..home() };
            let open = Network { ssid: net.ssid.clone(), psk: None };
            let path = s.0.join(file_name(ssid));
            let edited = render(&open, PRIORITY).replace("method=auto", "method=disabled");
            fs::write(&path, &edited).unwrap();
            sync_with_mode(&s.0, &net, &[], PRIORITY, Mode::Sae).unwrap();
            let new = fs::read_to_string(&path).unwrap();
            assert!(new.contains("\nkey-mgmt=sae\n"));
            assert!(new.contains("method=disabled"));
            assert_eq!(sync_with_mode(&s.0, &net, &[], PRIORITY, Mode::Sae).unwrap(), Outcome::Unchanged);
        }
    }

    #[test]
    fn preserve_keyring_sae_when_cache_is_missing() {
        let s = Scratch::new("sae-keyring");
        let net = home();
        let path = s.0.join(file_name(&net.ssid));
        let edited = render_with_mode(&net, PRIORITY, Mode::Sae)
            .replace("psk=correct\\shorse", "psk-flags=1");
        for text in [
            edited.clone(),
            edited.replace("[wifi-security]", "[802-11-wireless-security]"),
            format!("{edited}\n[user]\npsk=unrelated\n"),
        ] {
            fs::write(&path, &text).unwrap();
            assert_eq!(sync_network(&s.0, &net, &[], PRIORITY).unwrap(), Outcome::Unchanged);
            assert!(fs::read_to_string(&path).unwrap() == text);
        }
    }

    #[test]
    fn raw_keys_are_never_sae_passwords() {
        let s = Scratch::new("raw-sae");
        let path = s.0.join(file_name(&home().ssid));
        for secret in [Secret::Psk([3; 32]), Secret::Passphrase("a".repeat(64))] {
            let net = Network { psk: Some(secret), ..home() };
            assert!(sync_with_mode(&s.0, &net, &[], PRIORITY, Mode::Sae).is_err());
            assert!(!path.exists());
            sync_with_mode(&s.0, &home(), &[], PRIORITY, Mode::Sae).unwrap();
            assert!(sync_network(&s.0, &net, &[], PRIORITY).is_err());
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn sae_does_not_replace_linux_choices() {
        let s = Scratch::new("linux-sae");
        let net = home();
        let path = s.0.join(file_name(&net.ssid));
        let text = render(&net, PRIORITY);
        for edited in [
            text.replace("method=auto", "method=disabled"),
            text.replace("psk=correct\\shorse", "psk-flags=1"),
        ] {
            fs::write(&path, &edited).unwrap();
            let result = sync_with_mode(&s.0, &net, &[], PRIORITY, Mode::Sae).unwrap();
            assert_eq!(result, Outcome::Unchanged);
            assert!(fs::read_to_string(&path).unwrap() == edited);
        }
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
}
