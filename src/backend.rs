use crate::config::{
    load_preferences, load_profiles, verify_or_trust_host_key, AuthMethod, HostKeyCheck,
    PortForwardKind, PortForwardRule, SessionKind, SessionProfile,
};
use anyhow::{Context, Result};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use russh::client::{self, AuthResult, Handler};
use russh::keys::{load_secret_key, HashAlg, PrivateKeyWithHashAlg};
use russh::{Channel, ChannelMsg, Pty};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::sync::Mutex as TokioMutex;

#[derive(Debug, Clone)]
pub struct ServerStats {
    pub cpu_pct: f32,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub disk_pct: u8,
    pub load_avg: String,
}

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub perms: String,
    pub owner: String,
    pub modified: String,
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    Output(Vec<u8>),
    Status(String),
    /// Terminal end of the session: normal shell exit, a fatal auth
    /// failure, or a local-shell error. No reconnect follows.
    Closed(String),
    AuthenticatedPassword(String),
    /// The SSH connection dropped unexpectedly and the supervisor is
    /// retrying. `delay_secs` is `Some` while waiting out the backoff
    /// before attempt `attempt`, `None` while that attempt is actually
    /// connecting. The pane keeps its old terminal content and shows
    /// a reconnect banner instead of the connecting overlay.
    Reconnecting {
        attempt: u32,
        delay_secs: Option<u64>,
        reason: String,
    },
    /// A reconnect attempt succeeded; a fresh shell is live.
    Reconnected,
    /// Disconnected and NOT retrying (the user cancelled the
    /// auto-reconnect). The backend task stays alive, waiting for
    /// `ReconnectNow` or `Close`, so the pane can offer a manual
    /// "重新连接" button.
    Disconnected { reason: String },
}

// ---- SFTP transfer progress -------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferDirection {
    Download,
    Upload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferState {
    Running,
    Done,
    Cancelled,
    Failed,
}

/// One finished transfer, persisted to disk as history. Only terminal
/// states are stored (Done / Cancelled / Failed); running transfers are
/// never persisted because they do not survive a restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferRecord {
    pub id: u64,
    pub direction: TransferDirection,
    pub name: String,
    pub local_path: String,
    pub remote_path: String,
    pub transferred: u64,
    pub total: Option<u64>,
    pub state: TransferState,
    pub error: Option<String>,
    pub started_at: u64,
    pub finished_at: u64,
    pub duration_secs: u64,
    /// This transfer wrote via `sudo -n` (the remote file is root-owned).
    #[serde(default)]
    pub elevated: bool,
    /// Failed because the directory is not writable AND sudo needs a
    /// password: the UI offers "retry as admin" / "retry to home".
    #[serde(default)]
    pub admin_denied: bool,
    /// Session profile the transfer used, so a failed record can be
    /// retried. Old records (written before this field) have None.
    #[serde(default)]
    pub profile_id: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TransferProgress {
    pub id: u64,
    pub direction: TransferDirection,
    pub name: String,
    pub transferred: u64,
    pub total: Option<u64>,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub state: TransferState,
    pub error: Option<String>,
    /// This transfer is writing via `sudo -n` (remote file root-owned).
    pub elevated: bool,
    /// Terminal failure: unwritable dir and sudo needs a password.
    pub admin_denied: bool,
}

/// Shared pause/cancel switch for one transfer. The UI owns a clone and the
/// backend task holds another; the transfer loop checks it between chunks so
/// pause really stops the data flow (not just the UI).
#[derive(Clone)]
pub struct TransferControl {
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

impl TransferControl {
    fn new() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

static NEXT_TRANSFER_ID: AtomicU64 = AtomicU64::new(1);

fn next_transfer_id() -> u64 {
    NEXT_TRANSFER_ID.fetch_add(1, Ordering::SeqCst)
}

/// Receive window we advertise to the server, per channel. russh's
/// default is 2 MiB: while a download is paused the server can push
/// that whole window into our buffers, and on resume the drain loop
/// writes it out at once, so progress jumps by megabytes. 256 KiB
/// still allows far more throughput than this link delivers
/// (~150-350 KiB/s over EasyTier), so downloads stay fast while any
/// pause/resume jump is bounded to 256 KiB.
const CHANNEL_WINDOW_SIZE: u32 = 256 * 1024;

/// Sliding-window transfer speed: bytes over roughly the last 3 seconds,
/// so the reported speed/ETA reflects recent throughput instead of the
/// whole-run average. The whole-run average spikes at the start (tiny
/// elapsed time) and collapses after a long pause (elapsed keeps growing
/// while nothing moves); the window avoids both.
struct SpeedWindow {
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedWindow {
    fn new() -> Self {
        Self {
            samples: VecDeque::new(),
        }
    }

    fn record(&mut self, at: Instant, transferred: u64) {
        self.samples.push_back((at, transferred));
        while let Some((t, _)) = self.samples.front() {
            if at.duration_since(*t) > Duration::from_secs(3) {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Bytes/second over the window. Returns 0 when the window is too
    /// short to measure (< 0.3s) so the UI shows a calm 0 instead of a
    /// spike right after the transfer starts.
    fn speed_bps(&self) -> u64 {
        let Some(&(t0, b0)) = self.samples.front() else {
            return 0;
        };
        let Some(&(t1, b1)) = self.samples.back() else {
            return 0;
        };
        let dt = t1.duration_since(t0).as_secs_f64();
        if dt < 0.3 {
            return 0;
        }
        ((b1.saturating_sub(b0)) as f64 / dt) as u64
    }

    fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Wire-rate estimator for the upload pacer: (time, bytes-sent)
/// samples over a ~3s sliding window. Only meaningful once the send
/// loop is window-limited (after the first window exhaustion); before
/// that, `sent` grows at queueing speed, not wire speed. Keeps the
/// last good rate so a pause (no samples for a while) does not make
/// the pacer forget the link speed on resume.
struct WireRate {
    samples: VecDeque<(Instant, u64)>,
    last_rate: u64,
}

impl WireRate {
    fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            last_rate: 0,
        }
    }

    fn record(&mut self, at: Instant, sent: u64) {
        self.samples.push_back((at, sent));
        while let Some((t, _)) = self.samples.front() {
            if at.duration_since(*t) > Duration::from_secs(3) {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Bytes/second over the window; 0 while the window is too short
    /// to measure (< 0.3s). Falls back to the last good rate when the
    /// window is empty (e.g. right after a long pause).
    fn rate_bps(&mut self) -> u64 {
        let Some(&(t0, b0)) = self.samples.front() else {
            return self.last_rate;
        };
        let Some(&(t1, b1)) = self.samples.back() else {
            return self.last_rate;
        };
        let dt = t1.duration_since(t0).as_secs_f64();
        if dt < 0.3 {
            return self.last_rate;
        }
        let r = ((b1.saturating_sub(b0)) as f64 / dt) as u64;
        if r > 0 {
            self.last_rate = r;
        }
        self.last_rate
    }

    fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Sleep for `delay` (paced upload), but wake early when the transfer
/// is paused or cancelled so those buttons stay responsive.
async fn pace_sleep(mut delay: Duration, ctl: &TransferControl) {
    while delay > Duration::ZERO {
        if ctl.is_paused() || ctl.is_cancelled() {
            return;
        }
        let step = delay.min(Duration::from_millis(50));
        tokio::time::sleep(step).await;
        delay -= step;
    }
}

/// Throttled progress emitter: computes windowed speed + ETA, and can
/// report a frozen (speed 0) event while paused so the UI never shows
/// stale speed/ETA from before the pause.
struct ProgressReporter {
    tx: Sender<TransferProgress>,
    id: u64,
    direction: TransferDirection,
    name: String,
    last_sent: Instant,
    last_transferred: u64,
    last_total: Option<u64>,
    window: SpeedWindow,
    /// Set by run_upload when the write goes through `sudo -n`.
    pub elevated: bool,
    /// Set by run_upload when the failure is "no write permission and
    /// sudo needs a password".
    pub admin_denied: bool,
}

impl ProgressReporter {
    fn new(
        tx: Sender<TransferProgress>,
        id: u64,
        direction: TransferDirection,
        name: String,
    ) -> Self {
        Self {
            tx,
            id,
            direction,
            name,
            last_sent: Instant::now(),
            last_transferred: 0,
            last_total: None,
            window: SpeedWindow::new(),
            elevated: false,
            admin_denied: false,
        }
    }

    fn send(
        &mut self,
        transferred: u64,
        total: Option<u64>,
        state: TransferState,
        error: Option<String>,
    ) {
        // Terminal states carry no live speed; running states use the
        // recent window so the number stays stable across pauses.
        let speed_bps = if matches!(state, TransferState::Running) {
            self.window.record(Instant::now(), transferred);
            self.window.speed_bps()
        } else {
            0
        };
        let eta_secs = match (total, speed_bps) {
            (Some(t), s) if s > 0 && t > transferred => Some((t - transferred) / s),
            _ => None,
        };
        let _ = self.tx.send(TransferProgress {
            id: self.id,
            direction: self.direction,
            name: self.name.clone(),
            transferred,
            total,
            speed_bps,
            eta_secs,
            state,
            error,
            elevated: self.elevated,
            admin_denied: self.admin_denied,
        });
        self.last_sent = Instant::now();
    }

    /// Emit one frozen progress event when a pause starts, so every
    /// consumer (drawer row, status bar) sees speed 0 / no ETA instead
    /// of the stale values from before the pause.
    fn send_paused(&mut self, transferred: u64, total: Option<u64>) {
        let _ = self.tx.send(TransferProgress {
            id: self.id,
            direction: self.direction,
            name: self.name.clone(),
            transferred,
            total,
            speed_bps: 0,
            eta_secs: None,
            state: TransferState::Running,
            error: None,
            elevated: self.elevated,
            admin_denied: self.admin_denied,
        });
        self.last_sent = Instant::now();
    }

    /// Called on resume: drop the pre-pause samples (the paused interval
    /// must not drag the window speed down) and let the next chunk
    /// report immediately instead of waiting out the throttle.
    fn note_resumed(&mut self) {
        self.window.clear();
        self.last_sent = Instant::now() - Duration::from_millis(100);
    }

    fn send_throttled(&mut self, transferred: u64, total: Option<u64>) {
        if self.last_sent.elapsed() >= Duration::from_millis(50) {
            self.send(transferred, total, TransferState::Running, None);
        }
    }
}

async fn wait_while_paused(ctl: &TransferControl) {
    while ctl.is_paused() && !ctl.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

enum TransferOutcome {
    Done,
    Cancelled,
}

#[derive(Debug)]
enum BackendCmd {
    Input(Vec<u8>),
    Resize(u16, u16),
    Close,
    /// Skip the reconnect backoff and try right now (also the manual
    /// "重新连接" button while disconnected-and-idle).
    ReconnectNow,
    /// Stop auto-reconnecting; stay disconnected until `ReconnectNow`
    /// or `Close`. Ignored while a session is actually connected.
    CancelReconnect,
}

#[derive(Clone)]
pub struct BackendHandle {
    cmd_tx: Sender<BackendCmd>,
}

impl BackendHandle {
    pub fn write_bytes(&self, bytes: Vec<u8>) {
        let _ = self.cmd_tx.send(BackendCmd::Input(bytes));
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.cmd_tx.send(BackendCmd::Resize(cols, rows));
    }

    pub fn close(&self) {
        let _ = self.cmd_tx.send(BackendCmd::Close);
    }

    pub fn reconnect_now(&self) {
        let _ = self.cmd_tx.send(BackendCmd::ReconnectNow);
    }

    pub fn cancel_reconnect(&self) {
        let _ = self.cmd_tx.send(BackendCmd::CancelReconnect);
    }
}

/// SSH keepalive: a probe every 30s of silence, and the connection is
/// declared dead after 3 unanswered probes (~2 minutes worst case).
/// This both stops servers / NATs from reaping an idle session and
/// turns a half-open connection (laptop sleep, network change) into a
/// clean disconnect the reconnect supervisor can act on, instead of
/// hanging forever pretending to be connected.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_MAX: usize = 3;
/// TCP connect / auth must not hang forever on a black-holed network:
/// fail the attempt so the backoff loop can retry (and the user can
/// cancel) instead of sitting in "connecting" indefinitely.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const AUTH_TIMEOUT: Duration = Duration::from_secs(20);

fn ssh_client_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        // No inactivity timeout: keepalive_max is the death detector.
        // (The old interactive config had a 3600s inactivity timeout,
        // which could kill a healthy-but-quiet session.)
        inactivity_timeout: None,
        keepalive_interval: Some(KEEPALIVE_INTERVAL),
        keepalive_max: KEEPALIVE_MAX,
        window_size: CHANNEL_WINDOW_SIZE,
        ..Default::default()
    })
}

/// Reconnect backoff before attempt `attempt` (1-based): 1s, 2s, 5s,
/// 10s, then 30s forever — quick to recover from a blip, never a
/// reconnect storm against a host that is down for a while.
fn reconnect_backoff(attempt: u32) -> Duration {
    match attempt {
        0 | 1 => Duration::from_secs(1),
        2 => Duration::from_secs(2),
        3 => Duration::from_secs(5),
        4 => Duration::from_secs(10),
        _ => Duration::from_secs(30),
    }
}

fn tokio_rt() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
    })
}

// ---- Reusable ops connection ---------------------------------------------
// Background operations (listing, stats, mkdir/remove, transfers) used to
// open a brand-new SSH connection (TCP + auth) for every single call, so
// every refresh and every cd-sync was slow. Each host now keeps one lazy,
// authenticated "ops" connection that all background ops share by opening
// new channels on it; the interactive terminal session keeps its own
// separate connection and never touches this pool.
//
// russh `Handle` does NOT implement Clone (0.66.1), but all of its
// methods take `&self`, so the pool holds it behind an `Arc` and every
// task shares the one transport: each `channel_open_session`
// multiplexes a new channel over it. A cached handle can go stale
// (server-side idle close, network blip); callers that hit a channel
// error evict the entry and retry once on a fresh connection.

static OPS_CONNS: OnceLock<TokioMutex<HashMap<String, Arc<client::Handle<SshClientHandler>>>>> =
    OnceLock::new();

fn ops_pool() -> &'static TokioMutex<HashMap<String, Arc<client::Handle<SshClientHandler>>>> {
    OPS_CONNS.get_or_init(|| TokioMutex::new(HashMap::new()))
}

fn ops_key(profile: &SessionProfile) -> String {
    format!(
        "{}@{}:{}|{:?}|{}",
        profile.username,
        profile.host,
        profile.port,
        profile.auth_method,
        profile.private_key_path.as_deref().unwrap_or("")
    )
}

#[cfg(test)]
static OPS_CONNECT_COUNT: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) fn ops_connect_count() -> u64 {
    OPS_CONNECT_COUNT.load(Ordering::SeqCst)
}

async fn connect_ops_handle(profile: &SessionProfile) -> Result<client::Handle<SshClientHandler>> {
    #[cfg(test)]
    OPS_CONNECT_COUNT.fetch_add(1, Ordering::SeqCst);
    // Same keepalive config as the interactive session: an idle ops
    // connection must neither be reaped silently nor hang half-open.
    let addr = format!("{}:{}", profile.host, profile.port);
    let handler = SshClientHandler::new(profile.host.clone(), profile.port);
    let mut session = tokio::time::timeout(
        CONNECT_TIMEOUT,
        connect_ssh_with_jump(profile, handler),
    )
    .await
    .map_err(|_| anyhow::anyhow!("连接 {addr} 超时"))?
    .with_context(|| format!("连接 {addr} 失败"))?;
    let auth_res = tokio::time::timeout(AUTH_TIMEOUT, authenticate_session(&mut session, profile))
        .await
        .map_err(|_| anyhow::anyhow!("认证超时"))??;
    if !matches!(auth_res, AuthResult::Success) {
        anyhow::bail!("认证失败（{auth_res:?}）");
    }
    Ok(session)
}

/// Get the cached ops connection for this host, connecting lazily on
/// first use. Concurrent first-use callers serialize on the pool lock;
/// connects are rare, so that is cheaper than a per-key lock.
async fn ops_session(
    profile: &SessionProfile,
) -> Result<Arc<client::Handle<SshClientHandler>>> {
    let key = ops_key(profile);
    let mut map = ops_pool().lock().await;
    if let Some(handle) = map.get(&key) {
        return Ok(Arc::clone(handle));
    }
    let handle = Arc::new(connect_ops_handle(profile).await?);
    map.insert(key, Arc::clone(&handle));
    Ok(handle)
}

/// Drop the cached ops connection for this host (after a channel error)
/// so the next use reconnects.
async fn ops_evict(profile: &SessionProfile) {
    let key = ops_key(profile);
    ops_pool().lock().await.remove(&key);
}

/// Open a session channel on the ops connection, retrying once on a
/// fresh connection if the cached one turns out to be dead. Only call
/// before any bytes have flowed on the channel (open is idempotent).
async fn open_ops_channel(
    profile: &SessionProfile,
) -> Result<russh::Channel<client::Msg>> {
    // A half-open cached handle (sleep / network change, keepalive
    // not yet declared dead) can make channel_open hang: bound it,
    // evict, and rebuild once on a fresh connection.
    let first = tokio::time::timeout(CONNECT_TIMEOUT, async {
        ops_session(profile)
            .await?
            .channel_open_session()
            .await
            .map_err(anyhow::Error::from)
    })
    .await;
    match first {
        Ok(Ok(ch)) => Ok(ch),
        _ => {
            ops_evict(profile).await;
            tokio::time::timeout(CONNECT_TIMEOUT, async {
                ops_session(profile)
                    .await?
                    .channel_open_session()
                    .await
                    .map_err(anyhow::Error::from)
            })
            .await
            .map_err(|_| anyhow::anyhow!("打开文件管理连接超时"))?
        }
    }
}

pub fn spawn_session(
    profile: SessionProfile,
    cols: u16,
    rows: u16,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> (BackendHandle, Receiver<BackendEvent>) {
    let (ev_tx, ev_rx) = mpsc::channel::<BackendEvent>();
    let (cmd_tx, cmd_rx) = mpsc::channel::<BackendCmd>();

    match profile.kind {
        SessionKind::LocalShell => {
            std::thread::spawn(move || {
                if let Err(e) = run_local_shell(cols, rows, ev_tx.clone(), cmd_rx, notify.clone()) {
                    let _ = ev_tx.send(BackendEvent::Closed(format!("本地 shell 错误：{e}")));
                    notify();
                }
            });
        }
        SessionKind::Ssh => {
            let (async_cmd_tx, async_cmd_rx) = tokio_mpsc::unbounded_channel::<BackendCmd>();
            std::thread::spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    let is_close = matches!(cmd, BackendCmd::Close);
                    if async_cmd_tx.send(cmd).is_err() || is_close {
                        break;
                    }
                }
            });
            // The supervisor owns the whole life of the pane: connect,
            // run, and — on an unexpected drop — backoff-reconnect
            // until the user closes the pane, cancels the reconnect,
            // or the shell exits normally. It reports every state
            // change as a BackendEvent; it never just dies silently.
            tokio_rt().spawn(async move {
                run_ssh_supervisor(profile, cols, rows, ev_tx, async_cmd_rx, notify).await;
            });
        }
        SessionKind::Telnet => {
            let (async_cmd_tx, async_cmd_rx) = tokio_mpsc::unbounded_channel::<BackendCmd>();
            std::thread::spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    let is_close = matches!(cmd, BackendCmd::Close);
                    if async_cmd_tx.send(cmd).is_err() || is_close {
                        break;
                    }
                }
            });
            tokio_rt().spawn(async move {
                run_telnet_session(profile, ev_tx, async_cmd_rx, notify).await;
            });
        }
        SessionKind::Serial => {
            std::thread::spawn(move || {
                if let Err(e) = run_serial_session(profile, ev_tx.clone(), cmd_rx, notify.clone()) {
                    let _ = ev_tx.send(BackendEvent::Closed(format!("串口连接错误：{e}")));
                    notify();
                }
            });
        }
        SessionKind::Mosh => {
            std::thread::spawn(move || {
                if let Err(e) =
                    run_mosh_session(profile, cols, rows, ev_tx.clone(), cmd_rx, notify.clone())
                {
                    let _ = ev_tx.send(BackendEvent::Closed(format!("Mosh 会话错误：{e}")));
                    notify();
                }
            });
        }
    }

    (BackendHandle { cmd_tx }, ev_rx)
}

fn run_serial_session(
    profile: SessionProfile,
    ev_tx: Sender<BackendEvent>,
    cmd_rx: Receiver<BackendCmd>,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> Result<()> {
    let baud = if profile.baud_rate == 0 {
        115200
    } else {
        profile.baud_rate
    };
    let port_name = profile.host.trim().to_string();
    if port_name.is_empty() {
        anyhow::bail!("未指定串口设备路径（如 /dev/cu.usbserial-0001 或 COM3）");
    }
    let mut port = serial2::SerialPort::open(&port_name, baud)
        .with_context(|| format!("无法打开串口 {port_name} @ {baud}"))?;
    let _ = port.set_read_timeout(Duration::from_millis(120));

    let _ = ev_tx.send(BackendEvent::Status(format!(
        "Connected (Serial {port_name} @ {baud})"
    )));
    notify();

    let stop = Arc::new(AtomicBool::new(false));
    let reader_port = port.try_clone()?;
    let stop_read = stop.clone();
    let ev_tx_read = ev_tx.clone();
    let notify_read = notify.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !stop_read.load(Ordering::Relaxed) {
            match reader_port.read(&mut buf) {
                Ok(n) if n > 0 => {
                    if ev_tx_read
                        .send(BackendEvent::Output(buf[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                    notify_read();
                }
                Ok(_) => {}
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    let _ = ev_tx_read.send(BackendEvent::Closed(format!("串口读取中断：{e}")));
                    notify_read();
                    break;
                }
            }
        }
    });

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            BackendCmd::Input(data) => {
                if let Err(e) = port.write_all(&data) {
                    let _ = ev_tx.send(BackendEvent::Closed(format!("串口写入失败：{e}")));
                    notify();
                    break;
                }
            }
            BackendCmd::Resize(_, _) | BackendCmd::CancelReconnect | BackendCmd::ReconnectNow => {}
            BackendCmd::Close => {
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    Ok(())
}

fn run_mosh_session(
    profile: SessionProfile,
    cols: u16,
    rows: u16,
    ev_tx: Sender<BackendEvent>,
    cmd_rx: Receiver<BackendCmd>,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> Result<()> {
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(PtySize {
        rows: rows.max(4),
        cols: cols.max(10),
        pixel_width: 0,
        pixel_height: 0,
    })?;

    let mut cmd = CommandBuilder::new("mosh");
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    let mut ssh_cmd = format!("ssh -p {}", if profile.port == 0 { 22 } else { profile.port });
    if let Some(key) = profile.private_key_path.as_deref().filter(|k| !k.trim().is_empty()) {
        let expanded = expand_tilde(key.trim());
        ssh_cmd.push_str(&format!(" -i {}", shell_quote(&expanded.to_string_lossy())));
    }
    cmd.arg("--ssh");
    cmd.arg(ssh_cmd);
    let target = if profile.username.trim().is_empty() {
        profile.host.trim().to_string()
    } else {
        format!("{}@{}", profile.username.trim(), profile.host.trim())
    };
    cmd.arg(target);

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .context("启动 mosh 失败，请确认本机已安装 mosh（macOS 可执行 brew install mosh）")?;
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    let master: Arc<Mutex<Box<dyn MasterPty + Send>>> = Arc::new(Mutex::new(pair.master));
    let writer = Arc::new(Mutex::new(writer));

    let _ = ev_tx.send(BackendEvent::Status(format!(
        "Connected (Mosh {})",
        profile.host
    )));
    notify();

    let ev_tx_read = ev_tx.clone();
    let notify_read = notify.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    let _ = ev_tx_read.send(BackendEvent::Closed("Mosh 会话已退出".to_string()));
                    notify_read();
                    break;
                }
                Ok(n) => {
                    if ev_tx_read
                        .send(BackendEvent::Output(buf[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                    notify_read();
                }
                Err(e) => {
                    let _ = ev_tx_read.send(BackendEvent::Closed(format!("Mosh 读取中断：{e}")));
                    notify_read();
                    break;
                }
            }
        }
    });

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            BackendCmd::Input(data) => {
                if let Ok(mut w) = writer.lock() {
                    let _ = w.write_all(&data);
                    let _ = w.flush();
                }
            }
            BackendCmd::Resize(cols, rows) => {
                if let Ok(m) = master.lock() {
                    let _ = m.resize(PtySize {
                        rows: rows.max(4),
                        cols: cols.max(10),
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                }
            }
            BackendCmd::CancelReconnect | BackendCmd::ReconnectNow => {}
            BackendCmd::Close => {
                let _ = child.kill();
                break;
            }
        }
    }
    let _ = child.wait();
    Ok(())
}

/// Download a remote file to a local temp workspace, launch the OS default
/// editor, and watch for saves to automatically upload changes back via SFTP.
pub fn spawn_sftp_edit_remote(
    profile: SessionProfile,
    remote_path: String,
    force_admin: bool,
    tx: Sender<Result<String>>,
) {
    tokio_rt().spawn(async move {
        let filename = remote_path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("remote_file")
            .to_string();
        let edit_dir = std::env::temp_dir()
            .join("weshell-edit")
            .join(uuid::Uuid::new_v4().to_string());
        if let Err(e) = std::fs::create_dir_all(&edit_dir) {
            let _ = tx.send(Err(anyhow::anyhow!("创建临时编辑目录失败：{e}")));
            return;
        }
        let local_path = edit_dir.join(&filename);

        let (dl_tx, _dl_rx) = mpsc::channel();
        let ctl = TransferControl::new();
        let mut rep = ProgressReporter::new(dl_tx, next_transfer_id(), TransferDirection::Download, filename.clone());
        if let Err(e) = run_download(&profile, &remote_path, &local_path, &ctl, &mut rep).await {
            let _ = tx.send(Err(anyhow::anyhow!("拉取远程文件失败：{e}")));
            let _ = std::fs::remove_dir_all(&edit_dir);
            return;
        }

        // Open with OS default editor
        let open_res = {
            #[cfg(target_os = "macos")]
            {
                std::process::Command::new("open").arg(&local_path).spawn()
            }
            #[cfg(target_os = "windows")]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "start", "", &local_path.to_string_lossy()])
                    .spawn()
            }
            #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
            {
                std::process::Command::new("xdg-open").arg(&local_path).spawn()
            }
        };
        if let Err(e) = open_res {
            let _ = tx.send(Err(anyhow::anyhow!("打开本地编辑器失败：{e}")));
            return;
        }

        let _ = tx.send(Ok(format!(
            "已打开 {filename}，保存后将自动回传至远程"
        )));

        let mut last_meta = std::fs::metadata(&local_path)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));

        // Poll for saves (up to 4 hours, every 1.2s)
        let deadline = Instant::now() + Duration::from_secs(4 * 3600);
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let cur_meta = match std::fs::metadata(&local_path) {
                Ok(m) => m.modified().ok().map(|t| (t, m.len())),
                Err(_) => break,
            };
            if cur_meta.is_some() && cur_meta != last_meta {
                last_meta = cur_meta;
                let (up_tx, _up_rx) = mpsc::channel();
                let up_ctl = TransferControl::new();
                let mut up_rep = ProgressReporter::new(
                    up_tx,
                    next_transfer_id(),
                    TransferDirection::Upload,
                    filename.clone(),
                );
                match run_upload(&profile, &local_path, &remote_path, &up_ctl, &mut up_rep, force_admin).await {
                    Ok(TransferOutcome::Done) => {
                        let _ = tx.send(Ok(format!("已自动回传 {filename} 到远程服务器")));
                    }
                    Ok(TransferOutcome::Cancelled) => {}
                    Err(e) => {
                        let _ = tx.send(Err(anyhow::anyhow!("自动回传 {filename} 失败：{e}")));
                    }
                }
            }
        }
    });
}

fn run_local_shell(
    cols: u16,
    rows: u16,
    ev_tx: Sender<BackendEvent>,
    cmd_rx: Receiver<BackendCmd>,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> Result<()> {
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(PtySize {
        rows: rows.max(4),
        cols: cols.max(10),
        pixel_width: 0,
        pixel_height: 0,
    })?;

    // Local shell per platform: $SHELL on Unix (zsh on macOS, bash
    // elsewhere as fallback), PowerShell on Windows.
    #[cfg(target_os = "windows")]
    let shell = "powershell.exe".to_string();
    #[cfg(target_os = "macos")]
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
    let mut cmd = CommandBuilder::new(&shell);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    // Prevent macOS /etc/zshrc_Apple_Terminal from restoring broken Terminal.app
    // ~/.zsh_sessions/*.session files (which emit `command not found: Saving`).
    #[cfg(target_os = "macos")]
    cmd.env("SHELL_SESSIONS_DISABLE", "1");
    // Ensure a UTF-8 locale for the local PTY: GUI-launched apps on macOS often
    // inherit an empty/C locale, causing zsh to count multi-byte prompt glyphs
    // (like `❯`, 3 UTF-8 bytes) as 3 columns instead of 1 and leaving orphaned
    // characters on the prompt line that Backspace can never clear.
    let has_utf8_locale = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|k| {
        std::env::var(k)
            .map(|v| {
                let u = v.to_ascii_uppercase();
                u.contains("UTF-8") || u.contains("UTF8")
            })
            .unwrap_or(false)
    });
    if !has_utf8_locale {
        cmd.env("LANG", "en_US.UTF-8");
        #[cfg(target_os = "macos")]
        cmd.env("LC_CTYPE", "UTF-8");
    }
    if let Some(home) = dirs::home_dir() {
        cmd.cwd(home);
    }

    let mut child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    let master: Arc<Mutex<Box<dyn MasterPty + Send>>> = Arc::new(Mutex::new(pair.master));
    let writer = Arc::new(Mutex::new(writer));

    let _ = ev_tx.send(BackendEvent::Status("Connected (Local)".to_string()));
    notify();

    let ev_tx_read = ev_tx.clone();
    let notify_read = notify.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    let _ = ev_tx_read.send(BackendEvent::Closed("本地 shell 已退出".to_string()));
                    notify_read();
                    break;
                }
                Ok(n) => {
                    if ev_tx_read
                        .send(BackendEvent::Output(buf[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                    notify_read();
                }
                Err(_) => {
                    let _ = ev_tx_read.send(BackendEvent::Closed("本地 shell 已关闭".to_string()));
                    notify_read();
                    break;
                }
            }
        }
    });

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            BackendCmd::Input(data) => {
                if let Ok(mut w) = writer.lock() {
                    let _ = w.write_all(&data);
                    let _ = w.flush();
                }
            }
            BackendCmd::Resize(c, r) => {
                if let Ok(m) = master.lock() {
                    let _ = m.resize(PtySize {
                        rows: r.max(4),
                        cols: c.max(10),
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                }
            }
            BackendCmd::Close => {
                let _ = child.kill();
                break;
            }
            // Reconnect controls are SSH-only; a local shell never
            // auto-restarts.
            BackendCmd::ReconnectNow | BackendCmd::CancelReconnect => {}
        }
    }

    Ok(())
}

/// Full result of a remote command: stdout, stderr and exit status.
/// Unlike `exec_ssh_command`, a nonzero exit is NOT an error here — the
/// caller decides (e.g. mkdir/remove fail loudly with the remote stderr,
/// while `ls` has its own `||` fallback).
pub struct ExecOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_status: Option<u32>,
}

async fn exec_full_inner(profile: &SessionProfile, command: &str) -> Result<ExecOutput> {
    let mut channel = open_ops_channel(profile).await?;
    channel.exec(true, command).await?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut exit_status = None;
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => out.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, .. } => err.extend_from_slice(&data),
            ChannelMsg::ExitStatus { exit_status: code } => exit_status = Some(code),
            // EOF does not end the wait: exit-status may still be on
            // its way (same ordering race as the upload drain). The
            // loop ends on Close, when the receiver itself ends.
            ChannelMsg::Eof => {}
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    Ok(ExecOutput {
        stdout: out,
        stderr: err,
        exit_status,
    })
}

/// Run one command on the shared ops connection and return stdout +
/// stderr + exit status. Retries once on a fresh connection if the
/// cached one is dead.
async fn exec_ssh_command_full(profile: &SessionProfile, command: &str) -> Result<ExecOutput> {
    match exec_full_inner(profile, command).await {
        Ok(out) => Ok(out),
        Err(e) => {
            ops_evict(profile).await;
            exec_full_inner(profile, command).await.map_err(|_| e)
        }
    }
}

async fn exec_ssh_command(profile: &SessionProfile, command: &str) -> Result<Vec<u8>> {
    exec_ssh_command_full(profile, command)
        .await
        .map(|o| o.stdout)
}

fn remote_error_text(stderr: &[u8], fallback: &str) -> String {
    let s = String::from_utf8_lossy(stderr).trim().to_string();
    if s.is_empty() {
        fallback.to_string()
    } else if s.len() > 500 {
        format!("{}…", &s[..500])
    } else {
        s
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Quote a remote path for the shell, keeping a leading `~` (home) or
/// `~/` unquoted so the remote shell still expands it. Every other
/// segment is single-quoted, so spaces and special characters are safe.
/// Plain `shell_quote` would turn `~` into the literal string `'~'`,
/// which is not a directory.
fn shell_quote_remote_path(p: &str) -> String {
    let mut parts = Vec::new();
    for (i, seg) in p.split('/').enumerate() {
        if i == 0 && seg == "~" {
            parts.push("~".to_string());
        } else if seg.is_empty() {
            parts.push(String::new());
        } else {
            parts.push(shell_quote(seg));
        }
    }
    parts.join("/")
}

pub fn spawn_fetch_stats(profile: SessionProfile, tx: Sender<Result<ServerStats>>) {
    tokio_rt().spawn(async move {
        let cmd = "sh -c '
CPU=$(top -bn1 2>/dev/null | awk \"/Cpu\\(s\\)|%Cpu/{for(i=1;i<=NF;i++)if(\\$i==\\\"id,\\\"||\\$i==\\\"id\\\"){print 100-\\$(i-1);exit}}\")
if [ -z \"$CPU\" ]; then CPU=$(awk \"{u=\\$2+\\$4; t=u+\\$5; if(t>0) printf \\\"%.1f\\\", u*100/t}\" /proc/stat 2>/dev/null | head -n1); fi
MEM=$(free -m 2>/dev/null | awk \"NR==2{print \\$3,\\$2}\")
DISK=$(df -k / 2>/dev/null | awk \"NR==2{gsub(\\\"%\\\",\\\"\\\",\\$5); print \\$5}\")
LOAD=$(cat /proc/loadavg 2>/dev/null | awk \"{print \\$1}\")
echo \"CPU=${CPU:-0}\"
echo \"MEM=${MEM:-0 0}\"
echo \"DISK=${DISK:-0}\"
echo \"LOAD=${LOAD:-0.00}\"
'";
        let res = exec_ssh_command(&profile, cmd).await.map(|bytes| {
            let text = String::from_utf8_lossy(&bytes);
            let mut stats = ServerStats {
                cpu_pct: 0.0,
                mem_used_mb: 0,
                mem_total_mb: 0,
                disk_pct: 0,
                load_avg: "0.00".to_string(),
            };
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("CPU=") {
                    stats.cpu_pct = v.trim().parse::<f32>().unwrap_or(0.0).clamp(0.0, 100.0);
                } else if let Some(v) = line.strip_prefix("MEM=") {
                    let mut it = v.split_whitespace();
                    stats.mem_used_mb = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    stats.mem_total_mb = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                } else if let Some(v) = line.strip_prefix("DISK=") {
                    stats.disk_pct = v.trim().parse::<u8>().unwrap_or(0).min(100);
                } else if let Some(v) = line.strip_prefix("LOAD=") {
                    let s = v.trim();
                    if !s.is_empty() {
                        stats.load_avg = s.to_string();
                    }
                }
            }
            stats
        });
        let _ = tx.send(res);
    });
}

pub fn spawn_sftp_list(
    profile: SessionProfile,
    path: String,
    tx: Sender<Result<(String, Vec<RemoteEntry>)>>,
) {
    tokio_rt().spawn(async move {
        let q = shell_quote_remote_path(&path);
        // No outer `sh -c '...'` wrapper: exec already runs one shell
        // layer, and a second layer re-splits the inner single quotes —
        // a directory with a space in its name ("my dir") used to fail
        // `cd` and then silently show an empty listing. `cd ... ||
        // exit 1` makes a bad path fail loudly instead of letting the
        // `|| ls` fallback list the wrong directory.
        let cmd = format!(
            "cd {q} || exit 1; pwd; ls -laL --time-style=long-iso 2>/dev/null || ls -laL"
        );
        // A fresh SSH connection per listing can hang (black-holed host,
        // stalled auth); bound it so the UI spinner can never spin forever.
        let res = match tokio::time::timeout(
            std::time::Duration::from_secs(20),
            exec_ssh_command_full(&profile, &cmd),
        )
        .await
        {
            Err(_) => Err(anyhow::anyhow!(
                "加载远程目录超时（20s），请检查网络后重试"
            )),
            Ok(res) => res.and_then(|o| match o.exit_status {
                Some(0) | None => Ok(o.stdout),
                Some(code) => Err(anyhow::anyhow!(
                    "远程目录无法打开 (exit {code})：{}",
                    remote_error_text(&o.stderr, "无权限或路径不存在")
                )),
            }),
        }
        .map(|bytes| {
            let text = String::from_utf8_lossy(&bytes);
            let mut lines = text.lines();
            let resolved_path = lines.next().unwrap_or(&path).trim().to_string();
            let mut entries = Vec::new();
            for line in lines {
                if line.starts_with("total ") || line.trim().is_empty() {
                    continue;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 8 {
                    continue;
                }
                let perms = parts[0].to_string();
                let is_dir = perms.starts_with('d');
                // `ls -laL`: perms links owner group size date time/name.
                let owner = parts.get(2).unwrap_or(&"").to_string();
                let size = parts[4].parse::<u64>().unwrap_or(0);
                // Handle both long-iso (8+ cols) and standard ls -la (9+ cols)
                let (modified, name) = if parts.len() >= 8 && parts[5].contains('-') {
                    (format!("{} {}", parts[5], parts[6]), parts[7..].join(" "))
                } else if parts.len() >= 9 {
                    (
                        format!("{} {} {}", parts[5], parts[6], parts[7]),
                        parts[8..].join(" "),
                    )
                } else {
                    (String::new(), parts.last().unwrap_or(&"").to_string())
                };
                if name == "." || name == ".." {
                    continue;
                }
                entries.push(RemoteEntry {
                    name,
                    is_dir,
                    size,
                    perms,
                    owner,
                    modified,
                });
            }
            entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
            (resolved_path, entries)
        });
        let _ = tx.send(res);
    });
}

/// Non-interactive sudo check: true only when this host lets the SSH
/// user run sudo without a password. `sudo -n` never waits for input,
/// so a host without passwordless sudo fails fast instead of hanging.
/// No password is ever read, prompted for, or stored anywhere.
async fn sudo_available(profile: &SessionProfile) -> bool {
    exec_ssh_command_full(profile, "sudo -n true")
        .await
        .map(|o| o.exit_status == Some(0))
        .unwrap_or(false)
}

pub fn spawn_sftp_mkdir(profile: SessionProfile, path: String, tx: Sender<Result<String>>) {
    tokio_rt().spawn(async move {
        let cmd = format!("mkdir -p {}", shell_quote_remote_path(&path));
        let res = match exec_ssh_command_full(&profile, &cmd).await {
            Ok(o) => match o.exit_status {
                Some(0) | None => Ok(format!("Created {path}")),
                Some(code) => {
                    // One sudo chance: the parent may be root-owned
                    // (e.g. /opt). Never chmod/chown the directory.
                    if sudo_available(&profile).await {
                        let sudo_cmd =
                            format!("sudo -n mkdir -p {}", shell_quote_remote_path(&path));
                        match exec_ssh_command_full(&profile, &sudo_cmd).await {
                            Ok(o2) if matches!(o2.exit_status, Some(0) | None) => {
                                Ok(format!("已用管理员身份创建 {path}（属主 root）"))
                            }
                            Ok(o2) => Err(anyhow::anyhow!(
                                "创建目录失败 (exit {})：{}（已试过 sudo，仍无权限）",
                                o2.exit_status.unwrap_or(0),
                                remote_error_text(&o2.stderr, "无写入权限")
                            )),
                            Err(_) => Err(anyhow::anyhow!(
                                "创建目录失败 (exit {code})：{}（sudo 也失败了）",
                                remote_error_text(&o.stderr, "无写入权限")
                            )),
                        }
                    } else {
                        let parent = path
                            .rsplit_once('/')
                            .map(|(p, _)| p)
                            .filter(|p| !p.is_empty())
                            .unwrap_or("~");
                        Err(anyhow::anyhow!(
                            "创建目录失败：用户 {} 对 {} 没有写入权限，且 sudo 需要密码（未配置免密 sudo）。请先在终端里执行一次 sudo -v 输入密码，或改建到有权限的目录（如 ~/）",
                            profile.username,
                            parent
                        ))
                    }
                }
            },
            Err(e) => Err(e),
        };
        let _ = tx.send(res);
    });
}

pub fn spawn_sftp_remove(
    profile: SessionProfile,
    path: String,
    is_dir: bool,
    tx: Sender<Result<String>>,
) {
    tokio_rt().spawn(async move {
        let flag = if is_dir { "-rf" } else { "-f" };
        let cmd = format!("rm {flag} {}", shell_quote_remote_path(&path));
        let res = match exec_ssh_command_full(&profile, &cmd).await {
            Ok(o) => match o.exit_status {
                Some(0) | None => Ok(format!("Removed {path}")),
                Some(code) => {
                    // One sudo chance: the file may be root-owned.
                    if sudo_available(&profile).await {
                        let sudo_cmd =
                            format!("sudo -n rm {flag} {}", shell_quote_remote_path(&path));
                        match exec_ssh_command_full(&profile, &sudo_cmd).await {
                            Ok(o2) if matches!(o2.exit_status, Some(0) | None) => {
                                Ok(format!("已用管理员身份删除 {path}"))
                            }
                            Ok(o2) => Err(anyhow::anyhow!(
                                "删除失败 (exit {})：{}（已试过 sudo，仍无权限）",
                                o2.exit_status.unwrap_or(0),
                                remote_error_text(&o2.stderr, "无权限或文件不存在")
                            )),
                            Err(_) => Err(anyhow::anyhow!(
                                "删除失败 (exit {code})：{}（sudo 也失败了）",
                                remote_error_text(&o.stderr, "无权限或文件不存在")
                            )),
                        }
                    } else {
                        Err(anyhow::anyhow!(
                            "删除失败：用户 {} 对 {} 没有写入权限，且 sudo 需要密码（未配置免密 sudo）。请先在终端里执行一次 sudo -v 输入密码",
                            profile.username,
                            path
                        ))
                    }
                }
            },
            Err(e) => Err(e),
        };
        let _ = tx.send(res);
    });
}

/// Stream-download a remote file with progress reporting.
/// The file is written incrementally (never fully buffered in memory).
/// Cancelling aborts the transfer and deletes the partial local file.
pub fn spawn_sftp_download(
    profile: SessionProfile,
    remote_path: String,
    local_path: PathBuf,
) -> (TransferControl, Receiver<TransferProgress>) {
    let (tx, rx) = mpsc::channel();
    let control = TransferControl::new();
    let ctl = control.clone();
    tokio_rt().spawn(async move {
        let id = next_transfer_id();
        let name = remote_path
            .rsplit('/')
            .next()
            .unwrap_or(&remote_path)
            .to_string();
        let mut rep = ProgressReporter::new(tx, id, TransferDirection::Download, name);
        match run_download(&profile, &remote_path, &local_path, &ctl, &mut rep).await {
            Ok(TransferOutcome::Done) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Done, None)
            }
            Ok(TransferOutcome::Cancelled) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Cancelled, None)
            }
            Err(e) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Failed, Some(format!("{e}")))
            }
        }
    });
    (control, rx)
}

async fn run_download(
    profile: &SessionProfile,
    remote_path: &str,
    local_path: &PathBuf,
    ctl: &TransferControl,
    rep: &mut ProgressReporter,
) -> Result<TransferOutcome> {
    // 1. Remote file size (for the progress total). Falls back to unknown.
    let size_cmd = format!(
        "stat -c %s {} 2>/dev/null || wc -c < {}",
        shell_quote_remote_path(remote_path),
        shell_quote_remote_path(remote_path)
    );
    let total = exec_ssh_command_full(profile, &size_cmd)
        .await
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
        });
    rep.last_total = total;
    rep.send(0, total, TransferState::Running, None);
    if ctl.is_cancelled() {
        return Ok(TransferOutcome::Cancelled);
    }

    // 2. Stream `cat` output to disk chunk by chunk, on the shared ops
    // connection (no fresh TCP+auth per download any more).
    let mut channel = open_ops_channel(profile).await?;
    if ctl.is_cancelled() {
        // Cancelled while connecting: no local file was created yet.
        return Ok(TransferOutcome::Cancelled);
    }
    channel
        .exec(true, format!("cat {}", shell_quote_remote_path(remote_path)))
        .await?;
    let file = std::fs::File::create(local_path)
        .with_context(|| format!("Failed to create {}", local_path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    let mut transferred: u64 = 0;
    let mut exit_code: Option<u32> = None;
    let mut stderr = String::new();
    // Whether the channel closed (Eof/Close/no more messages). The loop
    // only exits through that arm, so this is a loop value, not a flag
    // initialized up front.
    let saw_close = loop {
        if ctl.is_cancelled() {
            let _ = channel.close().await;
            drop(writer);
            let _ = std::fs::remove_file(local_path);
            return Ok(TransferOutcome::Cancelled);
        }
        // Pause is checked BEFORE pulling the next chunk, so pausing
        // genuinely stops the data flow: nothing is read, nothing is
        // held in memory, and the remote `cat` stalls on SSH
        // backpressure. (The old code pulled a chunk first and then
        // waited, which held data and let progress jump on resume.)
        // `wait_while_paused` only returns once resumed, so the frozen
        // event fires exactly once per pause.
        if ctl.is_paused() {
            rep.send_paused(transferred, total);
            wait_while_paused(ctl).await;
            if ctl.is_cancelled() {
                let _ = channel.close().await;
                drop(writer);
                let _ = std::fs::remove_file(local_path);
                return Ok(TransferOutcome::Cancelled);
            }
            rep.note_resumed();
            continue;
        }
        // The 100ms tick makes cancel/pause responsive even while the
        // server is silent: a bare `channel.wait()` could block forever
        // and the Cancel button would look dead.
        let msg = tokio::select! {
            m = channel.wait() => m,
            _ = tokio::time::sleep(Duration::from_millis(100)) => continue,
        };
        match msg {
            Some(ChannelMsg::Data { data }) => {
                if let Err(e) = writer.write_all(&data).and_then(|_| writer.flush()) {
                    drop(writer);
                    let _ = std::fs::remove_file(local_path);
                    return Err(e.into());
                }
                transferred += data.len() as u64;
                rep.last_transferred = transferred;
                rep.send_throttled(transferred, total);
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                exit_code = Some(exit_status);
            }
            Some(ChannelMsg::ExtendedData { data, .. }) => {
                // stderr from `cat` (e.g. "No such file"): keep it so a
                // failure can say WHY instead of a bare exit code.
                if stderr.len() < 2000 {
                    stderr.push_str(&String::from_utf8_lossy(&data));
                    stderr.truncate(2000);
                }
            }
            // EOF alone does not end the transfer: the server may send
            // it before exit-status. Only Close (or the receiver
            // ending) means no more messages are coming.
            Some(ChannelMsg::Eof) => {}
            Some(ChannelMsg::Close) | None => {
                break true;
            }
            _ => {}
        }
    };
    drop(writer);
    if ctl.is_cancelled() {
        let _ = std::fs::remove_file(local_path);
        return Ok(TransferOutcome::Cancelled);
    }
    if let Some(code) = exit_code {
        if code != 0 {
            let _ = std::fs::remove_file(local_path);
            anyhow::bail!(
                "远程读取失败 (exit {code})：{}",
                remote_error_text(stderr.as_bytes(), "文件可能不存在或无权限")
            );
        }
    } else if saw_close && total.map_or(false, |t| transferred < t) {
        // Channel ended without an exit status and short of the known
        // size: the connection broke mid-transfer, not a clean finish.
        let _ = std::fs::remove_file(local_path);
        anyhow::bail!("远程连接意外中断，已传 {transferred} 字节");
    }
    rep.last_transferred = transferred;
    Ok(TransferOutcome::Done)
}

/// Stream-upload a local file with progress reporting.
/// The parent directory is created on the same connection first, so uploads
/// to nested paths (e.g. from a drag-and-dropped folder) always land.
/// Cancelling aborts the transfer and removes the partial remote file.
pub fn spawn_sftp_upload(
    profile: SessionProfile,
    local_path: PathBuf,
    remote_path: String,
    force_admin: bool,
) -> (TransferControl, Receiver<TransferProgress>) {
    let (tx, rx) = mpsc::channel();
    let control = TransferControl::new();
    let ctl = control.clone();
    tokio_rt().spawn(async move {
        let id = next_transfer_id();
        let name = local_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| remote_path.clone());
        let mut rep = ProgressReporter::new(tx, id, TransferDirection::Upload, name);
        match run_upload(&profile, &local_path, &remote_path, &ctl, &mut rep, force_admin).await {
            Ok(TransferOutcome::Done) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Done, None)
            }
            Ok(TransferOutcome::Cancelled) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Cancelled, None)
            }
            Err(e) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Failed, Some(format!("{e}")))
            }
        }
    });
    (control, rx)
}

/// Server-to-server direct file transfer (Server A -> local temp relay -> Server B),
/// reporting live progress through the standard `TransferProgress` channel and
/// always cleaning up the temporary relay file.
pub fn spawn_sftp_relay(
    src_profile: SessionProfile,
    src_remote_path: String,
    dst_profile: SessionProfile,
    dst_remote_path: String,
) -> (TransferControl, Receiver<TransferProgress>) {
    let (tx, rx) = mpsc::channel();
    let control = TransferControl::new();
    let ctl = control.clone();
    tokio_rt().spawn(async move {
        let id = next_transfer_id();
        let name = src_remote_path
            .rsplit('/')
            .next()
            .unwrap_or(&src_remote_path)
            .to_string();
        let safe_name: String = name
            .chars()
            .map(|c| if c == '/' || c == '\\' || c == '\0' { '_' } else { c })
            .collect();
        let tmp_path = std::env::temp_dir().join(format!("weshell-relay-{id}-{safe_name}"));
        let mut rep = ProgressReporter::new(tx, id, TransferDirection::Upload, name);
        let res = match run_download(&src_profile, &src_remote_path, &tmp_path, &ctl, &mut rep).await
        {
            Ok(TransferOutcome::Done) => {
                run_upload(&dst_profile, &tmp_path, &dst_remote_path, &ctl, &mut rep, false).await
            }
            other => other,
        };
        let _ = std::fs::remove_file(&tmp_path);
        match res {
            Ok(TransferOutcome::Done) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Done, None)
            }
            Ok(TransferOutcome::Cancelled) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Cancelled, None)
            }
            Err(e) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Failed, Some(format!("{e}")))
            }
        }
    });
    (control, rx)
}

/// Discover all regular files inside a remote directory in one SSH round-trip.
async fn list_remote_files_recursive(
    profile: &SessionProfile,
    remote_dir: &str,
) -> Result<Vec<String>> {
    let cmd = format!("find {} -type f", shell_quote_remote_path(remote_dir));
    let out = exec_ssh_command_full(profile, &cmd).await?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let files: Vec<String> = stdout
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect();
    Ok(files)
}

/// Recursively download an entire remote directory into `local_dir`.
pub fn spawn_sftp_download_dir(
    profile: SessionProfile,
    remote_dir: String,
    local_dir: PathBuf,
) -> (TransferControl, Receiver<TransferProgress>) {
    let (tx, rx) = mpsc::channel();
    let control = TransferControl::new();
    let ctl = control.clone();
    tokio_rt().spawn(async move {
        let id = next_transfer_id();
        let name = remote_dir
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&remote_dir)
            .to_string();
        let mut rep = ProgressReporter::new(tx, id, TransferDirection::Download, name);
        let res: Result<TransferOutcome> = async {
            std::fs::create_dir_all(&local_dir)?;
            let files = list_remote_files_recursive(&profile, &remote_dir).await?;
            let prefix = remote_dir.trim_end_matches('/');
            for rf in files {
                if ctl.is_cancelled() {
                    return Ok(TransferOutcome::Cancelled);
                }
                let rel = rf
                    .strip_prefix(prefix)
                    .unwrap_or(&rf)
                    .trim_start_matches('/');
                if rel.is_empty() {
                    continue;
                }
                let local_file = local_dir.join(rel);
                if let Some(parent) = local_file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if let TransferOutcome::Cancelled =
                    run_download(&profile, &rf, &local_file, &ctl, &mut rep).await?
                {
                    return Ok(TransferOutcome::Cancelled);
                }
            }
            Ok(TransferOutcome::Done)
        }
        .await;
        match res {
            Ok(TransferOutcome::Done) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Done, None)
            }
            Ok(TransferOutcome::Cancelled) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Cancelled, None)
            }
            Err(e) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Failed, Some(format!("{e}")))
            }
        }
    });
    (control, rx)
}

/// Recursively relay an entire remote directory from Server A to Server B.
pub fn spawn_sftp_relay_dir(
    src_profile: SessionProfile,
    src_remote_dir: String,
    dst_profile: SessionProfile,
    dst_remote_dir: String,
) -> (TransferControl, Receiver<TransferProgress>) {
    let (tx, rx) = mpsc::channel();
    let control = TransferControl::new();
    let ctl = control.clone();
    tokio_rt().spawn(async move {
        let id = next_transfer_id();
        let name = src_remote_dir
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&src_remote_dir)
            .to_string();
        let tmp_root = std::env::temp_dir().join(format!("weshell-relay-dir-{id}"));
        let mut rep = ProgressReporter::new(tx, id, TransferDirection::Upload, name);
        let res: Result<TransferOutcome> = async {
            std::fs::create_dir_all(&tmp_root)?;
            let mkdir_cmd = format!("mkdir -p {}", shell_quote_remote_path(&dst_remote_dir));
            let _ = exec_ssh_command_full(&dst_profile, &mkdir_cmd).await?;
            let files = list_remote_files_recursive(&src_profile, &src_remote_dir).await?;
            let src_prefix = src_remote_dir.trim_end_matches('/');
            let dst_prefix = dst_remote_dir.trim_end_matches('/');
            for (idx, rf) in files.iter().enumerate() {
                if ctl.is_cancelled() {
                    return Ok(TransferOutcome::Cancelled);
                }
                let rel = rf
                    .strip_prefix(src_prefix)
                    .unwrap_or(rf)
                    .trim_start_matches('/');
                if rel.is_empty() {
                    continue;
                }
                let tmp_file = tmp_root.join(format!("f-{idx}"));
                let dst_file = format!("{dst_prefix}/{rel}");
                let dl = run_download(&src_profile, rf, &tmp_file, &ctl, &mut rep).await?;
                if matches!(dl, TransferOutcome::Cancelled) {
                    let _ = std::fs::remove_file(&tmp_file);
                    return Ok(TransferOutcome::Cancelled);
                }
                let ul = run_upload(&dst_profile, &tmp_file, &dst_file, &ctl, &mut rep, false).await;
                let _ = std::fs::remove_file(&tmp_file);
                if matches!(ul?, TransferOutcome::Cancelled) {
                    return Ok(TransferOutcome::Cancelled);
                }
            }
            Ok(TransferOutcome::Done)
        }
        .await;
        let _ = std::fs::remove_dir_all(&tmp_root);
        match res {
            Ok(TransferOutcome::Done) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Done, None)
            }
            Ok(TransferOutcome::Cancelled) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Cancelled, None)
            }
            Err(e) => {
                let (t, tot) = (rep.last_transferred, rep.last_total);
                rep.send(t, tot, TransferState::Failed, Some(format!("{e}")))
            }
        }
    });
    (control, rx)
}

/// What the remote command said on stderr / how it exited, collected by
/// a drain task that owns the channel's read half while the main loop
/// sends on the write half. Without this, a remote failure is invisible:
/// `cat > /opt/x` dies instantly with "Permission denied" on stderr, but
/// the old send-only loop never read a single inbound message, so the
/// transfer just sat at 1% forever.
struct RemoteCmdState {
    stderr: Mutex<String>,
    exit_status: Mutex<Option<u32>>,
    closed: AtomicBool,
}

impl RemoteCmdState {
    fn new() -> Self {
        Self {
            stderr: Mutex::new(String::new()),
            exit_status: Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    fn push_stderr(&self, data: &[u8]) {
        let mut g = self.stderr.lock().unwrap();
        if g.len() < 2000 {
            g.push_str(&String::from_utf8_lossy(data));
            g.truncate(2000);
        }
    }

    fn set_exit(&self, code: u32) {
        *self.exit_status.lock().unwrap() = Some(code);
    }

    fn set_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn stderr_text(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn exit_status(&self) -> Option<u32> {
        *self.exit_status.lock().unwrap()
    }
}

/// Drain one channel's inbound messages into shared state until it
/// closes. Runs as its own task so the send loop can keep working while
/// the remote side reports errors.
///
/// NOTE: break only on Close (or the receiver ending). EOF does NOT end
/// the drain: the server may send EOF *before* exit-status (OpenSSH
/// sends both when the child exits, in no guaranteed order), and
/// breaking on EOF used to swallow the exit status — the upload then
/// failed with "ended without a status code" even though the remote
/// `cat` had exited 0.
async fn drain_remote_cmd(mut read_half: russh::ChannelReadHalf, state: Arc<RemoteCmdState>) {
    while let Some(msg) = read_half.wait().await {
        match msg {
            ChannelMsg::ExtendedData { data, .. } => state.push_stderr(&data),
            ChannelMsg::ExitStatus { exit_status } => state.set_exit(exit_status),
            ChannelMsg::Close => break,
            // EOF: the remote side closed its stdout, but exit-status
            // may still be on its way — keep draining.
            ChannelMsg::Eof => {}
            _ => {}
        }
    }
    state.set_closed();
}

/// Best-effort removal of a partial remote file (cancel / failure).
/// Runs on the shared ops connection; errors are swallowed — cleanup
/// must never turn a cancel into a failure. An elevated upload leaves a
/// root-owned partial file, so its removal needs the same sudo.
async fn remove_remote_partial(profile: &SessionProfile, remote_path: &str, elevated: bool) {
    let cmd = if elevated {
        format!("sudo -n rm -f {}", shell_quote_remote_path(remote_path))
    } else {
        format!("rm -f {}", shell_quote_remote_path(remote_path))
    };
    let _ = exec_ssh_command(profile, &cmd).await;
}

/// Fire-and-forget version of [`remove_remote_partial`]. The terminal
/// (Cancelled / Failed) event must NOT wait for it: at cancel time the
/// slow link (Mac→desktop EasyTier, ~150–350KB/s) can still hold
/// megabytes of already-queued upload data, and any network round trip
/// made before reporting Cancelled queues behind that backlog — the
/// awaited `rm` took ~7s on the shared session and ~6s even on a fresh
/// connection, while the channel close itself took under 1ms. The file
/// is still deleted, just a few seconds after the UI already says
/// "cancelled"; the live test polls for its disappearance instead of
/// asserting it instantly.
fn spawn_remove_remote_partial(profile: SessionProfile, remote_path: String, elevated: bool) {
    tokio_rt().spawn(async move {
        remove_remote_partial(&profile, &remote_path, elevated).await;
    });
}

/// Cancel path for an in-flight upload: close our write side, stop the
/// drain task, delete the partial remote file in the background (see
/// [`spawn_remove_remote_partial`]).
async fn cancel_upload_cleanup(
    profile: &SessionProfile,
    remote_path: &str,
    write_half: &russh::ChannelWriteHalf<client::Msg>,
    drain_handle: &tokio::task::JoinHandle<()>,
    elevated: bool,
) {
    let _ = write_half.close().await;
    drain_handle.abort();
    spawn_remove_remote_partial(profile.clone(), remote_path.to_string(), elevated);
}

async fn run_upload(
    profile: &SessionProfile,
    local_path: &PathBuf,
    remote_path: &str,
    ctl: &TransferControl,
    rep: &mut ProgressReporter,
    force_admin: bool,
) -> Result<TransferOutcome> {
    let total = std::fs::metadata(local_path).map(|m| m.len()).ok();
    rep.last_total = total;
    rep.send(0, total, TransferState::Running, None);
    if ctl.is_cancelled() {
        return Ok(TransferOutcome::Cancelled);
    }
    let mut file = std::fs::File::open(local_path)
        .with_context(|| format!("Failed to read {}", local_path.display()))?;

    // Make sure the remote parent directory exists. A failure here is
    // surfaced (exit code + stderr) instead of silently letting the
    // upload die later at `cat`. The parent may not exist under a
    // root-owned tree (e.g. /opt/easytier/sub), so a plain failure gets
    // one `sudo -n mkdir -p` chance — never a chmod/chown.
    if let Some((parent, _)) = remote_path.rsplit_once('/') {
        if !parent.is_empty() && parent != "." {
            let cmd = format!("mkdir -p {}", shell_quote_remote_path(parent));
            match exec_ssh_command_full(profile, &cmd).await {
                Ok(o) => match o.exit_status {
                    Some(0) | None => {}
                    Some(code) => {
                        let sudo_ok = sudo_available(profile).await
                            && matches!(
                                exec_ssh_command_full(
                                    profile,
                                    &format!(
                                        "sudo -n mkdir -p {}",
                                        shell_quote_remote_path(parent)
                                    )
                                )
                                .await,
                                Ok(o2) if matches!(o2.exit_status, Some(0) | None)
                            );
                        if !sudo_ok {
                            anyhow::bail!(
                                "创建远端目录失败 (exit {code})：{}（用户 {} 对 {} 无写入权限）",
                                remote_error_text(&o.stderr, "无写入权限"),
                                profile.username,
                                parent
                            );
                        }
                    }
                },
                Err(e) => return Err(e),
            }
            if ctl.is_cancelled() {
                return Ok(TransferOutcome::Cancelled);
            }
        }
    }

    // Preflight: fail fast with a clear reason when the target directory
    // is not writable, instead of dying at 0% with a truncated remote
    // error. `mkdir -p` above succeeds on an existing directory even
    // when it is not writable (a no-op), so it cannot catch this.
    //
    // Unwritable does NOT mean "cannot upload": when this host allows
    // passwordless sudo, the write goes through `sudo -n tee` instead
    // and the file ends up root-owned (expected — the UI says so).
    // `sudo -n` never waits for a password: when sudo needs one, fail
    // fast and tell the user the two ways out.
    let parent_dir = remote_path
        .rsplit_once('/')
        .map(|(p, _)| p)
        .filter(|p| !p.is_empty())
        .unwrap_or(".");
    let mut elevated = false;
    match exec_ssh_command_full(
        profile,
        &format!("test -w {}", shell_quote_remote_path(parent_dir)),
    )
    .await
    {
        Ok(o) if o.exit_status == Some(0) => {
            if force_admin {
                if sudo_available(profile).await {
                    elevated = true;
                } else {
                    rep.admin_denied = true;
                    anyhow::bail!(
                        "管理员上传不可用：目标目录 {} 本可以写，但 sudo 需要密码（未配置免密 sudo）。请先在终端里执行一次 sudo -v 输入密码，或直接传（不走管理员）",
                        parent_dir
                    );
                }
            }
        }
        Ok(_) => {
            if sudo_available(profile).await {
                elevated = true;
            } else {
                rep.admin_denied = true;
                anyhow::bail!(
                    "用户 {} 对目录 {} 没有写入权限，且 sudo 需要密码（未配置免密 sudo）。请先在终端里执行一次 sudo -v 输入密码，或改传到有权限的目录（如 ~/）",
                    profile.username,
                    parent_dir
                );
            }
        }
        Err(e) => return Err(e),
    }
    rep.elevated = elevated;
    if ctl.is_cancelled() {
        return Ok(TransferOutcome::Cancelled);
    }

    // One channel on the shared ops connection for the whole transfer.
    let channel = open_ops_channel(profile).await?;
    if ctl.is_cancelled() {
        // Cancelled while connecting: nothing was created remotely yet.
        return Ok(TransferOutcome::Cancelled);
    }
    // Elevated write: `sudo -n tee` reads stdin and writes the file as
    // root. Its stdout echoes the input back, so it MUST go to
    // /dev/null — otherwise the echo floods the channel and the drain
    // never sees a clean exit status. Progress / pause / cancel work
    // exactly as with `cat`: both are plain stdin streamers.
    let writer_cmd = if elevated {
        format!(
            "sudo -n tee {} > /dev/null",
            shell_quote_remote_path(remote_path)
        )
    } else {
        format!("cat > {}", shell_quote_remote_path(remote_path))
    };
    channel.exec(true, writer_cmd).await?;
    // Split so a drain task can watch stderr/exit while we send: the
    // remote side can die (or refuse the file) at any moment, and the
    // send loop must find out within ~100ms, not at the end.
    let (read_half, write_half) = channel.split();
    let cmd_state = Arc::new(RemoteCmdState::new());
    let drain_handle = tokio_rt().spawn(drain_remote_cmd(read_half, cmd_state.clone()));

    // If the remote command already died, fail now with what it said
    // (e.g. "Permission denied") instead of pushing bytes at a corpse.
    // Returns the failure error when the remote side is dead.
    let check_remote_dead = |transferred: u64| -> Option<anyhow::Error> {
        if !cmd_state.is_closed() {
            return None;
        }
        match cmd_state.exit_status() {
            Some(0) => None,
            Some(code) => Some(anyhow::anyhow!(
                "远端写入失败 (exit {code})：{}",
                remote_error_text(cmd_state.stderr_text().as_bytes(), "无写入权限或磁盘已满")
            )),
            None => Some(anyhow::anyhow!(
                "远端命令意外结束（已传 {}）：{}",
                human_size(transferred),
                remote_error_text(cmd_state.stderr_text().as_bytes(), "连接中断")
            )),
        }
    };

    let mut buf = [0u8; 64 * 1024];
    let mut transferred: u64 = 0;
    // Bytes of `buf` read from disk but not sent yet. A pause can only
    // happen between chunks, so the unsent tail of a chunk must survive
    // the pause instead of being overwritten by the next `file.read`.
    let mut pending: Option<(usize, usize)> = None;
    // Upload pacing (see the root-cause note on `data_bytes` below):
    // once the send window has been exhausted once, the loop is
    // wire-limited and `transferred` grows at link speed, so the
    // estimator below measures the true wire rate and the injection
    // is paced to it. `max_writable_seen` is the largest window value
    // ever observed, i.e. the max packet size once the window is full.
    let mut wire = WireRate::new();
    let mut paced = false;
    let mut max_writable_seen: usize = 0;
    let outcome: Result<TransferOutcome> = async {
        loop {
            if ctl.is_cancelled() {
                cancel_upload_cleanup(profile, remote_path, &write_half, &drain_handle, elevated).await;
                return Ok(TransferOutcome::Cancelled);
            }
            if let Some(e) = check_remote_dead(transferred) {
                return Err(e);
            }
            // Pause stops the data flow before anything is read or sent,
            // and reports one frozen (speed 0) event so the UI never shows
            // stale speed/ETA from before the pause.
            // `wait_while_paused` only returns once resumed, so the frozen
            // event fires exactly once per pause.
            if ctl.is_paused() {
                rep.send_paused(transferred, total);
                wait_while_paused(ctl).await;
                if ctl.is_cancelled() {
                    cancel_upload_cleanup(profile, remote_path, &write_half, &drain_handle, elevated).await;
                    return Ok(TransferOutcome::Cancelled);
                }
                rep.note_resumed();
                continue;
            }
            // Either resume an unsent tail or read a fresh chunk.
            let (start, len) = match pending.take() {
                Some((s, l)) => (s, l),
                None => {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    (0, n)
                }
            };
            // Send this chunk only as far as the remote window allows.
            // `channel.data()` would block forever on a dead remote once
            // the window runs out (nothing ever replenishes it, and the
            // close is never delivered to the blocked sender), which is
            // exactly how the old code got stuck at 1% with a dead
            // Cancel button. Gating on `writable_packet_size` means we
            // never enter a send we cannot finish; a zero window just
            // waits on a 100ms tick that re-checks cancel / pause /
            // remote-dead.
            let end = start + len;
            let mut off = start;
            while off < end {
                if ctl.is_cancelled() {
                    cancel_upload_cleanup(profile, remote_path, &write_half, &drain_handle, elevated).await;
                    return Ok(TransferOutcome::Cancelled);
                }
                if let Some(e) = check_remote_dead(transferred) {
                    return Err(e);
                }
                if ctl.is_paused() {
                    // Keep the unsent tail for after the resume.
                    pending = Some((off, end - off));
                    break;
                }
                let writable = write_half.writable_packet_size().await;
                if writable > max_writable_seen {
                    max_writable_seen = writable;
                }
                if writable == 0 {
                    // First exhaustion: from here on the loop is
                    // wire-limited, so the rate estimator's samples
                    // are real link speed — drop the fill-burst samples
                    // taken while `data_bytes` was just queueing.
                    if !paced {
                        paced = true;
                        wire.clear();
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                let w = writable.min(end - off);
                // The window only shrinks through our own sends (we are
                // the only sender on this half), so a chunk measured
                // against the current window completes without blocking.
                // Own the bytes first: `data_bytes` takes
                // `impl Into<Bytes>`, and handing it a `&buf` slice
                // would hold a borrow of `buf` across the await, which
                // conflicts with `file.read(&mut buf)` above.
                let chunk = buf[off..off + w].to_vec();
                if let Err(e) = write_half.data_bytes(chunk).await {
                    return Err(e.into());
                }
                off += w;
                transferred += w as u64;
                wire.record(Instant::now(), transferred);
                rep.last_transferred = transferred;
                rep.send_throttled(transferred, total);
                // Pace the injection to the wire rate, so at most ~one
                // chunk sits ahead of the remote: a pause then stops
                // the flow within ~a chunk instead of letting a whole
                // ~2MB SSH window drain for seconds afterwards, and
                // progress can never jump by a windowful on resume.
                // Root cause of the old jump: `data_bytes` only queues
                // into russh's session mpsc (window ~2MB), so
                // `transferred` counted bytes the remote had not
                // received yet; the loop refilled the freed window in
                // milliseconds after a resume and the next throttled
                // UI event leapt by megabytes.
                if paced {
                    let mut rate = wire.rate_bps();
                    // Window still full while paced: we are injecting
                    // slower than the link, so grow the rate instead
                    // of trusting a stale low estimate.
                    if rate > 0 && max_writable_seen > 0 && writable >= max_writable_seen {
                        rate = ((rate as f64 * 1.25) as u64).min(64 * 1024 * 1024);
                    }
                    if rate >= 16 * 1024 {
                        let delay = Duration::from_secs_f64(w as f64 / rate as f64)
                            .min(Duration::from_millis(250));
                        pace_sleep(delay, ctl).await;
                    }
                }
            }
        }
        // All bytes sent: tell the remote `cat` we are done, then wait
        // for it to exit (bounded, cancel-aware). The drain task has
        // been collecting the exit status all along.
        if let Err(e) = write_half.eof().await {
            return Err(e.into());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if ctl.is_cancelled() {
                cancel_upload_cleanup(profile, remote_path, &write_half, &drain_handle, elevated).await;
                return Ok(TransferOutcome::Cancelled);
            }
            // End when the channel closed OR the exit status is known:
            // the server may send exit-status without a following Close,
            // and the drain keeps waiting in that case.
            if cmd_state.is_closed() || cmd_state.exit_status().is_some() {
                break;
            }
            if Instant::now() > deadline {
                return Err(anyhow::anyhow!("等待远端命令结束超时（30s）"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        match cmd_state.exit_status() {
            Some(0) => {}
            Some(code) => {
                return Err(anyhow::anyhow!(
                    "远端写入失败 (exit {code})：{}",
                    remote_error_text(
                        cmd_state.stderr_text().as_bytes(),
                        "无写入权限或磁盘已满"
                    )
                ));
            }
            None => {
                return Err(anyhow::anyhow!(
                    "远端命令结束时未返回状态码：{}",
                    remote_error_text(cmd_state.stderr_text().as_bytes(), "连接中断")
                ));
            }
        }
        rep.last_transferred = transferred;
        Ok(TransferOutcome::Done)
    }
    .await;

    drain_handle.abort();
    match outcome {
        Ok(TransferOutcome::Cancelled) => Ok(TransferOutcome::Cancelled),
        Ok(TransferOutcome::Done) => Ok(TransferOutcome::Done),
        Err(e) => {
            // A failed upload must not leave a partial file behind.
            // Backgrounded: same slow-link queue as the cancel path —
            // the Failed event must not wait for the `rm`.
            spawn_remove_remote_partial(profile.clone(), remote_path.to_string(), elevated);
            Err(e)
        }
    }
}

fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

struct SshClientHandler {
    host: String,
    port: u16,
    remote_forwards: Arc<Mutex<HashMap<u16, (String, u16)>>>,
    host_key_mismatch: Arc<Mutex<Option<(String, String)>>>,
}

impl SshClientHandler {
    fn new(host: String, port: u16) -> Self {
        Self {
            host,
            port,
            remote_forwards: Arc::new(Mutex::new(HashMap::new())),
            host_key_mismatch: Arc::new(Mutex::new(None)),
        }
    }
}

fn server_key_fingerprint(key: &russh::keys::PublicKeyOrCertificate) -> String {
    match key {
        russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => {
            key.fingerprint(HashAlg::Sha256).to_string()
        }
        russh::keys::PublicKeyOrCertificate::Certificate(cert) => {
            cert.public_key().fingerprint(HashAlg::Sha256).to_string()
        }
    }
}

impl Handler for SshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let fp = server_key_fingerprint(server_public_key);
        let strict = load_preferences().strict_host_key;
        match verify_or_trust_host_key(&self.host, self.port, &fp, strict) {
            HostKeyCheck::Trusted | HostKeyCheck::NewlyTrusted => Ok(true),
            HostKeyCheck::Changed { expected, received } => {
                if let Ok(mut g) = self.host_key_mismatch.lock() {
                    *g = Some((expected, received));
                }
                Ok(false)
            }
        }
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        _reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> std::result::Result<(), Self::Error> {
        let target = self
            .remote_forwards
            .lock()
            .ok()
            .and_then(|map| map.get(&(connected_port as u16)).cloned());
        if let Some((local_host, local_port)) = target {
            tokio::spawn(async move {
                if let Ok(mut tcp) =
                    tokio::net::TcpStream::connect((local_host.as_str(), local_port)).await
                {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                }
            });
        }
        Ok(())
    }
}

/// Resolve a `ProxyJump` target (`profile_name` or `user@host[:port]`) into a
/// `SessionProfile` for the bastion host.
fn resolve_jump_profile(spec: &str, fallback_user: &str) -> SessionProfile {
    let trimmed = spec.trim();
    if let Some(found) = load_profiles()
        .into_iter()
        .find(|p| p.kind == SessionKind::Ssh && (p.name == trimmed || p.id == trimmed))
    {
        return found;
    }
    let (user, host_port) = match trimmed.split_once('@') {
        Some((u, hp)) => (u.trim().to_string(), hp.trim()),
        None => (fallback_user.to_string(), trimmed),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.trim().to_string(), p.trim().parse::<u16>().unwrap_or(22)),
        None => (host_port.to_string(), 22),
    };
    SessionProfile::new_ssh(
        format!("jump-{host}"),
        "跳板机",
        host,
        port,
        user,
        AuthMethod::PrivateKey,
        None,
        Some("~/.ssh/id_ed25519".to_string()),
    )
}

/// Connect an SSH session directly or through an optional `ProxyJump` bastion.
async fn connect_ssh_with_jump(
    profile: &SessionProfile,
    handler: SshClientHandler,
) -> Result<client::Handle<SshClientHandler>> {
    let config = ssh_client_config();
    if let Some(jump_spec) = profile
        .proxy_jump
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let jump_prof = resolve_jump_profile(jump_spec, &profile.username);
        let jump_addr = format!("{}:{}", jump_prof.host, jump_prof.port);
        let jump_handler = SshClientHandler::new(jump_prof.host.clone(), jump_prof.port);
        let mut jump_session = client::connect(ssh_client_config(), &jump_addr, jump_handler)
            .await
            .with_context(|| format!("连接跳板机 {jump_addr} 失败"))?;
        let jump_auth = authenticate_session(&mut jump_session, &jump_prof)
            .await
            .with_context(|| format!("跳板机 {jump_addr} 认证失败"))?;
        if !matches!(jump_auth, AuthResult::Success) {
            anyhow::bail!("跳板机 {jump_addr} 认证被拒绝（请确认跳板机已配置公钥或已保存密码）");
        }
        let tunnel_ch = jump_session
            .channel_open_direct_tcpip(&profile.host, profile.port as u32, "127.0.0.1", 0)
            .await
            .with_context(|| {
                format!(
                    "通过跳板机 {jump_addr} 隧道连接 {}:{} 失败",
                    profile.host, profile.port
                )
            })?;
        let session = client::connect_stream(config, tunnel_ch.into_stream(), handler).await?;
        tokio::spawn(async move {
            let _keep = jump_session;
            std::future::pending::<()>().await;
        });
        Ok(session)
    } else {
        let addr = format!("{}:{}", profile.host, profile.port);
        Ok(client::connect(config, &addr, handler).await?)
    }
}

/// RAII guard that aborts all port-forwarding tasks when the SSH attempt ends.
struct TunnelGuard(Vec<tokio::task::JoinHandle<()>>);

impl Drop for TunnelGuard {
    fn drop(&mut self) {
        for h in self.0.drain(..) {
            h.abort();
        }
    }
}

/// Minimal RFC 1928 SOCKS5 server over an SSH `direct-tcpip` tunnel (`-D`).
async fn serve_socks5_conn(
    mut tcp: tokio::net::TcpStream,
    session: Arc<client::Handle<SshClientHandler>>,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut hdr = [0u8; 2];
    tcp.read_exact(&mut hdr).await?;
    if hdr[0] != 0x05 {
        anyhow::bail!("unsupported SOCKS version");
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    tcp.read_exact(&mut methods).await?;
    tcp.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    tcp.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        let _ = tcp
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        anyhow::bail!("only SOCKS5 CONNECT is supported");
    }
    let dest_host = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            tcp.read_exact(&mut ip).await?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            tcp.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            tcp.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
        0x04 => {
            let mut ip = [0u8; 16];
            tcp.read_exact(&mut ip).await?;
            std::net::Ipv6Addr::from(ip).to_string()
        }
        _ => anyhow::bail!("invalid SOCKS5 atyp"),
    };
    let mut port_buf = [0u8; 2];
    tcp.read_exact(&mut port_buf).await?;
    let dest_port = u16::from_be_bytes(port_buf);

    match session
        .channel_open_direct_tcpip(&dest_host, dest_port as u32, "127.0.0.1", 0)
        .await
    {
        Ok(ch) => {
            tcp.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?;
            let mut stream = ch.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
        }
        Err(_) => {
            let _ = tcp
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
        }
    }
    Ok(())
}

/// Start all configured `-L`, `-R`, `-D` port forwards on an authenticated SSH session.
async fn start_port_forwards(
    session: &Arc<client::Handle<SshClientHandler>>,
    remote_forwards: &Arc<Mutex<HashMap<u16, (String, u16)>>>,
    rules: &[PortForwardRule],
) -> (TunnelGuard, Vec<String>) {
    let mut handles = Vec::new();
    let mut notices = Vec::new();
    for rule in rules {
        match rule.kind {
            PortForwardKind::Local => {
                let bind = format!("127.0.0.1:{}", rule.bind_port);
                match tokio::net::TcpListener::bind(&bind).await {
                    Ok(listener) => {
                        let sess = session.clone();
                        let thost = rule.target_host.clone();
                        let tport = rule.target_port;
                        notices.push(format!("L:{}→{}:{}", rule.bind_port, thost, tport));
                        handles.push(tokio::spawn(async move {
                            while let Ok((mut tcp, _)) = listener.accept().await {
                                let sess = sess.clone();
                                let thost = thost.clone();
                                tokio::spawn(async move {
                                    if let Ok(ch) = sess
                                        .channel_open_direct_tcpip(
                                            &thost,
                                            tport as u32,
                                            "127.0.0.1",
                                            0,
                                        )
                                        .await
                                    {
                                        let mut stream = ch.into_stream();
                                        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream)
                                            .await;
                                    }
                                });
                            }
                        }));
                    }
                    Err(e) => notices.push(format!("L:{} 绑定失败({e})", rule.bind_port)),
                }
            }
            PortForwardKind::Dynamic => {
                let bind = format!("127.0.0.1:{}", rule.bind_port);
                match tokio::net::TcpListener::bind(&bind).await {
                    Ok(listener) => {
                        let sess = session.clone();
                        notices.push(format!("D:{} (SOCKS5)", rule.bind_port));
                        handles.push(tokio::spawn(async move {
                            while let Ok((tcp, _)) = listener.accept().await {
                                let sess = sess.clone();
                                tokio::spawn(async move {
                                    let _ = serve_socks5_conn(tcp, sess).await;
                                });
                            }
                        }));
                    }
                    Err(e) => notices.push(format!("D:{} 绑定失败({e})", rule.bind_port)),
                }
            }
            PortForwardKind::Remote => {
                if let Ok(mut map) = remote_forwards.lock() {
                    map.insert(
                        rule.bind_port,
                        (rule.target_host.clone(), rule.target_port),
                    );
                }
                match session
                    .tcpip_forward("0.0.0.0", rule.bind_port as u32)
                    .await
                {
                    Ok(_) => notices.push(format!(
                        "R:{}→{}:{}",
                        rule.bind_port, rule.target_host, rule.target_port
                    )),
                    Err(e) => notices.push(format!("R:{} 转发失败({e})", rule.bind_port)),
                }
            }
        }
    }
    (TunnelGuard(handles), notices)
}

/// Native Telnet client backend (RFC 854 minimal IAC negotiation).
async fn run_telnet_session(
    profile: SessionProfile,
    ev_tx: Sender<BackendEvent>,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<BackendCmd>,
    notify: Arc<dyn Fn() + Send + Sync>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let port = if profile.port == 0 { 23 } else { profile.port };
    let addr = format!("{}:{}", profile.host, port);
    let _ = ev_tx.send(BackendEvent::Status(format!("Telnet 连接中 · {addr}…")));
    notify();

    let mut tcp =
        match tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(&addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let _ = ev_tx.send(BackendEvent::Closed(format!("Telnet 连接失败：{e}")));
                notify();
                return;
            }
            Err(_) => {
                let _ = ev_tx.send(BackendEvent::Closed(format!("Telnet 连接 {addr} 超时")));
                notify();
                return;
            }
        };

    let _ = ev_tx.send(BackendEvent::Status(format!("Connected (Telnet {addr})")));
    notify();

    let mut buf = [0u8; 4096];
    loop {
        tokio::select! {
            res = tcp.read(&mut buf) => {
                match res {
                    Ok(0) => {
                        let _ = ev_tx.send(BackendEvent::Closed("Telnet 连接已关闭".to_string()));
                        notify();
                        break;
                    }
                    Ok(n) => {
                        let mut clean = Vec::with_capacity(n);
                        let mut replies = Vec::new();
                        let mut i = 0;
                        while i < n {
                            if buf[i] == 0xFF && i + 1 < n {
                                let cmd = buf[i + 1];
                                if cmd == 0xFF {
                                    clean.push(0xFF);
                                    i += 2;
                                } else if matches!(cmd, 0xFB..=0xFE) && i + 2 < n {
                                    let opt = buf[i + 2];
                                    let reply = if cmd == 0xFD || cmd == 0xFE { 0xFC } else { 0xFE };
                                    replies.extend_from_slice(&[0xFF, reply, opt]);
                                    i += 3;
                                } else {
                                    i += 2;
                                }
                            } else {
                                clean.push(buf[i]);
                                i += 1;
                            }
                        }
                        if !replies.is_empty() {
                            let _ = tcp.write_all(&replies).await;
                        }
                        if !clean.is_empty() {
                            let _ = ev_tx.send(BackendEvent::Output(clean));
                            notify();
                        }
                    }
                    Err(e) => {
                        let _ = ev_tx.send(BackendEvent::Closed(format!("Telnet 读取错误：{e}")));
                        notify();
                        break;
                    }
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(BackendCmd::Input(bytes)) => {
                        if tcp.write_all(&bytes).await.is_err() {
                            break;
                        }
                    }
                    Some(BackendCmd::Close) | None => break,
                    Some(_) => {}
                }
            }
        }
    }
}

async fn authenticate_session(
    session: &mut client::Handle<SshClientHandler>,
    profile: &SessionProfile,
) -> Result<AuthResult> {
    match profile.auth_method {
        AuthMethod::Password => {
            let pwd = profile.password.clone().unwrap_or_default();
            Ok(session.authenticate_password(&profile.username, pwd).await?)
        }
        AuthMethod::PrivateKey => {
            // 1. Try Unix SSH Agent (SSH_AUTH_SOCK) first, just like OpenSSH / XSH Term
            #[cfg(unix)]
            if let Ok(mut agent) = russh::keys::agent::client::AgentClient::connect_env().await {
                if let Ok(identities) = agent.request_identities().await {
                    let best_hash = session
                        .best_supported_rsa_hash()
                        .await
                        .ok()
                        .flatten()
                        .flatten();
                    for id in identities {
                        if let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = id {
                            let hash = if key.algorithm().is_rsa() {
                                best_hash
                            } else {
                                None
                            };
                            if let Ok(res) = session
                                .authenticate_publickey_with(
                                    &profile.username,
                                    key,
                                    hash,
                                    &mut agent,
                                )
                                .await
                            {
                                if matches!(res, AuthResult::Success) {
                                    return Ok(res);
                                }
                            }
                        }
                    }
                }
            }

            // 2. Fallback to key files on disk
            let mut candidates: Vec<String> = Vec::new();
            if let Some(p) = &profile.private_key_path {
                if !p.trim().is_empty() {
                    candidates.push(p.clone());
                }
            }
            for fallback in ["~/.ssh/id_ed25519", "~/.ssh/id_rsa", "~/.ssh/id_ecdsa"] {
                if !candidates.iter().any(|c| c == fallback) {
                    candidates.push(fallback.to_string());
                }
            }

            let existing_keys: Vec<PathBuf> = candidates
                .into_iter()
                .map(|c| expand_tilde(&c))
                .filter(|p| p.exists())
                .collect();

            if existing_keys.is_empty() {
                return Ok(AuthResult::Failure {
                    remaining_methods: russh::MethodSet::empty(),
                    partial_success: false,
                });
            }

            let best_hash = session.best_supported_rsa_hash().await?.flatten();
            let mut last_res = None;
            let mut key_errors = Vec::new();

            for resolved in existing_keys {
                match load_secret_key(&resolved, profile.password.as_deref()) {
                    Ok(key) => {
                        let res = session
                            .authenticate_publickey(
                                &profile.username,
                                PrivateKeyWithHashAlg::new(Arc::new(key), best_hash),
                            )
                            .await?;
                        if matches!(res, AuthResult::Success) {
                            return Ok(res);
                        }
                        last_res = Some(res);
                    }
                    Err(e) => {
                        key_errors.push(format!("{}: {e}", resolved.display()));
                    }
                }
            }

            if let Some(pwd) = &profile.password {
                if !pwd.is_empty() {
                    let res = session
                        .authenticate_password(&profile.username, pwd.clone())
                        .await?;
                    if matches!(res, AuthResult::Success) {
                        return Ok(res);
                    }
                    last_res = Some(res);
                }
            }

            if let Some(res) = last_res {
                Ok(res)
            } else if !key_errors.is_empty() {
                anyhow::bail!("Failed to load SSH key(s): {}", key_errors.join("; "))
            } else {
                anyhow::bail!("No usable SSH key found in ~/.ssh/ and no password provided")
            }
        }
    }
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(stripped) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    }
    PathBuf::from(path)
}

/// How one SSH connection attempt ended. The supervisor decides what
/// happens next; the attempt itself never retries.
enum AttemptOutcome {
    /// The remote shell exited and reported an exit status (`exit`,
    /// logout, …). Never auto-reconnect.
    NormalExit(Option<u32>),
    /// The user closed the pane/tab (or cancelled the initial
    /// connect). Never auto-reconnect.
    UserClose,
    /// The user pressed 取消重连 during a reconnect attempt.
    CancelReconnect,
    /// The connection dropped unexpectedly (network, keepalive death,
    /// remote sshd killed, …). `connected` says whether this attempt
    /// had reached a live shell before dropping.
    Unexpected { reason: String, connected: bool },
    /// Do not retry: authentication definitively failed / was
    /// cancelled, no usable credentials, …
    Fatal(String),
}

/// Classify a channel ending: an exit status means the shell itself
/// exited normally (even a nonzero code — `exit 3` is still the user
/// leaving); an exit signal or a bare EOF/close means the connection
/// was cut under us.
fn classify_channel_end(
    exit_status: Option<u32>,
    exit_signal: Option<String>,
    fallback_reason: &str,
) -> AttemptOutcome {
    if exit_status.is_some() {
        AttemptOutcome::NormalExit(exit_status)
    } else if let Some(sig) = exit_signal {
        AttemptOutcome::Unexpected {
            reason: format!("远端 shell 被信号终止（{sig}）"),
            connected: true,
        }
    } else {
        AttemptOutcome::Unexpected {
            reason: fallback_reason.to_string(),
            connected: true,
        }
    }
}

/// One connection attempt: TCP → auth (with the in-terminal password
/// prompt) → pty/shell → pump until the channel ends. `attempt_no` is
/// 0 for the first connect, ≥1 for reconnect attempts; `ever_connected`
/// distinguishes "never got in" (auth failure is fatal) from "was in,
/// got dropped" (auth failure is worth retrying — the credentials
/// demonstrably worked before).
#[allow(clippy::too_many_arguments)]
async fn run_ssh_attempt(
    profile: &mut SessionProfile,
    cur_cols: &mut u16,
    cur_rows: &mut u16,
    attempt_no: u32,
    ever_connected: bool,
    ev_tx: &Sender<BackendEvent>,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<BackendCmd>,
    notify: &Arc<dyn Fn() + Send + Sync>,
) -> AttemptOutcome {
    let reconnecting = attempt_no > 0;
    let _ = ev_tx.send(BackendEvent::Status(if reconnecting {
        format!(
            "正在重新连接 · {}@{}（第 {attempt_no} 次尝试）…",
            profile.username, profile.host
        )
    } else {
        format!("TCP 连接中 · {}:{}…", profile.host, profile.port)
    }));
    notify();

    let addr = format!("{}:{}", profile.host, profile.port);
    let handler = SshClientHandler::new(profile.host.clone(), profile.port);
    let remote_forwards = handler.remote_forwards.clone();
    let host_key_mismatch = handler.host_key_mismatch.clone();
    let mut session = {
        let mut connect_fut = Box::pin(connect_ssh_with_jump(profile, handler));
        let mut connect_deadline = Box::pin(tokio::time::sleep(CONNECT_TIMEOUT));
        loop {
            tokio::select! {
                res = &mut connect_fut => {
                    match res {
                        Ok(s) => break s,
                        Err(e) => {
                            if let Ok(Some((expected, received))) =
                                host_key_mismatch.lock().map(|g| g.clone())
                            {
                                return AttemptOutcome::Fatal(format!(
                                    "主机指纹变更告警（已拦截）！\n原指纹: {expected}\n新指纹: {received}\n若服务器已重装，请在「设置 → 通用」清空已知主机指纹后重试。"
                                ));
                            }
                            return AttemptOutcome::Unexpected {
                                reason: format!("连接 {addr} 失败：{e}"),
                                connected: false,
                            };
                        }
                    }
                }
                _ = &mut connect_deadline => {
                    return AttemptOutcome::Unexpected {
                        reason: format!("连接 {addr} 超时"),
                        connected: false,
                    };
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(BackendCmd::Resize(c, r)) => {
                            *cur_cols = c;
                            *cur_rows = r;
                        }
                        Some(BackendCmd::Close) | None => return AttemptOutcome::UserClose,
                        Some(BackendCmd::CancelReconnect) if reconnecting => {
                            return AttemptOutcome::CancelReconnect;
                        }
                        Some(_) => {}
                    }
                }
            }
        }
    };

    let mut auth_res = {
        let _ = ev_tx.send(BackendEvent::Status(format!(
            "认证中 · {}@{}…",
            profile.username, profile.host
        )));
        notify();
        let mut auth_fut = Box::pin(authenticate_session(&mut session, profile));
        let mut auth_deadline = Box::pin(tokio::time::sleep(AUTH_TIMEOUT));
        loop {
            tokio::select! {
                res = &mut auth_fut => {
                    match res {
                        Ok(r) => break r,
                        Err(e) => return AttemptOutcome::Unexpected {
                            reason: format!("认证时连接中断：{e}"),
                            connected: false,
                        },
                    }
                }
                _ = &mut auth_deadline => {
                    return AttemptOutcome::Unexpected {
                        reason: "认证超时".to_string(),
                        connected: false,
                    };
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(BackendCmd::Resize(c, r)) => {
                            *cur_cols = c;
                            *cur_rows = r;
                        }
                        Some(BackendCmd::Close) | None => return AttemptOutcome::UserClose,
                        Some(BackendCmd::CancelReconnect) if reconnecting => {
                            return AttemptOutcome::CancelReconnect;
                        }
                        Some(_) => {}
                    }
                }
            }
        }
    };

    // Interactive password prompt inside the terminal if key auth
    // failed and no (working) password was pre-set. On a reconnect the
    // learned password is already in `profile`, so this only runs
    // when the credentials genuinely stopped working.
    let mut attempts = 0;
    while !matches!(auth_res, AuthResult::Success) && attempts < 3 {
        attempts += 1;
        let prompt = if attempts == 1 {
            format!("{}@{}'s password: ", profile.username, profile.host)
        } else {
            format!(
                "\r\nPermission denied, please try again.\r\n{}@{}'s password: ",
                profile.username, profile.host
            )
        };
        let _ = ev_tx.send(BackendEvent::Output(prompt.into_bytes()));
        let _ = ev_tx.send(BackendEvent::Status("等待输入密码…".to_string()));
        notify();

        let mut pwd_buf = String::new();
        loop {
            match cmd_rx.recv().await {
                Some(BackendCmd::Input(bytes)) => {
                    let mut done = false;
                    let mut cancelled = false;
                    for &b in &bytes {
                        match b {
                            b'\r' | b'\n' => {
                                let _ = ev_tx.send(BackendEvent::Output(b"\r\n".to_vec()));
                                notify();
                                done = true;
                                break;
                            }
                            0x7f | 0x08 => {
                                pwd_buf.pop();
                            }
                            0x03 => {
                                cancelled = true;
                                break;
                            }
                            _ if !b.is_ascii_control() => {
                                pwd_buf.push(b as char);
                            }
                            _ => {}
                        }
                    }
                    if cancelled {
                        return AttemptOutcome::Fatal("认证已取消".to_string());
                    }
                    if done {
                        break;
                    }
                }
                Some(BackendCmd::Close) | None => return AttemptOutcome::UserClose,
                Some(BackendCmd::CancelReconnect) if reconnecting => {
                    return AttemptOutcome::CancelReconnect;
                }
                Some(BackendCmd::Resize(c, r)) => {
                    *cur_cols = c;
                    *cur_rows = r;
                }
                Some(_) => {}
            }
        }

        let pwd_attempt = pwd_buf.clone();
        match tokio::time::timeout(
            AUTH_TIMEOUT,
            session.authenticate_password(&profile.username, pwd_buf),
        )
        .await
        {
            Ok(Ok(res)) => auth_res = res,
            Ok(Err(e)) => {
                return AttemptOutcome::Unexpected {
                    reason: format!("认证时连接中断：{e}"),
                    connected: false,
                };
            }
            Err(_) => {
                return AttemptOutcome::Unexpected {
                    reason: "认证超时".to_string(),
                    connected: false,
                };
            }
        }
        if matches!(auth_res, AuthResult::Success) {
            // Remember it for the next reconnect attempt (the UI also
            // persists it via the event, as before).
            profile.auth_method = AuthMethod::Password;
            profile.password = Some(pwd_attempt.clone());
            let _ = ev_tx.send(BackendEvent::AuthenticatedPassword(pwd_attempt));
        }
    }

    if !matches!(auth_res, AuthResult::Success) {
        let reason = "认证失败：密码或密钥不正确".to_string();
        return if ever_connected {
            // These credentials worked before the drop; a rejection
            // now is more likely a server hiccup than a wrong secret.
            AttemptOutcome::Unexpected {
                reason,
                connected: false,
            }
        } else {
            AttemptOutcome::Fatal(reason)
        };
    }

    let _ = ev_tx.send(BackendEvent::Status("正在打开会话…".to_string()));
    notify();

    let session = Arc::new(session);
    let (_tunnel_guard, tunnel_notices) = if !profile.port_forwards.is_empty() {
        start_port_forwards(&session, &remote_forwards, &profile.port_forwards).await
    } else {
        (TunnelGuard(Vec::new()), Vec::new())
    };
    if !tunnel_notices.is_empty() {
        let msg = format!(
            "\x1b[36m[WeShell 隧道]\x1b[0m {}\r\n",
            tunnel_notices.join(" · ")
        );
        let _ = ev_tx.send(BackendEvent::Output(msg.into_bytes()));
        notify();
    }

    // Open the channel / pty / shell, still honouring Close and
    // CancelReconnect while each request is in flight.
    macro_rules! await_cmd {
        ($fut:expr, $what:expr) => {{
            let mut fut = Box::pin($fut);
            let mut deadline = Box::pin(tokio::time::sleep(AUTH_TIMEOUT));
            loop {
                tokio::select! {
                    res = &mut fut => {
                        match res {
                            Ok(v) => break v,
                            Err(e) => return AttemptOutcome::Unexpected {
                                reason: format!("{}失败：{e}", $what),
                                connected: false,
                            },
                        }
                    }
                    _ = &mut deadline => {
                        return AttemptOutcome::Unexpected {
                            reason: format!("{}超时", $what),
                            connected: false,
                        };
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(BackendCmd::Resize(c, r)) => {
                                *cur_cols = c;
                                *cur_rows = r;
                            }
                            Some(BackendCmd::Close) | None => {
                                return AttemptOutcome::UserClose;
                            }
                            Some(BackendCmd::CancelReconnect) if reconnecting => {
                                return AttemptOutcome::CancelReconnect;
                            }
                            Some(_) => {}
                        }
                    }
                }
            }
        }};
    }

    let mut channel = await_cmd!(session.channel_open_session(), "打开会话通道");
    await_cmd!(
        channel.request_pty(
            false,
            "xterm-256color",
            (*cur_cols).max(10) as u32,
            (*cur_rows).max(4) as u32,
            0,
            0,
            &[(Pty::ECHO, 1)],
        ),
        "请求终端"
    );
    await_cmd!(channel.request_shell(false), "打开 shell");

    if reconnecting {
        // Say it in the terminal itself, honestly: this is a NEW
        // shell; whatever was running in the old one is gone.
        let _ = ev_tx.send(BackendEvent::Output(
            "\r\n\x1b[32m[已重新连接 — 这是新的 shell 会话，断开前的远端进程不会恢复]\x1b[0m\r\n"
                .as_bytes()
                .to_vec(),
        ));
        let _ = ev_tx.send(BackendEvent::Reconnected);
    }
    let _ = ev_tx.send(BackendEvent::Status(format!(
        "Connected ({}@{})",
        profile.username, profile.host
    )));
    notify();

    let mut exit_status: Option<u32> = None;
    let mut exit_signal: Option<String> = None;
    // After EOF/Close, give the exit-status a short grace window to
    // arrive before classifying: EOF can precede exit-status, and
    // mistaking a normal `exit` for a drop would reconnect a session
    // the user deliberately left.
    let mut close_deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        tokio::select! {
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { ref data }) => {
                        let _ = ev_tx.send(BackendEvent::Output(data.to_vec()));
                        notify();
                    }
                    Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                        let _ = ev_tx.send(BackendEvent::Output(data.to_vec()));
                        notify();
                    }
                    Some(ChannelMsg::ExitStatus { exit_status: code }) => {
                        exit_status = Some(code);
                        if close_deadline.is_some() {
                            return AttemptOutcome::NormalExit(exit_status);
                        }
                    }
                    Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                        exit_signal = Some(format!("{signal_name:?}"));
                        if close_deadline.is_none() {
                            close_deadline = Some(Box::pin(tokio::time::sleep(
                                Duration::from_millis(500),
                            )));
                        }
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) => {
                        if exit_status.is_some() {
                            return AttemptOutcome::NormalExit(exit_status);
                        }
                        if close_deadline.is_none() {
                            close_deadline = Some(Box::pin(tokio::time::sleep(
                                Duration::from_millis(500),
                            )));
                        }
                    }
                    None => {
                        // The transport is gone (keepalive death,
                        // network cut, sshd killed): no more messages
                        // can arrive, classify on what we have.
                        return classify_channel_end(
                            exit_status,
                            exit_signal.take(),
                            "连接已断开（远端关闭或网络中断）",
                        );
                    }
                    _ => {}
                }
            }
            _ = async {
                match close_deadline.as_mut() {
                    Some(d) => d.await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                return classify_channel_end(
                    exit_status,
                    exit_signal.take(),
                    "连接已断开（远端关闭或网络中断）",
                );
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(BackendCmd::Input(bytes)) => {
                        if let Err(e) = channel.data(&bytes[..]).await {
                            return classify_channel_end(
                                exit_status,
                                exit_signal.take(),
                                &format!("连接已断开（发送失败：{e}）"),
                            );
                        }
                    }
                    Some(BackendCmd::Resize(c, r)) => {
                        *cur_cols = c;
                        *cur_rows = r;
                        let _ = channel
                            .window_change(c.max(10) as u32, r.max(4) as u32, 0, 0)
                            .await;
                    }
                    Some(BackendCmd::Close) | None => {
                        let _ = channel.eof().await;
                        let _ = channel.close().await;
                        return AttemptOutcome::UserClose;
                    }
                    // Reconnect controls are meaningless while live.
                    Some(_) => {}
                }
            }
        }
    }
}

/// What the backoff wait / disconnected-idle wait decided.
enum WaitDecision {
    /// Proceed with the next attempt now.
    Proceed,
    /// The user cancelled auto-reconnect: go idle-disconnected.
    Cancelled,
    /// The user closed the pane: end the supervisor.
    Closed,
}

/// Owns one SSH pane for its whole life: first connect, then — after
/// any unexpected drop — backoff auto-reconnect (1s → 2s → 5s → 10s
/// → 30s…) until it succeeds, the user cancels (idle, with a manual
/// retry button), the shell exits normally, or auth definitively
/// fails. Every transition is reported to the UI; nothing fails
/// silently into a dead pane with a red dot.
async fn run_ssh_supervisor(
    mut profile: SessionProfile,
    cols: u16,
    rows: u16,
    ev_tx: Sender<BackendEvent>,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<BackendCmd>,
    notify: Arc<dyn Fn() + Send + Sync>,
) {
    let mut cur_cols = cols;
    let mut cur_rows = rows;
    let mut ever_connected = false;
    let mut attempt_no: u32 = 0;
    // Set when the user pressed 重新连接 from the idle state: the
    // next attempt runs immediately instead of after a backoff.
    let mut manual_immediate = false;
    let mut last_reason = String::new();

    'outer: loop {
        if attempt_no > 0 && !manual_immediate {
            let delay = reconnect_backoff(attempt_no);
            let _ = ev_tx.send(BackendEvent::Reconnecting {
                attempt: attempt_no,
                delay_secs: Some(delay.as_secs()),
                reason: last_reason.clone(),
            });
            notify();
            match wait_backoff(delay, &mut cur_cols, &mut cur_rows, &mut cmd_rx).await {
                WaitDecision::Proceed => {}
                WaitDecision::Closed => return,
                WaitDecision::Cancelled => {
                    match wait_disconnected_idle(
                        &last_reason,
                        &ev_tx,
                        &notify,
                        &mut cur_cols,
                        &mut cur_rows,
                        &mut cmd_rx,
                    )
                    .await
                    {
                        WaitDecision::Proceed => {
                            manual_immediate = true;
                            attempt_no = 1;
                            continue 'outer;
                        }
                        _ => return,
                    }
                }
            }
        }
        manual_immediate = false;

        if attempt_no > 0 {
            let _ = ev_tx.send(BackendEvent::Reconnecting {
                attempt: attempt_no,
                delay_secs: None,
                reason: last_reason.clone(),
            });
            notify();
        }

        let outcome = run_ssh_attempt(
            &mut profile,
            &mut cur_cols,
            &mut cur_rows,
            attempt_no,
            ever_connected,
            &ev_tx,
            &mut cmd_rx,
            &notify,
        )
        .await;

        match outcome {
            AttemptOutcome::NormalExit(code) => {
                let msg = match code {
                    Some(0) | None => "会话已退出".to_string(),
                    Some(c) => format!("会话已退出（退出码 {c}）"),
                };
                let _ = ev_tx.send(BackendEvent::Closed(msg));
                notify();
                return;
            }
            AttemptOutcome::UserClose => return,
            AttemptOutcome::Fatal(reason) => {
                let _ = ev_tx.send(BackendEvent::Output(
                    format!("\r\n\x1b[31m[SSH 错误] {reason}\x1b[0m\r\n").into_bytes(),
                ));
                let _ = ev_tx.send(BackendEvent::Closed(reason));
                notify();
                return;
            }
            AttemptOutcome::CancelReconnect => {
                match wait_disconnected_idle(
                    &last_reason,
                    &ev_tx,
                    &notify,
                    &mut cur_cols,
                    &mut cur_rows,
                    &mut cmd_rx,
                )
                .await
                {
                    WaitDecision::Proceed => {
                        manual_immediate = true;
                        attempt_no = 1;
                        continue 'outer;
                    }
                    _ => return,
                }
            }
            AttemptOutcome::Unexpected { reason, connected } => {
                if connected {
                    ever_connected = true;
                    // A live session just dropped: the next retry is
                    // attempt 1 again, whatever the counter was.
                    attempt_no = 0;
                }
                last_reason = reason;
                // The file-management (ops) connection for this host
                // is presumably just as dead: evict it so the drawer
                // rebuilds a fresh one instead of reusing a corpse.
                // (The drawer UI itself clears on the Reconnecting
                // event — it must not show the old listing as if
                // still connected.)
                ops_evict(&profile).await;
                attempt_no += 1;
                continue 'outer;
            }
        }
    }
}

/// Sleep out one backoff delay, still honouring pane commands:
/// ReconnectNow skips the wait, CancelReconnect goes idle, Close
/// ends everything, Resize is remembered for the next attempt, and
/// typed input is dropped (there is no shell to receive it — the
/// banner says so).
async fn wait_backoff(
    delay: Duration,
    cur_cols: &mut u16,
    cur_rows: &mut u16,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<BackendCmd>,
) -> WaitDecision {
    let mut deadline = Box::pin(tokio::time::sleep(delay));
    loop {
        tokio::select! {
            _ = &mut deadline => return WaitDecision::Proceed,
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(BackendCmd::ReconnectNow) => return WaitDecision::Proceed,
                    Some(BackendCmd::CancelReconnect) => return WaitDecision::Cancelled,
                    Some(BackendCmd::Close) | None => return WaitDecision::Closed,
                    Some(BackendCmd::Resize(c, r)) => {
                        *cur_cols = c;
                        *cur_rows = r;
                    }
                    Some(BackendCmd::Input(_)) => {}
                }
            }
        }
    }
}

/// Disconnected and not retrying (user cancelled): report it once,
/// then wait for a manual 重新连接 or pane close. No timers, no
/// knocking on the host.
async fn wait_disconnected_idle(
    reason: &str,
    ev_tx: &Sender<BackendEvent>,
    notify: &Arc<dyn Fn() + Send + Sync>,
    cur_cols: &mut u16,
    cur_rows: &mut u16,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<BackendCmd>,
) -> WaitDecision {
    let _ = ev_tx.send(BackendEvent::Disconnected {
        reason: if reason.is_empty() {
            "连接已断开".to_string()
        } else {
            reason.to_string()
        },
    });
    notify();
    loop {
        match cmd_rx.recv().await {
            Some(BackendCmd::ReconnectNow) => return WaitDecision::Proceed,
            Some(BackendCmd::Close) | None => return WaitDecision::Closed,
            Some(BackendCmd::Resize(c, r)) => {
                *cur_cols = c;
                *cur_rows = r;
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_backoff_grows_then_caps_at_30s() {
        let seq: Vec<u64> = (1..=7).map(|a| reconnect_backoff(a).as_secs()).collect();
        assert_eq!(seq, vec![1, 2, 5, 10, 30, 30, 30]);
    }

    #[test]
    fn channel_end_classification_distinguishes_exit_from_drop() {
        // `exit` / `exit 3`: exit status present → normal, no retry.
        assert!(matches!(
            classify_channel_end(Some(0), None, "x"),
            AttemptOutcome::NormalExit(Some(0))
        ));
        assert!(matches!(
            classify_channel_end(Some(3), None, "x"),
            AttemptOutcome::NormalExit(Some(3))
        ));
        // Killed shell: exit signal → unexpected, retry.
        assert!(matches!(
            classify_channel_end(None, Some("Kill".into()), "x"),
            AttemptOutcome::Unexpected { connected: true, .. }
        ));
        // Bare EOF/close (network cut, sshd killed, keepalive death).
        assert!(matches!(
            classify_channel_end(None, None, "连接已断开"),
            AttemptOutcome::Unexpected { connected: true, .. }
        ));
    }

    #[test]
    fn ssh_config_has_keepalive_and_no_inactivity_kill() {
        let cfg = ssh_client_config();
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(30)));
        assert_eq!(cfg.keepalive_max, 3);
        assert_eq!(cfg.inactivity_timeout, None);
    }

    #[test]
    fn remote_path_quoting_keeps_tilde_expandable() {
        assert_eq!(shell_quote_remote_path("~"), "~");
        assert_eq!(shell_quote_remote_path("~/x"), "~/'x'");
        assert_eq!(shell_quote_remote_path("/home/user/a b"), "/'home'/'user'/'a b'");
        assert_eq!(shell_quote_remote_path("name"), "'name'");
    }

    #[test]
    fn speed_window_ignores_short_spans_and_uses_recent_samples() {
        let mut w = SpeedWindow::new();
        let t0 = Instant::now();
        w.record(t0, 0);
        w.record(t0 + Duration::from_millis(100), 100_000);
        // Span < 0.3s: no speed yet instead of a start-up spike.
        assert_eq!(w.speed_bps(), 0);
        w.record(t0 + Duration::from_secs(1), 1_100_000);
        assert_eq!(w.speed_bps(), 1_100_000);
        // Samples older than 3s fall out of the window.
        w.record(t0 + Duration::from_secs(5), 1_200_000);
        assert_eq!(w.speed_bps(), 0);
        w.record(t0 + Duration::from_millis(6500), 2_700_000);
        assert_eq!(w.speed_bps(), 1_000_000);
        w.clear();
        assert_eq!(w.speed_bps(), 0);
    }

    #[test]
    fn wire_rate_measures_wire_limited_sends_and_keeps_last_rate() {
        let mut w = WireRate::new();
        let t0 = Instant::now();
        w.record(t0, 0);
        w.record(t0 + Duration::from_millis(100), 100_000);
        // Span < 0.3s: no rate yet instead of a start-up spike.
        assert_eq!(w.rate_bps(), 0);
        w.record(t0 + Duration::from_secs(1), 400_000);
        assert_eq!(w.rate_bps(), 400_000);
        w.record(t0 + Duration::from_secs(2), 700_000);
        assert_eq!(w.rate_bps(), 350_000);
        // Samples older than 3s fall out, but the last good rate is
        // kept so a pause does not make the pacer forget the link.
        w.record(t0 + Duration::from_secs(6), 700_000);
        assert_eq!(w.rate_bps(), 350_000);
        w.clear();
        // After a clear with no fresh samples the remembered rate is
        // still returned (the pacer re-warms from it, then measures).
        assert_eq!(w.rate_bps(), 350_000);
    }

    #[test]
    fn reporter_pause_event_freezes_speed_and_eta() {
        let (tx, rx) = mpsc::channel();
        let mut rep = ProgressReporter::new(tx, 1, TransferDirection::Download, "f".into());
        rep.send(1_000_000, Some(10_000_000), TransferState::Running, None);
        rep.send_paused(1_000_000, Some(10_000_000));
        let mut last = None;
        while let Ok(p) = rx.try_recv() {
            last = Some(p);
        }
        let p = last.expect("pause event");
        assert_eq!(p.speed_bps, 0);
        assert_eq!(p.eta_secs, None);
        assert_eq!(p.transferred, 1_000_000);
        assert!(matches!(p.state, TransferState::Running));
    }

    // ---- Live-SSH integration tests (env-gated) -------------------------
    // These hit a real server and are skipped unless WESHELL_TEST_SSH is
    // set, e.g. `WESHELL_TEST_SSH=user@192.0.2.10 cargo test
    // ops_transfers_end_to_end`. Auth is key-based (ssh-agent, then
    // ~/.ssh/id_ed25519 etc.), exactly like the app. All remote writes
    // go to ~/weshell-test/ and are cleaned up at the end.

    fn test_profile_from_env() -> Option<SessionProfile> {
        let spec = std::env::var("WESHELL_TEST_SSH").ok()?;
        let (user_host, port) = match spec.rsplit_once(':') {
            Some((uh, p)) if p.chars().all(|c| c.is_ascii_digit()) => {
                (uh.to_string(), p.parse().unwrap_or(22))
            }
            _ => (spec.clone(), 22),
        };
        let (username, host) = match user_host.split_once('@') {
            Some((u, h)) => (u.to_string(), h.to_string()),
            None => (std::env::var("USER").unwrap_or_else(|_| "root".into()), user_host),
        };
        Some(SessionProfile::new_ssh(
            "test",
            "test",
            host,
            port,
            username,
            AuthMethod::PrivateKey,
            None,
            None,
        ))
    }

    fn write_zeros(path: &PathBuf, bytes: usize) {
        std::fs::write(path, vec![0u8; bytes]).expect("write test file");
    }

    /// Drain a transfer's progress channel until a terminal state arrives
    /// (or the deadline passes). Returns the last progress event.
    fn wait_terminal(rx: &Receiver<TransferProgress>, timeout: Duration) -> TransferProgress {
        let deadline = Instant::now() + timeout;
        let mut last: Option<TransferProgress> = None;
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(p) => {
                    let done = matches!(
                        p.state,
                        TransferState::Done | TransferState::Cancelled | TransferState::Failed
                    );
                    last = Some(p);
                    if done {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() > deadline {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        last.expect("transfer produced no terminal progress event")
    }

    #[test]
    fn ops_transfers_end_to_end() {
        let Some(profile) = test_profile_from_env() else {
            eprintln!("skipping live-SSH test: set WESHELL_TEST_SSH=user@host[:port]");
            return;
        };
        tokio_rt().block_on(async {
            let tmp = std::env::temp_dir();
            let remote_base = "~/weshell-test";
            // Read the counter BEFORE any command: the cleanup below is
            // the first connect, and the two echos must reuse it.
            let before = ops_connect_count();
            // Clean slate (ignore errors: dir may not exist yet).
            let _ = exec_ssh_command(&profile, &format!("rm -rf {remote_base}")).await;

            // 1. Ops connection reuse: three commands, one fresh connect.
            let out = exec_ssh_command(&profile, "echo hi")
                .await
                .expect("first exec");
            assert_eq!(String::from_utf8_lossy(&out).trim(), "hi");
            let _ = exec_ssh_command(&profile, "echo hi2")
                .await
                .expect("second exec");
            assert_eq!(
                ops_connect_count() - before,
                1,
                "three commands on one host must share a single ops connection"
            );

            // 2. Upload 5MB to a writable dir, then download it back.
            let up5 = tmp.join("weshell-test-5mb.bin");
            write_zeros(&up5, 5 * 1024 * 1024);
            let (ctl, rx) = spawn_sftp_upload(
                profile.clone(),
                up5.clone(),
                format!("{remote_base}/5mb.bin"),
                false,
            );
            drop(ctl);
            let done = wait_terminal(&rx, Duration::from_secs(120));
            assert!(
                matches!(done.state, TransferState::Done),
                "5MB upload should finish, got {:?}: {:?}",
                done.state,
                done.error
            );
            assert_eq!(done.transferred, 5 * 1024 * 1024);
            let size = exec_ssh_command(&profile, &format!("stat -c %s {remote_base}/5mb.bin"))
                .await
                .expect("stat remote file");
            assert_eq!(
                String::from_utf8_lossy(&size).trim(),
                "5242880",
                "remote file size must match"
            );
            let down5 = tmp.join("weshell-test-5mb-down.bin");
            let (_ctl, rx) = spawn_sftp_download(
                profile.clone(),
                format!("{remote_base}/5mb.bin"),
                down5.clone(),
            );
            let done = wait_terminal(&rx, Duration::from_secs(120));
            assert!(
                matches!(done.state, TransferState::Done),
                "5MB download should finish, got {:?}: {:?}",
                done.state,
                done.error
            );
            assert_eq!(
                std::fs::read(&up5).unwrap(),
                std::fs::read(&down5).unwrap(),
                "round-tripped bytes must match"
            );

            // 3. Upload to a root-owned directory: with passwordless
            // sudo the upload must SUCCEED via `sudo -n tee` (the file
            // ends up root-owned), not fail. The old "must fail"
            // assertion was the pre-sudo behavior; the fast-fail path
            // now only applies when sudo needs a password.
            assert!(
                sudo_available(&profile).await,
                "test host must have passwordless sudo"
            );
            let small = tmp.join("weshell-test-small.bin");
            write_zeros(&small, 64 * 1024);
            let started = Instant::now();
            let (_ctl, rx) = spawn_sftp_upload(
                profile.clone(),
                small.clone(),
                "/opt/weshell-test-sudo.bin".to_string(),
                false,
            );
            let done = wait_terminal(&rx, Duration::from_secs(60));
            assert!(
                matches!(done.state, TransferState::Done),
                "sudo upload to /opt should succeed, got {:?}: {:?}",
                done.state,
                done.error
            );
            assert!(
                done.elevated,
                "upload to a root-owned dir must have gone through sudo"
            );
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "sudo upload must not hang, took {:?}",
                started.elapsed()
            );
            let owner = exec_ssh_command(&profile, "stat -c %U /opt/weshell-test-sudo.bin")
                .await
                .expect("stat remote owner");
            assert_eq!(
                String::from_utf8_lossy(&owner).trim(),
                "root",
                "sudo-uploaded file must be root-owned"
            );
            let size = exec_ssh_command(&profile, "stat -c %s /opt/weshell-test-sudo.bin")
                .await
                .expect("stat remote size");
            assert_eq!(
                String::from_utf8_lossy(&size).trim(),
                "65536",
                "remote file size must match"
            );
            let _ = exec_ssh_command(&profile, "sudo -n rm -f /opt/weshell-test-sudo.bin").await;
            let _ = std::fs::remove_file(&small);

            // 4. Cancel a big upload mid-flight: prompt Cancelled state
            // and no partial file left behind.
            let big = tmp.join("weshell-test-20mb.bin");
            write_zeros(&big, 20 * 1024 * 1024);
            let (ctl, rx) = spawn_sftp_upload(
                profile.clone(),
                big.clone(),
                format!("{remote_base}/20mb.bin"),
                false,
            );
            // Wait until bytes are actually flowing, then cancel.
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut saw_flow = false;
            while Instant::now() < deadline {
                if let Ok(p) = rx.try_recv() {
                    if p.transferred > 0 {
                        saw_flow = true;
                        break;
                    }
                    if matches!(
                        p.state,
                        TransferState::Done | TransferState::Cancelled | TransferState::Failed
                    ) {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !saw_flow {
                eprintln!("upload finished before cancel could be tested; skipping cancel check");
            } else {
                let cancel_at = Instant::now();
                ctl.cancel();
                let cancelled = wait_terminal(&rx, Duration::from_secs(10));
                assert!(
                    matches!(cancelled.state, TransferState::Cancelled),
                    "cancelled upload must report Cancelled, got {:?}: {:?}",
                    cancelled.state,
                    cancelled.error
                );
                assert!(
                    cancel_at.elapsed() < Duration::from_secs(5),
                    "cancel must be answered promptly, took {:?}",
                    cancel_at.elapsed()
                );
                // The background `rm` lands a few seconds after
                // Cancelled on a slow link, so poll until the partial
                // file is gone (bounded) instead of asserting it
                // instantly.
                let poll_deadline = Instant::now() + Duration::from_secs(30);
                let mut gone = false;
                while Instant::now() < poll_deadline {
                    let check = exec_ssh_command(
                        &profile,
                        &format!("test -e {remote_base}/20mb.bin && echo yes || echo no"),
                    )
                    .await
                    .expect("check partial file");
                    if String::from_utf8_lossy(&check).trim() == "no" {
                        gone = true;
                        break;
                    }
                }
                assert!(
                    gone,
                    "cancelled upload must not leave a partial remote file"
                );
            }

            // 5. Pause really pauses: start a 20MB upload, pause
            // mid-flight, watch the REMOTE file size for 10s (it must
            // stop growing once the small paced in-flight drains),
            // then resume and check the reported progress continues
            // smoothly (no multi-MB jump between consecutive samples).
            let pause_file = tmp.join("weshell-test-20mb-pause.bin");
            write_zeros(&pause_file, 20 * 1024 * 1024);
            let (ctl, rx) = spawn_sftp_upload(
                profile.clone(),
                pause_file.clone(),
                format!("{remote_base}/20mb-pause.bin"),
                false,
            );
            // Wait until ~25% is reported, then pause.
            let mut paused_at = 0u64;
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut saw_flow = false;
            while Instant::now() < deadline {
                if let Ok(p) = rx.try_recv() {
                    if p.transferred >= 5 * 1024 * 1024 {
                        paused_at = p.transferred;
                        saw_flow = true;
                        break;
                    }
                    if matches!(
                        p.state,
                        TransferState::Done | TransferState::Cancelled | TransferState::Failed
                    ) {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !saw_flow {
                eprintln!("upload finished before pause could be tested; skipping pause check");
                ctl.cancel();
                let _ = wait_terminal(&rx, Duration::from_secs(10));
            } else {
                ctl.pause();
                // Let the frozen pause event land, then sample the
                // remote size 5x over ~10s.
                std::thread::sleep(Duration::from_millis(500));
                let remote = format!("{remote_base}/20mb-pause.bin");
                let mut sizes = Vec::new();
                for _ in 0..5 {
                    let out = exec_ssh_command(
                        &profile,
                        &format!("stat -c %s {remote} 2>/dev/null || echo 0"),
                    )
                    .await
                    .expect("stat during pause");
                    sizes.push(
                        String::from_utf8_lossy(&out)
                            .trim()
                            .parse::<u64>()
                            .unwrap_or(0),
                    );
                    std::thread::sleep(Duration::from_secs(2));
                }
                eprintln!(
                    "pause: reported={paused_at} remote sizes during 10s pause: {sizes:?}"
                );
                // After the first sample (paced in-flight draining,
                // <= ~1 chunk + TCP buffers), the remote file must
                // stop growing: the last three samples are identical.
                assert_eq!(
                    sizes[2], sizes[3],
                    "remote file kept growing while paused: {sizes:?}"
                );
                assert_eq!(
                    sizes[3], sizes[4],
                    "remote file kept growing while paused: {sizes:?}"
                );
                // The post-pause drain itself must be small.
                assert!(
                    sizes[4] <= sizes[0] + 512 * 1024,
                    "too much data drained after pause: first={} settled={}",
                    sizes[0],
                    sizes[4]
                );
                // Resume: progress must continue smoothly — no single
                // jump bigger than 512 KiB between consecutive samples.
                ctl.resume();
                let mut prev = paused_at;
                let mut max_jump = 0u64;
                let resume_deadline = Instant::now() + Duration::from_secs(150);
                let mut done_state = None;
                while Instant::now() < resume_deadline {
                    if let Ok(p) = rx.try_recv() {
                        if p.transferred > prev {
                            max_jump = max_jump.max(p.transferred - prev);
                            prev = p.transferred;
                        }
                        if matches!(
                            p.state,
                            TransferState::Done | TransferState::Cancelled | TransferState::Failed
                        ) {
                            done_state = Some(p);
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                eprintln!("resume: max single-sample jump after resume: {max_jump} bytes");
                assert!(
                    max_jump <= 512 * 1024,
                    "progress jumped by {max_jump} bytes on resume (must be <= 512 KiB)"
                );
                let done = done_state.expect("upload should finish after resume");
                assert!(
                    matches!(done.state, TransferState::Done),
                    "resumed upload should finish, got {:?}: {:?}",
                    done.state,
                    done.error
                );
                assert_eq!(done.transferred, 20 * 1024 * 1024);
                let _ = std::fs::remove_file(&pause_file);
            }

            // 6. Download of a missing file fails with the remote reason.
            let (_ctl, rx) = spawn_sftp_download(
                profile.clone(),
                format!("{remote_base}/does-not-exist.bin"),
                tmp.join("weshell-test-missing.bin"),
            );
            let failed = wait_terminal(&rx, Duration::from_secs(60));
            assert!(
                matches!(failed.state, TransferState::Failed),
                "missing-file download must fail, got {:?}",
                failed.state
            );
            let err = failed.error.clone().unwrap_or_default();
            assert!(
                err.contains("No such file") || err.contains("exit"),
                "error must say why, got: {err}"
            );

            // Cleanup.
            let _ = exec_ssh_command(&profile, &format!("rm -rf {remote_base}")).await;
            let _ = std::fs::remove_file(&up5);
            let _ = std::fs::remove_file(&down5);
            let _ = std::fs::remove_file(&big);
            let _ = std::fs::remove_file(tmp.join("weshell-test-missing.bin"));
        });
    }
    // ---- Live reconnect test (env-gated) ------------------------------
    // `WESHELL_TEST_SSH=user@192.0.2.10 cargo test
    // ssh_reconnect_end_to_end -- --nocapture`
    // Simulates a dropped connection by killing THIS test session's
    // own sshd process on the remote (identified by diffing the
    // interactive-session pid set before/after spawn, so no other
    // session of the user's is touched), then checks: auto-reconnect
    // with backoff, cancel-reconnect → idle, manual reconnect, and
    // that a normal `exit` does NOT reconnect.

    fn ssh_cmd(profile: &SessionProfile, cmd: &str) -> String {
        let out = std::process::Command::new("ssh")
            .args([
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "ConnectTimeout=8",
                &format!("{}@{}", profile.username, profile.host),
                cmd,
            ])
            .output()
            .expect("run ssh helper");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    /// Pids of interactive (pty) sshd sessions for the user on the
    /// remote. The helper ssh itself is `@notty`, so it never
    /// pollutes the set.
    fn remote_pty_sshd_pids(profile: &SessionProfile) -> std::collections::HashSet<i32> {
        let out = ssh_cmd(
            profile,
            &format!("ps -u {} -o pid=,args=", profile.username),
        );
        out.lines()
            .filter(|l| l.contains("sshd:") && l.contains("@pts/"))
            .filter_map(|l| l.trim().split_whitespace().next()?.parse().ok())
            .collect()
    }

    struct EvLog {
        events: Vec<BackendEvent>,
        output: String,
    }

    impl EvLog {
        fn new() -> Self {
            Self {
                events: Vec::new(),
                output: String::new(),
            }
        }
        /// Collect events until `pred` matches one of them (or the
        /// accumulated output contains `needle`), or timeout.
        fn wait_for(
            &mut self,
            rx: &Receiver<BackendEvent>,
            timeout: Duration,
            needle: Option<&str>,
            pred: impl Fn(&BackendEvent) -> bool,
        ) -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(n) = needle {
                    if self.output.contains(n) {
                        return true;
                    }
                }
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(ev) => {
                        if let BackendEvent::Output(bytes) = &ev {
                            self.output.push_str(&String::from_utf8_lossy(bytes));
                        }
                        let hit = pred(&ev);
                        self.events.push(ev);
                        if hit {
                            return true;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if Instant::now() > deadline {
                            return false;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                }
            }
        }
        fn count_reconnecting(&self) -> usize {
            self.events
                .iter()
                .filter(|e| matches!(e, BackendEvent::Reconnecting { .. }))
                .count()
        }
    }

    #[test]
    fn ssh_reconnect_end_to_end() {
        let Some(profile) = test_profile_from_env() else {
            eprintln!("skipping live reconnect test: set WESHELL_TEST_SSH=user@host[:port]");
            return;
        };
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        // A. Unreachable port: initial connect failure must enter
        // backoff auto-retry (not a dead pane), and cancel must park
        // it in the disconnected-idle state.
        {
            let mut bad = profile.clone();
            bad.port = 9;
            let (handle, rx) = spawn_session(bad, 100, 32, notify.clone());
            let mut log = EvLog::new();
            let retrying = log.wait_for(&rx, Duration::from_secs(25), None, |e| {
                matches!(
                    e,
                    BackendEvent::Reconnecting {
                        attempt: 1,
                        delay_secs: Some(1),
                        ..
                    }
                )
            });
            assert!(retrying, "bad-port connect must enter reconnect backoff");
            handle.cancel_reconnect();
            let idle = log.wait_for(&rx, Duration::from_secs(10), None, |e| {
                matches!(e, BackendEvent::Disconnected { .. })
            });
            assert!(idle, "cancel during backoff must park disconnected-idle");
            handle.close();
        }

        // B. Real session: connect, echo, kill its sshd, expect
        // auto-reconnect and a working new shell.
        let before = remote_pty_sshd_pids(&profile);
        let (handle, rx) = spawn_session(profile.clone(), 100, 32, notify.clone());
        let mut log = EvLog::new();
        assert!(
            log.wait_for(&rx, Duration::from_secs(30), None, |e| matches!(
                e,
                BackendEvent::Status(s) if s.starts_with("Connected")
            )),
            "initial connect"
        );
        handle.write_bytes(b"echo WESHELL_R12_$((40+2))\n".to_vec());
        assert!(
            log.wait_for(&rx, Duration::from_secs(15), Some("WESHELL_R12_42"), |_| {
                false
            }),
            "echo before drop"
        );

        let kill_ours = |profile: &SessionProfile,
                         before: &std::collections::HashSet<i32>|
         -> std::collections::HashSet<i32> {
            let now = remote_pty_sshd_pids(profile);
            let new: Vec<i32> = now.difference(before).copied().collect();
            assert!(!new.is_empty(), "our sshd session pid must be findable");
            let pid = *new.iter().max().unwrap();
            eprintln!("killing our sshd session pid {pid} to simulate a drop");
            ssh_cmd(profile, &format!("kill {pid}"));
            now
        };

        let after_first = kill_ours(&profile, &before);
        assert!(
            log.wait_for(&rx, Duration::from_secs(15), None, |e| matches!(
                e,
                BackendEvent::Reconnecting { .. }
            )),
            "drop must surface as Reconnecting"
        );
        assert!(
            log.wait_for(&rx, Duration::from_secs(40), None, |e| matches!(
                e,
                BackendEvent::Reconnected
            )),
            "auto-reconnect must succeed once the host is reachable"
        );
        handle.write_bytes(b"echo WESHELL_R12_AFTER_$((40+3))\n".to_vec());
        assert!(
            log.wait_for(
                &rx,
                Duration::from_secs(15),
                Some("WESHELL_R12_AFTER_43"),
                |_| false
            ),
            "new shell must accept input after reconnect"
        );
        assert!(
            log.output.contains("已重新连接"),
            "terminal must say it reconnected (new shell, old processes gone)"
        );

        // C. Drop again: cancel the auto-reconnect, verify it stays
        // down, then manual reconnect.
        let _ = kill_ours(&profile, &after_first);
        assert!(
            log.wait_for(&rx, Duration::from_secs(15), None, |e| matches!(
                e,
                BackendEvent::Reconnecting {
                    delay_secs: Some(_),
                    ..
                }
            )),
            "second drop must enter backoff"
        );
        handle.cancel_reconnect();
        assert!(
            log.wait_for(&rx, Duration::from_secs(10), None, |e| matches!(
                e,
                BackendEvent::Disconnected { .. }
            )),
            "cancel must park disconnected-idle"
        );
        let reconnects_before = log.count_reconnecting();
        std::thread::sleep(Duration::from_secs(3));
        // Drain anything that arrived while sleeping.
        let _ = log.wait_for(&rx, Duration::from_millis(300), None, |_| false);
        assert_eq!(
            log.count_reconnecting(),
            reconnects_before,
            "cancelled reconnect must not keep retrying"
        );
        handle.reconnect_now();
        assert!(
            log.wait_for(&rx, Duration::from_secs(40), None, |e| matches!(
                e,
                BackendEvent::Reconnected
            )),
            "manual reconnect must succeed"
        );

        // D. Normal `exit`: Closed, and NO reconnect afterwards.
        handle.write_bytes(b"exit\n".to_vec());
        assert!(
            log.wait_for(&rx, Duration::from_secs(15), None, |e| matches!(
                e,
                BackendEvent::Closed(_)
            )),
            "exit must close the session"
        );
        let reconnects_before = log.count_reconnecting();
        std::thread::sleep(Duration::from_secs(3));
        let _ = log.wait_for(&rx, Duration::from_millis(300), None, |_| false);
        assert_eq!(
            log.count_reconnecting(),
            reconnects_before,
            "normal exit must not auto-reconnect"
        );
        handle.close();
    }

}
