use crate::backend::TransferRecord;
use crate::theme::{CursorStyle, IpDisplayMode, ThemeId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    LocalShell,
    Ssh,
    Telnet,
    Serial,
    Mosh,
}

fn default_baud_rate() -> u32 {
    115200
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PortForwardKind {
    /// Local forward (`-L bind_port:target_host:target_port`)
    Local,
    /// Remote forward (`-R bind_port:target_host:target_port`)
    Remote,
    /// Dynamic SOCKS5 proxy (`-D bind_port`)
    Dynamic,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortForwardRule {
    pub kind: PortForwardKind,
    pub bind_port: u16,
    #[serde(default)]
    pub target_host: String,
    #[serde(default)]
    pub target_port: u16,
}

impl PortForwardRule {
    pub fn to_spec(&self) -> String {
        match self.kind {
            PortForwardKind::Local => {
                format!("L:{}:{}:{}", self.bind_port, self.target_host, self.target_port)
            }
            PortForwardKind::Remote => {
                format!("R:{}:{}:{}", self.bind_port, self.target_host, self.target_port)
            }
            PortForwardKind::Dynamic => format!("D:{}", self.bind_port),
        }
    }
}

/// Parse comma/whitespace-separated port-forward specs:
/// - `L:8080:127.0.0.1:80` (local forward)
/// - `R:9090:127.0.0.1:3000` (remote forward)
/// - `D:1080` (dynamic SOCKS5)
pub fn parse_port_forward_specs(input: &str) -> Vec<PortForwardRule> {
    let mut out = Vec::new();
    for raw in input.split([',', ';', '\n']).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let parts: Vec<&str> = raw.split(':').map(|s| s.trim()).collect();
        match parts.as_slice() {
            [kind_s, bind_s, host, tport_s] => {
                let kind = match kind_s.to_ascii_uppercase().as_str() {
                    "L" | "LOCAL" => Some(PortForwardKind::Local),
                    "R" | "REMOTE" => Some(PortForwardKind::Remote),
                    _ => None,
                };
                if let (Some(kind), Ok(bind_port), Ok(target_port)) =
                    (kind, bind_s.parse::<u16>(), tport_s.parse::<u16>())
                {
                    if !host.is_empty() {
                        out.push(PortForwardRule {
                            kind,
                            bind_port,
                            target_host: (*host).to_string(),
                            target_port,
                        });
                    }
                }
            }
            [kind_s, bind_s] if matches!(kind_s.to_ascii_uppercase().as_str(), "D" | "DYNAMIC" | "SOCKS5") => {
                if let Ok(bind_port) = bind_s.parse::<u16>() {
                    out.push(PortForwardRule {
                        kind: PortForwardKind::Dynamic,
                        bind_port,
                        target_host: String::new(),
                        target_port: 0,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

pub fn format_port_forward_specs(rules: &[PortForwardRule]) -> String {
    rules
        .iter()
        .map(PortForwardRule::to_spec)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HighlightColor {
    Red,
    Amber,
    Green,
    Blue,
    Purple,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HighlightRule {
    pub keyword: String,
    pub color: HighlightColor,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

pub fn default_highlight_rules() -> Vec<HighlightRule> {
    vec![
        HighlightRule { keyword: "ERROR".into(), color: HighlightColor::Red, enabled: true },
        HighlightRule { keyword: "FATAL".into(), color: HighlightColor::Red, enabled: true },
        HighlightRule { keyword: "Exception".into(), color: HighlightColor::Red, enabled: true },
        HighlightRule { keyword: "FAILED".into(), color: HighlightColor::Red, enabled: true },
        HighlightRule { keyword: "WARN".into(), color: HighlightColor::Amber, enabled: true },
        HighlightRule { keyword: "WARNING".into(), color: HighlightColor::Amber, enabled: true },
        HighlightRule { keyword: "SUCCESS".into(), color: HighlightColor::Green, enabled: true },
        HighlightRule { keyword: "READY".into(), color: HighlightColor::Green, enabled: true },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    Password,
    PrivateKey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionProfile {
    pub id: String,
    pub name: String,
    pub group: String,
    pub kind: SessionKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_method: AuthMethod,
    pub password: Option<String>,
    pub private_key_path: Option<String>,
    /// Optional bastion/jump host (`name` of another saved profile, or `user@host[:port]`).
    #[serde(default)]
    pub proxy_jump: Option<String>,
    /// Optional SSH port forwarding rules (`-L`, `-R`, `-D`).
    #[serde(default)]
    pub port_forwards: Vec<PortForwardRule>,
    /// Serial port baud rate (only used when `kind == SessionKind::Serial`).
    #[serde(default = "default_baud_rate")]
    pub baud_rate: u32,
}

impl SessionProfile {
    pub fn local_default() -> Self {
        Self {
            id: "local-zsh".to_string(),
            name: "本地终端 (Zsh)".to_string(),
            group: "本地".to_string(),
            kind: SessionKind::LocalShell,
            host: "localhost".to_string(),
            port: 0,
            username: std::env::var("USER").unwrap_or_else(|_| "user".to_string()),
            auth_method: AuthMethod::Password,
            password: None,
            private_key_path: None,
            proxy_jump: None,
            port_forwards: Vec::new(),
            baud_rate: default_baud_rate(),
        }
    }

    pub fn new_ssh(
        name: impl Into<String>,
        group: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        auth_method: AuthMethod,
        password: Option<String>,
        private_key_path: Option<String>,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            group: group.into(),
            kind: SessionKind::Ssh,
            host: host.into(),
            port,
            username: username.into(),
            auth_method,
            password,
            private_key_path,
            proxy_jump: None,
            port_forwards: Vec::new(),
            baud_rate: default_baud_rate(),
        }
    }
}

pub fn format_host(host: &str, mask: bool) -> String {
    if !mask {
        return host.to_string();
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok()) {
        format!("{}.{}.*.*", parts[0], parts[1])
    } else {
        host.to_string()
    }
}

pub fn config_path() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("weshell").join("sessions.json")
}

/// Where the file manager / drawer docks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrawerPosition {
    Right,
    Bottom,
}

impl Default for DrawerPosition {
    fn default() -> Self {
        DrawerPosition::Right
    }
}

/// Right-click behavior in the terminal canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RightClickMode {
    /// Open customizable context menu (default).
    Menu,
    /// Xshell / PuTTY style: copy when text is selected, otherwise paste immediately.
    SmartCopyPaste,
}

impl Default for RightClickMode {
    fn default() -> Self {
        Self::Menu
    }
}

/// Customizable terminal right-click context menu action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextMenuAction {
    Copy,
    Paste,
    Find,
    FinderMode,
    OpenUrl,
    SelectAll,
    ClearScreen,
    SplitRight,
    SplitDown,
    ClosePane,
}

impl ContextMenuAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Copy => "复制",
            Self::Paste => "粘贴",
            Self::Find => "搜索日志",
            Self::FinderMode => "访达文件模式",
            Self::OpenUrl => "打开链接",
            Self::SelectAll => "全选当前屏",
            Self::ClearScreen => "清空屏幕",
            Self::SplitRight => "向右分屏",
            Self::SplitDown => "向下分屏",
            Self::ClosePane => "关闭当前窗格",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextMenuItemPref {
    pub action: ContextMenuAction,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

pub fn default_context_menu_items() -> Vec<ContextMenuItemPref> {
    [
        ContextMenuAction::Copy,
        ContextMenuAction::Paste,
        ContextMenuAction::Find,
        ContextMenuAction::FinderMode,
        ContextMenuAction::OpenUrl,
        ContextMenuAction::SelectAll,
        ContextMenuAction::ClearScreen,
        ContextMenuAction::SplitRight,
        ContextMenuAction::SplitDown,
        ContextMenuAction::ClosePane,
    ]
    .into_iter()
    .map(|action| ContextMenuItemPref {
        action,
        enabled: true,
    })
    .collect()
}

/// App preferences (theme, font, drawer, …). Stored next to the session
/// config as `preferences.json`; a missing file or missing fields fall
/// back to the defaults below, so old installs keep working.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub theme: ThemeId,
    pub font_size_px: f32,
    #[serde(default = "default_font_family")]
    pub font_family: String,
    pub cursor_style: CursorStyle,
    pub ip_mode: IpDisplayMode,
    pub show_local_files: bool,
    pub drawer_position: DrawerPosition,
    /// Download target directory. `Some("~/Downloads")` by default;
    /// `None` means "ask every time" (a folder picker pops up on each
    /// download). Stored as entered (a leading `~` is expanded on use).
    #[serde(default = "default_download_dir")]
    pub download_dir: Option<String>,
    /// Keyword highlight sets (ERROR / WARN / SUCCESS …) in terminal output.
    #[serde(default = "default_true")]
    pub highlight_enabled: bool,
    #[serde(default = "default_highlight_rules")]
    pub highlight_rules: Vec<HighlightRule>,
    /// Automatically record session output to `weshell/logs/`.
    #[serde(default)]
    pub session_logging: bool,
    /// Reject SSH connections if a previously trusted host key changes (MITM protection).
    #[serde(default = "default_true")]
    pub strict_host_key: bool,
    /// Copy selected terminal text to clipboard automatically on mouse release (Xshell / iTerm2 style).
    #[serde(default)]
    pub copy_on_select: bool,
    /// Right-click behavior inside the terminal canvas.
    #[serde(default)]
    pub right_click_mode: RightClickMode,
    /// Ordered, toggleable terminal right-click context menu items.
    #[serde(default = "default_context_menu_items")]
    pub context_menu_items: Vec<ContextMenuItemPref>,
    /// Show live command & path autosuggestions while typing at a shell prompt.
    #[serde(default = "default_true")]
    pub autosuggest_enabled: bool,
}

fn default_font_family() -> String {
    #[cfg(target_os = "macos")]
    {
        "Menlo".to_string()
    }
    #[cfg(target_os = "windows")]
    {
        "Consolas".to_string()
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        "DejaVu Sans Mono".to_string()
    }
}

fn default_download_dir() -> Option<String> {
    Some("~/Downloads".to_string())
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: ThemeId::MacOsLight,
            font_size_px: 13.5,
            font_family: default_font_family(),
            cursor_style: CursorStyle::Beam,
            ip_mode: IpDisplayMode::Masked,
            show_local_files: true,
            drawer_position: DrawerPosition::Right,
            download_dir: default_download_dir(),
            highlight_enabled: true,
            highlight_rules: default_highlight_rules(),
            session_logging: false,
            strict_host_key: true,
            copy_on_select: false,
            right_click_mode: RightClickMode::Menu,
            context_menu_items: default_context_menu_items(),
            autosuggest_enabled: true,
        }
    }
}

pub fn preferences_path() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("weshell").join("preferences.json")
}

pub fn load_preferences() -> Preferences {
    let mut prefs: Preferences = match fs::read_to_string(preferences_path()) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => Preferences::default(),
    };
    // Backfill any newly added context menu actions into older preferences files.
    for def in default_context_menu_items() {
        if !prefs.context_menu_items.iter().any(|it| it.action == def.action) {
            prefs.context_menu_items.push(def);
        }
    }
    prefs
}

pub fn save_preferences(prefs: &Preferences) -> anyhow::Result<()> {
    let path = preferences_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(prefs)?;
    fs::write(path, json)?;
    Ok(())
}

/// Transfer history lives next to the session config (same directory,
/// separate file so the session format is untouched).
pub fn transfer_history_path() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("weshell").join("transfers.json")
}

pub fn load_transfer_history() -> Vec<TransferRecord> {
    match fs::read_to_string(transfer_history_path()) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub fn save_transfer_history(records: &[TransferRecord]) -> anyhow::Result<()> {
    let path = transfer_history_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(records)?;
    fs::write(path, json)?;
    Ok(())
}

fn matches_pattern(alias: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return alias.starts_with(prefix);
    }
    if let Some(suffix) = pattern.strip_prefix('*') {
        return alias.ends_with(suffix);
    }
    alias == pattern
}

/// Returns true when an `~/.ssh/config` entry is a Git code-hosting endpoint
/// (e.g. `github.com`, `ssh.github.com`, `gitlab.com`, `gitee.com`, `git@*`)
/// rather than an interactive SSH shell host.
pub fn is_git_hosting_ssh_entry(alias: &str, hostname: &str, username: &str) -> bool {
    let a = alias.trim().to_ascii_lowercase();
    let h = hostname.trim().to_ascii_lowercase();
    let u = username.trim().to_ascii_lowercase();

    const GIT_HOSTS: &[&str] = &[
        "github.com",
        "ssh.github.com",
        "gitlab.com",
        "altssh.gitlab.com",
        "gitee.com",
        "bitbucket.org",
        "altssh.bitbucket.org",
        "codeberg.org",
        "git.sr.ht",
        "ssh.dev.azure.com",
        "vs-ssh.visualstudio.com",
        "e.coding.net",
        "codeup.aliyun.com",
        "git.coding.net",
        "git.code.tencent.com",
        "git.weixin.qq.com",
        "cnb.cool",
    ];

    let matches_git_domain = |s: &str| -> bool {
        GIT_HOSTS.iter().any(|g| {
            s == *g
                || s.ends_with(&format!(".{g}"))
                || s.starts_with(&format!("{g}-"))
                || s.starts_with(&format!("{g}_"))
        }) || s.starts_with("git-codecommit.")
    };

    if matches_git_domain(&h) || matches_git_domain(&a) {
        return true;
    }
    if u == "git"
        && (h.contains("git")
            || a.contains("git")
            || h.contains("github")
            || a.contains("github")
            || h.contains("gitlab")
            || a.contains("gitlab")
            || h.contains("gitee")
            || a.contains("gitee")
            || h.contains("codeup")
            || a.contains("codeup"))
    {
        return true;
    }
    false
}

/// Deduplicate SSH Config profiles that point to the exact same `(username, host, port)`
/// (e.g. `no1` and `82.156.136.111` both targeting `root@82.156.136.111:22`),
/// preferring a friendly named alias over a raw IP/hostname alias.
pub fn deduplicate_ssh_config_profiles(profiles: Vec<SessionProfile>) -> Vec<SessionProfile> {
    let mut best_by_target: std::collections::BTreeMap<(String, String, u16), usize> =
        std::collections::BTreeMap::new();
    let mut out: Vec<SessionProfile> = Vec::with_capacity(profiles.len());

    let is_raw_host_name = |p: &SessionProfile| -> bool {
        p.name.eq_ignore_ascii_case(&p.host) || p.name.parse::<std::net::IpAddr>().is_ok()
    };

    for prof in profiles {
        if !(prof.id.starts_with("sshcfg-") && prof.group == "SSH Config 导入") {
            out.push(prof);
            continue;
        }
        let key = (
            prof.username.to_ascii_lowercase(),
            prof.host.to_ascii_lowercase(),
            prof.port,
        );
        if let Some(&existing_idx) = best_by_target.get(&key) {
            if is_raw_host_name(&out[existing_idx]) && !is_raw_host_name(&prof) {
                out[existing_idx] = prof;
            }
        } else {
            let idx = out.len();
            best_by_target.insert(key, idx);
            out.push(prof);
        }
    }
    out
}

pub fn import_ssh_config() -> Vec<SessionProfile> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let ssh_cfg = home.join(".ssh").join("config");
    let Ok(content) = fs::read_to_string(ssh_cfg) else {
        return Vec::new();
    };

    #[derive(Default, Clone)]
    struct Block {
        patterns: Vec<String>,
        hostname: Option<String>,
        port: Option<u16>,
        user: Option<String>,
        identity_file: Option<String>,
        proxy_jump: Option<String>,
    }

    let mut blocks: Vec<Block> = Vec::new();
    let mut current: Option<Block> = None;

    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, |c: char| c.is_whitespace() || c == '=');
        let key = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let val = parts
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .to_string();
        if val.is_empty() {
            continue;
        }

        if key == "host" {
            if let Some(b) = current.take() {
                blocks.push(b);
            }
            let patterns = val.split_whitespace().map(|s| s.to_string()).collect();
            current = Some(Block {
                patterns,
                ..Default::default()
            });
        } else if let Some(ref mut b) = current {
            match key.as_str() {
                "hostname" => b.hostname = Some(val),
                "port" => {
                    if let Ok(p) = val.parse::<u16>() {
                        b.port = Some(p);
                    }
                }
                "user" => b.user = Some(val),
                "identityfile" => b.identity_file = Some(val),
                "proxyjump" => b.proxy_jump = Some(val),
                _ => {}
            }
        }
    }
    if let Some(b) = current {
        blocks.push(b);
    }

    let mut aliases: Vec<String> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for b in &blocks {
        for p in &b.patterns {
            if !p.contains('*') && !p.contains('?') && seen.insert(p.clone()) {
                aliases.push(p.clone());
            }
        }
    }

    let default_user = std::env::var("USER").unwrap_or_else(|_| "root".to_string());
    let mut out = Vec::new();

    for alias in aliases {
        let mut hostname: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut user: Option<String> = None;
        let mut identity_file: Option<String> = None;
        let mut proxy_jump: Option<String> = None;

        // OpenSSH rule: first matching value wins across all matching Host blocks
        for b in &blocks {
            if b.patterns.iter().any(|p| matches_pattern(&alias, p)) {
                if hostname.is_none() {
                    hostname = b.hostname.clone();
                }
                if port.is_none() {
                    port = b.port;
                }
                if user.is_none() {
                    user = b.user.clone();
                }
                if identity_file.is_none() {
                    identity_file = b.identity_file.clone();
                }
                if proxy_jump.is_none() {
                    proxy_jump = b.proxy_jump.clone();
                }
            }
        }

        let target_host = hostname.unwrap_or_else(|| alias.clone());
        let target_user = user.unwrap_or_else(|| default_user.clone());
        if is_git_hosting_ssh_entry(&alias, &target_host, &target_user) {
            continue;
        }
        let key_path = identity_file.or_else(|| Some("~/.ssh/id_ed25519".to_string()));

        out.push(SessionProfile {
            id: format!("sshcfg-{alias}"),
            name: alias,
            group: "SSH Config 导入".to_string(),
            kind: SessionKind::Ssh,
            host: target_host,
            port: port.unwrap_or(22),
            username: target_user,
            auth_method: AuthMethod::PrivateKey,
            password: None,
            private_key_path: key_path,
            proxy_jump,
            port_forwards: Vec::new(),
            baud_rate: default_baud_rate(),
        });
    }

    deduplicate_ssh_config_profiles(out)
}

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "com.mikoyeah.weshell.ssh";

/// Derive a machine-local keystream using SHA-256 so stored passwords are
/// never written in plaintext even on platforms without macOS Keychain.
fn vault_xor(profile_id: &str, data: &[u8]) -> Vec<u8> {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "weshell".to_string());
    let home = dirs::home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out = Vec::with_capacity(data.len());
    let mut counter: u32 = 0;
    while out.len() < data.len() {
        let mut h = Sha256::new();
        h.update(b"weshell-vault-v1:");
        h.update(user.as_bytes());
        h.update(b":");
        h.update(home.as_bytes());
        h.update(b":");
        h.update(profile_id.as_bytes());
        h.update(counter.to_le_bytes());
        let block = h.finalize();
        for &b in &block {
            if out.len() == data.len() {
                break;
            }
            out.push(data[out.len()] ^ b);
        }
        counter = counter.wrapping_add(1);
    }
    out
}

fn encrypt_password(profile_id: &str, plain: &str) -> String {
    let cipher = vault_xor(profile_id, plain.as_bytes());
    let hex: String = cipher.iter().map(|b| format!("{b:02x}")).collect();
    format!("enc:v1:{hex}")
}

fn decrypt_password(profile_id: &str, stored: &str) -> String {
    let Some(hex) = stored.strip_prefix("enc:v1:") else {
        return stored.to_string();
    };
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .filter_map(|i| hex.get(i..i + 2).and_then(|s| u8::from_str_radix(s, 16).ok()))
        .collect();
    let plain = vault_xor(profile_id, &bytes);
    String::from_utf8(plain).unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn keychain_set(profile_id: &str, password: &str) -> bool {
    std::process::Command::new("/usr/bin/security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            profile_id,
            "-w",
            password,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn keychain_get(profile_id: &str) -> Option<String> {
    let out = std::process::Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            profile_id,
            "-w",
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .trim_end_matches(['\r', '\n'])
            .to_string(),
    )
}

#[cfg(target_os = "macos")]
pub fn delete_profile_secret(profile_id: &str) {
    let _ = std::process::Command::new("/usr/bin/security")
        .args([
            "delete-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            profile_id,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(target_os = "macos"))]
pub fn delete_profile_secret(_profile_id: &str) {}

pub fn session_logs_dir() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("weshell").join("logs")
}

pub fn known_hosts_path() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("weshell").join("known_hosts.json")
}

pub fn load_known_hosts() -> BTreeMap<String, String> {
    match fs::read_to_string(known_hosts_path()) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => BTreeMap::new(),
    }
}

pub fn save_known_hosts(map: &BTreeMap<String, String>) -> anyhow::Result<()> {
    let path = known_hosts_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(map)?)?;
    Ok(())
}

pub fn clear_known_hosts() -> anyhow::Result<()> {
    save_known_hosts(&BTreeMap::new())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyCheck {
    /// Previously trusted and matches.
    Trusted,
    /// First time seeing this host (TOFU) — recorded automatically.
    NewlyTrusted,
    /// Fingerprint changed! Contains `(expected, received)`.
    Changed { expected: String, received: String },
}

pub fn verify_or_trust_host_key(
    host: &str,
    port: u16,
    fingerprint: &str,
    strict: bool,
) -> HostKeyCheck {
    let key = format!("{host}:{port}");
    let mut map = load_known_hosts();
    match map.get(&key) {
        Some(existing) if existing == fingerprint => HostKeyCheck::Trusted,
        Some(existing) => {
            if !strict {
                map.insert(key, fingerprint.to_string());
                let _ = save_known_hosts(&map);
                HostKeyCheck::NewlyTrusted
            } else {
                HostKeyCheck::Changed {
                    expected: existing.clone(),
                    received: fingerprint.to_string(),
                }
            }
        }
        None => {
            map.insert(key, fingerprint.to_string());
            let _ = save_known_hosts(&map);
            HostKeyCheck::NewlyTrusted
        }
    }
}

pub fn load_profiles() -> Vec<SessionProfile> {
    let path = config_path();
    let mut profiles = if let Ok(content) = fs::read_to_string(&path) {
        serde_json::from_str::<Vec<SessionProfile>>(&content).unwrap_or_default()
    } else {
        Vec::new()
    };

    // Hydrate secrets from macOS Keychain or encrypted vault blobs.
    for p in &mut profiles {
        if let Some(raw) = p.password.clone() {
            if raw == "__keychain__" {
                #[cfg(target_os = "macos")]
                {
                    p.password = keychain_get(&p.id);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    p.password = None;
                }
            } else if raw.starts_with("enc:v1:") {
                p.password = Some(decrypt_password(&p.id, &raw));
            }
        }
    }

    // Prune previously auto-imported Git code-hosting entries (e.g. github.com,
    // github.com-mikoyeah) and duplicate raw-IP aliases pointing to the same
    // user@host:port in `SSH Config 导入`.
    let before_len = profiles.len();
    profiles.retain(|p| {
        !(p.id.starts_with("sshcfg-")
            && p.group == "SSH Config 导入"
            && is_git_hosting_ssh_entry(&p.name, &p.host, &p.username))
    });
    profiles = deduplicate_ssh_config_profiles(profiles);
    if profiles.len() != before_len {
        let _ = save_profiles(&profiles);
    }

    if profiles.is_empty() {
        let imported = import_ssh_config();
        if !imported.is_empty() {
            profiles = imported;
        } else {
            profiles.push(SessionProfile::local_default());
        }
        let _ = save_profiles(&profiles);
    }

    profiles
}

pub fn save_profiles(profiles: &[SessionProfile]) -> anyhow::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut sanitized: Vec<SessionProfile> = profiles.to_vec();
    for p in &mut sanitized {
        if let Some(pwd) = p.password.clone() {
            if !pwd.is_empty() && pwd != "__keychain__" && !pwd.starts_with("enc:v1:") {
                #[cfg(target_os = "macos")]
                {
                    if keychain_set(&p.id, &pwd) {
                        p.password = Some("__keychain__".to_string());
                    } else {
                        p.password = Some(encrypt_password(&p.id, &pwd));
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    p.password = Some(encrypt_password(&p.id, &pwd));
                }
            }
        }
    }
    let json = serde_json::to_string_pretty(&sanitized)?;
    fs::write(path, json)?;
    Ok(())
}

/// Persisted shell command history for terminal autosuggestions (`history.json`).
/// Persisted shell command history keyed by host (`"local"` or `"user@host:port"`),
/// so local macOS `~/.zsh_history` never pollutes remote Linux SSH servers.
fn command_history_path() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("weshell").join("history_by_host.json")
}

fn is_sensitive_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("api_key")
        || lower.contains("ghp_")
        || lower.contains("gho_")
}

/// Read recent shell commands from local `~/.zsh_history` and `~/.bash_history`
/// (most recent first, stripping zsh extended `: timestamp:0;` prefixes).
/// Used ONLY for Local Shell panes — never leaked onto remote SSH servers.
fn import_local_shell_history(limit: usize) -> Vec<String> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for file in [".zsh_history", ".bash_history"] {
        let Ok(bytes) = fs::read(home.join(file)) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for raw in text.lines().rev() {
            let line = if let Some(rest) = raw.strip_prefix(": ") {
                rest.split_once(';').map(|(_, c)| c).unwrap_or(raw)
            } else {
                raw
            };
            let cmd = line.trim();
            if cmd.len() < 2 || cmd.len() > 240 || cmd.contains('\n') || is_sensitive_command(cmd) {
                continue;
            }
            out.push(cmd.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

pub fn load_command_history_map() -> std::collections::BTreeMap<String, Vec<String>> {
    let mut map: std::collections::BTreeMap<String, Vec<String>> =
        fs::read_to_string(command_history_path())
            .ok()
            .and_then(|data| serde_json::from_str(&data).ok())
            .unwrap_or_default();

    let local_entry = map.entry("local".to_string()).or_default();
    let mut seen: std::collections::HashSet<String> = local_entry.iter().cloned().collect();
    for cmd in import_local_shell_history(600) {
        if seen.insert(cmd.clone()) {
            local_entry.push(cmd);
        }
        if local_entry.len() >= 800 {
            break;
        }
    }
    map
}

pub fn save_command_history_map(
    map: &std::collections::BTreeMap<String, Vec<String>>,
) -> anyhow::Result<()> {
    let path = command_history_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(map)?;
    fs::write(path, json)?;
    Ok(())
}

/// User-customizable command snippet persisted in `snippets.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserSnippet {
    pub id: String,
    pub title: String,
    pub command: String,
}

pub fn default_snippets() -> Vec<UserSnippet> {
    let presets: &[(&str, &str)] = &[
        ("查看系统资源 (top)", "top\n"),
        ("磁盘使用情况", "df -h\n"),
        ("内存与负载", "uptime && free -h 2>/dev/null || vm_stat\n"),
        ("监听端口列表", "ss -tulnp 2>/dev/null || lsof -iTCP -sTCP:LISTEN -P -n\n"),
        ("Docker 容器状态", "docker ps --format 'table {{.Names}}\\t{{.Status}}\\t{{.Ports}}'\n"),
        ("最近系统日志", "journalctl -n 50 --no-pager 2>/dev/null || tail -n 50 /var/log/syslog\n"),
        ("Nginx 测试并重载", "nginx -t && systemctl reload nginx\n"),
        ("列出当前目录", "ls -lah\n"),
    ];
    presets
        .iter()
        .enumerate()
        .map(|(i, (title, cmd))| UserSnippet {
            id: format!("builtin-{i}"),
            title: (*title).to_string(),
            command: (*cmd).to_string(),
        })
        .collect()
}

pub fn snippets_path() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("weshell").join("snippets.json")
}

pub fn load_snippets() -> Vec<UserSnippet> {
    match fs::read_to_string(snippets_path()) {
        Ok(content) => serde_json::from_str::<Vec<UserSnippet>>(&content)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(default_snippets),
        Err(_) => default_snippets(),
    }
}

pub fn save_snippets(snippets: &[UserSnippet]) -> anyhow::Result<()> {
    let path = snippets_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(snippets)?;
    fs::write(path, json)?;
    Ok(())
}

/// Encrypted cross-device config sync bundle (AES-256-GCM + iterated SHA-256 KDF).
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncBundle {
    pub version: u32,
    pub profiles: Vec<SessionProfile>,
    pub preferences: Preferences,
    pub snippets: Vec<UserSnippet>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedSyncEnvelope {
    format: String,
    salt_b64: String,
    nonce_b64: String,
    ciphertext_b64: String,
}

#[allow(dead_code)]
fn derive_sync_key(passphrase: &str, salt: &[u8; 16]) -> [u8; 32] {
    let mut hash = {
        let mut h = Sha256::new();
        h.update(b"weshell-sync-v1:");
        h.update(salt);
        h.update(passphrase.as_bytes());
        let d = h.finalize();
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&d);
        arr
    };
    for _ in 0..100_000u32 {
        let mut h = Sha256::new();
        h.update(&hash);
        h.update(salt);
        let d = h.finalize();
        hash.copy_from_slice(&d);
    }
    hash
}

#[allow(dead_code)]
pub fn export_encrypted_sync_bundle(
    bundle: &SyncBundle,
    passphrase: &str,
) -> anyhow::Result<String> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    use base64::Engine as _;

    if passphrase.is_empty() {
        anyhow::bail!("加密口令不能为空");
    }
    let salt: [u8; 16] = *Uuid::new_v4().as_bytes();
    let nonce_uuid = Uuid::new_v4();
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(&nonce_uuid.as_bytes()[..12]);

    let key_bytes = derive_sync_key(passphrase, &salt);
    let cipher = Aes256Gcm::new_from_slice(&key_bytes)
        .map_err(|_| anyhow::anyhow!("初始化加密器失败"))?;
    let plaintext = serde_json::to_vec(bundle)?;
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce_bytes), plaintext.as_ref())
        .map_err(|_| anyhow::anyhow!("AES-256-GCM 加密失败"))?;

    let env = EncryptedSyncEnvelope {
        format: "weshell-sync-v1".to_string(),
        salt_b64: base64::engine::general_purpose::STANDARD.encode(salt),
        nonce_b64: base64::engine::general_purpose::STANDARD.encode(nonce_bytes),
        ciphertext_b64: base64::engine::general_purpose::STANDARD.encode(ciphertext),
    };
    Ok(serde_json::to_string_pretty(&env)?)
}

#[allow(dead_code)]
pub fn import_encrypted_sync_bundle(
    encoded: &str,
    passphrase: &str,
) -> anyhow::Result<SyncBundle> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    use base64::Engine as _;

    let env: EncryptedSyncEnvelope = serde_json::from_str(encoded)?;
    if env.format != "weshell-sync-v1" {
        anyhow::bail!("不支持的同步包格式：{}", env.format);
    }
    let salt_vec = base64::engine::general_purpose::STANDARD.decode(&env.salt_b64)?;
    let nonce_vec = base64::engine::general_purpose::STANDARD.decode(&env.nonce_b64)?;
    let ct_vec = base64::engine::general_purpose::STANDARD.decode(&env.ciphertext_b64)?;
    if salt_vec.len() != 16 || nonce_vec.len() != 12 {
        anyhow::bail!("同步包元数据损坏");
    }
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&salt_vec);
    let key_bytes = derive_sync_key(passphrase, &salt);
    let cipher = Aes256Gcm::new_from_slice(&key_bytes)
        .map_err(|_| anyhow::anyhow!("初始化解密器失败"))?;
    let mut nonce_arr = [0u8; 12];
    nonce_arr.copy_from_slice(&nonce_vec);
    let plaintext = cipher
        .decrypt(&Nonce::from(nonce_arr), ct_vec.as_ref())
        .map_err(|_| anyhow::anyhow!("解密失败：口令错误或文件已篡改"))?;
    let bundle: SyncBundle = serde_json::from_slice(&plaintext)?;
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_and_mosh_session_kinds_round_trip() {
        let mut p = SessionProfile::local_default();
        p.kind = SessionKind::Serial;
        p.host = "/dev/cu.usbserial-0001".into();
        p.baud_rate = 115200;
        let json = serde_json::to_string(&p).unwrap();
        let parsed: SessionProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.kind, SessionKind::Serial);
        assert_eq!(parsed.baud_rate, 115200);

        p.kind = SessionKind::Mosh;
        let json2 = serde_json::to_string(&p).unwrap();
        let parsed2: SessionProfile = serde_json::from_str(&json2).unwrap();
        assert_eq!(parsed2.kind, SessionKind::Mosh);
    }

    #[test]
    fn encrypted_sync_bundle_round_trip_and_wrong_passphrase() {
        let bundle = SyncBundle {
            version: 1,
            profiles: vec![SessionProfile::local_default()],
            preferences: Preferences::default(),
            snippets: default_snippets(),
        };
        let enc = export_encrypted_sync_bundle(&bundle, "s3cr3t-pass").unwrap();
        assert!(enc.contains("weshell-sync-v1"));
        assert!(!enc.contains("local-zsh"));

        let dec = import_encrypted_sync_bundle(&enc, "s3cr3t-pass").unwrap();
        assert_eq!(dec.profiles.len(), 1);
        assert_eq!(dec.profiles[0].id, "local-zsh");
        assert_eq!(dec.snippets.len(), bundle.snippets.len());

        assert!(import_encrypted_sync_bundle(&enc, "wrong-pass").is_err());
    }

    #[test]
    fn git_hosting_ssh_entries_are_filtered() {
        assert!(is_git_hosting_ssh_entry("github.com", "ssh.github.com", "git"));
        assert!(is_git_hosting_ssh_entry(
            "github.com-mikoyeah",
            "ssh.github.com",
            "git"
        ));
        assert!(is_git_hosting_ssh_entry("gitlab.com", "gitlab.com", "git"));
        assert!(is_git_hosting_ssh_entry("gitee", "gitee.com", "git"));
        assert!(is_git_hosting_ssh_entry(
            "my-gitlab",
            "git.internal.corp",
            "git"
        ));
        assert!(!is_git_hosting_ssh_entry("dev82", "10.216.10.82", "root"));
        assert!(!is_git_hosting_ssh_entry("comp", "10.144.144.6", "znroot"));
        assert!(!is_git_hosting_ssh_entry("no1", "82.156.136.111", "root"));
    }

    #[test]
    fn ssh_config_deduplicates_raw_ip_when_named_alias_exists() {
        let mut p1 = SessionProfile::local_default();
        p1.id = "sshcfg-82.156.136.111".into();
        p1.name = "82.156.136.111".into();
        p1.group = "SSH Config 导入".into();
        p1.kind = SessionKind::Ssh;
        p1.host = "82.156.136.111".into();
        p1.username = "root".into();
        p1.port = 22;

        let mut p2 = p1.clone();
        p2.id = "sshcfg-no1".into();
        p2.name = "no1".into();

        let deduped = deduplicate_ssh_config_profiles(vec![p1, p2]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].name, "no1");
    }
}
