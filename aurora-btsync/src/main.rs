// SPDX-License-Identifier: MIT
//! aurora-btsync: use the Bluetooth pairings macOS made on Linux too.

use std::{
    io::{self, stdout, Write},
    path::Path,
    process::ExitCode,
};

use apple_nvram::{nvram_parse, VarType};

mod adapter;
mod dbus;
mod keyfile;
mod parse;
mod sync;

use parse::{parse_ble_info, parse_bt_info, BleDevice, BtInfo, Mac};
use sync::format_mac;

const BT_VAR: &str = "BluetoothUHEDevices";
const BLE_VAR: &str = "BluetoothInfo";
const BLUEZ_DIR: &str = "/var/lib/bluetooth";

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("aurora-btsync: {e}");
            ExitCode::FAILURE
        }
    }
}

fn parse_nvram_pairings(
    bt_raw: Option<&[u8]>,
    ble_raw: Option<&[u8]>,
) -> Result<(Option<BtInfo>, Vec<BleDevice>), String> {
    let bt = bt_raw
        .map(|raw| parse_bt_info(raw).map_err(|e| format!("{BT_VAR}: {e}")))
        .transpose()?;
    let ble = ble_raw
        .map(|raw| parse_ble_info(raw).map_err(|e| format!("{BLE_VAR}: {e}")))
        .transpose()?
        .unwrap_or_default();
    Ok((bt, ble))
}

fn run_dump(bt_raw: Option<&[u8]>, out: &mut impl Write) -> Result<(), String> {
    let Some(raw) = bt_raw else {
        return Err(format!("{BT_VAR}: not found in NVRAM"));
    };
    out.write_all(raw).map_err(|e| e.to_string())
}

fn run_list(bt: Option<&BtInfo>, ble: &[BleDevice], out: &mut impl Write) -> io::Result<()> {
    let bt_devices = bt.map_or(&[][..], |b| b.devices.as_slice());
    if bt_devices.is_empty() && ble.is_empty() {
        writeln!(out, "no Bluetooth pairings in NVRAM")?;
        return Ok(());
    }
    for d in bt_devices {
        writeln!(
            out,
            "ID {:04x}:{:04x} {} ({}) BR/EDR",
            d.vendor_id,
            d.product_id,
            d.name,
            format_mac(&d.mac)
        )?;
    }
    for d in ble {
        writeln!(
            out,
            "ID {:04x}:{:04x} {} ({}) LE",
            d.vendor_id,
            d.product_id,
            d.name,
            format_mac(&d.mac)
        )?;
    }
    Ok(())
}

fn run_sync(
    config: &Path,
    state_path: &Path,
    bt: Option<&BtInfo>,
    ble: &[BleDevice],
    bluez: &dyn sync::Bluez,
    opts: &sync::Options,
    resolve_adapter: impl FnOnce(Option<Mac>) -> Result<Mac, String>,
) -> Result<Option<sync::Report>, String> {
    if bt.is_none_or(|b| b.devices.is_empty()) && ble.is_empty() {
        println!("no Bluetooth pairings in NVRAM");
        return Ok(None);
    }
    if !config.is_dir() {
        return Err(format!(
            "{}: BlueZ storage directory not found",
            config.display()
        ));
    }
    let mut state = sync::State::load(state_path)
        .map_err(|e| format!("{}: {e}", state_path.display()))?;
    let effective_bt = match bt {
        Some(info) if adapter::is_valid_mac(&info.adapter) => info.clone(),
        other => BtInfo {
            adapter: resolve_adapter(other.map(|b| b.adapter))?,
            devices: other.map(|b| b.devices.clone()).unwrap_or_default(),
        },
    };
    sync::sync(config, &effective_bt, ble, &mut state, bluez, opts).map(Some)
}

fn run_resolve(config: &Path, bt: Option<&BtInfo>, bluez: &dyn sync::Bluez) -> Result<(), String> {
    let Some(bt) = bt else {
        return Ok(());
    };
    sync::resolve(config, bt, bluez)
}

fn run_connect(config: &Path, bt: Option<&BtInfo>, bluez: &dyn sync::Bluez) -> Result<(), String> {
    let Some(bt) = bt else {
        return Ok(());
    };
    sync::connect(config, bt, bluez)
}

fn real_main() -> Result<(), String> {
    let matches = clap::command!()
        .arg(
            clap::arg!(-d --device [DEVICE] "Path to the nvram device.")
                .default_value("/dev/mtd/by-name/nvram"),
        )
        .subcommand(clap::Command::new("list").about("List the Bluetooth devices paired in macOS"))
        .subcommand(
            clap::Command::new("sync")
                .about("Add or refresh the macOS pairings in BlueZ's storage")
                .arg(
                    clap::arg!(-c --config [CONFIG] "BlueZ storage directory.")
                        .default_value(BLUEZ_DIR),
                )
                .arg(
                    clap::arg!(-s --state [STATE] "Where to record the keys last synced.")
                        .default_value("/var/lib/aurora-btsync/devices"),
                ),
        )
        .subcommand(
            clap::Command::new("resolve")
                .about("Have bluetoothd read the services of the BR/EDR devices from macOS")
                .arg(
                    clap::arg!(-c --config [CONFIG] "BlueZ storage directory.")
                        .default_value(BLUEZ_DIR),
                ),
        )
        .subcommand(
            clap::Command::new("connect")
                .about("Connect the keyboards, mice and trackpads paired in macOS")
                .arg(
                    clap::arg!(-c --config [CONFIG] "BlueZ storage directory.")
                        .default_value(BLUEZ_DIR),
                ),
        )
        .subcommand(clap::Command::new("dump").about("Dump the raw BR/EDR device record"))
        .get_matches();

    let device = matches.get_one::<String>("device").unwrap();
    let data =
        apple_nvram::read_active_image_path(Path::new(device)).map_err(|e| format!("{device}: {e}"))?;
    let mut nv = nvram_parse(&data).map_err(|e| format!("{device}: {e:?}"))?;
    let active = nv.active_part_mut();
    let bt_raw = active
        .get_variable(BT_VAR.as_bytes(), VarType::System)
        .map(|v| v.value());
    let ble_raw = active
        .get_variable(BLE_VAR.as_bytes(), VarType::System)
        .map(|v| v.value());

    if let Some(("dump", _)) = matches.subcommand() {
        return run_dump(bt_raw.as_deref(), &mut stdout());
    }

    let (bt, ble) = parse_nvram_pairings(bt_raw.as_deref(), ble_raw.as_deref())?;

    match matches.subcommand() {
        Some(("sync", args)) => {
            let config = Path::new(args.get_one::<String>("config").unwrap());
            let state_path = Path::new(args.get_one::<String>("state").unwrap());
            let bus = dbus::SystemBus::new();
            let env = adapter::Env::system();
            let opts = sync::Options {
                notify_bluetoothd: config == Path::new(BLUEZ_DIR),
                restart_after_exit: std::env::var_os("AURORA_BTSYNC_UNIT").is_some(),
            };
            run_sync(
                config,
                state_path,
                bt.as_ref(),
                &ble,
                &bus,
                &opts,
                |bt_mac| adapter::resolve_adapter(bt_mac, || bus.adapters(), &env, config),
            )?;
            Ok(())
        }
        Some(("resolve", args)) => {
            let config = Path::new(args.get_one::<String>("config").unwrap());
            run_resolve(config, bt.as_ref(), &dbus::SystemBus::new())
        }
        Some(("connect", args)) => {
            let config = Path::new(args.get_one::<String>("config").unwrap());
            run_connect(config, bt.as_ref(), &dbus::SystemBus::new())
        }
        _ => run_list(bt.as_ref(), &ble, &mut stdout()).map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::fixtures::*;
    use std::{cell::RefCell, fs, path::PathBuf, time::Duration};

    struct Scratch {
        root: PathBuf,
        config: PathBuf,
        state: PathBuf,
        sysfs: PathBuf,
        dt: PathBuf,
    }

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let root = std::env::temp_dir()
                .join(format!("aurora-btsync-main-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let config = root.join("bluetooth");
            let state = root.join("state/devices");
            let sysfs = root.join("sysfs");
            let dt = root.join("dt");
            fs::create_dir_all(&config).unwrap();
            fs::create_dir_all(&sysfs).unwrap();
            fs::create_dir_all(&dt).unwrap();
            Scratch {
                root,
                config,
                state,
                sysfs,
                dt,
            }
        }

        fn env(&self) -> adapter::Env<'_> {
            adapter::Env {
                sysfs_bluetooth: &self.sysfs,
                devicetree_base: &self.dt,
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[derive(Default)]
    struct StubBluez {
        running: bool,
        log: RefCell<Vec<String>>,
    }

    impl sync::Bluez for StubBluez {
        fn running(&self) -> bool {
            self.running
        }
        fn restart(&self, adapter: &Mac, wait: bool) -> Result<(), String> {
            self.log
                .borrow_mut()
                .push(format!("restart {} wait={wait}", format_mac(adapter)));
            Ok(())
        }
        fn connect(&self, adapter: &Mac, dev: &Mac) -> Result<(), String> {
            self.log.borrow_mut().push(format!(
                "connect {} {}",
                format_mac(adapter),
                format_mac(dev)
            ));
            Ok(())
        }
        fn wait_adapter(&self, adapter: &Mac) {
            self.log
                .borrow_mut()
                .push(format!("wait_adapter {}", format_mac(adapter)));
        }
        fn wait_connected(&self, _: &Mac, _: &[Mac]) -> Result<Mac, String> {
            Err("unexpected wait_connected".into())
        }
        fn connected(&self, _: &Mac, _: &Mac) -> bool {
            false
        }
        fn pause(&self, _: Duration) {}
    }

    const NOW: sync::Options = sync::Options {
        notify_bluetoothd: true,
        restart_after_exit: false,
    };

    #[test]
    fn ble_only_list_prints_le_devices() {
        let ble_raw = ble_record(&[legacy_mouse(), sc_keyboard()]);
        let (bt, ble) = parse_nvram_pairings(None, Some(&ble_raw)).unwrap();
        assert!(bt.is_none());
        assert_eq!(ble.len(), 2);

        let mut out = Vec::new();
        run_list(bt.as_ref(), &ble, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("no Bluetooth pairings in NVRAM"), "{text}");
        assert_eq!(
            text,
            "ID 046d:b023 Test Mouse (C1:11:22:33:44:55) LE\n\
             ID 004c:029c Test Keyboard (00:66:77:88:99:AA) LE\n"
        );
    }

    #[test]
    fn list_reports_no_pairings_when_both_absent_or_empty() {
        // Both variables absent from NVRAM.
        let (bt, ble) = parse_nvram_pairings(None, None).unwrap();
        let mut out = Vec::new();
        run_list(bt.as_ref(), &ble, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "no Bluetooth pairings in NVRAM\n"
        );

        // Both variables present, both empty.
        let bt_raw = bt_record(ADAPTER, &[]);
        let ble_raw = ble_record(&[]);
        let (bt, ble) = parse_nvram_pairings(Some(&bt_raw), Some(&ble_raw)).unwrap();
        let mut out = Vec::new();
        run_list(bt.as_ref(), &ble, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "no Bluetooth pairings in NVRAM\n"
        );

        // BluetoothUHEDevices absent, BluetoothInfo contains only empty separator.
        let (bt, ble) = parse_nvram_pairings(None, Some(&ble_raw)).unwrap();
        let mut out = Vec::new();
        run_list(bt.as_ref(), &ble, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "no Bluetooth pairings in NVRAM\n"
        );
    }

    #[test]
    fn ble_only_sync_via_dbus_writes_info_and_connects() {
        let s = Scratch::new("ble_sync_dbus");
        let ble_raw = ble_record(&[legacy_mouse(), sc_keyboard()]);
        let (bt, ble) = parse_nvram_pairings(None, Some(&ble_raw)).unwrap();
        let bluez = StubBluez {
            running: true,
            ..Default::default()
        };
        let env = s.env();
        let adapter_mac: Mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];

        let report = run_sync(
            &s.config,
            &s.state,
            bt.as_ref(),
            &ble,
            &bluez,
            &NOW,
            |bt_mac| adapter::resolve_adapter(bt_mac, || Ok(vec![adapter_mac]), &env, &s.config),
        )
        .unwrap()
        .unwrap();

        assert_eq!(report.changed.len(), 2);
        let mouse_info = s
            .config
            .join("00:11:22:33:44:55")
            .join("C1:11:22:33:44:55")
            .join("info");
        let text = fs::read_to_string(&mouse_info).unwrap();
        assert!(text.contains("Name=Test Mouse\n"), "{text}");
        assert!(text.contains("[LongTermKey]\nKey=202122232425262728292A2B2C2D2E2F\n"), "{text}");
        assert_eq!(
            *bluez.log.borrow(),
            vec![
                "restart 00:11:22:33:44:55 wait=true".to_string(),
                "connect 00:11:22:33:44:55 C1:11:22:33:44:55".to_string(),
                "connect 00:11:22:33:44:55 00:66:77:88:99:AA".to_string(),
            ]
        );
    }

    #[test]
    fn ble_only_sync_via_dt_local_bd_address_reverses_byte_order() {
        let s = Scratch::new("ble_sync_dt");
        let aliases = s.dt.join("aliases");
        fs::create_dir_all(&aliases).unwrap();
        fs::write(
            aliases.join("bluetooth0"),
            b"/pcie@1cb0000000/pci@0,0/bluetooth@0,1\0",
        )
        .unwrap();
        let node = s.dt.join("pcie@1cb0000000/pci@0,0/bluetooth@0,1");
        fs::create_dir_all(&node).unwrap();
        // LSB-first bytes for 12:34:56:78:9A:BC.
        fs::write(
            node.join("local-bd-address"),
            [0xBC, 0x9A, 0x78, 0x56, 0x34, 0x12],
        )
        .unwrap();

        let ble_raw = ble_record(&[sc_keyboard()]);
        let (bt, ble) = parse_nvram_pairings(None, Some(&ble_raw)).unwrap();
        let bluez = StubBluez::default();
        let env = s.env();

        let report = run_sync(
            &s.config,
            &s.state,
            bt.as_ref(),
            &ble,
            &bluez,
            &NOW,
            |bt_mac| {
                adapter::resolve_adapter(
                    bt_mac,
                    || Err("no system bus connection".into()),
                    &env,
                    &s.config,
                )
            },
        )
        .unwrap()
        .unwrap();

        assert_eq!(report.changed.len(), 1);
        let kbd_info = s
            .config
            .join("12:34:56:78:9A:BC")
            .join("00:66:77:88:99:AA")
            .join("info");
        assert!(kbd_info.is_file(), "expected {}", kbd_info.display());
    }

    #[test]
    fn ble_only_sync_via_single_config_dir_succeeds() {
        let s = Scratch::new("ble_sync_config");
        fs::create_dir_all(s.config.join("AA:BB:CC:DD:EE:FF")).unwrap();

        let ble_raw = ble_record(&[legacy_mouse()]);
        let (bt, ble) = parse_nvram_pairings(None, Some(&ble_raw)).unwrap();
        let bluez = StubBluez::default();
        let env = s.env();

        let report = run_sync(
            &s.config,
            &s.state,
            bt.as_ref(),
            &ble,
            &bluez,
            &NOW,
            |bt_mac| adapter::resolve_adapter(bt_mac, || Ok(vec![]), &env, &s.config),
        )
        .unwrap()
        .unwrap();

        assert_eq!(report.changed.len(), 1);
        assert!(s
            .config
            .join("AA:BB:CC:DD:EE:FF")
            .join("C1:11:22:33:44:55")
            .join("info")
            .is_file());
    }

    #[test]
    fn ble_only_sync_errors_on_ambiguous_adapters() {
        let s = Scratch::new("ble_sync_ambig");
        let ble_raw = ble_record(&[legacy_mouse()]);
        let (bt, ble) = parse_nvram_pairings(None, Some(&ble_raw)).unwrap();
        let bluez = StubBluez::default();
        let env = s.env();

        let err = run_sync(
            &s.config,
            &s.state,
            bt.as_ref(),
            &ble,
            &bluez,
            &NOW,
            |bt_mac| {
                adapter::resolve_adapter(
                    bt_mac,
                    || Ok(vec![[0x00, 0x11, 0x22, 0x33, 0x44, 0x55], [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]]),
                    &env,
                    &s.config,
                )
            },
        )
        .unwrap_err();

        assert!(err.contains("multiple Bluetooth adapters"), "{err}");
        assert!(bluez.log.borrow().is_empty());
    }

    #[test]
    fn sync_with_both_absent_returns_ok_without_needing_adapter() {
        let s = Scratch::new("sync_empty");
        let (bt, ble) = parse_nvram_pairings(None, None).unwrap();
        let bluez = StubBluez::default();

        let report = run_sync(
            &s.config,
            &s.state,
            bt.as_ref(),
            &ble,
            &bluez,
            &NOW,
            |_| panic!("adapter should not be resolved when there are no pairings"),
        )
        .unwrap();

        assert!(report.is_none());
        assert!(bluez.log.borrow().is_empty());
    }

    #[test]
    fn resolve_and_connect_with_absent_bt_are_noops() {
        let s = Scratch::new("resolve_connect_absent");
        let bluez = StubBluez {
            running: true,
            ..Default::default()
        };
        run_resolve(&s.config, None, &bluez).unwrap();
        run_connect(&s.config, None, &bluez).unwrap();
        assert!(bluez.log.borrow().is_empty());
    }

    #[test]
    fn dump_errors_when_bt_var_absent_and_writes_when_present() {
        let mut out = Vec::new();
        assert!(run_dump(None, &mut out).is_err());
        assert!(out.is_empty());

        let raw = bt_record(ADAPTER, &[]);
        run_dump(Some(&raw), &mut out).unwrap();
        assert_eq!(out, raw);
    }
}
