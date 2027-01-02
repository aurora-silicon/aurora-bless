// SPDX-License-Identifier: MIT
//! Use the Wi-Fi networks saved in macOS on Linux: macOS shares them with
//! its boot environment in the `preferred-networks` and `current-network`
//! NVRAM variables, and `aurora-wifisync sync` turns them into NetworkManager
//! profiles. Keys are never printed or logged.

mod nm;
mod parse;

use std::{fs, os::unix::fs::DirBuilderExt, path::Path, process::ExitCode, time::Duration};

use apple_nvram::{nvram_parse, VarType};

const PREFERRED_VAR: &str = "preferred-networks";
const CURRENT_VAR: &str = "current-network";
const NM_DIR: &str = "/etc/NetworkManager/system-connections";
const STATE_DIR: &str = "/var/lib/aurora-wifisync";
/// In the state directory once the files written before imported networks
/// had a priority have been given one.
const PRIORITIES_ADDED: &str = "priorities-added";
/// In the state directory: fingerprints of the keys last imported.
const IMPORTED_KEYS: &str = "imported-keys";

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("aurora-wifisync: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Asks a running NetworkManager to load the new files. NM that is not
/// running reads them when it starts.
fn reload_networkmanager() {
    let Ok(con) = dbus::blocking::Connection::new_system() else { return };
    let proxy = con.with_proxy(
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager/Settings",
        Duration::from_secs(10),
    );
    let r: Result<(bool,), _> =
        proxy.method_call("org.freedesktop.NetworkManager.Settings", "ReloadConnections", ());
    if r.is_ok() {
        println!("NetworkManager reloaded its profiles");
    }
}

fn real_main() -> Result<(), String> {
    let matches = clap::command!()
        .arg(clap::arg!(-d --device [DEVICE] "Path to the nvram device.")
            .default_value("/dev/mtd/by-name/nvram"))
        .subcommand(clap::Command::new("list").about("List the Wi-Fi networks saved in macOS (no keys printed)"))
        .subcommand(
            clap::Command::new("sync")
                .about("Add the Wi-Fi networks saved in macOS to NetworkManager")
                // A sync into another directory keeps its own record, so it
                // cannot mark the system's profiles as done.
                .arg(clap::arg!(-c --config <CONFIG> "NetworkManager system-connections directory.")
                    .default_value(NM_DIR)
                    .requires("state"))
                .arg(clap::arg!(-s --state <STATE> "Where to record what a sync does only once.")
                    .default_value(STATE_DIR)),
        )
        .get_matches();

    let device = matches.get_one::<String>("device").unwrap();
    let data = apple_nvram::read_active_image_path(Path::new(device)).map_err(|e| format!("{device}: {e}"))?;
    let mut nv = nvram_parse(&data).map_err(|e| format!("{device}: {e:?}"))?;
    let active = nv.active_part_mut();
    let current = active
        .get_variable(CURRENT_VAR.as_bytes(), VarType::System)
        .map(|v| v.value());
    let preferred = active
        .get_variable(PREFERRED_VAR.as_bytes(), VarType::System)
        .map(|v| v.value());
    if current.is_none() && preferred.is_none() {
        // sync still has the files it wrote earlier to look after.
        println!("no Wi-Fi networks saved in NVRAM");
    }
    let nets = parse::merge_networks(current.as_deref(), preferred.as_deref());

    match matches.subcommand() {
        Some(("sync", args)) => {
            let dir = Path::new(args.get_one::<String>("config").unwrap());
            let state = Path::new(args.get_one::<String>("state").unwrap());
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
            let keys_path = state.join(IMPORTED_KEYS);
            let linux = nm::linux_ssids(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            // The network macOS was last on is tried first among the imported ones.
            let last: Vec<Vec<u8>> = current
                .as_deref()
                .map(parse::parse_networks)
                .unwrap_or_default()
                .into_iter()
                .map(|net| net.ssid)
                .collect();
            let mut changed = false;
            match nm::ImportedKeys::load(&keys_path) {
                Ok(mut keys) => {
                    for net in &nets {
                        let priority = if last.contains(&net.ssid) {
                            nm::CURRENT_PRIORITY
                        } else {
                            nm::PRIORITY
                        };
                        match nm::sync_new_key(dir, net, &linux, priority, &mut keys) {
                            Ok(nm::Outcome::Added) => {
                                println!("{}: added", net.ssid_lossy());
                                changed = true;
                            }
                            Ok(nm::Outcome::Updated) => {
                                println!("{}: updated", net.ssid_lossy());
                                changed = true;
                            }
                            Ok(nm::Outcome::KeptLinuxProfile) => {
                                println!("{}: kept the profile made on Linux", net.ssid_lossy())
                            }
                            Ok(nm::Outcome::Unchanged) => {}
                            Err(e) => eprintln!("{}: {e}", net.ssid_lossy()),
                        }
                    }
                    if let Err(e) = keys.save(&keys_path) {
                        eprintln!("{}: {e}", keys_path.display());
                    }
                }
                // Whether a key was imported before cannot be told, so do not
                // touch the profiles or overwrite the record.
                Err(e) => eprintln!("{}: {e}", keys_path.display()),
            }
            // Only once: NetworkManager leaves its default priority 0 out of
            // the files it writes, so after this a file without a priority is
            // one the user set to 0 on Linux, and it stays as it is.
            let done = state.join(PRIORITIES_ADDED);
            match done.try_exists() {
                Ok(true) => {}
                Ok(false) => match nm::add_missing_priorities(dir, &last) {
                    Ok(names) => {
                        for name in &names {
                            println!("{name}: now autoconnects after the networks set up on Linux");
                        }
                        changed |= !names.is_empty();
                        if let Err(e) = fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(state)
                            .and_then(|()| fs::write(&done, ""))
                        {
                            eprintln!("{}: {e}", done.display());
                        }
                    }
                    Err(e) => eprintln!("{}: {e}", dir.display()),
                },
                // Whether the pass ran before cannot be told, so it does
                // not run: it would lower a priority set to 0 on Linux.
                Err(e) => eprintln!("{}: {e}", done.display()),
            }
            if changed && dir == Path::new(NM_DIR) {
                reload_networkmanager();
            }
            Ok(())
        }
        _ => {
            for net in &nets {
                let sec = if net.psk.is_some() { "WPA-PSK" } else { "open" };
                println!("SSID {} ({sec})", net.ssid_lossy());
            }
            Ok(())
        }
    }
}
