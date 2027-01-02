// SPDX-License-Identifier: MIT
//! Use NetworkManager's existing cache. Never request a scan or log AP data.
use crate::nm::Mode;
use dbus::{
    arg::{prop_cast, PropMap},
    blocking::{stdintf::org_freedesktop_dbus::ObjectManager, Connection},
};
use std::{collections::HashMap, time::Duration};

// NM80211ApSecurityFlags. The low byte describes ciphers, not key management.
const PSK: u32 = 0x100;
const SAE: u32 = 0x400;
const AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
const WIFI: &str = "org.freedesktop.NetworkManager.Device.Wireless";

#[derive(Default)]
pub struct Cache(HashMap<Vec<u8>, Option<Mode>>);

impl Cache {
    pub fn mode(&self, ssid: &[u8]) -> Option<Mode> {
        self.0.get(ssid).copied().flatten()
    }

    fn observe(&mut self, props: &PropMap, iwd: bool) {
        let Some(ssid) = prop_cast::<Vec<u8>>(props, "Ssid") else {
            return;
        };
        let mode = match (
            prop_cast::<u32>(props, "WpaFlags"),
            prop_cast::<u32>(props, "RsnFlags"),
        ) {
            (Some(wpa), Some(rsn)) => match (wpa | rsn) & !0xff {
                SAE if rsn & SAE != 0 => Some(Mode::Sae),
                // NM 1.58 with iwd 3.12 reports PSK even for an SAE-only AP.
                PSK if iwd => None,
                flags if flags == PSK || flags == PSK | SAE => Some(Mode::Personal),
                _ => None,
            },
            _ => None,
        };
        // Never infer SAE-only from one radio when another disagrees.
        self.0
            .entry(ssid.clone())
            .and_modify(|prev| {
                if *prev != mode {
                    *prev = None;
                }
            })
            .or_insert(mode);
    }

    fn ready<'a>(objects: impl Iterator<Item = &'a HashMap<String, PropMap>>, iwd: Option<bool>) -> bool {
        if iwd == Some(true) {
            return true;
        }
        let mut found_radio = false;
        let mut all_ready = true;
        for obj in objects {
            if let Some(wifi) = obj.get(WIFI) {
                found_radio = true;
                all_ready &= prop_cast::<i64>(wifi, "LastScan").is_some_and(|v| *v >= 0);
            }
        }
        found_radio && all_ready
    }

    pub fn read() -> Result<Self, dbus::Error> {
        let bus = Connection::new_system()?;
        let proxy = bus.with_proxy(
            "org.freedesktop.NetworkManager",
            "/org/freedesktop",
            Duration::from_secs(1),
        );
        // NameHasOwner never starts iwd. With autonomous scans its LastScan
        // can stay negative indefinitely. Read the current cache once.
        let daemon = bus.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_secs(1));
        let owner: Result<(bool,), _> =
            daemon.method_call("org.freedesktop.DBus", "NameHasOwner", ("net.connman.iwd",));
        let iwd = owner.ok().map(|(active,)| active);
        // At startup NM may still be completing its first ordinary scan.
        for attempt in 0..=4 {
            let objects = proxy.get_managed_objects()?;
            let ready = Self::ready(objects.values(), iwd);
            if ready || attempt == 4 {
                if !ready {
                    eprintln!("Wi-Fi scan incomplete. Using available access points only.");
                }
                let mut cache = Self::default();
                for ap in objects.values().filter_map(|obj| obj.get(AP)) {
                    cache.observe(ap, iwd.unwrap_or(true));
                }
                return Ok(cache);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbus::arg::Variant;

    fn fixture(wpa: u32, rsn: u32) -> PropMap {
        let mut p = PropMap::new();
        p.insert("Ssid".into(), Variant(Box::new(b"fixture\xff".to_vec())));
        p.insert("WpaFlags".into(), Variant(Box::new(wpa)));
        p.insert("RsnFlags".into(), Variant(Box::new(rsn)));
        p
    }

    #[test]
    fn wait_for_each_radio_before_using_a_partial_scan() {
        let radio = |scan: i64| {
            let mut props = PropMap::new();
            props.insert("LastScan".into(), Variant(Box::new(scan)));
            HashMap::from([(WIFI.into(), props)])
        };
        let sae = HashMap::from([(AP.into(), fixture(0, SAE))]);
        let mixed = HashMap::from([(AP.into(), fixture(0, SAE | PSK))]);
        let ready = radio(1);
        let pending = radio(-1);
        assert!(Cache::ready([&pending].into_iter(), Some(true)));
        assert!(!Cache::ready([&pending].into_iter(), None));
        for radios in [[&ready, &pending], [&pending, &ready]] {
            assert!(!Cache::ready(radios.into_iter().chain([&sae]), Some(false)));
        }
        assert!(!Cache::ready([&sae].into_iter(), None));
        assert!(Cache::ready([&ready, &radio(2), &sae, &mixed].into_iter(), Some(false)));
    }

    #[test]
    fn iwd_can_present_sae_only_as_psk() {
        for (rsn, mode) in [(0x1cc, None), (0x4cc, Some(Mode::Sae)), (0x5cc, Some(Mode::Personal))] {
            let mut cache = Cache::default();
            cache.observe(&fixture(0, rsn), true);
            assert_eq!(cache.mode(b"fixture\xff"), mode);
        }
    }

    #[test]
    fn classifies_only_unambiguous_personal_modes() {
        for (wpa, rsn, expected) in [
            (0, 0x4cc, Some(Mode::Sae)),
            (0, 0x5cc, Some(Mode::Personal)),
            (0x100, 0x400, Some(Mode::Personal)),
            (0, 0x100, Some(Mode::Personal)),
            (0, 0x200, None),
            (0, 0x800, None),
            (0, 0, None),
        ] {
            let mut cache = Cache::default();
            cache.observe(&fixture(wpa, rsn), false);
            assert_eq!(cache.mode(b"fixture\xff"), expected);
            assert_eq!(cache.mode(b"fixture\xfe"), None);
        }
    }

    #[test]
    fn incomplete_and_conflicting_capabilities_are_unknown() {
        let mut partial = fixture(0, SAE);
        partial.remove("WpaFlags");
        for other in [fixture(0, PSK), partial] {
            let mut cache = Cache::default();
            cache.observe(&fixture(0, SAE), false);
            cache.observe(&other, false);
            cache.observe(&fixture(0, SAE), false);
            assert_eq!(cache.mode(b"fixture\xff"), None);
        }
    }
}
