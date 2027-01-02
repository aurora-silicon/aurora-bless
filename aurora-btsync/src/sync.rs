// SPDX-License-Identifier: MIT
//! Writes the pairings found in NVRAM into BlueZ's storage.
//!
//! A device with no BlueZ `info` file gets a new one. A device that already
//! has one gets its key groups replaced and everything else (services, name,
//! appearance, connection parameters) kept, but only when macOS changed the
//! keys since the last sync: the state file records a fingerprint of the
//! NVRAM keys last applied, so a pairing made later on Linux is not undone
//! by older keys still sitting in NVRAM. Devices that are not in NVRAM are
//! never touched.
//!
//! A BR/EDR input device (a keyboard, mouse or trackpad) also gets the HID
//! service in `Services`, so bluetoothd registers it as an input device
//! when it loads the file. Without that, bluetoothd treats the device's
//! first HID connection as one from an unknown device and answers it with
//! a HID virtual cable unplug, which makes the device drop its pairing with
//! this controller address, the one macOS uses too. BlueZ still needs the
//! device's SDP records (the HID record carries the report descriptor);
//! [`resolve`] has bluetoothd read them from the device.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use crate::keyfile::{escape, KeyFile};
use crate::parse::{BleDevice, BtDevice, BtInfo, Key, Mac};

pub fn format_mac(mac: &Mac) -> String {
    mac.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// BR/EDR link keys are stored byte-reversed relative to NVRAM.
fn link_key_hex(key: &Key) -> String {
    key.iter().rev().map(|b| format!("{b:02X}")).collect()
}

/// LE keys are stored in NVRAM byte order.
fn le_key_hex(key: &Key) -> String {
    key.iter().map(|b| format!("{b:02X}")).collect()
}

/// BlueZ's `Authenticated` value is the mgmt LTK type.
const LTK_UNAUTHENTICATED: u8 = 0x00;
const LTK_P256_UNAUTH: u8 = 0x02;

/// The key groups this tool owns in an LE device's `info` file.
const LE_KEY_GROUPS: [&str; 4] = [
    "IdentityResolvingKey",
    "LongTermKey",
    "PeripheralLongTermKey",
    "SlaveLongTermKey",
];

/// `Services` with the HID service class (Bluetooth Assigned Numbers,
/// 0x1124), with the trailing separator BlueZ writes.
const HID_SERVICES: &str = "00001124-0000-1000-8000-00805f9b34fb;";

/// The HID service class UUID, as BlueZ lists it in `Services`.
const HID_UUID: &str = "00001124-0000-1000-8000-00805f9b34fb";

/// Audio and telephony BR/EDR service UUIDs (HSP, A2DP Source/Sink, HSP-AG,
/// HFP, HFP-AG). Phones (e.g. Android's BluetoothHidDevice profile) and
/// headsets/earbuds can advertise HID (0x1124) alongside these profiles, so
/// devices exposing any of them are never auto-connected as desktop input
/// peripherals.
const NON_INPUT_UUIDS: [&str; 6] = [
    "00001108-0000-1000-8000-00805f9b34fb", // Headset (HSP)
    "0000110a-0000-1000-8000-00805f9b34fb", // Audio Source (A2DP)
    "0000110b-0000-1000-8000-00805f9b34fb", // Audio Sink (A2DP)
    "00001112-0000-1000-8000-00805f9b34fb", // Headset Audio Gateway (HSP-AG)
    "0000111e-0000-1000-8000-00805f9b34fb", // Hands-Free (HFP)
    "0000111f-0000-1000-8000-00805f9b34fb", // Hands-Free Audio Gateway (HFP-AG)
];

/// Major device class "Peripheral" (keyboards, pointing devices, game
/// controllers), bits 8-12 of the class of device.
const MAJOR_CLASS_PERIPHERAL: u16 = 0x05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    BrEdr,
    Le,
}

impl Transport {
    pub fn label(self) -> &'static str {
        match self {
            Transport::BrEdr => "BR/EDR",
            Transport::Le => "LE",
        }
    }
}

pub trait Device {
    fn mac(&self) -> Mac;
    fn transport(&self) -> Transport;
    /// The `info` file for a device BlueZ has never seen.
    fn render_new(&self) -> KeyFile;
    /// Replaces the key material in an existing `info` file.
    fn apply_keys(&self, kf: &mut KeyFile);
    /// The `Services` list BlueZ needs before it has the device's SDP
    /// records, if any.
    fn services(&self) -> Option<&'static str> {
        None
    }
}

/// Gives a file with no `Services` the ones the device needs. A list BlueZ
/// wrote itself (after reading the device's records) is kept.
fn add_services(dev: &dyn Device, kf: &mut KeyFile) {
    if let Some(uuids) = dev.services() {
        if kf.get("General", "Services").is_none() {
            kf.set("General", "Services", uuids);
        }
    }
}

fn set_ltk(kf: &mut KeyFile, group: &str, key: &Key, auth: u8, ediv: u16, rand: u64) {
    kf.set(group, "Key", &le_key_hex(key));
    kf.set(group, "Authenticated", &auth.to_string());
    kf.set(group, "EncSize", "16");
    kf.set(group, "EDiv", &ediv.to_string());
    kf.set(group, "Rand", &rand.to_string());
}

impl Device for BtDevice {
    fn mac(&self) -> Mac {
        self.mac
    }
    fn transport(&self) -> Transport {
        Transport::BrEdr
    }
    fn render_new(&self) -> KeyFile {
        let mut kf = KeyFile::default();
        kf.set("General", "Name", &escape(&self.name));
        kf.set("General", "Class", &format!("0x{:06x}", self.class));
        kf.set("General", "SupportedTechnologies", "BR/EDR;");
        kf.set("General", "Trusted", "true");
        kf.set("General", "Blocked", "false");
        kf.set("General", "WakeAllowed", "true");
        add_services(self, &mut kf);
        self.apply_keys(&mut kf);
        kf.set("DeviceID", "Vendor", &self.vendor_id.to_string());
        kf.set("DeviceID", "Product", &self.product_id.to_string());
        kf
    }
    fn apply_keys(&self, kf: &mut KeyFile) {
        // Type and PINLength describe how the device pairs, which a
        // re-pair does not change, so BlueZ's values are kept.
        kf.set("LinkKey", "Key", &link_key_hex(&self.link_key));
    }
    fn services(&self) -> Option<&'static str> {
        let hid = (self.class >> 8) & 0x1f == MAJOR_CLASS_PERIPHERAL;
        hid.then_some(HID_SERVICES)
    }
}

impl Device for BleDevice {
    fn mac(&self) -> Mac {
        self.mac
    }
    fn transport(&self) -> Transport {
        Transport::Le
    }
    fn render_new(&self) -> KeyFile {
        let mut kf = KeyFile::default();
        kf.set("General", "Name", &escape(&self.name));
        if let Some(a) = self.appearance {
            kf.set("General", "Appearance", &format!("0x{a:04x}"));
        }
        let addr_type = if self.mac_type == 0 { "public" } else { "static" };
        kf.set("General", "AddressType", addr_type);
        kf.set("General", "SupportedTechnologies", "LE;");
        kf.set("General", "Trusted", "true");
        kf.set("General", "Blocked", "false");
        kf.set("General", "CablePairing", "false");
        kf.set("General", "WakeAllowed", "true");
        kf.set("ConnectionParameters", "MinInterval", "6");
        kf.set("ConnectionParameters", "MaxInterval", "6");
        kf.set("ConnectionParameters", "Latency", "0");
        kf.set("ConnectionParameters", "Timeout", "300");
        self.apply_keys(&mut kf);
        kf.set("DeviceID", "Source", &self.vendor_source.to_string());
        kf.set("DeviceID", "Vendor", &self.vendor_id.to_string());
        kf.set("DeviceID", "Product", &self.product_id.to_string());
        kf.set("DeviceID", "Version", "0");
        kf
    }
    fn apply_keys(&self, kf: &mut KeyFile) {
        for g in LE_KEY_GROUPS {
            kf.remove_group(g);
        }
        if let Some(irk) = self.irk.filter(|k| *k != [0; 16]) {
            kf.set("IdentityResolvingKey", "Key", &le_key_hex(&irk));
        }
        let ltk = self.ltk.filter(|k| k.key != [0; 16]);
        let pltk = self.pltk.filter(|k| k.key != [0; 16]);
        // [LongTermKey] is the key BlueZ starts encryption with when Linux
        // is the central, which is the normal role with a mouse, keyboard
        // or trackpad; without it the device connects but HID never comes
        // up. With legacy pairing that is the key the device handed out,
        // with its EDIV and Rand. With LE Secure Connections there is one
        // key for both roles and no EDIV/Rand.
        let legacy = ltk.filter(|_| self.ediv != 0 || self.rand != 0);
        let sc = pltk.or(ltk.filter(|_| legacy.is_none()));
        if let Some(k) = legacy {
            set_ltk(kf, "LongTermKey", &k.key, LTK_UNAUTHENTICATED, self.ediv, self.rand);
        } else if let Some(k) = sc {
            set_ltk(kf, "LongTermKey", &k.key, LTK_P256_UNAUTH, 0, 0);
        }
        // The key used when the device is the central. BlueZ reads either
        // name; both are written, as BlueZ does itself.
        if let Some(k) = sc {
            for g in ["PeripheralLongTermKey", "SlaveLongTermKey"] {
                set_ltk(kf, g, &k.key, LTK_P256_UNAUTH, 0, 0);
            }
        }
    }
}

/// A fingerprint of the key material NVRAM holds for a device (FNV-1a over
/// the rendered key groups). Only used to notice that macOS changed them.
fn fingerprint(dev: &dyn Device) -> String {
    let mut kf = KeyFile::default();
    dev.apply_keys(&mut kf);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in kf.to_text().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// `<adapter>/<device> <fingerprint>` lines.
#[derive(Debug, Default)]
pub struct State {
    path: Option<PathBuf>,
    entries: BTreeMap<String, String>,
}

impl State {
    pub fn load(path: &Path) -> io::Result<State> {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let entries = text
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(k, v)| (k.to_owned(), v.trim().to_owned()))
            .collect();
        Ok(State {
            path: Some(path.to_owned()),
            entries,
        })
    }

    fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let text: String = self
            .entries
            .iter()
            .map(|(k, v)| format!("{k} {v}\n"))
            .collect();
        if let Some(dir) = path.parent() {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        write_atomic(path, &text)
    }
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_extension("aurora-btsync.tmp");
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// No `info` file existed; one was written.
    Added,
    /// macOS changed the keys, or the file lacked the services the device
    /// needs; the file was rewritten.
    Updated,
    /// Nothing to do.
    Unchanged,
}

pub fn sync_device(
    adapter_dir: &Path,
    adapter: &Mac,
    dev: &dyn Device,
    state: &mut State,
) -> io::Result<Outcome> {
    let mac = format_mac(&dev.mac());
    let dev_dir = adapter_dir.join(&mac);
    let info = dev_dir.join("info");
    let state_key = format!("{}/{}", format_mac(adapter), mac);
    let fp = fingerprint(dev);

    let outcome = match fs::read_to_string(&info) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dev_dir)?;
            write_atomic(&info, &dev.render_new().to_text())?;
            Outcome::Added
        }
        Err(e) => return Err(e),
        Ok(text) => {
            let mut kf = KeyFile::parse(&text);
            // Keys macOS has not changed since the last sync stay as they
            // are, so a later Linux pairing keeps its keys.
            if state.entries.get(&state_key) != Some(&fp) {
                dev.apply_keys(&mut kf);
            }
            add_services(dev, &mut kf);
            let new = kf.to_text();
            if new == text {
                Outcome::Unchanged
            } else {
                write_atomic(&info, &new)?;
                Outcome::Updated
            }
        }
    };
    state.entries.insert(state_key, fp);
    Ok(outcome)
}

/// What sync needs from bluetoothd, behind a trait so it can be tested.
pub trait Bluez {
    /// Whether bluetooth.service is running (or starting).
    fn running(&self) -> bool;
    /// Restarts bluetoothd so it loads the new files. With `wait`, returns
    /// once the adapter is back; without, only queues the restart.
    fn restart(&self, adapter: &Mac, wait: bool) -> Result<(), String>;
    fn connect(&self, adapter: &Mac, dev: &Mac) -> Result<(), String>;
    /// Returns once bluetoothd has this adapter and it is powered, or
    /// after a while if it is not.
    fn wait_adapter(&self, adapter: &Mac);
    /// Returns one of `devs` that is connected to the adapter, or blocks
    /// until one connects (a connection the device or someone else starts).
    fn wait_connected(&self, adapter: &Mac, devs: &[Mac]) -> Result<Mac, String>;
    /// Whether the device's BR/EDR link to the adapter is up.
    fn connected(&self, adapter: &Mac, dev: &Mac) -> bool;
    /// Waits between connection attempts.
    fn pause(&self, d: Duration);
}

pub struct Options {
    /// The storage directory is bluetoothd's own, so bluetoothd has to be
    /// told about changes. False when syncing into another directory.
    pub notify_bluetoothd: bool,
    /// bluetoothd restarts after this process exits (we run as a unit that
    /// bluetooth.service is ordered after), so do not wait or connect.
    pub restart_after_exit: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub changed: Vec<(Mac, Transport, Outcome)>,
    pub connect_failures: usize,
}

pub fn sync(
    config: &Path,
    bt: &BtInfo,
    ble: &[BleDevice],
    state: &mut State,
    bluez: &dyn Bluez,
    opts: &Options,
) -> Result<Report, String> {
    let adapter_dir = config.join(format_mac(&bt.adapter));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&adapter_dir)
        .map_err(|e| format!("{}: {e}", adapter_dir.display()))?;

    let devices = bt
        .devices
        .iter()
        .map(|d| d as &dyn Device)
        .chain(ble.iter().map(|d| d as &dyn Device));
    let mut report = Report::default();
    for dev in devices {
        let mac = format_mac(&dev.mac());
        match sync_device(&adapter_dir, &bt.adapter, dev, state) {
            Ok(Outcome::Unchanged) => {}
            Ok(o) => {
                let what = if o == Outcome::Added { "added" } else { "updated" };
                println!("{mac} {} {what}", dev.transport().label());
                report.changed.push((dev.mac(), dev.transport(), o));
            }
            Err(e) => eprintln!("{mac}: {e}"),
        }
    }
    state.save().map_err(|e| format!("state file: {e}"))?;

    if report.changed.is_empty() || !opts.notify_bluetoothd {
        return Ok(report);
    }
    if !bluez.running() {
        println!("bluetoothd is not running; it loads the keys when it starts");
        return Ok(report);
    }
    if opts.restart_after_exit {
        bluez.restart(&bt.adapter, false)?;
        println!("bluetoothd restarts after this sync to load the keys");
        return Ok(report);
    }
    bluez.restart(&bt.adapter, true)?;
    // Only the devices whose keys changed are connected. A device that is
    // off or out of range just times out; that is not a sync failure.
    // A BR/EDR device without its SDP records is left to `resolve`: paging
    // it while it is asleep fails the record read, bluetoothd still marks
    // its services as resolved, and the device then cannot connect until
    // bluetoothd restarts.
    let waiting = unresolved(config, bt);
    for (mac, _, _) in report.changed.iter().filter(|(m, t, _)| {
        !(*t == Transport::BrEdr && waiting.contains(m))
    }) {
        if let Err(e) = bluez.connect(&bt.adapter, mac) {
            eprintln!("{}: connect failed: {e}", format_mac(mac));
            report.connect_failures += 1;
        }
    }
    Ok(report)
}

/// Whether bluetoothd has the device's SDP records (its cache file has a
/// `[ServiceRecords]` group, which is what bluetoothd itself checks).
fn has_records(adapter_dir: &Path, mac: &Mac) -> bool {
    let cache = adapter_dir.join("cache").join(format_mac(mac));
    fs::read_to_string(cache).is_ok_and(|t| KeyFile::parse(&t).has_group("ServiceRecords"))
}

/// The BR/EDR devices from NVRAM that BlueZ has a pairing for but no SDP
/// records. bluetoothd only reads records when it pairs a device itself or
/// is asked to connect one, so a pairing copied from macOS has none.
pub fn unresolved(config: &Path, bt: &BtInfo) -> Vec<Mac> {
    let adapter_dir = config.join(format_mac(&bt.adapter));
    bt.devices
        .iter()
        .map(|d| d.mac)
        .filter(|mac| adapter_dir.join(format_mac(mac)).join("info").is_file())
        .filter(|mac| !has_records(&adapter_dir, mac))
        .collect()
}

/// How often resolve restarts bluetoothd after a failed read before it
/// gives up for this boot.
const MAX_RESTARTS: usize = 2;

/// Has bluetoothd read the SDP records of the devices that lack them.
///
/// `Device1.Connect` on a device whose records bluetoothd does not have
/// makes it read them first, store them, and then connect the device's
/// profiles. That is only asked of a device that is connected, so the
/// records are read over the device's own link: bluetoothd marks a
/// device's services as resolved after a failed read too (a page to a
/// device that is off or asleep), and then never reads them again until
/// it restarts. Devices that are not connected are waited for; a key
/// press wakes a keyboard, which then connects to the last host it used.
/// If a read still fails, bluetoothd is restarted so that it reads them
/// on the next connection. Returns when every device has its records.
pub fn resolve(config: &Path, bt: &BtInfo, bluez: &dyn Bluez) -> Result<(), String> {
    if unresolved(config, bt).is_empty() {
        return Ok(());
    }
    bluez.wait_adapter(&bt.adapter);
    let mut restarts = 0;
    loop {
        let pending = unresolved(config, bt);
        if pending.is_empty() {
            println!("all devices paired in macOS have their services");
            return Ok(());
        }
        let mac = bluez.wait_connected(&bt.adapter, &pending)?;
        println!("{}: connected; reading its services", format_mac(&mac));
        if let Err(e) = bluez.connect(&bt.adapter, &mac) {
            eprintln!("{}: {e}", format_mac(&mac));
        }
        if unresolved(config, bt).contains(&mac) {
            if restarts == MAX_RESTARTS {
                return Err(format!(
                    "{}: bluetoothd could not read its services",
                    format_mac(&mac)
                ));
            }
            restarts += 1;
            println!("{}: reading its services failed; restarting bluetoothd", format_mac(&mac));
            bluez.restart(&bt.adapter, true)?;
        }
    }
}

/// Parses a non-zero Bluetooth Class of Device from BlueZ's `[General] Class=`.
fn parse_class(kf: &KeyFile) -> Option<u32> {
    let raw = kf.get("General", "Class")?.trim();
    let hex = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    u32::from_str_radix(hex, 16).ok().filter(|&c| c != 0)
}

/// Whether a Bluetooth Class of Device describes a desktop input peripheral
/// (keyboard, pointing device, combo, digitizer, or uncategorized peripheral).
/// Rejects phones (major 0x02), audio/video devices (major 0x04), computers
/// (major 0x01), and non-desktop peripherals such as gamepads (0x0508) or
/// remote controls (0x050c).
fn is_input_peripheral_class(cod: u32) -> bool {
    let major = (cod >> 8) & 0x1f;
    if major != MAJOR_CLASS_PERIPHERAL as u32 {
        return false;
    }
    let minor = cod & 0xfc;
    // Bits 7..6: 0x40 = keyboard, 0x80 = pointing device, 0xc0 = combo.
    // Also accept 0x00 (uncategorized peripheral) and 0x14 (digitizer).
    (minor & 0xc0) != 0 || minor == 0x00 || minor == 0x14
}

/// The BR/EDR devices from NVRAM that bluetoothd knows as desktop input
/// devices: their Class of Device is a Peripheral keyboard/pointing device,
/// their `info` lists the HID service without audio/telephony profiles, and
/// bluetoothd has their SDP records. Connecting one of these is safe; a device
/// without its records is left to `resolve` (see `sync`).
pub fn hid_ready(config: &Path, bt: &BtInfo) -> Vec<Mac> {
    let adapter_dir = config.join(format_mac(&bt.adapter));
    bt.devices
        .iter()
        .filter(|d| {
            let info = adapter_dir.join(format_mac(&d.mac)).join("info");
            fs::read_to_string(info).is_ok_and(|t| {
                let kf = KeyFile::parse(&t);
                let cod = parse_class(&kf).unwrap_or(d.class as u32);
                if !is_input_peripheral_class(cod) {
                    return false;
                }
                kf.get("General", "Services").is_some_and(|s| {
                    let mut has_hid = false;
                    for u in s.split(';') {
                        if u.eq_ignore_ascii_case(HID_UUID) {
                            has_hid = true;
                        } else if NON_INPUT_UUIDS.iter().any(|n| u.eq_ignore_ascii_case(n)) {
                            return false;
                        }
                    }
                    has_hid
                })
            })
        })
        .map(|d| d.mac)
        .filter(|mac| has_records(&adapter_dir, mac))
        .collect()
}

/// Pauses (seconds) before each round of `connect`: about a minute in all.
/// The leading 2-second settle window lets a Bluetooth HID device waking the
/// Mac from suspend finish its own inbound reconnect before we issue an
/// outbound D-Bus Connect(), which otherwise collides with the wake ACL
/// (`Connection reset by peer (104)`).
const CONNECT_PAUSES: [u64; 7] = [2, 2, 4, 8, 15, 15, 15];

/// Maximum number of BR/EDR page timeouts per device before giving up for
/// this boot/resume. Each `br-connection-page-timeout` holds the 2.4 GHz
/// radio in continuous BR/EDR paging for ~5.12 s, which starves concurrent
/// BLE peripherals (such as a BLE mouse). Two full page windows (~10 s of
/// active paging) let an awake input device answer while stopping quickly
/// when a device is off or out of range; transient local errors (such as
/// `br-connection-create-socket`) still retry across all `CONNECT_PAUSES`
/// rounds.
const MAX_PAGE_TIMEOUTS: usize = 2;

fn is_page_timeout(err: &str) -> bool {
    err.contains("br-connection-page-timeout") || err.contains("Host is down")
}

/// Connects the keyboards, mice and trackpads paired in macOS, as macOS does
/// when it starts, so they work at the login screen without a key press
/// first. BlueZ does not do this itself: it only reconnects a HID device
/// after it loses the link, and only one whose records allow it.
///
/// Each device that is not connected yet is asked to connect, in rounds
/// until it is connected (by us or by itself). A device that does not answer
/// two BR/EDR page attempts (`br-connection-page-timeout`) is left to connect
/// by itself when it wakes so off/away devices do not starve concurrent BLE
/// links; transient local errors retry across the full backoff schedule.
pub fn connect(config: &Path, bt: &BtInfo, bluez: &dyn Bluez) -> Result<(), String> {
    let mut pending = hid_ready(config, bt);
    if pending.is_empty() {
        return Ok(());
    }
    bluez.wait_adapter(&bt.adapter);
    pending.retain(|mac| !bluez.connected(&bt.adapter, mac));
    if pending.is_empty() {
        println!("every input device paired in macOS is connected");
        return Ok(());
    }
    let mut page_timeouts: BTreeMap<Mac, usize> = BTreeMap::new();
    let mut gave_up: Vec<Mac> = Vec::new();
    for pause in CONNECT_PAUSES {
        if pause > 0 {
            bluez.pause(Duration::from_secs(pause));
        }
        pending.retain(|mac| !bluez.connected(&bt.adapter, mac));
        if pending.is_empty() {
            break;
        }
        let mut drop_now: Vec<Mac> = Vec::new();
        for mac in &pending {
            match bluez.connect(&bt.adapter, mac) {
                Ok(()) => println!("{}: connected", format_mac(mac)),
                Err(e) => {
                    println!("{}: no answer yet ({e})", format_mac(mac));
                    if is_page_timeout(&e) {
                        let count = page_timeouts.entry(*mac).or_insert(0);
                        *count += 1;
                        if *count >= MAX_PAGE_TIMEOUTS {
                            drop_now.push(*mac);
                        }
                    }
                }
            }
        }
        for mac in &drop_now {
            if !bluez.connected(&bt.adapter, mac) {
                println!(
                    "{}: did not answer; it connects when it wakes",
                    format_mac(mac)
                );
                gave_up.push(*mac);
            }
        }
        pending.retain(|mac| !bluez.connected(&bt.adapter, mac) && !drop_now.contains(mac));
        if pending.is_empty() {
            break;
        }
    }
    for mac in &pending {
        println!(
            "{}: did not answer; it connects when it wakes",
            format_mac(mac)
        );
        gave_up.push(*mac);
    }
    if gave_up.is_empty() {
        println!("every input device paired in macOS is connected");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::fixtures::*;
    use crate::parse::{parse_ble_info, parse_bt_info};
    use std::cell::RefCell;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir()
                .join(format!("aurora-btsync-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
        fn info(&self, mac: &Mac) -> PathBuf {
            self.0.join(format_mac(&ADAPTER)).join(format_mac(mac)).join("info")
        }
        fn state(&self) -> State {
            State::load(&self.0.join("state/devices")).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct FakeBluez {
        running: bool,
        fail_connect: Vec<Mac>,
        /// Optional queued per-device connect errors (popped in order; once
        /// empty, `connect` succeeds unless also in `fail_connect`).
        fail_errors: RefCell<BTreeMap<Mac, Vec<String>>>,
        log: RefCell<Vec<String>>,
        /// Where a successful connect stores the device's SDP records, as
        /// bluetoothd does (the adapter's storage directory).
        store_records: Option<PathBuf>,
        /// Devices whose next connect fails (once each).
        fail_once: RefCell<Vec<Mac>>,
        /// The devices that connect by themselves, in order.
        arrivals: RefCell<Vec<Mac>>,
        /// Devices whose BR/EDR link is up.
        links: RefCell<Vec<Mac>>,
        /// Devices that connect by themselves at the next pause.
        wake: RefCell<Vec<Mac>>,
    }

    impl Bluez for FakeBluez {
        fn running(&self) -> bool {
            self.running
        }
        fn restart(&self, _: &Mac, wait: bool) -> Result<(), String> {
            self.log.borrow_mut().push(format!("restart wait={wait}"));
            Ok(())
        }
        fn connect(&self, _: &Mac, dev: &Mac) -> Result<(), String> {
            self.log.borrow_mut().push(format!("connect {}", format_mac(dev)));
            if let Some(err) = self
                .fail_errors
                .borrow_mut()
                .get_mut(dev)
                .and_then(|q| (!q.is_empty()).then(|| q.remove(0)))
            {
                return Err(err);
            }
            let once = {
                let mut f = self.fail_once.borrow_mut();
                let hit = f.contains(dev);
                f.retain(|d| d != dev);
                hit
            };
            if self.fail_connect.contains(dev) || once {
                return Err("org.bluez.Error.Failed: br-connection-page-timeout".into());
            }
            if let Some(dir) = &self.store_records {
                fs::create_dir_all(dir.join("cache")).unwrap();
                fs::write(
                    dir.join("cache").join(format_mac(dev)),
                    "[General]\nName=x\n\n[ServiceRecords]\n0x00010000=3601\n",
                )
                .unwrap();
            }
            self.links.borrow_mut().push(*dev);
            Ok(())
        }
        fn connected(&self, _: &Mac, dev: &Mac) -> bool {
            self.links.borrow().contains(dev)
        }
        fn pause(&self, d: Duration) {
            self.log.borrow_mut().push(format!("pause {}", d.as_secs()));
            let woke: Vec<Mac> = self.wake.borrow_mut().drain(..).collect();
            self.links.borrow_mut().extend(woke);
        }
        fn wait_adapter(&self, _: &Mac) {
            self.log.borrow_mut().push("wait adapter".into());
        }
        fn wait_connected(&self, _: &Mac, devs: &[Mac]) -> Result<Mac, String> {
            let mut arrivals = self.arrivals.borrow_mut();
            while !arrivals.is_empty() {
                let dev = arrivals.remove(0);
                if devs.contains(&dev) {
                    self.log.borrow_mut().push(format!("arrived {}", format_mac(&dev)));
                    return Ok(dev);
                }
            }
            Err("bluetoothd went away".into())
        }
    }

    const NOW: Options = Options {
        notify_bluetoothd: true,
        restart_after_exit: false,
    };

    fn headphones() -> BtDevice {
        bt_device([0xAC, 0x80, 0x0A, 0x01, 0x02, 0x03], "Headphones", key(0x50))
    }

    /// Class of device 0x0540: major class peripheral, keyboard.
    fn bt_keyboard() -> BtDevice {
        BtDevice {
            class: 0x0540,
            ..bt_device([0x20, 0x91, 0x0A, 0x04, 0x05, 0x06], "Keyboard", key(0x60))
        }
    }

    /// Class of device 0x0418: major class audio/video, headphones.
    fn bt_audio() -> BtDevice {
        BtDevice {
            class: 0x0418,
            ..bt_device([0x08, 0xFF, 0x0A, 0x07, 0x08, 0x09], "Speaker", key(0x30))
        }
    }

    fn adapter_dir(s: &Scratch) -> PathBuf {
        s.0.join(format_mac(&ADAPTER))
    }

    /// Parses synthetic NVRAM records, as main does with the real ones.
    fn nvram(bt: &[BtDevice], ble: &[BleDevice]) -> (BtInfo, Vec<BleDevice>) {
        (
            parse_bt_info(&bt_record(ADAPTER, bt)).unwrap(),
            parse_ble_info(&ble_record(ble)).unwrap(),
        )
    }

    fn run(s: &Scratch, bt: &BtInfo, ble: &[BleDevice], bluez: &FakeBluez) -> Report {
        let mut state = s.state();
        sync(&s.0, bt, ble, &mut state, bluez, &NOW).unwrap()
    }

    #[test]
    fn new_devices_get_info_files() {
        let s = Scratch::new("new");
        let (bt, ble) = nvram(&[headphones()], &[legacy_mouse(), sc_keyboard()]);
        let bluez = FakeBluez {
            running: true,
            ..Default::default()
        };
        let r = run(&s, &bt, &ble, &bluez);
        assert_eq!(r.changed.len(), 3);

        let hp = fs::read_to_string(s.info(&headphones().mac)).unwrap();
        assert!(hp.contains("[LinkKey]\nKey=5F5E5D5C5B5A59585756555453525150\n"), "{hp}");
        assert!(hp.contains("Class=0x002540\n"));
        assert!(!hp.contains("SelficeID"));

        let mouse = fs::read_to_string(s.info(&legacy_mouse().mac)).unwrap();
        assert!(mouse.contains("Appearance=0x03c2\n"));
        assert!(mouse.contains("AddressType=static\n"));
        assert!(mouse.contains(
            "[LongTermKey]\nKey=202122232425262728292A2B2C2D2E2F\nAuthenticated=0\nEncSize=16\n\
             EDiv=4660\nRand=72623859790382856\n"
        ), "{mouse}");
        // Legacy pairing: the key Linux would hand out as peripheral is not in NVRAM.
        assert!(!mouse.contains("PeripheralLongTermKey"));
        assert!(mouse.contains("[IdentityResolvingKey]\nKey=101112131415161718191A1B1C1D1E1F\n"));

        let kbd = fs::read_to_string(s.info(&sc_keyboard().mac)).unwrap();
        let sc = "Key=404142434445464748494A4B4C4D4E4F\nAuthenticated=2\nEncSize=16\nEDiv=0\nRand=0\n";
        for g in ["LongTermKey", "PeripheralLongTermKey", "SlaveLongTermKey"] {
            assert!(kbd.contains(&format!("[{g}]\n{sc}")), "{g}: {kbd}");
        }
        assert!(kbd.contains("AddressType=public\n"));

        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(s.info(&sc_keyboard().mac)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let log = bluez.log.borrow();
        assert_eq!(log[0], "restart wait=true");
        // The two LE devices; the headphones wait for resolve (no records).
        assert_eq!(log.len(), 3);
    }

    #[test]
    fn a_second_run_changes_nothing() {
        let s = Scratch::new("idem");
        let (bt, ble) = nvram(&[headphones()], &[legacy_mouse()]);
        let bluez = FakeBluez {
            running: true,
            ..Default::default()
        };
        run(&s, &bt, &ble, &bluez);
        let before = fs::read_to_string(s.info(&legacy_mouse().mac)).unwrap();
        bluez.log.borrow_mut().clear();
        let r = run(&s, &bt, &ble, &bluez);
        assert!(r.changed.is_empty());
        assert!(bluez.log.borrow().is_empty(), "no restart, no connect");
        assert_eq!(fs::read_to_string(s.info(&legacy_mouse().mac)).unwrap(), before);
    }

    /// The device is already known to BlueZ (older sync, or paired on Linux
    /// before), then macOS re-pairs it: new keys, BlueZ's fields kept.
    #[test]
    fn existing_info_gets_new_keys_and_keeps_bluez_fields() {
        let s = Scratch::new("update");
        let mouse = legacy_mouse();
        let info = s.info(&mouse.mac);
        fs::create_dir_all(info.parent().unwrap()).unwrap();
        let bluez_file = "[General]\nName=Test Mouse\nAppearance=0x03c2\nAddressType=static\n\
SupportedTechnologies=LE;\nTrusted=true\nBlocked=false\nWakeAllowed=true\n\
Services=00001800-0000-1000-8000-00805f9b34fb;00001812-0000-1000-8000-00805f9b34fb;\n\n\
[IdentityResolvingKey]\nKey=FFEEDDCCBBAA99887766554433221100\n\n\
[PeripheralLongTermKey]\nKey=00000000000000000000000000000001\nAuthenticated=2\nEncSize=16\nEDiv=0\nRand=0\n\n\
[DeviceID]\nSource=2\nVendor=1133\nProduct=45091\nVersion=17\n";
        fs::write(&info, bluez_file).unwrap();

        let (bt, ble) = nvram(&[], &[mouse.clone()]);
        let bluez = FakeBluez {
            running: true,
            ..Default::default()
        };
        let r = run(&s, &bt, &ble, &bluez);
        assert_eq!(r.changed, vec![(mouse.mac, Transport::Le, Outcome::Updated)]);

        let new = fs::read_to_string(&info).unwrap();
        assert!(new.contains("Services=00001800-0000-1000-8000-00805f9b34fb;00001812"));
        assert!(new.contains("[DeviceID]\nSource=2\nVendor=1133\nProduct=45091\nVersion=17\n"));
        assert!(new.contains("[IdentityResolvingKey]\nKey=101112131415161718191A1B1C1D1E1F\n"));
        assert!(new.contains("[LongTermKey]\nKey=202122232425262728292A2B2C2D2E2F\n"));
        assert!(!new.contains("FFEEDDCC"));
        assert!(!new.contains("PeripheralLongTermKey"), "stale key group removed: {new}");
        assert_eq!(*bluez.log.borrow(), vec![
            "restart wait=true".to_string(),
            format!("connect {}", format_mac(&mouse.mac)),
        ]);
    }

    #[test]
    fn br_edr_refresh_keeps_link_key_type() {
        let s = Scratch::new("bredr");
        let hp = headphones();
        let info = s.info(&hp.mac);
        fs::create_dir_all(info.parent().unwrap()).unwrap();
        fs::write(&info, "[General]\nName=Headphones\nServices=0000110b-0000-1000-8000-00805f9b34fb;\n\n\
[LinkKey]\nKey=00000000000000000000000000000000\nType=4\nPINLength=0\n").unwrap();
        let (bt, ble) = nvram(&[hp.clone()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let new = fs::read_to_string(&info).unwrap();
        assert!(new.contains("[LinkKey]\nKey=5F5E5D5C5B5A59585756555453525150\nType=4\nPINLength=0\n"), "{new}");
        assert!(new.contains("Services=0000110b"));
    }

    /// Pairings that exist only on Linux are never touched.
    #[test]
    fn linux_only_pairings_are_left_alone() {
        let s = Scratch::new("linuxonly");
        let other: Mac = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        let info = s.info(&other);
        fs::create_dir_all(info.parent().unwrap()).unwrap();
        let text = "[General]\nName=Linux Only\n\n[LinkKey]\nKey=0123\n";
        fs::write(&info, text).unwrap();
        let (bt, ble) = nvram(&[headphones()], &[sc_keyboard()]);
        run(&s, &bt, &ble, &FakeBluez::default());
        assert_eq!(fs::read_to_string(&info).unwrap(), text);
    }

    /// After a sync, the device is re-paired on Linux. NVRAM still holds the
    /// keys macOS had, so the Linux keys must stay.
    #[test]
    fn a_later_linux_pairing_is_not_undone() {
        let s = Scratch::new("relinux");
        let (bt, ble) = nvram(&[], &[sc_keyboard()]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let info = s.info(&sc_keyboard().mac);
        let relinux = fs::read_to_string(&info)
            .unwrap()
            .replace("404142434445464748494A4B4C4D4E4F", "99999999999999999999999999999999");
        fs::write(&info, &relinux).unwrap();
        let r = run(&s, &bt, &ble, &FakeBluez::default());
        assert!(r.changed.is_empty());
        assert_eq!(fs::read_to_string(&info).unwrap(), relinux);

        // Then macOS re-pairs it: the new NVRAM keys win again.
        let mut kbd = sc_keyboard();
        kbd.pltk.as_mut().unwrap().key = key(0x70);
        let (bt, ble) = nvram(&[], &[kbd]);
        let r = run(&s, &bt, &ble, &FakeBluez::default());
        assert_eq!(r.changed.len(), 1);
        assert!(fs::read_to_string(&info).unwrap().contains("Key=707172737475767778797A7B7C7D7E7F"));
    }

    #[test]
    fn connect_timeouts_are_logged_and_ignored() {
        let s = Scratch::new("timeout");
        let hp = headphones();
        // bluetoothd already has the headphones' records (they were used
        // on Linux before), so the sync connects them.
        let cache = s.info(&hp.mac).parent().unwrap().parent().unwrap().join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join(format_mac(&hp.mac)), "[ServiceRecords]\n0x00010000=3601\n").unwrap();
        let (bt, ble) = nvram(&[hp.clone()], &[legacy_mouse()]);
        let bluez = FakeBluez {
            running: true,
            fail_connect: vec![hp.mac],
            ..Default::default()
        };
        let r = run(&s, &bt, &ble, &bluez);
        assert_eq!(r.connect_failures, 1);
        assert_eq!(r.changed.len(), 2);
        // The mouse after the failing headphones is still connected.
        assert_eq!(bluez.log.borrow().last().unwrap(), &format!("connect {}", format_mac(&legacy_mouse().mac)));
        assert!(s.info(&legacy_mouse().mac).exists());
    }

    /// A BR/EDR device with no SDP records is not paged after a sync: a
    /// failed page would leave bluetoothd unable to read them until it
    /// restarts. `resolve` reads them once the device connects.
    #[test]
    fn devices_without_records_are_not_paged() {
        let s = Scratch::new("nopage");
        let (bt, ble) = nvram(&[headphones()], &[legacy_mouse()]);
        let bluez = FakeBluez { running: true, ..Default::default() };
        let r = run(&s, &bt, &ble, &bluez);
        assert_eq!(r.changed.len(), 2);
        let log = bluez.log.borrow();
        assert!(!log.contains(&format!("connect {}", format_mac(&headphones().mac))));
        assert!(log.contains(&format!("connect {}", format_mac(&legacy_mouse().mac))));
    }

    #[test]
    fn bluetoothd_not_running_means_no_restart() {
        let s = Scratch::new("stopped");
        let (bt, ble) = nvram(&[headphones()], &[]);
        let bluez = FakeBluez::default();
        let r = run(&s, &bt, &ble, &bluez);
        assert_eq!(r.changed.len(), 1);
        assert!(bluez.log.borrow().is_empty());
    }

    #[test]
    fn another_directory_leaves_bluetoothd_alone() {
        let s = Scratch::new("otherdir");
        let (bt, ble) = nvram(&[headphones()], &[]);
        let bluez = FakeBluez {
            running: true,
            ..Default::default()
        };
        let mut state = s.state();
        let opts = Options {
            notify_bluetoothd: false,
            restart_after_exit: false,
        };
        let r = sync(&s.0, &bt, &ble, &mut state, &bluez, &opts).unwrap();
        assert_eq!(r.changed.len(), 1);
        assert!(bluez.log.borrow().is_empty());
    }

    #[test]
    fn inside_the_unit_the_restart_is_only_queued() {
        let s = Scratch::new("unit");
        let (bt, ble) = nvram(&[headphones()], &[]);
        let bluez = FakeBluez {
            running: true,
            ..Default::default()
        };
        let mut state = s.state();
        let opts = Options {
            notify_bluetoothd: true,
            restart_after_exit: true,
        };
        sync(&s.0, &bt, &ble, &mut state, &bluez, &opts).unwrap();
        assert_eq!(*bluez.log.borrow(), vec!["restart wait=false".to_string()]);
    }

    /// bluetoothd answers the first HID connection of a device it has not
    /// registered as an input device with a virtual cable unplug, and the
    /// device then drops its pairing (with macOS too, which uses the same
    /// controller address). So a BR/EDR input device gets the HID service.
    #[test]
    fn br_edr_input_devices_get_the_hid_service() {
        let s = Scratch::new("hid");
        let (bt, ble) = nvram(&[bt_keyboard(), bt_audio()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let kbd = fs::read_to_string(s.info(&bt_keyboard().mac)).unwrap();
        assert!(kbd.contains("Services=00001124-0000-1000-8000-00805f9b34fb;\n"), "{kbd}");
        let audio = fs::read_to_string(s.info(&bt_audio().mac)).unwrap();
        assert!(!audio.contains("Services="), "{audio}");
    }

    /// A keyboard synced before the HID service was written: its keys are
    /// unchanged in NVRAM, but the file still gets the service, and the key
    /// in the file (here one from a later Linux pairing) is kept.
    #[test]
    fn an_earlier_import_gets_the_hid_service() {
        let s = Scratch::new("hidlate");
        let kb = bt_keyboard();
        let (bt, ble) = nvram(&[kb.clone()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let info = s.info(&kb.mac);
        let old = fs::read_to_string(&info)
            .unwrap()
            .replace("Services=00001124-0000-1000-8000-00805f9b34fb;\n", "")
            .replace(&link_key_hex(&kb.link_key), "99999999999999999999999999999999");
        fs::write(&info, &old).unwrap();

        let bluez = FakeBluez {
            running: true,
            ..Default::default()
        };
        let r = run(&s, &bt, &ble, &bluez);
        assert_eq!(r.changed, vec![(kb.mac, Transport::BrEdr, Outcome::Updated)]);
        let new = fs::read_to_string(&info).unwrap();
        assert!(new.contains("Services=00001124-0000-1000-8000-00805f9b34fb;\n"), "{new}");
        assert!(new.contains("Key=99999999999999999999999999999999\n"), "{new}");

        // And then nothing more to do.
        let r = run(&s, &bt, &ble, &bluez);
        assert!(r.changed.is_empty());
    }

    /// A list of services bluetoothd wrote after reading the records is kept.
    #[test]
    fn services_bluez_wrote_are_kept() {
        let s = Scratch::new("hidkeep");
        let kb = bt_keyboard();
        let info = s.info(&kb.mac);
        fs::create_dir_all(info.parent().unwrap()).unwrap();
        let services = "Services=00001124-0000-1000-8000-00805f9b34fb;00001200-0000-1000-8000-00805f9b34fb;\n";
        fs::write(&info, format!("[General]\nName=Keyboard\n{services}\n[LinkKey]\nKey=00\nType=4\n")).unwrap();
        let (bt, ble) = nvram(&[kb], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let new = fs::read_to_string(&info).unwrap();
        assert_eq!(new.matches("Services=").count(), 1);
        assert!(new.contains(services), "{new}");
    }

    #[test]
    fn unresolved_lists_known_br_edr_devices_without_records() {
        let s = Scratch::new("unresolved");
        let (bt, ble) = nvram(&[bt_keyboard(), bt_audio(), headphones()], &[sc_keyboard()]);
        run(&s, &bt, &ble, &FakeBluez::default());
        // Not known to BlueZ: nothing to read records for.
        fs::remove_dir_all(s.info(&headphones().mac).parent().unwrap()).unwrap();
        // bluetoothd read the speaker's records earlier.
        let cache = adapter_dir(&s).join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join(format_mac(&bt_audio().mac)), "[ServiceRecords]\n0x00010000=36\n").unwrap();
        // A cache file with only the name, as bluetoothd writes it when the
        // device connects, does not count.
        fs::write(cache.join(format_mac(&bt_keyboard().mac)), "[General]\nName=Keyboard\n").unwrap();
        assert_eq!(unresolved(&s.0, &bt), vec![bt_keyboard().mac]);
    }

    #[test]
    fn resolve_with_nothing_missing_does_nothing() {
        let s = Scratch::new("resolvenone");
        let (bt, _) = nvram(&[], &[]);
        let bluez = FakeBluez::default();
        resolve(&s.0, &bt, &bluez).unwrap();
        assert!(bluez.log.borrow().is_empty());
    }

    /// Nothing is paged: each device's records are read when it connects.
    #[test]
    fn resolve_reads_records_when_the_device_connects() {
        let s = Scratch::new("resolve");
        let (kb, sp) = (bt_keyboard().mac, bt_audio().mac);
        let (bt, ble) = nvram(&[bt_keyboard(), bt_audio()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let bluez = FakeBluez {
            store_records: Some(adapter_dir(&s)),
            arrivals: RefCell::new(vec![sp, kb]),
            ..Default::default()
        };
        resolve(&s.0, &bt, &bluez).unwrap();
        assert!(unresolved(&s.0, &bt).is_empty());
        let (kb, sp) = (format_mac(&kb), format_mac(&sp));
        assert_eq!(*bluez.log.borrow(), vec![
            "wait adapter".to_string(),
            format!("arrived {sp}"),
            format!("connect {sp}"),
            format!("arrived {kb}"),
            format!("connect {kb}"),
        ]);

        // Every device has its records now: the next boot does nothing.
        let bluez = FakeBluez::default();
        resolve(&s.0, &bt, &bluez).unwrap();
        assert!(bluez.log.borrow().is_empty());
    }

    /// bluetoothd does not read the records again after a failed read, so
    /// it is restarted and the device is asked again when it reconnects.
    #[test]
    fn a_failed_read_restarts_bluetoothd() {
        let s = Scratch::new("resolvefail");
        let kb = bt_keyboard().mac;
        let (bt, ble) = nvram(&[bt_keyboard()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let bluez = FakeBluez {
            store_records: Some(adapter_dir(&s)),
            fail_once: RefCell::new(vec![kb]),
            arrivals: RefCell::new(vec![kb, kb]),
            ..Default::default()
        };
        resolve(&s.0, &bt, &bluez).unwrap();
        let k = format_mac(&kb);
        assert_eq!(*bluez.log.borrow(), vec![
            "wait adapter".to_string(),
            format!("arrived {k}"),
            format!("connect {k}"),
            "restart wait=true".to_string(),
            format!("arrived {k}"),
            format!("connect {k}"),
        ]);
    }

    #[test]
    fn resolve_gives_up_after_repeated_failures() {
        let s = Scratch::new("resolvegiveup");
        let kb = bt_keyboard().mac;
        let (bt, ble) = nvram(&[bt_keyboard()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let bluez = FakeBluez {
            fail_connect: vec![kb],
            arrivals: RefCell::new(vec![kb; 5]),
            ..Default::default()
        };
        let e = resolve(&s.0, &bt, &bluez).unwrap_err();
        assert!(e.contains("could not read its services"), "{e}");
        let restarts = bluez.log.borrow().iter().filter(|l| l.starts_with("restart")).count();
        assert_eq!(restarts, MAX_RESTARTS);
    }

    /// A device that never connects is never paged and keeps resolve
    /// waiting; it only ends when bluetoothd does (here: the fake has no
    /// more arrivals).
    #[test]
    fn resolve_keeps_waiting_for_a_device_that_stays_off() {
        let s = Scratch::new("resolveoff");
        let kb = bt_keyboard().mac;
        let (bt, ble) = nvram(&[bt_keyboard()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let bluez = FakeBluez::default();
        assert!(resolve(&s.0, &bt, &bluez).is_err());
        assert_eq!(*bluez.log.borrow(), vec!["wait adapter".to_string()]);
        assert_eq!(unresolved(&s.0, &bt), vec![kb]);
    }

    fn store_records(s: &Scratch, mac: &Mac) {
        let dir = adapter_dir(s).join("cache");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format_mac(mac)), "[ServiceRecords]\n0x00010000=3601\n").unwrap();
    }

    /// Class of device 0x0580: major class peripheral, pointing device.
    fn bt_mouse() -> BtDevice {
        BtDevice {
            class: 0x0580,
            ..bt_device([0xA0, 0x78, 0x0A, 0x0A, 0x0B, 0x0C], "Mouse", key(0x70))
        }
    }

    /// Only input devices whose records bluetoothd has are paged: the
    /// speaker is no input device, the mouse still waits for `resolve`.
    #[test]
    fn connect_pages_only_input_devices_with_records() {
        let s = Scratch::new("connectwho");
        let (kb, sp, ms) = (bt_keyboard().mac, bt_audio().mac, bt_mouse().mac);
        let (bt, ble) = nvram(&[bt_keyboard(), bt_audio(), bt_mouse()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        store_records(&s, &kb);
        store_records(&s, &sp);
        assert_eq!(hid_ready(&s.0, &bt), vec![kb]);
        let bluez = FakeBluez::default();
        connect(&s.0, &bt, &bluez).unwrap();
        assert_eq!(*bluez.log.borrow(), vec![
            "wait adapter".to_string(),
            "pause 2".to_string(),
            format!("connect {}", format_mac(&kb)),
        ]);
        assert!(!bluez.connected(&ADAPTER, &ms));
    }

    #[test]
    fn connect_with_no_input_devices_does_nothing() {
        let s = Scratch::new("connectnone");
        let (bt, ble) = nvram(&[bt_audio()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        let bluez = FakeBluez::default();
        connect(&s.0, &bt, &bluez).unwrap();
        assert!(bluez.log.borrow().is_empty());
    }

    /// A device that is already connected returns immediately without pausing or paging.
    #[test]
    fn connect_skips_pause_when_already_connected() {
        let s = Scratch::new("connectalready");
        let kb = bt_keyboard().mac;
        let (bt, ble) = nvram(&[bt_keyboard()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        store_records(&s, &kb);
        let bluez = FakeBluez {
            links: RefCell::new(vec![kb]),
            ..Default::default()
        };
        connect(&s.0, &bt, &bluez).unwrap();
        assert_eq!(*bluez.log.borrow(), vec!["wait adapter".to_string()]);
    }

    /// A device that completes its own inbound reconnect during the initial
    /// settle pause (e.g. a Bluetooth HID keyboard waking from suspend) is
    /// never paged with a colliding outbound Connect().
    #[test]
    fn connect_stops_when_the_device_connects_itself() {
        let s = Scratch::new("connectself");
        let kb = bt_keyboard().mac;
        let (bt, ble) = nvram(&[bt_keyboard()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        store_records(&s, &kb);
        let bluez = FakeBluez {
            fail_connect: vec![kb],
            wake: RefCell::new(vec![kb]),
            ..Default::default()
        };
        connect(&s.0, &bt, &bluez).unwrap();
        assert_eq!(*bluez.log.borrow(), vec![
            "wait adapter".to_string(),
            "pause 2".to_string(),
        ]);
    }

    /// An off device returning `br-connection-page-timeout` stops being paged
    /// after two full page windows (~10 s of active paging) so it does not
    /// starve concurrent BLE peripherals (such as a BLE mouse) for ~100 s.
    #[test]
    fn connect_gives_up_on_a_device_that_stays_off() {
        let s = Scratch::new("connectoff");
        let kb = bt_keyboard().mac;
        let (bt, ble) = nvram(&[bt_keyboard()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        store_records(&s, &kb);
        let bluez = FakeBluez {
            fail_connect: vec![kb],
            ..Default::default()
        };
        connect(&s.0, &bt, &bluez).unwrap();
        let log = bluez.log.borrow();
        assert_eq!(log.iter().filter(|l| l.starts_with("connect ")).count(), 2);
        let paused: u64 = log
            .iter()
            .filter_map(|l| l.strip_prefix("pause ")?.parse::<u64>().ok())
            .sum();
        assert_eq!(paused, 4);
    }

    /// Transient local errors (like `br-connection-create-socket`) do not
    /// count against the page-timeout cap and still retry across all rounds.
    #[test]
    fn connect_retries_transient_errors_across_full_schedule() {
        let s = Scratch::new("connecttransient");
        let kb = bt_keyboard().mac;
        let (bt, ble) = nvram(&[bt_keyboard()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        store_records(&s, &kb);
        let bluez = FakeBluez {
            fail_errors: RefCell::new(BTreeMap::from([(
                kb,
                vec!["org.bluez.Error.Failed: br-connection-create-socket".into(); 7],
            )])),
            ..Default::default()
        };
        connect(&s.0, &bt, &bluez).unwrap();
        let log = bluez.log.borrow();
        assert_eq!(log.iter().filter(|l| l.starts_with("connect ")).count(), 7);
        let paused: u64 = log
            .iter()
            .filter_map(|l| l.strip_prefix("pause ")?.parse::<u64>().ok())
            .sum();
        assert_eq!(paused, 61);
    }

    /// A sleeping input device that misses the first page window still
    /// connects on the second page attempt.
    #[test]
    fn connect_succeeds_after_single_page_timeout() {
        let s = Scratch::new("connectsecondpage");
        let kb = bt_keyboard().mac;
        let (bt, ble) = nvram(&[bt_keyboard()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        store_records(&s, &kb);
        let bluez = FakeBluez {
            fail_once: RefCell::new(vec![kb]),
            ..Default::default()
        };
        connect(&s.0, &bt, &bluez).unwrap();
        assert!(bluez.connected(&ADAPTER, &kb));
        assert_eq!(
            *bluez.log.borrow(),
            vec![
                "wait adapter".to_string(),
                "pause 2".to_string(),
                format!("connect {}", format_mac(&kb)),
                "pause 2".to_string(),
                format!("connect {}", format_mac(&kb)),
            ]
        );
    }

    /// Dropping an off device after two page timeouts does not prevent another
    /// device hitting transient errors from connecting on a later round.
    #[test]
    fn connect_drops_timed_out_device_while_continuing_for_other_device() {
        let s = Scratch::new("connectmixed");
        let (kb, ms) = (bt_keyboard().mac, bt_mouse().mac);
        let (bt, ble) = nvram(&[bt_keyboard(), bt_mouse()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());
        store_records(&s, &kb);
        store_records(&s, &ms);
        let bluez = FakeBluez {
            fail_connect: vec![ms],
            fail_errors: RefCell::new(BTreeMap::from([(
                kb,
                vec![
                    "org.bluez.Error.Failed: br-connection-create-socket".into(),
                    "org.bluez.Error.Failed: br-connection-create-socket".into(),
                ],
            )])),
            ..Default::default()
        };
        connect(&s.0, &bt, &bluez).unwrap();
        assert!(bluez.connected(&ADAPTER, &kb));
        assert!(!bluez.connected(&ADAPTER, &ms));
        let log = bluez.log.borrow();
        let ms_connects = log
            .iter()
            .filter(|l| **l == format!("connect {}", format_mac(&ms)))
            .count();
        let kb_connects = log
            .iter()
            .filter(|l| **l == format!("connect {}", format_mac(&kb)))
            .count();
        assert_eq!(ms_connects, 2, "off mouse paged more than twice: {log:?}");
        assert_eq!(kb_connects, 3, "keyboard did not retry to round 3: {log:?}");
    }

    /// Reproduces aurora-silicon/linux#8806: phones (e.g. Android exposing
    /// BluetoothHidDevice + HFP AG), headsets/earbuds with HID media buttons,
    /// and gamepads must not be treated as auto-connectable desktop input
    /// devices even when BlueZ cached their SDP records with HID (0x1124).
    /// Real keyboards, mice, and trackpads still pass.
    #[test]
    fn hid_ready_skips_non_input_devices_that_advertise_hid() {
        let s = Scratch::new("noninputhid");
        // Phone (Major 0x02) exposing HID (0x1124) + HFP-AG (0x111f) + A2DP Source (0x110a).
        let phone = BtDevice {
            class: 0x020c,
            ..bt_device(
                [0x02, 0x11, 0x22, 0x33, 0x44, 0x01],
                "Test Phone",
                key(0x11),
            )
        };
        // Headset (Major 0x04) exposing HID (0x1124) + HFP (0x111e) + A2DP Sink (0x110b).
        let headset = BtDevice {
            class: 0x0404,
            ..bt_device(
                [0x02, 0x11, 0x22, 0x33, 0x44, 0x02],
                "Test Headset",
                key(0x22),
            )
        };
        // Audio/telephony device with a spoofed Peripheral class (0x0500) + HFP-AG (0x111f).
        let spoofed = BtDevice {
            class: 0x0500,
            ..bt_device(
                [0x02, 0x11, 0x22, 0x33, 0x44, 0x03],
                "Odd Headset",
                key(0x33),
            )
        };
        // Gamepad (Major 0x05, Minor 0x08).
        let gamepad = BtDevice {
            class: 0x0508,
            ..bt_device([0x10, 0x20, 0x30, 0x40, 0x50, 0x60], "Gamepad", key(0x44))
        };
        // Negative controls: real Magic Keyboard (0x0540), Magic Trackpad (0x0594),
        // Magic Mouse (0x0580), and a keyboard whose info lacks Class= (falls back to NVRAM).
        let kb = bt_keyboard();
        let trackpad = BtDevice {
            class: 0x0594,
            ..bt_device(
                [0xA0, 0x78, 0x0A, 0x01, 0x02, 0x03],
                "Magic Trackpad",
                key(0x55),
            )
        };
        let mouse = bt_mouse();
        let kb_noclass = BtDevice {
            class: 0x0540,
            ..bt_device(
                [0x20, 0x91, 0x0A, 0x07, 0x08, 0x09],
                "Fallback Keyboard",
                key(0x66),
            )
        };

        let all = [
            phone.clone(),
            headset.clone(),
            spoofed.clone(),
            gamepad.clone(),
            kb.clone(),
            trackpad.clone(),
            mouse.clone(),
            kb_noclass.clone(),
        ];
        let (bt, ble) = nvram(&all, &[]);
        run(&s, &bt, &ble, &FakeBluez::default());

        // Simulate BlueZ having resolved SDP records and written full Services / 24-bit Class.
        let write_info = |mac: &Mac, body: &str| {
            fs::write(s.info(mac), body).unwrap();
            store_records(&s, mac);
        };
        write_info(
            &phone.mac,
            "[General]\nName=Test Phone\nClass=0x5a020c\nSupportedTechnologies=BR/EDR;\n\
             Services=0000110a-0000-1000-8000-00805f9b34fb;0000111f-0000-1000-8000-00805f9b34fb;\
             00001124-0000-1000-8000-00805f9b34fb;00001200-0000-1000-8000-00805f9b34fb;\n\n\
             [LinkKey]\nKey=00\n",
        );
        write_info(
            &headset.mac,
            "[General]\nName=Test Headset\nClass=0x240404\nSupportedTechnologies=BR/EDR;\n\
             Services=0000110b-0000-1000-8000-00805f9b34fb;0000111e-0000-1000-8000-00805f9b34fb;\
             00001124-0000-1000-8000-00805f9b34fb;\n\n[LinkKey]\nKey=00\n",
        );
        write_info(
            &spoofed.mac,
            "[General]\nName=Odd Headset\nClass=0x000500\nSupportedTechnologies=BR/EDR;\n\
             Services=0000111f-0000-1000-8000-00805f9b34fb;00001124-0000-1000-8000-00805f9b34fb;\n\n\
             [LinkKey]\nKey=00\n",
        );
        store_records(&s, &gamepad.mac);
        store_records(&s, &kb.mac);
        store_records(&s, &trackpad.mac);
        store_records(&s, &mouse.mac);
        write_info(
            &kb_noclass.mac,
            "[General]\nName=Fallback Keyboard\nSupportedTechnologies=BR/EDR;\n\
             Services=00001124-0000-1000-8000-00805f9b34fb;00001200-0000-1000-8000-00805f9b34fb;\n\n\
             [LinkKey]\nKey=00\n",
        );

        assert_eq!(
            hid_ready(&s.0, &bt),
            vec![kb.mac, trackpad.mac, mouse.mac, kb_noclass.mac]
        );

        // When only non-input devices are present, connect() does nothing at all.
        let (bt_only_non_input, _) = nvram(&[phone, headset, spoofed, gamepad], &[]);
        let bluez = FakeBluez::default();
        connect(&s.0, &bt_only_non_input, &bluez).unwrap();
        assert!(bluez.log.borrow().is_empty());
    }

    /// When NVRAM has class 0, BlueZ's discovered `Class=` in `info` decides.
    #[test]
    fn hid_ready_uses_bluez_class_when_nvram_class_is_zero() {
        let s = Scratch::new("zeronvramclass");
        let phone = BtDevice {
            class: 0,
            ..bt_device([0x02, 0x11, 0x22, 0x00, 0x00, 0x01], "Phone", key(0x71))
        };
        let kb = BtDevice {
            class: 0,
            ..bt_device([0x20, 0x91, 0x0A, 0x00, 0x00, 0x02], "Keyboard", key(0x72))
        };
        let (bt, ble) = nvram(&[phone.clone(), kb.clone()], &[]);
        run(&s, &bt, &ble, &FakeBluez::default());

        fs::write(
            s.info(&phone.mac),
            "[General]\nName=Phone\nClass=0x5a020c\n\
             Services=00001124-0000-1000-8000-00805f9b34fb;\n\n[LinkKey]\nKey=00\n",
        )
        .unwrap();
        fs::write(
            s.info(&kb.mac),
            "[General]\nName=Keyboard\nClass=0x002540\n\
             Services=00001124-0000-1000-8000-00805f9b34fb;\n\n[LinkKey]\nKey=00\n",
        )
        .unwrap();
        store_records(&s, &phone.mac);
        store_records(&s, &kb.mac);

        assert_eq!(hid_ready(&s.0, &bt), vec![kb.mac]);
    }

    #[test]
    fn write_atomic_cleans_up_temp_file_on_rename_error() {
        let s = Scratch::new("atomicfail");
        // Renaming a file onto an existing directory fails with EISDIR.
        let target = s.0.join("info");
        fs::create_dir(&target).unwrap();
        assert!(write_atomic(&target, "[LinkKey]\nKey=SECRET\n").is_err());
        assert!(!target.with_extension("aurora-btsync.tmp").exists());
    }
}
