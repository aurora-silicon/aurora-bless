// SPDX-License-Identifier: MIT
//! Runs the aurora-wifisync binary against a synthetic NVRAM v3 image and a
//! scratch NetworkManager directory.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
};

const BANK_SIZE: usize = 0x10000;

/// A file as the versions before imported networks had a priority wrote it.
const OLD_PROFILE: &str = "[connection]\nid=Cafe\nuuid=0b0e4a57-6f0c-4a5e-8d53-0a4c3f1f7f10\ntype=wifi\n\n\
                           [wifi]\nmode=infrastructure\nssid=Cafe\n\n[ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n";

/// An erased two-bank v3 store with a valid header in bank 0: no networks.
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

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("aurora-wifisync-cli-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("connections")).unwrap();
        fs::write(dir.join("nvram.bin"), empty_v3_image()).unwrap();
        Scratch(dir)
    }

    fn profile(&self) -> PathBuf {
        self.0.join("connections/aurora-macos-43616665.nmconnection")
    }

    /// Makes `key` the password macOS has saved for the network Cafe.
    fn save_in_macos(&self, key: &str) {
        let mut rec = vec![0u8; 0xc0];
        rec[0x08] = 4;
        rec[0x0c] = 4;
        rec[0x10..0x14].copy_from_slice(b"Cafe");
        rec[0x58..0x58 + key.len()].copy_from_slice(key.as_bytes());
        rec[0x9c] = key.len() as u8;
        let image = empty_v3_image();
        let mut nv = apple_nvram::nvram_parse(&image).unwrap();
        nv.active_part_mut().insert_variable(b"current-network", rec.into(), apple_nvram::VarType::System);
        fs::write(self.0.join("nvram.bin"), nv.serialize().unwrap()).unwrap();
    }

    /// Changes the password in the profile, as a settings app would.
    fn correct_on_linux(&self, old: &str, new: &str) {
        let t = fs::read_to_string(self.profile()).unwrap();
        assert!(t.contains(&format!("psk={old}\n")), "{t}");
        fs::write(self.profile(), t.replace(&format!("psk={old}\n"), &format!("psk={new}\n"))).unwrap();
    }

    fn assert_password(&self, key: &str) {
        let t = fs::read_to_string(self.profile()).unwrap();
        assert!(t.contains(&format!("psk={key}\n")), "expected {key}: {t}");
    }

    fn sync(&self) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_aurora-wifisync"))
            .arg("-d")
            .arg(self.0.join("nvram.bin"))
            .arg("sync")
            .arg("-c")
            .arg(self.0.join("connections"))
            .arg("-s")
            .arg(self.0.join("state"))
            .output()
            .unwrap();
        assert!(out.status.success(), "aurora-wifisync failed: {}", String::from_utf8_lossy(&out.stderr));
        out
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn old_profiles_get_the_lower_priority_when_nvram_has_no_networks() {
    let s = Scratch::new("no-networks");
    fs::write(s.profile(), OLD_PROFILE).unwrap();
    s.sync();
    let t = fs::read_to_string(s.profile()).unwrap();
    assert!(t.contains("type=wifi\nautoconnect-priority=-10\n\n[wifi]"), "{t}");
}

#[test]
fn a_priority_set_to_zero_on_linux_is_kept() {
    let s = Scratch::new("zero");
    fs::write(s.profile(), OLD_PROFILE).unwrap();
    s.sync();
    assert!(fs::read_to_string(s.profile()).unwrap().contains("autoconnect-priority=-10\n"));
    assert!(s.0.join("state/priorities-added").is_file());
    // `nmcli connection modify <id> connection.autoconnect-priority 0`:
    // NetworkManager leaves its default 0 out of the file it writes.
    fs::write(s.profile(), OLD_PROFILE).unwrap();
    let out = s.sync();
    assert_eq!(fs::read_to_string(s.profile()).unwrap(), OLD_PROFILE);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "no Wi-Fi networks saved in NVRAM\n");
}

#[test]
fn a_password_corrected_on_linux_stays_until_macos_has_a_new_one() {
    let s = Scratch::new("corrected");
    s.save_in_macos("old-made-up");
    s.sync();
    s.correct_on_linux("old-made-up", "router-made-up");
    for _ in 0..2 {
        s.sync();
        s.assert_password("router-made-up");
    }
    s.save_in_macos("newer-made-up");
    s.sync();
    s.assert_password("newer-made-up");
    // The record is private and does not hold the password.
    let record = s.0.join("state/imported-keys");
    assert_eq!(fs::metadata(&record).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!fs::read_to_string(&record).unwrap().contains("made-up"));
}

#[test]
fn a_profile_from_a_version_without_the_record_takes_the_macos_password_once() {
    let s = Scratch::new("no-record");
    s.save_in_macos("old-made-up");
    s.sync();
    fs::remove_dir_all(s.0.join("state")).unwrap();
    s.save_in_macos("newer-made-up");
    s.sync();
    s.assert_password("newer-made-up");
    s.correct_on_linux("newer-made-up", "router-made-up");
    s.sync();
    s.assert_password("router-made-up");
}

#[test]
fn a_deleted_profile_is_imported_again() {
    let s = Scratch::new("deleted");
    s.save_in_macos("old-made-up");
    s.sync();
    fs::remove_file(s.profile()).unwrap();
    s.sync();
    s.assert_password("old-made-up");
}

#[test]
fn a_sync_into_another_directory_needs_its_own_state_directory() {
    let s = Scratch::new("needs-state");
    let out = Command::new(env!("CARGO_BIN_EXE_aurora-wifisync"))
        .arg("-d")
        .arg(s.0.join("nvram.bin"))
        .arg("sync")
        .arg("-c")
        .arg(s.0.join("connections"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--state"), "{err}");
}

#[test]
fn an_option_without_its_value_is_a_usage_error() {
    let s = Scratch::new("no-value");
    let connections = s.0.join("connections").into_os_string();
    let state = s.0.join("state").into_os_string();
    for args in [["-c".into(), connections, "-s".into()], ["-s".into(), state, "-c".into()]] {
        let out = Command::new(env!("CARGO_BIN_EXE_aurora-wifisync"))
            .arg("-d")
            .arg(s.0.join("nvram.bin"))
            .arg("sync")
            .args(&args)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(!err.contains("panicked"), "{args:?}: {err}");
    }
}

#[test]
fn a_record_that_cannot_be_read_leaves_the_profiles_alone() {
    let s = Scratch::new("state-is-a-file");
    fs::write(s.profile(), OLD_PROFILE).unwrap();
    // A file where the state directory should be: whether the pass ran
    // before cannot be told.
    fs::write(s.0.join("state"), "").unwrap();
    let out = s.sync();
    assert_eq!(fs::read_to_string(s.profile()).unwrap(), OLD_PROFILE);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("state/priorities-added: "), "{err}");
}
