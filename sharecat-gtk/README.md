# ShareCat for Zorin OS 18 and GNOME 46

The everyday controls are **Quick Settings → ShareCat** for incoming files and **Files → right-click → Send to phone…** for outgoing files. The full GTK app is optional for settings, enrollment, and manual transfers. Logs stay on disk for diagnostics and are not shown in the app.

On BlueZ 5.72 the receiver uses an embedded helper via `sudo -n` to open the Linux Bluetooth management channel. It drops privileges before installing an advertisement and removes that instance when the receiver exits. If unavailable, the receiver falls back to BlueZ D-Bus, which may omit the MTA name. Check `~/.local/state/mta-share/events.jsonl` for the advertisement, GATT, Wi-Fi, offer and decision stages.

## First use

The project is installed in this user's home directory. After saving your work, sign out and sign back in to load the Files extension and let GNOME Shell discover the new tile. Then run

```sh
gnome-extensions enable sharecat@local
```

**Sending needs one administrator setup.** Creating the Wi-Fi Direct hotspot
(`wpa_cli`), assigning the local address (`ip`) and running DHCP (`dnsmasq`)
require root/CAP_NET_ADMIN; receiving only uses NetworkManager and needs no
privileges. Install the project-provided, narrowly scoped sudoers rule once:

```sh
sudo ./sharecat/scripts/install-privileged.sh "$USER"
# or from an installed release:
sudo ~/.local/bin/sharecat-install-privileged
```

The rule is stored at `/etc/sudoers.d/sharecat` and survives ShareCat updates
and reboots. Remove it with `sudo ~/.local/bin/sharecat-install-privileged --uninstall`.

Disconnect the VPN yourself before sharing and reconnect it afterward. The desktop entry points never pause a VPN. The backend refuses startup when it detects an active VPN or unmanaged tunnel, even if the earlier UI check succeeded. An unrecognized VPN can escape detection, and this check cannot stop a VPN from reconnecting mid-transfer.

- **Receive** — Click the tile once. Wait for “Ready to receive”, select this PC on the phone, and accept or decline the notification within 45 seconds. If you explicitly enabled owner mode, only the verified bonded owner can send, with no approval prompt. One session receives one transfer. Tap again to stop. If the banner is hidden, open the arrow beside the tile to accept or decline the pending offer.
- **Send** — Select one or more local files. Choose “Send to phone…”. Turn on Xiaomi Share and keep the phone awake. Choose the destination in the [picker](screenshots/picker.png). Select the phone, click Send, then Confirm & send in the same picker. Cancel clears the confirmation. The picker shows progress and average ZIP streaming speed. Wi-Fi disconnects during sending and the engine attempts to restore it afterward. Accept the offer on the phone.
- **Settings** — Use the arrow beside the tile, the launcher’s Settings action or `sharecat --settings` to set the local name, download folder and owner. Run `sharecat` for the full app. Default folder is ~/Downloads/ShareCat. A bond is trusted by address, so forget it before replacing or re-pairing a phone. Test with two phones before relying on unattended mode.

Only one sharing operation can use the radio lock. Stop the tile before using the picker. If a legacy CLI session left recovery pending, use Settings → Restore VPN, verify connectivity and then disconnect the VPN yourself before starting a new transfer.

## Build and install

Use the normal user account with GTK 4.14+, Nautilus 4, python3-nautilus, GNOME 46 and the working [sharectl backend](../sharecat/docs/GUI_API.md). Keep the workspace in place because installation uses symlinks.

```sh
cd sharecat-gtk
export TMPDIR="$PWD/../sharecat/.temp"
mkdir -p "$TMPDIR"
(cd ../sharecat && cargo build --release -p sharecat-headless -p sharecat-send-cli)
cargo build --release --locked
/usr/bin/python3 desktop/install.py
```

The installer adds the GNOME extension, the Nautilus provider and the GTK executable link, and tries to enable the extension. Sign out and back in if the tile is not visible yet. To hide the tile run `gnome-extensions disable sharecat@local`.

## Offline checks

Use the bundled fake process. The picker is a separate instance. Select a sample phone, then click Send and Confirm & send to preview simulated progress. No files leave the machine in this mock mode.

```sh
SHARECTL="$PWD/tests/mock-sharectl" target/release/sharecat-gtk --pick "$PWD/README.md"
MOCK_VPN=1 SHARECTL="$PWD/tests/mock-sharectl" target/release/sharecat-gtk --pick "$PWD/README.md"
cargo test --offline
cargo test --offline picker_with_sample_backend -- --ignored
/usr/bin/python3 -B tests/nautilus_menu.py
for case in accept decline cancel; do gjs -m tests/listener.js "$case"; done
MOCK_VPN=1 gjs -m tests/listener.js blocked
(cd ../sharecat && python3 scripts/test_sharectl.py)
```

The GJS tests exercise the real listener subprocess adapter against simulated events. They do not run the GNOME panel. The GTK smoke test requires a display. Hardware tests must be user-initiated.
