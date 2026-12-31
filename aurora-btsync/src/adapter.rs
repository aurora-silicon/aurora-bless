// SPDX-License-Identifier: MIT
//! Resolves the local Bluetooth adapter MAC address when `BluetoothUHEDevices`
//! is absent from NVRAM (BLE-only macOS pairings).

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use crate::parse::Mac;
use crate::sync::format_mac;

pub const SYSFS_BLUETOOTH: &str = "/sys/class/bluetooth";
pub const DEVICETREE_BASE: &str = "/sys/firmware/devicetree/base";

const MAX_DT_DEPTH: usize = 10;

/// Filesystem roots inspected during fallback adapter discovery.
pub struct Env<'a> {
    pub sysfs_bluetooth: &'a Path,
    pub devicetree_base: &'a Path,
}

impl Env<'static> {
    pub fn system() -> Env<'static> {
        Env {
            sysfs_bluetooth: Path::new(SYSFS_BLUETOOTH),
            devicetree_base: Path::new(DEVICETREE_BASE),
        }
    }
}

/// Rejects uninitialized all-zero and broadcast Bluetooth addresses.
pub fn is_valid_mac(mac: &Mac) -> bool {
    *mac != [0; 6] && *mac != [0xff; 6]
}

/// Parses a colon-separated Bluetooth MAC address (`AA:BB:CC:DD:EE:FF`,
/// case-insensitive, ignoring surrounding whitespace).
pub fn parse_mac(s: &str) -> Option<Mac> {
    let mut parts = s.trim().split(':');
    let mut mac = [0u8; 6];
    for slot in &mut mac {
        let hex = parts.next()?;
        if hex.len() != 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *slot = u8::from_str_radix(hex, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    is_valid_mac(&mac).then_some(mac)
}

/// Parses a Device Tree `local-bd-address` property (6 bytes, least
/// significant byte first per `bluetooth-controller.yaml` and Apple's
/// `btcentauri`/`hci_bcm4377` drivers) into network/display byte order.
pub fn parse_dt_bdaddr(bytes: &[u8]) -> Option<Mac> {
    let raw: [u8; 6] = bytes.try_into().ok()?;
    let mac = [raw[5], raw[4], raw[3], raw[2], raw[1], raw[0]];
    is_valid_mac(&mac).then_some(mac)
}

fn dedup_sorted(mut macs: Vec<Mac>) -> Vec<Mac> {
    macs.retain(is_valid_mac);
    macs.sort_unstable();
    macs.dedup();
    macs
}

fn format_mac_list(macs: &[Mac]) -> String {
    macs.iter().map(format_mac).collect::<Vec<_>>().join(", ")
}

fn is_hci_adapter_name(name: &str) -> bool {
    name.strip_prefix("hci")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Reads adapter addresses from `<sysfs_bt>/hci*/address`.
pub fn sysfs_adapters(sysfs_bt: &Path) -> Vec<Mac> {
    let Ok(entries) = fs::read_dir(sysfs_bt) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_hci_adapter_name(name))
        .collect();
    names.sort();

    let mut macs = Vec::new();
    for name in names {
        let addr_path = sysfs_bt.join(&name).join("address");
        if let Ok(text) = fs::read_to_string(addr_path) {
            if let Some(mac) = parse_mac(&text) {
                macs.push(mac);
            }
        }
    }
    dedup_sorted(macs)
}

fn resolve_dt_alias_target(dt_root: &Path, raw: &[u8]) -> Option<PathBuf> {
    let trimmed = raw
        .iter()
        .position(|&b| b == 0)
        .map_or(raw, |end| &raw[..end]);
    let s = std::str::from_utf8(trimmed).ok()?.trim();
    let rel = s.strip_prefix('/').unwrap_or(s);
    if rel.is_empty() {
        return None;
    }
    let mut out = dt_root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            _ => return None,
        }
    }
    Some(out)
}

fn scan_dt_bdaddr(dir: &Path, depth: usize, out: &mut Vec<Mac>) {
    if depth > MAX_DT_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(PathBuf, fs::FileType)> = entries
        .flatten()
        .filter_map(|e| Some((e.path(), e.file_type().ok()?)))
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (path, ftype) in children {
        if ftype.is_symlink() {
            continue;
        }
        if ftype.is_dir() {
            scan_dt_bdaddr(&path, depth + 1, out);
        } else if ftype.is_file() && path.file_name().and_then(|n| n.to_str()) == Some("local-bd-address") {
            if let Ok(bytes) = fs::read(&path) {
                if let Some(mac) = parse_dt_bdaddr(&bytes) {
                    out.push(mac);
                }
            }
        }
    }
}

/// Reads `local-bd-address` from the Device Tree, preferring `aliases/bluetooth*`
/// (which all Apple silicon DTs define as `bluetooth0`) and falling back to a
/// bounded scan of `dt_root` when aliases are absent.
pub fn devicetree_adapters(dt_root: &Path) -> Vec<Mac> {
    let mut macs = Vec::new();
    let aliases = dt_root.join("aliases");
    if let Ok(entries) = fs::read_dir(&aliases) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.starts_with("bluetooth"))
            .collect();
        names.sort();

        for name in names {
            let Ok(raw) = fs::read(aliases.join(&name)) else {
                continue;
            };
            let Some(node) = resolve_dt_alias_target(dt_root, &raw) else {
                continue;
            };
            if let Ok(bytes) = fs::read(node.join("local-bd-address")) {
                if let Some(mac) = parse_dt_bdaddr(&bytes) {
                    macs.push(mac);
                }
            }
        }
    }
    let macs = dedup_sorted(macs);
    if !macs.is_empty() {
        return macs;
    }

    let mut scanned = Vec::new();
    scan_dt_bdaddr(dt_root, 0, &mut scanned);
    dedup_sorted(scanned)
}

/// Reads existing MAC-named adapter subdirectories under BlueZ's storage dir.
pub fn config_dir_adapters(config_dir: &Path) -> Vec<Mac> {
    let Ok(entries) = fs::read_dir(config_dir) else {
        return Vec::new();
    };
    let mut macs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        if let Some(mac) = parse_mac(&name) {
            macs.push(mac);
        }
    }
    dedup_sorted(macs)
}

/// Resolves the local Bluetooth adapter MAC using a deterministic fallback chain:
/// 1. Existing adapter MAC from `BluetoothUHEDevices`, if present and valid.
/// 2. BlueZ D-Bus `org.bluez.Adapter1` `Address`.
/// 3. `/sys/class/bluetooth/hci*/address`.
/// 4. Device Tree `local-bd-address` (LSB-first).
/// 5. Single existing MAC directory under `--config`.
///
/// When BlueZ D-Bus or sysfs reports multiple adapters, Device Tree
/// `local-bd-address` is used to disambiguate the built-in controller if it
/// uniquely matches one of them; otherwise an error is returned.
pub fn resolve_adapter(
    bt_adapter: Option<Mac>,
    dbus_adapters: impl FnOnce() -> Result<Vec<Mac>, String>,
    env: &Env<'_>,
    config_dir: &Path,
) -> Result<Mac, String> {
    if let Some(mac) = bt_adapter.filter(is_valid_mac) {
        return Ok(mac);
    }

    if let Ok(raw) = dbus_adapters() {
        let macs = dedup_sorted(raw);
        if macs.len() == 1 {
            return Ok(macs[0]);
        }
        if macs.len() > 1 {
            let dt = devicetree_adapters(env.devicetree_base);
            if dt.len() == 1 && macs.contains(&dt[0]) {
                return Ok(dt[0]);
            }
            return Err(format!(
                "multiple Bluetooth adapters found via BlueZ D-Bus ({}); \
                 cannot determine which adapter owns the NVRAM pairings",
                format_mac_list(&macs)
            ));
        }
    }

    let sysfs = sysfs_adapters(env.sysfs_bluetooth);
    if sysfs.len() == 1 {
        return Ok(sysfs[0]);
    }
    if sysfs.len() > 1 {
        let dt = devicetree_adapters(env.devicetree_base);
        if dt.len() == 1 && sysfs.contains(&dt[0]) {
            return Ok(dt[0]);
        }
        return Err(format!(
            "multiple Bluetooth adapters found in {} ({}); \
             cannot determine which adapter owns the NVRAM pairings",
            env.sysfs_bluetooth.display(),
            format_mac_list(&sysfs)
        ));
    }

    let dt = devicetree_adapters(env.devicetree_base);
    if dt.len() == 1 {
        return Ok(dt[0]);
    }
    if dt.len() > 1 {
        return Err(format!(
            "multiple Bluetooth local-bd-address entries found in device tree ({}); \
             cannot determine which adapter owns the NVRAM pairings",
            format_mac_list(&dt)
        ));
    }

    let dirs = config_dir_adapters(config_dir);
    if dirs.len() == 1 {
        return Ok(dirs[0]);
    }
    if dirs.len() > 1 {
        return Err(format!(
            "multiple Bluetooth adapter directories found in {} ({}); \
             cannot determine which adapter owns the NVRAM pairings",
            config_dir.display(),
            format_mac_list(&dirs)
        ));
    }

    Err(format!(
        "could not determine local Bluetooth adapter address \
         (BluetoothUHEDevices is absent; no adapter found via BlueZ D-Bus, \
         {}/hci*/address, device tree local-bd-address, or {})",
        env.sysfs_bluetooth.display(),
        config_dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC_A: Mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
    const MAC_B: Mac = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
    const MAC_C: Mac = [0x02, 0xA0, 0xB0, 0xC0, 0xD0, 0x01];

    struct Scratch {
        root: PathBuf,
        sysfs: PathBuf,
        dt: PathBuf,
        config: PathBuf,
    }

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let root = std::env::temp_dir()
                .join(format!("aurora-btsync-adapter-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let sysfs = root.join("sysfs");
            let dt = root.join("dt");
            let config = root.join("config");
            fs::create_dir_all(&sysfs).unwrap();
            fs::create_dir_all(&dt).unwrap();
            fs::create_dir_all(&config).unwrap();
            Scratch {
                root,
                sysfs,
                dt,
                config,
            }
        }

        fn env(&self) -> Env<'_> {
            Env {
                sysfs_bluetooth: &self.sysfs,
                devicetree_base: &self.dt,
            }
        }

        fn write_dt_alias(&self, alias: &str, node_path: &str, lsb_bytes: &[u8]) {
            let aliases = self.dt.join("aliases");
            fs::create_dir_all(&aliases).unwrap();
            let mut val = node_path.as_bytes().to_vec();
            val.push(0);
            fs::write(aliases.join(alias), val).unwrap();

            let rel = node_path.strip_prefix('/').unwrap_or(node_path);
            let node_dir = self.dt.join(rel);
            fs::create_dir_all(&node_dir).unwrap();
            fs::write(node_dir.join("local-bd-address"), lsb_bytes).unwrap();
        }

        fn write_sysfs_hci(&self, name: &str, addr: &str) {
            let dir = self.sysfs.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("address"), addr).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn parse_mac_accepts_valid_and_rejects_invalid() {
        assert_eq!(parse_mac("00:11:22:33:44:55"), Some(MAC_A));
        assert_eq!(parse_mac("  aa:bb:cc:dd:ee:ff\n"), Some(MAC_B));
        assert_eq!(parse_mac("00:00:00:00:00:00"), None);
        assert_eq!(parse_mac("FF:FF:FF:FF:FF:FF"), None);
        assert_eq!(parse_mac("00:11:22:33:44"), None);
        assert_eq!(parse_mac("00:11:22:33:44:55:66"), None);
        assert_eq!(parse_mac("0:11:22:33:44:55"), None);
        assert_eq!(parse_mac("+1:11:22:33:44:55"), None);
        assert_eq!(parse_mac("GG:11:22:33:44:55"), None);
        assert_eq!(parse_mac("cache"), None);
    }

    #[test]
    fn parse_dt_bdaddr_reverses_lsb_first_bytes() {
        // bluetooth-controller.yaml: 00:11:22:33:44:55 is [55 44 33 22 11 00]
        assert_eq!(
            parse_dt_bdaddr(&[0x55, 0x44, 0x33, 0x22, 0x11, 0x00]),
            Some(MAC_A)
        );
        assert_eq!(parse_dt_bdaddr(&[0; 6]), None);
        assert_eq!(parse_dt_bdaddr(&[0xff; 6]), None);
        assert_eq!(parse_dt_bdaddr(&[1, 2, 3, 4, 5]), None);
        assert_eq!(parse_dt_bdaddr(&[1, 2, 3, 4, 5, 6, 7]), None);
    }

    #[test]
    fn prefers_bt_nvram_adapter_without_querying_fallbacks() {
        let s = Scratch::new("bt_nvram");
        s.write_sysfs_hci("hci0", "AA:BB:CC:DD:EE:FF\n");
        let mac = resolve_adapter(
            Some(MAC_C),
            || panic!("D-Bus should not be queried when BluetoothUHEDevices has adapter"),
            &s.env(),
            &s.config,
        )
        .unwrap();
        assert_eq!(mac, MAC_C);
    }

    #[test]
    fn falls_back_to_bluez_dbus_single_adapter() {
        let s = Scratch::new("dbus_single");
        s.write_sysfs_hci("hci0", "AA:BB:CC:DD:EE:FF\n");
        let mac = resolve_adapter(None, || Ok(vec![MAC_A]), &s.env(), &s.config).unwrap();
        assert_eq!(mac, MAC_A);
    }

    #[test]
    fn falls_back_to_sysfs_when_dbus_unavailable_or_empty() {
        let s = Scratch::new("sysfs_fallback");
        s.write_sysfs_hci("hci0", "00:11:22:33:44:55\n");
        // Link entries like hci0:2 must be ignored.
        s.write_sysfs_hci("hci0:2", "AA:BB:CC:DD:EE:FF\n");

        let mac = resolve_adapter(
            None,
            || Err("no system bus connection".into()),
            &s.env(),
            &s.config,
        )
        .unwrap();
        assert_eq!(mac, MAC_A);

        let mac = resolve_adapter(None, || Ok(vec![]), &s.env(), &s.config).unwrap();
        assert_eq!(mac, MAC_A);
    }

    #[test]
    fn falls_back_to_devicetree_alias_with_lsb_first_byte_order() {
        let s = Scratch::new("dt_alias");
        // 00:11:22:33:44:55 encoded LSB-first in DT.
        s.write_dt_alias(
            "bluetooth0",
            "/soc/pcie@1cb0000000/pci@0,0/bluetooth@0,1",
            &[0x55, 0x44, 0x33, 0x22, 0x11, 0x00],
        );

        let mac = resolve_adapter(None, || Ok(vec![]), &s.env(), &s.config).unwrap();
        assert_eq!(mac, MAC_A);
    }

    #[test]
    fn falls_back_to_devicetree_scan_without_aliases() {
        let s = Scratch::new("dt_scan");
        let node = s.dt.join("soc/bluetooth@0,1");
        fs::create_dir_all(&node).unwrap();
        // 02:A0:B0:C0:D0:01 encoded LSB-first.
        fs::write(
            node.join("local-bd-address"),
            [0x01, 0xD0, 0xC0, 0xB0, 0xA0, 0x02],
        )
        .unwrap();

        let mac = resolve_adapter(None, || Ok(vec![]), &s.env(), &s.config).unwrap();
        assert_eq!(mac, MAC_C);
    }

    #[test]
    fn zero_dt_placeholder_falls_through_to_config_dir() {
        let s = Scratch::new("dt_zero_to_config");
        s.write_dt_alias("bluetooth0", "/soc/bluetooth@0,1", &[0; 6]);
        fs::create_dir_all(s.config.join("00:11:22:33:44:55")).unwrap();
        // Non-MAC directories and files must be ignored.
        fs::create_dir_all(s.config.join("mesh")).unwrap();
        fs::write(s.config.join("AA:BB:CC:DD:EE:FF"), "not a dir").unwrap();

        let mac = resolve_adapter(None, || Ok(vec![]), &s.env(), &s.config).unwrap();
        assert_eq!(mac, MAC_A);
    }

    #[test]
    fn errors_on_ambiguous_multiple_dbus_adapters() {
        let s = Scratch::new("multi_dbus");
        let err = resolve_adapter(None, || Ok(vec![MAC_A, MAC_B]), &s.env(), &s.config)
            .unwrap_err();
        assert!(err.contains("multiple Bluetooth adapters"), "{err}");
        assert!(err.contains("00:11:22:33:44:55"), "{err}");
        assert!(err.contains("AA:BB:CC:DD:EE:FF"), "{err}");
    }

    #[test]
    fn disambiguates_multiple_dbus_adapters_using_dt_local_bd_address() {
        let s = Scratch::new("multi_dbus_dt_disambig");
        s.write_dt_alias(
            "bluetooth0",
            "/pcie@1cb0000000/pci@0,0/bluetooth@0,1",
            &[0x55, 0x44, 0x33, 0x22, 0x11, 0x00],
        );
        let mac =
            resolve_adapter(None, || Ok(vec![MAC_A, MAC_B]), &s.env(), &s.config).unwrap();
        assert_eq!(mac, MAC_A);
    }

    #[test]
    fn errors_on_ambiguous_multiple_sysfs_adapters() {
        let s = Scratch::new("multi_sysfs");
        s.write_sysfs_hci("hci0", "00:11:22:33:44:55\n");
        s.write_sysfs_hci("hci1", "AA:BB:CC:DD:EE:FF\n");
        let err = resolve_adapter(None, || Ok(vec![]), &s.env(), &s.config).unwrap_err();
        assert!(err.contains("multiple Bluetooth adapters"), "{err}");
    }

    #[test]
    fn errors_on_ambiguous_multiple_config_dirs() {
        let s = Scratch::new("multi_config");
        fs::create_dir_all(s.config.join("00:11:22:33:44:55")).unwrap();
        fs::create_dir_all(s.config.join("AA:BB:CC:DD:EE:FF")).unwrap();
        let err = resolve_adapter(None, || Ok(vec![]), &s.env(), &s.config).unwrap_err();
        assert!(err.contains("multiple Bluetooth adapter directories"), "{err}");
    }

    #[test]
    fn errors_when_no_adapter_found_anywhere() {
        let s = Scratch::new("none_found");
        let err = resolve_adapter(
            None,
            || Err("no system bus connection".into()),
            &s.env(),
            &s.config,
        )
        .unwrap_err();
        assert!(err.contains("could not determine local Bluetooth adapter address"), "{err}");
    }
}
