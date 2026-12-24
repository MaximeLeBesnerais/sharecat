# MTA Share backend for Linux

Use `sharectl` as the only GUI entry point. No daemon, shell parsing, Rust binding or root GUI is needed. Use a process API with an argument array, pipes for stdin/stdout/stderr, and the logged-in user's system bus access. Do not start the old receiver alongside it. The legacy headless binary defaults to accepting everyone.

## Build and package

From the sharecat directory with Python 3.10+, Cargo and the existing Linux build dependencies installed, run

```sh
cargo build --release -p sharecat-headless -p sharecat-send-cli
python3 scripts/test_sharectl.py
```

Keep the launcher beside `target/release/{sharecat-send-cli,sharecat-headless}`. Build and ship both binaries from the same revision. Linux dependencies include BlueZ, bluetoothctl, NetworkManager, nmcli and a Wi-Fi Direct capable adapter. The sender also invokes wpa_cli, ip and dnsmasq through noninteractive sudo. Preserve the detached Wi-Fi watchdog. Do not restart network services or disable radios.

## Process protocol, version 1

Start one process per operation. Each stdout line is a UTF-8 JSON object with `api: 1` and `event`. Drain stderr independently for diagnostics. Never parse log messages or render a peer name as HTML. Ignore unknown fields. Exit zero and a final `{"api":1,"event":"finished","ok":true}` indicate success. Treat EOF without a final event as failure. Help is human-readable. A transfer owns the radio lock. Stop a running receive operation and wait for its exit before scanning or sending. Polling status and bonds is allowed.

| Arguments after sharectl | Events or behavior |
|---|---|
| `status` | `status` with config, interfaces, vpn, unmanaged and recovery_pending |
| `scan --seconds 6` | `scan_started`, zero or more `device`, `scan_finished` with count |
| `bonds` | One `bond` with address and name per bonded Bluetooth device, including non-phones |
| `send --address ADDR --brand Xiaomi -- FILE ...` | Use the device selected by the user. Pass its brand. Only Xiaomi, Redmi and Poco trigger the Xiaomi warmup. Use absolute paths. |
| `receive --out DIR` | Advertise until one incoming transfer succeeds, fails, is rejected, or is cancelled. Defaults to ~/Downloads/ShareCat. Start another process to listen again. |
| `settings` | Read display name, out, mode and owner without probing network state. |
| `settings --name NAME --out DIR` | Save either or both preferences. The name applies to sending and advertising. Per-operation overrides are temporary. |
| `receive --enroll` | One manual incoming transfer from a bonded phone. Success replaces the owner and enables owner-only reception. |
| `remember ADDR` | Save the selected bonded identity. Resets policy to ask. |
| `mode owner` | Reject other BLE credential writes before Wi-Fi setup. Automatically accept the remembered owner's file offer. |
| `mode ask` | Require an explicit decision for every offer. Keep the saved owner. |
| `forget` | Forget the identity and reset to ask. Does not remove a Bluetooth pairing. |
| `recover` | Retry pending VPN restores after an abnormal exit. |

Config changes emit `config` with name, out, owner and mode. The default is ask. The file is `$XDG_CONFIG_HOME/mta-share/config.json`, normally `~/.config/mta-share/config.json`, written atomically with mode 0600. Select the owner from **bonds**, not from a scan. In owner mode the receiver requires an encrypted GATT write, BlueZ Connected, Paired and Bonded properties and a matching Device1.Address. A missing bond blocks startup. This uses the operating system's bond as the identity check. It does not pin a long-term MTA signing key. A replacement bond at the same address will be trusted. Forget the owner before re-pairing or changing phones. Devices that write via a separate unbonded identity may need ask mode.

Discovery targets MTA v1 receivers advertising in range. Device fields are address, name, sender_id, brand, rssi (possibly null) and supports_5ghz. Scan again if an address expires. Names and sender IDs are display hints, never authentication. Bluetooth pairing for a new phone uses the desktop agent. A phone may require pairing in system settings first. No Xiaomi sign-in is used.

Both transfer commands support `--iface IFACE`, `--name NAME` (local display name, default ShareCat) and `--vpn require-off|auto|keep`. Select an interface from status on multi-adapter systems. Send defaults to 2.4 GHz. Pass `--5ghz` only for capable peers. Starting a send can temporarily disconnect the current Wi-Fi network. Warn the user before starting. The phone still controls acceptance of outbound files.

## Set or replace the owner with one incoming transfer

Pair the phone in Bluetooth settings. Start `receive --enroll` only after explicit user action. This session temporarily permits any bonded phone to make an offer, even if owner mode is enabled. Require the user to check the offer and verified Bluetooth address before accepting. When `offer.enroll` is true, show `offer.bond`, the existing owner if any, and an “Accept and set owner” button. Use the normal accept JSON. A terminal user can enter y. Never infer ownership from the displayed sender name. Wait for the config event and successful finish. A decline, failed transfer, empty download or missing bond leaves the previous policy intact. Normal receive never enrolls a phone.

## Events and decisions

- `status` during a transfer contains message, for display only.
- `listening` includes the advertised name once the receiver has started advertising.
- `offer` contains sender, file, count, bytes and automatic. The file field describes the first file. In ask mode the phone's Wi-Fi group is already connected when this event arrives. No file download starts before approval.
- If automatic is false, write exactly one line `{"accept":true}\n` or `{"accept":false}\n` to stdin and flush. Use an actual newline. EOF, invalid JSON, a negative answer or 45 seconds without an answer decline. For automatic offers send nothing.
- `progress` for send retains `percent` and `total` (100). New senders also report `bytes_sent`, `bytes_total` (ZIP body) and `elapsed_ms` since streaming began. Divide bytes sent by elapsed seconds for the average stream rate when elapsed time is positive. Receive uses `received` and `total` bytes. Treat a zero total as indeterminate.
- `complete` indicates a transfer completed and includes files on receive. Wait for `finished` before re-enabling the controls. A cleanup failure can follow completion.
- `error` contains message. Rejection and cancellation can return a nonzero exit. For cancellation send SIGTERM to the launcher, keep draining both pipes, and wait for cleanup. Avoid SIGKILL.
- `vpn` contains active and unmanaged arrays. `vpn_paused` identifies provider. `vpn_restored` lists providers. A VPN restore failure returns failure and keeps the recovery journal.

## VPN scope

The default is **require-off**. The GTK app, quick tile and Files picker always use it. The launcher checks VPNs and detected unmanaged tunnels immediately before starting the transfer process. When blocked, it emits `vpn_blocked` with active and unmanaged arrays, followed by an error and unsuccessful finish. The user must disconnect manually and retry. This checks startup only. It cannot prevent a VPN client reconnecting later. The following explicit CLI options are retained for compatibility.


Auto pauses active Mullvad, NetworkManager VPN profiles and managed WireGuard profiles for the operation, including the entire receive listening period. This can expose unrelated traffic outside the VPN. Show this consequence before starting, or use `--vpn keep`. No kill switch is modified. Externally controlled tunnel devices are not forcibly lowered. Detection cannot enumerate every vendor daemon. An unmanaged tunnel may still block local transfers.

To add a vendor client, install a trusted executable in `~/.config/mta-share/vpn.d/` (or equivalent XDG directory). It runs as the user with one argument. For `status`, print exactly `connected` or `disconnected`. For `down` and `up`, wait for the transition and exit zero on success. Keep actions idempotent and under 30 seconds. Avoid duplicate providers for the same tunnel. Status probes must be read-only. The launcher uses no shell to invoke adapters.

Pauses are journaled before each command and restored in reverse order on normal exit, failure and handled signals. After a hard kill verify the backend has stopped, then use `recover`. The existing independent Wi-Fi watchdog covers sender Wi-Fi recovery. It does not restore arbitrary VPN adapters.

## Validation

The Rust sender previously transferred a file to stock HyperOS on Xiaomi 17 Ultra. The launcher tests use fake Bluetooth, transfer and VPN commands. Validate owner mode with the intended phone and a second, non-owner phone before enabling unattended reception. Only the sender/receiver engine has been exercised with the real phone so far. A GUI should never enable owner mode implicitly.

### Local diagnostics

For transfers launched through `sharectl`, inspect
`${XDG_STATE_HOME:-$HOME/.local/state}/mta-share/events.jsonl`.
Group records by launcher PID and timestamp. The last send stage before cleanup
helps distinguish Bluetooth setup, Wi-Fi Direct, phone connection and acceptance.
The launcher records selected milestones and error codes without copying raw
messages, file paths, credentials or device names. Files are private (0600).
Rotation at 512 KiB retains one previous file, `events.jsonl.1`.
