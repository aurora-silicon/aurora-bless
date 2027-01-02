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
The unit runs before `NetworkManager.service`, so at boot NetworkManager
finds the profiles when it starts; when it is already running, the sync asks
it to reload.

## What sync does

- Each network gets `/etc/NetworkManager/system-connections/aurora-macos-<SSID
  in hex>.nmconnection` (root, mode 0600), a WPA-PSK profile with the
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
- A key counts as new when it differs from the one last imported, so a
  password corrected on Linux stays until macOS has another one (non-key
  updates such as the `current-network` priority still apply).
  `/var/lib/aurora-wifisync/imported-keys` (mode 0600 in a mode 0700
  directory) holds a SHA-256 fingerprint of each imported key. The first
  sync with a version that keeps this record still takes the key from macOS;
  if the record exists but cannot be read, sync leaves the profiles and
  record alone.

## The NVRAM records

One 0xc0-byte record per network: security flags at 0x08 (0 = open), SSID
length at 0x0c and SSID at 0x10, the passphrase NUL-padded at 0x58 with its
length at 0x9c. That is the layout current macOS writes (seen on M1 Pro, M4 Pro and
MacBook Neo). A secured record with no
passphrase but a 256-bit key at 0xa0 (where the upstream asahi-wifisync
read it) gets that key instead. Records with an empty or oversized SSID, or
a key NetworkManager cannot use, are skipped. Profiles use `wpa-psk`, which
also joins WPA2/WPA3 transition networks; a WPA3-only network needs its
profile switched to `sae` on Linux.
