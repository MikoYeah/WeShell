# WeShell

A high-performance, GPU-accelerated native **SSH, SFTP & Local Terminal** client built with **Rust**, **GPUI**, **Alacritty Terminal**, and **russh**.

## Highlights

- **Pure Rust + GPU-Accelerated UI**: Powered by `gpui` (Metal / Vulkan / DirectX) and `alacritty_terminal` — instant startup, low memory footprint, and silky-smooth scrolling with zero Electron or WebView overhead.
- **Multi-Protocol Connectivity (`russh`, `tokio`, `serial2`, `portable-pty`)**:
  - **SSH**: Password, Private Key, SSH Agent, multi-hop **ProxyJump**, auto exponential-backoff reconnect, and **Port Forwarding** (`-L` Local, `-R` Remote, `-D` Dynamic SOCKS5).
  - **Telnet, Mosh & Serial**: Native Telnet, mobile-roaming Mosh, and **Serial port** (`/dev/cu.*`, `/dev/ttyUSB*`, `COM*` with custom baud rate) for embedded & network engineering.
  - **Split Panes & Broadcast Input**: Drag tabs to split horizontally/vertically and broadcast commands across all split panes or connected tabs.
  - **Privacy / Host Masking & Encrypted Sync**: Mask IPs for screen sharing and export/import AES-256-GCM encrypted config bundles.
- **Built-In SFTP File Manager, Live Remote Edit & Server Monitor**:
  - Browse, upload, download, create/remove directories, track live transfer speed/ETA with pause/cancel, and **one-click Edit remote files** in your local editor with automatic SFTP re-upload on save.
  - Real-time remote **Server Stats** (CPU, memory, disk, network) alongside your terminal.
- **Refined Terminal & Custom Snippets**:
  - Local PTY shell, full CJK IME composition support, trackpad pinch & keyboard font zoom, customizable keyword highlighting, persistent **Custom Command Snippets** (add/delete/search), and automatic session logging.
- **Secure In-App Updates**:
  - Checks `MikoYeah/WeShell` GitHub Releases with SHA-256 verification and automatic `.bak` rollback.

## Development

```bash
# Run in debug mode
cargo run

# Run unit tests
cargo test

# Build release binary
cargo build --release
```

## Releases

Download installers for **macOS (Apple Silicon & Intel `.dmg`)**, **Windows (`.exe`)**, and **Linux (`.deb`)** from [GitHub Releases](https://github.com/MikoYeah/WeShell/releases).

See [RELEASING.md](./RELEASING.md) for the release workflow.
