//! In-app updates via GitHub Releases.
//!
//! Flow: pushing a `v*` tag triggers CI, which builds all platforms
//! and creates a **draft** Release. Nothing reaches clients while it
//! is a draft — `GET /repos/{owner}/{repo}/releases/latest` only ever
//! returns the newest *published* release, so the update becomes
//! visible exactly when the maintainer clicks Publish.
//!
//! The client checks that endpoint (silently at startup, or from
//! Settings → 关于）, and only downloads / installs after the user
//! clicks 下载并升级. The platform asset's SHA-256 (the API's
//! `digest` field, falling back to the release's `SHA256SUMS.txt`)
//! is verified before anything is replaced; a mismatch deletes the
//! download and aborts. Replacement keeps the old binary as `.bak`
//! and rolls back on failure.
//!
//! HTTPS is done by the system `curl` (present on macOS, Windows 10+
//! and mainstream Linux) instead of a bundled HTTP/TLS stack: the
//! binary stays lean and certificate handling is the OS's. If curl
//! is missing, checking fails with a clear message and nothing else
//! is affected.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Version of this build, from Cargo.toml.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// GitHub repository hosting WeShell releases (`owner/repo`).
pub const RELEASE_REPO: &str = "MikoYeah/WeShell";

/// Optional tag prefix for WeShell releases (also accepts plain `v*` tags).
pub const TAG_PREFIX: &str = "weshell-v";

/// Releases list endpoint (filtered client-side by `TAG_PREFIX` and
/// `!draft && !prerelease`). Overridable via `WESHELL_UPDATE_API` for
/// local testing against a mock server.
fn default_update_api() -> String {
    format!("https://api.github.com/repos/{RELEASE_REPO}/releases?per_page=30")
}

fn update_api_url() -> String {
    std::env::var("WESHELL_UPDATE_API").unwrap_or_else(|_| default_update_api())
}

/// Release asset name for this platform, matching the CI packaging
/// matrix in `.github/workflows/release.yml`.
pub fn platform_asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("weshell-macos-arm64.tar.gz"),
        ("macos", "x86_64") => Some("weshell-macos-x64.tar.gz"),
        ("windows", "x86_64") => Some("weshell-windows-x64.zip"),
        ("linux", "x86_64") => Some("weshell-linux-x64.tar.gz"),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    /// Release version without the leading `v`, e.g. `0.2.0`.
    pub version: String,
    /// Release notes (the Release body), may be empty.
    pub notes: String,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    /// Expected SHA-256 (hex) of the asset archive, if known.
    pub sha256: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ReleaseEntry {
    /// Release version without leading `v`, e.g. `0.1.1`.
    pub version: String,
    /// Release date formatted as `YYYY-MM-DD`, if provided by GitHub.
    pub published_at: String,
    /// Release notes markdown body.
    pub notes: String,
    /// GitHub Release page URL.
    pub html_url: String,
}

#[derive(Debug, Clone)]
pub struct UpdateCheckOutcome {
    /// Strictly newer release available for upgrade, if any.
    pub update: Option<UpdateInfo>,
    /// All published WeShell releases ordered newest-first (for cumulative changelog).
    pub releases: Vec<ReleaseEntry>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    /// `sha256:<hex>` on newer GitHub API responses.
    #[serde(default)]
    digest: Option<String>,
}

/// Parse `v1.2.3` / `1.2.3` into comparable numeric components.
/// A `-prerelease` / `+build` suffix is ignored for ordering (our
/// tags are plain releases).
fn version_parts(v: &str) -> Vec<u64> {
    let core = v.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next().unwrap_or(core);
    core.split('.')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect()
}

/// True when `remote` is a strictly newer version than `current`.
pub fn is_newer(remote: &str, current: &str) -> bool {
    let r = version_parts(remote);
    let c = version_parts(current);
    for i in 0..r.len().max(c.len()) {
        let (a, b) = (
            r.get(i).copied().unwrap_or(0),
            c.get(i).copied().unwrap_or(0),
        );
        if a != b {
            return a > b;
        }
    }
    false
}

/// Parse macOS `scutil --proxy` output into a curl-compatible proxy URL
/// (e.g. `http://127.0.0.1:7890` or `socks5h://127.0.0.1:7891`).
fn parse_macos_scutil_proxy(output: &str) -> Option<String> {
    let mut vals: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for line in output.lines() {
        if let Some((k, v)) = line.split_once(':') {
            vals.insert(k.trim(), v.trim());
        }
    }
    if vals.get("HTTPSEnable").copied() == Some("1") {
        if let (Some(h), Some(p)) = (vals.get("HTTPSProxy"), vals.get("HTTPSPort")) {
            if !h.is_empty() && !p.is_empty() && *p != "0" {
                return Some(format!("http://{h}:{p}"));
            }
        }
    }
    if vals.get("HTTPEnable").copied() == Some("1") {
        if let (Some(h), Some(p)) = (vals.get("HTTPProxy"), vals.get("HTTPPort")) {
            if !h.is_empty() && !p.is_empty() && *p != "0" {
                return Some(format!("http://{h}:{p}"));
            }
        }
    }
    if vals.get("SOCKSEnable").copied() == Some("1") {
        if let (Some(h), Some(p)) = (vals.get("SOCKSProxy"), vals.get("SOCKSPort")) {
            if !h.is_empty() && !p.is_empty() && *p != "0" {
                return Some(format!("socks5h://{h}:{p}"));
            }
        }
    }
    None
}

/// Detect the active proxy for `curl`, since macOS `.app` bundles launched from
/// Finder and Windows GUI apps do not automatically pass OS proxy settings to `curl`.
fn detect_system_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(v) = std::env::var(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("scutil").arg("--proxy").output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(p) = parse_macos_scutil_proxy(&text) {
                    return Some(p);
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let reg = Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Ok(out) = reg {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let enabled = text.lines().any(|l| {
                    l.contains("ProxyEnable") && (l.contains("0x1") || l.trim().ends_with('1'))
                });
                if enabled {
                    for line in text.lines() {
                        if line.contains("ProxyServer") {
                            if let Some(raw) = line.split_whitespace().last() {
                                let host_port = raw
                                    .split(';')
                                    .find_map(|seg| seg.strip_prefix("https="))
                                    .or_else(|| {
                                        raw.split(';').find_map(|seg| seg.strip_prefix("http="))
                                    })
                                    .unwrap_or(raw)
                                    .trim();
                                if !host_port.is_empty() {
                                    if host_port.contains("://") {
                                        return Some(host_port.to_string());
                                    }
                                    return Some(format!("http://{host_port}"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    None
}

fn new_curl_command() -> Command {
    let mut cmd = Command::new("curl");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    if let Some(proxy) = detect_system_proxy() {
        cmd.arg("--proxy").arg(proxy);
    }
    cmd
}

fn curl_get(url: &str) -> Result<Vec<u8>, String> {
    let out = new_curl_command()
        .args([
            "-fsSL",
            "--http1.1",
            "--connect-timeout",
            "12",
            "--max-time",
            "20",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &format!("User-Agent: weshell/{CURRENT_VERSION}"),
            url,
        ])
        .output()
        .map_err(|e| format!("无法运行 curl（{e}），请确认系统已安装 curl"))?;
    if !out.status.success() {
        let err_tail = String::from_utf8_lossy(&out.stderr)
            .lines()
            .last()
            .unwrap_or("")
            .trim()
            .to_string();
        if err_tail.is_empty() {
            return Err(format!(
                "请求更新信息失败（curl 退出码 {}）",
                out.status.code().unwrap_or(-1)
            ));
        }
        return Err(format!("请求更新信息失败：{err_tail}"));
    }
    Ok(out.stdout)
}

/// Extract normalized version string from a WeShell release tag
/// (`weshell-v0.2.0` -> `Some("0.2.0")`, also accepts plain `v0.2.0` for
/// direct single-release mocks). Returns `None` for other apps' tags
/// (like `aether-v0.3.2`) when filtering a shared multi-app repo.
fn extract_weshell_version(tag: &str, allow_plain_v: bool) -> Option<String> {
    let t = tag.trim();
    if let Some(rest) = t.strip_prefix(TAG_PREFIX) {
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    if allow_plain_v {
        if let Some(rest) = t.strip_prefix('v') {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

/// Pick this platform's asset (and its checksum) out of a release.
/// Pure function over the API payload so it is unit-testable.
fn update_from_release(rel: &GhRelease) -> Result<Option<UpdateInfo>, String> {
    let version = extract_weshell_version(&rel.tag_name, true)
        .unwrap_or_else(|| rel.tag_name.trim().trim_start_matches('v').to_string());
    if !is_newer(&version, CURRENT_VERSION) {
        return Ok(None);
    }
    let want = platform_asset_name()
        .ok_or_else(|| "当前平台没有对应的升级包".to_string())?;
    let asset = rel
        .assets
        .iter()
        .find(|a| a.name == want)
        .ok_or_else(|| format!("新版本 v{version} 没有本平台的升级包（{want}）"))?;
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(|h| h.to_ascii_lowercase());
    Ok(Some(UpdateInfo {
        version,
        notes: rel.body.clone().unwrap_or_default(),
        asset_name: asset.name.clone(),
        asset_url: asset.browser_download_url.clone(),
        asset_size: asset.size,
        sha256,
    }))
}

/// Pick the latest published WeShell release from the GitHub releases list.
/// Accepts both plain `v*` and `weshell-v*` tags, skipping drafts & prereleases.
fn pick_latest_weshell_release(releases: &[GhRelease]) -> Option<&GhRelease> {
    releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let ver = extract_weshell_version(&r.tag_name, true)?;
            Some((r, version_parts(&ver)))
        })
        .max_by(|a, b| a.1.cmp(&b.1))
        .map(|(r, _)| r)
}

/// Collect all published WeShell releases ordered newest-first.
fn collect_weshell_releases(releases: &[GhRelease]) -> Vec<ReleaseEntry> {
    let mut entries: Vec<(Vec<u64>, ReleaseEntry)> = releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let ver = extract_weshell_version(&r.tag_name, true)?;
            let date = r
                .published_at
                .as_deref()
                .and_then(|s| s.split('T').next())
                .unwrap_or("")
                .to_string();
            let html_url = r.html_url.clone().unwrap_or_else(|| {
                format!("https://github.com/{RELEASE_REPO}/releases/tag/{}", r.tag_name)
            });
            Some((
                version_parts(&ver),
                ReleaseEntry {
                    version: ver,
                    published_at: date,
                    notes: r.body.clone().unwrap_or_default(),
                    html_url,
                },
            ))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.into_iter().map(|(_, e)| e).collect()
}

/// Check GitHub for a newer published release AND return the cumulative
/// published release history (newest-first). Blocking (curl); call from a
/// worker thread.
pub fn check_for_update_with_history() -> Result<UpdateCheckOutcome, String> {
    let body = curl_get(&update_api_url())?;
    let (mut info, releases) = if let Ok(list) = serde_json::from_slice::<Vec<GhRelease>>(&body) {
        let history = collect_weshell_releases(&list);
        let latest = match pick_latest_weshell_release(&list) {
            Some(rel) => update_from_release(rel)?,
            None => None,
        };
        (latest, history)
    } else {
        let rel: GhRelease = serde_json::from_slice(&body)
            .map_err(|e| format!("解析更新信息失败：{e}"))?;
        let history = collect_weshell_releases(std::slice::from_ref(&rel));
        let latest = update_from_release(&rel)?;
        (latest, history)
    };
    if let Some(info) = &mut info {
        if info.sha256.is_none() {
            if let Some(base) = info.asset_url.rsplit_once('/').map(|(b, _)| b.to_string()) {
                if let Ok(sums) = curl_get(&format!("{base}/SHA256SUMS.txt")) {
                    info.sha256 = parse_sha256sums(&String::from_utf8_lossy(&sums), &info.asset_name);
                }
            }
        }
    }
    Ok(UpdateCheckOutcome {
        update: info,
        releases,
    })
}

/// Check GitHub for a newer published release. `Ok(None)` = up to
/// date. Blocking (curl); call from a worker thread.
#[allow(dead_code)]
pub fn check_for_update() -> Result<Option<UpdateInfo>, String> {
    check_for_update_with_history().map(|o| o.update)
}

fn parse_sha256sums(text: &str, asset_name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == asset_name).then(|| hash.to_ascii_lowercase())
    })
}

#[allow(dead_code)]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("打开下载文件失败：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取下载文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Download the asset archive to `dest`, reporting `(done, total)`
/// bytes as the file grows. Blocking; call from a worker thread.
fn download_asset(
    info: &UpdateInfo,
    dest: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<(), String> {
    let stderr_path = dest.with_extension("curl.err");
    let stderr_stdio = std::fs::File::create(&stderr_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    let mut child = new_curl_command()
        .args([
            "-fSL",
            "--http1.1",
            "--connect-timeout",
            "15",
            "--speed-time",
            "20",
            "--speed-limit",
            "1024",
            "--retry",
            "2",
            "--retry-delay",
            "2",
            "-H",
            &format!("User-Agent: weshell/{CURRENT_VERSION}"),
            "-o",
        ])
        .arg(dest)
        .arg(&info.asset_url)
        .stdout(Stdio::null())
        .stderr(stderr_stdio)
        .spawn()
        .map_err(|e| format!("无法运行 curl（{e}），请确认系统已安装 curl"))?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let err_detail = std::fs::read_to_string(&stderr_path)
                    .ok()
                    .and_then(|s| {
                        s.lines()
                            .rev()
                            .find(|l| l.contains("curl:") || !l.trim().is_empty())
                            .map(|l| l.trim().to_string())
                    })
                    .unwrap_or_default();
                let _ = std::fs::remove_file(&stderr_path);
                if status.success() {
                    progress(info.asset_size, info.asset_size);
                    return Ok(());
                }
                if !err_detail.is_empty() {
                    return Err(format!("下载升级包失败：{err_detail}"));
                }
                return Err(format!(
                    "下载升级包失败（curl 退出码 {}，请检查网络或代理设置）",
                    status.code().unwrap_or(-1)
                ));
            }
            Ok(None) => {
                let done = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
                progress(done, info.asset_size);
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&stderr_path);
                return Err(format!("下载升级包失败：{e}"));
            }
        }
    }
}

/// Extract the single binary from the downloaded archive (system
/// `tar` reads both .tar.gz and .zip on macOS / Windows 10+ / Linux).
fn extract_binary(archive: &Path, dir: &Path) -> Result<PathBuf, String> {
    let mut cmd = Command::new("tar");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let status = cmd
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("无法运行 tar 解压升级包（{e}）"))?;
    if !status.success() {
        return Err("解压升级包失败".to_string());
    }
    let name = if cfg!(windows) {
        "weshell.exe"
    } else {
        "weshell"
    };
    let direct = dir.join(name);
    if direct.is_file() {
        return Ok(direct);
    }
    // Tolerate one level of wrapping directory.
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let candidate = entry.path().join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(format!("升级包里没有找到 {name}"))
}

/// Replace `exe` with `new_binary`, keeping the old one as
/// `<exe>.bak`. The running executable is renamed aside first (the
/// only order that also works on Windows), then the new binary is
/// moved into place; any failure rolls the backup back.
fn install_binary(new_binary: &Path, exe: &Path) -> Result<(), String> {
    let bak = exe.with_extension(match exe.extension() {
        Some(ext) => format!("{}.bak", ext.to_string_lossy()),
        None => "bak".to_string(),
    });
    let staged = exe.with_extension(match exe.extension() {
        Some(ext) => format!("{}.new", ext.to_string_lossy()),
        None => "new".to_string(),
    });
    // Stage next to the exe so the final rename stays on one volume.
    std::fs::copy(new_binary, &staged)
        .map_err(|e| format!("写入新版本失败（{}）：{e}", staged.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
    }
    let _ = std::fs::remove_file(&bak);
    std::fs::rename(exe, &bak)
        .map_err(|e| format!("备份当前版本失败（{}）：{e}", bak.display()))?;
    if let Err(e) = std::fs::rename(&staged, exe) {
        // Roll back: put the old binary back where it was.
        let _ = std::fs::rename(&bak, exe);
        let _ = std::fs::remove_file(&staged);
        return Err(format!("替换当前版本失败，已回滚到旧版本：{e}"));
    }
    Ok(())
}

/// Full upgrade: download → verify SHA-256 → extract → replace the
/// running binary (old one kept as `.bak`). Never called without an
/// explicit user click. Blocking; call from a worker thread.
pub fn download_and_install(
    info: &UpdateInfo,
    progress: impl FnMut(u64, u64),
) -> Result<(), String> {
    let expected = info
        .sha256
        .as_deref()
        .ok_or("升级包没有可用的 SHA-256 校验值，已中止升级")?;
    let exe = std::env::current_exe().map_err(|e| format!("找不到当前程序路径：{e}"))?;
    let work = std::env::temp_dir().join(format!("weshell-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| format!("创建临时目录失败：{e}"))?;
    let result = (|| {
        let archive = work.join(&info.asset_name);
        download_asset(info, &archive, progress)?;
        let actual = sha256_file(&archive)?;
        if actual != expected {
            return Err(format!(
                "升级包校验失败（SHA-256 不匹配），已删除下载文件，未做任何替换。\n期望 {expected}\n实际 {actual}"
            ));
        }
        let binary = extract_binary(&archive, &work)?;
        install_binary(&binary, &exe)
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// Start the (newly installed) executable again; the caller then
/// quits the old process.
pub fn restart_app() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("找不到当前程序路径：{e}"))?;
    Command::new(&exe)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动新版本失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_macos_scutil_proxy_detects_https_and_socks() {
        let https_out = "\
<dictionary> {
  HTTPEnable : 1
  HTTPPort : 7890
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7890
  HTTPSProxy : 127.0.0.1
}";
        assert_eq!(
            parse_macos_scutil_proxy(https_out),
            Some("http://127.0.0.1:7890".to_string())
        );

        let socks_out = "\
<dictionary> {
  HTTPEnable : 0
  HTTPSEnable : 0
  SOCKSEnable : 1
  SOCKSPort : 7891
  SOCKSProxy : 127.0.0.1
}";
        assert_eq!(
            parse_macos_scutil_proxy(socks_out),
            Some("socks5h://127.0.0.1:7891".to_string())
        );
    }

    #[test]
    fn semver_ordering() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256sums_parsing() {
        let text = "aaaa  weshell-linux-x64.tar.gz\nbbbb *weshell-macos-arm64.tar.gz\n";
        assert_eq!(
            parse_sha256sums(text, "weshell-macos-arm64.tar.gz"),
            Some("bbbb".to_string())
        );
        assert_eq!(parse_sha256sums(text, "nope.zip"), None);
    }

    #[test]
    fn release_payload_picks_platform_asset() {
        let name = platform_asset_name().expect("test platform has an asset");
        let json = format!(
            r#"{{"tag_name":"v99.0.0","body":"notes here","assets":[
                {{"name":"other.tar.gz","browser_download_url":"https://example.invalid/other","size":1}},
                {{"name":"{name}","browser_download_url":"https://example.invalid/{name}","size":42,"digest":"sha256:ABCD"}}
            ]}}"#
        );
        let rel: GhRelease = serde_json::from_str(&json).unwrap();
        let info = update_from_release(&rel).unwrap().expect("newer release");
        assert_eq!(info.version, "99.0.0");
        assert_eq!(info.asset_name, name);
        assert_eq!(info.sha256.as_deref(), Some("abcd"));
        // Same version as current: no update offered.
        let json = format!(
            r#"{{"tag_name":"v{CURRENT_VERSION}","assets":[]}}"#
        );
        let rel: GhRelease = serde_json::from_str(&json).unwrap();
        assert!(update_from_release(&rel).unwrap().is_none());
    }

    #[test]
    fn install_replaces_and_keeps_backup() {
        let dir = std::env::temp_dir().join(format!("weshell-install-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("weshell");
        let new = dir.join("weshell-new");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        install_binary(&new, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join("weshell.bak")).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
