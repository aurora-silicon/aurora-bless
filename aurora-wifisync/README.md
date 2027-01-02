# aurora-wifisync

Lets Linux join the Wi-Fi networks saved in macOS on first boot, without
typing the passwords again. macOS shares the networks it knows with its boot
environment in the `preferred-networks` and `current-network` NVRAM variables
(SSID and WPA passphrase); `aurora-wifisync sync` writes them as NetworkManager
profiles. Some macOS installs populate only `current-network`; when both are
present, `current-network` takes precedence on matching SSIDs.

    aurora-wifisync list   # the networks saved in macOS (no keys printed)
    aurora-wifisync sync   # needs root

The udev rule starts `aurora-wifisync.service` when the NVRAM device appears.
The unit runs after `NetworkManager.service` when both start together.
Unless iwd is running, it waits up to four seconds for the first scan
before import. It asks NetworkManager to reload changed profiles and never requests a scan.

## What sync does

- Each network gets `/etc/NetworkManager/system-connections/aurora-macos-<SSID
  in hex>.nmconnection` (root, mode 0600), a personal profile with the
  passphrase macOS stored, or an open profile.
- Imported profiles autoconnect after every profile made on Linux:
  `autoconnect-priority=-10`, and -5 for the network macOS was last on
  (NetworkManager's default is 0), so with both in range NetworkManager
  joins the user's own network. It does not leave an active connection for
  a better one, though: if the user's network is gone when it reconnects,
  it joins an imported one and stays until the next reconnect.
- A profile written by an older version has no priority and gets one on
  the next sync, also for a network macOS no longer lists or one that has
  a profile made on Linux by now. A priority already in the file is kept.
  This runs once, recorded in `/var/lib/aurora-wifisync/priorities-added`:
  NetworkManager leaves its default priority 0 out of the files it writes,
  so afterwards a profile without a priority is one the user set to 0 on
  Linux, and it stays that way. A sync into another directory with
  `--config` needs its own `--state` directory, so that it cannot mark the
  system's profiles as done.
- A network that already has a profile made on Linux (any other keyfile with
  the same SSID) is left alone.
- A profile written before only gets its key replaced when macOS has a new
  one; settings changed on Linux are kept. If the password was moved out of
  the profile on Linux (kept in the keyring or asked for every time), it is
  not written back. Networks removed in macOS are not removed on Linux.
- Keys are never printed or logged.

## The NVRAM records

One 0xc0-byte record per network: security flags at 0x08 (0 = open), SSID
length at 0x0c and SSID at 0x10, the passphrase NUL-padded at 0x58 with its
length at 0x9c. That is the layout current macOS writes (seen on M1 Pro, M4 Pro and
MacBook Neo). A secured record with no
passphrase but a 256-bit key at 0xa0 (where the upstream asahi-wifisync
read it) gets that key instead. Records with an empty or oversized SSID, or
a key NetworkManager cannot use, are skipped.

## Choosing a personal security mode

The nonzero NVRAM word has no verified mapping here to WPA3-only.
For system imports the tool matches the raw SSID against NetworkManager's
cached access points and reads their WPA and RSN flags. It waits up to
four one-second intervals for all Wi-Fi devices to finish a first scan.
When iwd is running, sync uses the current cache immediately because
autonomous scans may never update the NetworkManager scan timestamp.
Otherwise, if a device is still pending, sync warns and uses the latest available
results. It selects `sae`
when all matching entries advertise only SAE. A raw 256-bit key cannot
supply the SAE password and is skipped in that case. WPA2 and transition
networks use NetworkManager's `wpa-psk` personal mode.

If the cache is unavailable, incomplete or inconsistent, or the network
is out of range, sync warns and defaults new secured profiles to
`wpa-psk`. An alternate output directory always uses this offline path.
NetworkManager 1.58 with iwd 3.12 can report PSK even on SAE-only
networks. When iwd is running or its status is unknown, a PSK-only
report therefore triggers the same warning. This can also happen if
iwd serves another radio. Use an explicit SAE profile for a known
WPA3-only network if the backend cannot distinguish it.
Retry sync in range to upgrade an unchanged generated profile. Existing
SAE settings are kept when the cache changes. Linux-managed profiles
take precedence.
