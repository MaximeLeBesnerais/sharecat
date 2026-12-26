# ShareCat

Send files from Files and receive them through GNOME Quick Settings on Linux.
The GTK 4 app manages your device name, download folder and trusted phone.
Compatible phones use their built-in Xiaomi Share (MTA v1) feature.

- [Build, install and use the desktop integration](sharecat-gtk/README.md)
- [Backend JSON API and tests](sharecat/docs/GUI_API.md)

Keep the two directories together. The frontend locates `sharecat/sharectl`
relative to the executable. The installer creates links into this checkout.
It will refuse to overwrite links belonging to another checkout.

Turn off the VPN manually before sharing. Wi-Fi may disconnect during a
transfer. Use the simulated backend described in the desktop guide for UI tests.

## Download

Download the latest Linux x86_64 binary release from the [GitHub Releases](https://github.com/MaximeLeBesnerais/ShareCat/releases/latest) page.

## Tested devices

- Xiaomi 17 Ultra (CN Version) — stock HyperOS
- Xiaomi 15 (CN Version) — stock HyperOS (rotating BLE private address)

## License and credits

MIT © 2026 MaximeLeBesnerais <maxime.le-besnerais@epitech.eu>. See [LICENSE](LICENSE).

This project is built on the work of two open-source projects:

- **[CattySend](https://github.com/Tinnci/cattysend)** by Tinnci — the Rust
  implementation of the MTA protocol for Linux that powers the backend engine.
  The backend includes modified code from CattySend based on commit
  `c0b2c757279c051c8f1ecc408462ac5a2d53dd8b`.
- **[CatShare](https://github.com/kmod-midori/CatShare)** by kmod-midori — the
  pioneering reverse-engineered implementation of the MTA (Mutual Transfer
  Alliance) protocol that both projects build upon.

Both are MIT licensed. The original MIT notices are preserved in
[sharecat/LICENSE](sharecat/LICENSE).
