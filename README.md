# WeShell

**A native, GPU-accelerated SSH, SFTP & terminal client — pure Rust, zero Electron.**

[English](README.md) · [简体中文](README.zh-CN.md)

![WeShell](assets/screenshot.png)

WeShell is built with [GPUI](https://www.gpui.rs/) (the GPU UI framework behind the Zed editor), `alacritty_terminal`, and `russh`. It starts instantly, sips memory, and scrolls like butter — while packing the protocols and workflows that usually take three different apps.

## Why WeShell

| | WeShell | Electron SSH clients | Classic terminal + ssh |
|---|---|---|---|
| Startup / memory | Native Rust, GPU-rendered | Heavy Chromium runtime | Fast, but no host management |
| SSH + SFTP + local shell | One window | Sometimes | Separate tools |
| ProxyJump / port forwarding | Built in (`-L` / `-R` / `-D`) | Varies | Manual flags |
| Telnet / Mosh / Serial | Built in | Rare | Separate tools |
| Split panes + broadcast input | Drag tabs to split | Rare | tmux required |
| Privacy masking for screen sharing | One click | No | No |

## Highlights

- **Pure Rust + GPU UI** — GPUI (Metal / Vulkan / DirectX) + `alacritty_terminal`. No Electron, no WebView.
- **SSH done properly** — password, private key, SSH agent, multi-hop **ProxyJump**, exponential-backoff auto-reconnect, and **port forwarding** (local `-L`, remote `-R`, dynamic SOCKS5 `-D`).
- **More than SSH** — native **Telnet**, roaming-friendly **Mosh**, and **serial port** (`/dev/cu.*`, `/dev/ttyUSB*`, `COM*`, custom baud rate) for embedded and network engineering.
- **Split panes & broadcast** — drag tabs to split horizontally/vertically; broadcast commands to all panes or connected tabs.
- **SFTP file manager** — browse, upload/download with live speed & ETA, pause/cancel, and **one-click remote edit** in your local editor with auto re-upload on save.
- **Live server monitor** — CPU, memory, disk and network stats next to your terminal.
- **Privacy & sync** — mask IPs/hosts for screen sharing; export/import AES-256-GCM encrypted config bundles.
- **Terminal refinements** — local PTY shell, full CJK IME composition, pinch/keyboard font zoom, keyword highlighting, persistent command **snippets**, session logging, `~/.ssh/config` import.
- **Secure updates** — checks GitHub Releases, verifies SHA-256, keeps a `.bak` rollback.

## Download

Installers for **macOS** (Apple Silicon & Intel `.dmg`), **Windows** (`.exe`) and **Linux** (`.deb`) are on the [Releases](https://github.com/MikoYeah/WeShell/releases) page.

## Development

```sh
cargo run              # debug build
cargo test             # unit tests
cargo build --release  # release binary
```

See [RELEASING.md](RELEASING.md) for the release workflow.

## License

WeShell is licensed under the [GNU General Public License v3.0](LICENSE) (GPL-3.0-only).

Versions released before 2026-12-18 were available under the MIT License; that grant remains valid for those versions. From this change onward, the project is distributed under the GPL-3.0-only.

Contributions are welcome and are accepted under our [Contributor License Agreement](CLA.md) — see [CONTRIBUTING.md](CONTRIBUTING.md).

