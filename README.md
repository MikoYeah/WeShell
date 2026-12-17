# WeShell

A high-performance, GPU-accelerated native **SSH, SFTP & Local Terminal** client built with **Rust**, **GPUI**, **Alacritty Terminal**, and **russh**.

## Highlights

- **Pure Rust + GPU-Accelerated UI**: Powered by `gpui` (Metal / Vulkan / DirectX) and `alacritty_terminal` — instant startup, low memory footprint, and silky-smooth scrolling with zero Electron or WebView overhead.
- **Full-Featured SSH Client (`russh` + `tokio`)**:
  - Password, Private Key, and SSH Agent authentication.
  - Multi-hop **ProxyJump / Bastion** support and automatic exponential-backoff reconnect.
  - **Port Forwarding** (`-L` Local, `-R` Remote, `-D` Dynamic SOCKS tunnels).
  - **Privacy / Host Masking** mode for safe screen sharing.
- **Built-In SFTP File Manager & Server Monitor**:
  - Browse, upload, download, create/remove directories, and track live transfer speed & progress with pause/cancel support.
  - Real-time remote **Server Stats** (CPU, memory, disk, network) alongside your terminal.
- **Refined Terminal Experience**:
  - Local PTY shell (`portable-pty`), full CJK IME composition support, trackpad pinch & keyboard font zoom, customizable keyword highlighting, and automatic session logging.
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
