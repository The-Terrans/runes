//! Persistent interactive engine daemon: durable private sockets, control plane
//! (`--running`, `--attach`, `--stop`), per-session locking, and stale socket cleanup.

use std::collections::HashSet;
use std::fs::TryLockError;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::SavedSession;

const CTL_IO_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const SHOWN_MATCHES: usize = 5;
const LOCK_RETRY_LIMIT: usize = 64;

/// Snapshot of a running daemon's state, returned over its control socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningInfo {
    pub pid: u32,
    pub session_id: String,
    pub session_path: PathBuf,
    pub cwd: PathBuf,
    pub model: String,
    pub busy: bool,
    pub attached: bool,
    pub attach_seq: u64,
    pub socket: PathBuf,
    pub ctl: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopResult {
    pub session_id: String,
    pub saved_path: Option<PathBuf>,
}

/// Requests forwarded from the control socket task to the daemon's main loop.
pub enum CtlReq {
    Status(oneshot::Sender<RunningInfo>),
    WaitAttach {
        after: u64,
        reply: oneshot::Sender<bool>,
    },
    Stop {
        reply: oneshot::Sender<Result<StopResult, String>>,
        flushed: oneshot::Receiver<()>,
    },
}

/// Exclusive lock on `run_dir/session-<id>.lock` preventing duplicate engines for one session.
pub struct SessionLock {
    path: PathBuf,
    file: std::fs::File,
}

impl SessionLock {
    pub fn acquire(run_dir: &Path, session_id: &str) -> Result<Self, String> {
        Self::acquire_with_hook(run_dir, session_id, |_| {})
    }

    fn acquire_with_hook<F: FnMut(usize)>(
        run_dir: &Path,
        session_id: &str,
        mut after_open: F,
    ) -> Result<Self, String> {
        ensure_run_dir(run_dir)?;
        let path = lock_path(run_dir, session_id);
        for attempt in 0..LOCK_RETRY_LIMIT {
            let file = match std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            // Cleanup can unlink the file between open and lock. An exclusive lock
            // only protects this session if the directory still names that inode.
            after_open(attempt);
            match file.try_lock() {
                Ok(()) => match path_matches_file(&file, &path) {
                    Ok(PathMatch::Same) => {
                        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
                        return Ok(Self { path, file });
                    }
                    Ok(PathMatch::Missing | PathMatch::Replaced) => continue,
                    Err(e) => return Err(format!("verifying lock {}: {e}", path.display())),
                },
                Err(TryLockError::WouldBlock) => {
                    return Err(format!(
                        "session {session_id} is already running (use `runes --attach {session_id}`)"
                    ));
                }
                Err(TryLockError::Error(e)) => {
                    return Err(format!("locking {}: {e}", path.display()));
                }
            }
        }
        Err(format!(
            "locking {}: lock file changed repeatedly",
            path.display()
        ))
    }

    /// Record UI activity, not log writes: a background turn can finish much later.
    pub fn mark_detached(&self) {
        let _ = self.file.set_modified(SystemTime::now());
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        unlink_if_same_inode(&self.file, &self.path);
    }
}

enum PathMatch {
    Same,
    Missing,
    Replaced,
}

fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn path_matches_file(file: &std::fs::File, path: &Path) -> std::io::Result<PathMatch> {
    let file_meta = file.metadata()?;
    match std::fs::symlink_metadata(path) {
        Ok(path_meta) if file_id(&path_meta) == file_id(&file_meta) => Ok(PathMatch::Same),
        Ok(_) => Ok(PathMatch::Replaced),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PathMatch::Missing),
        Err(e) => Err(e),
    }
}

fn unlink_if_same_inode(file: &std::fs::File, path: &Path) {
    if matches!(path_matches_file(file, path), Ok(PathMatch::Same)) {
        let _ = std::fs::remove_file(path);
    }
}

fn lock_path(run_dir: &Path, session_id: &str) -> PathBuf {
    run_dir.join(format!("session-{session_id}.lock"))
}

pub fn ensure_run_dir(run_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(run_dir).map_err(|e| format!("{}: {e}", run_dir.display()))?;
    std::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod {}: {e}", run_dir.display()))?;
    Ok(())
}

/// Durable private sockets owned by a running daemon: `<pid>.ctl` and `<pid>.sock`.
pub struct DaemonSockets {
    pub sock_path: PathBuf,
    pub ctl_path: PathBuf,
    pub ui_listener: UnixListener,
    pub ctl_rx: mpsc::Receiver<CtlReq>,
    ctl_task: JoinHandle<()>,
}

impl DaemonSockets {
    pub fn bind(run_dir: &Path) -> Result<Self, String> {
        ensure_run_dir(run_dir)?;
        let pid = std::process::id();
        let ctl_path = run_dir.join(format!("{pid}.ctl"));
        let sock_path = run_dir.join(format!("{pid}.sock"));
        let _ = std::fs::remove_file(&ctl_path);
        let _ = std::fs::remove_file(&sock_path);

        let ctl_listener = UnixListener::bind(&ctl_path)
            .map_err(|e| format!("control socket {}: {e}", ctl_path.display()))?;
        let _ = std::fs::set_permissions(&ctl_path, std::fs::Permissions::from_mode(0o600));

        let ui_listener = match UnixListener::bind(&sock_path) {
            Ok(l) => l,
            Err(e) => {
                let _ = std::fs::remove_file(&ctl_path);
                return Err(format!("socket {}: {e}", sock_path.display()));
            }
        };
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

        let (ctl_tx, ctl_rx) = mpsc::channel(16);
        let ctl_task = tokio::spawn(run_ctl_listener(ctl_listener, ctl_tx));
        Ok(Self {
            sock_path,
            ctl_path,
            ui_listener,
            ctl_rx,
            ctl_task,
        })
    }

    pub fn remove_ui_socket(&self) {
        let _ = std::fs::remove_file(&self.sock_path);
    }

    pub fn remove_ctl_socket(&self) {
        let _ = std::fs::remove_file(&self.ctl_path);
    }
}

impl Drop for DaemonSockets {
    fn drop(&mut self) {
        self.ctl_task.abort();
        let _ = std::fs::remove_file(&self.sock_path);
        let _ = std::fs::remove_file(&self.ctl_path);
    }
}

async fn run_ctl_listener(listener: UnixListener, tx: mpsc::Sender<CtlReq>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            break;
        };
        let tx = tx.clone();
        tokio::spawn(async move {
            let _ = handle_ctl_conn(stream, tx).await;
        });
    }
}

async fn handle_ctl_conn(stream: UnixStream, tx: mpsc::Sender<CtlReq>) -> Result<(), ()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read = tokio::time::timeout(CTL_IO_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if read == 0 {
        return Ok(());
    }
    let req: Value = serde_json::from_str(&line).map_err(|_| ())?;
    let mut stop_flushed: Option<oneshot::Sender<()>> = None;
    let reply_json = match req["op"].as_str() {
        Some("status") => {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(CtlReq::Status(reply_tx)).await.map_err(|_| ())?;
            let info = reply_rx.await.map_err(|_| ())?;
            json!({ "ok": true, "info": info })
        }
        Some("wait_attach") => {
            let after = req["after"].as_u64().unwrap_or(0);
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(CtlReq::WaitAttach {
                after,
                reply: reply_tx,
            })
            .await
            .map_err(|_| ())?;
            let attached = reply_rx.await.unwrap_or(false);
            if attached {
                json!({ "ok": true })
            } else {
                json!({ "ok": false, "error": "engine stopped before UI connected" })
            }
        }
        Some("stop") => {
            let (reply_tx, reply_rx) = oneshot::channel();
            let (flushed_tx, flushed_rx) = oneshot::channel();
            stop_flushed = Some(flushed_tx);
            tx.send(CtlReq::Stop {
                reply: reply_tx,
                flushed: flushed_rx,
            })
            .await
            .map_err(|_| ())?;
            match reply_rx.await {
                Ok(Ok(res)) => json!({ "ok": true, "result": res }),
                Ok(Err(e)) => json!({ "ok": false, "error": e }),
                Err(_) => json!({ "ok": false, "error": "engine stopped" }),
            }
        }
        _ => json!({ "ok": false, "error": "unknown control op" }),
    };
    let mut out = reply_json.to_string();
    out.push('\n');
    let _ = write_half.write_all(out.as_bytes()).await;
    let _ = write_half.flush().await;
    let _ = write_half.shutdown().await;
    if let Some(done) = stop_flushed {
        let _ = done.send(());
    }
    Ok(())
}

/// Helper to build a `StopResult` from `Engine::shutdown()`.
pub fn stop_result(session_id: String, saved: SavedSession) -> StopResult {
    StopResult {
        session_id,
        saved_path: saved.map(|(_, path)| path),
    }
}

async fn ctl_rpc(ctl_path: &Path, req: Value, timeout: Duration) -> Result<Value, std::io::Error> {
    let mut stream = UnixStream::connect(ctl_path).await?;
    let mut payload = req.to_string();
    payload.push('\n');
    stream.write_all(payload.as_bytes()).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    tokio::time::timeout(timeout, reader.read_line(&mut line))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "control timeout"))??;
    serde_json::from_str(&line).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

pub async fn status(ctl_path: &Path) -> Result<RunningInfo, String> {
    let v = ctl_rpc(ctl_path, json!({"op": "status"}), CTL_IO_TIMEOUT)
        .await
        .map_err(|e| format!("{}: {e}", ctl_path.display()))?;
    if v["ok"].as_bool() == Some(true) {
        serde_json::from_value(v["info"].clone()).map_err(|e| e.to_string())
    } else {
        Err(v["error"]
            .as_str()
            .unwrap_or("control request failed")
            .to_string())
    }
}

pub async fn wait_attach(ctl_path: &Path, after: u64) -> Result<(), String> {
    let v = ctl_rpc(
        ctl_path,
        json!({"op": "wait_attach", "after": after}),
        Duration::from_secs(15),
    )
    .await
    .map_err(|e| format!("waiting for UI connection: {e}"))?;
    if v["ok"].as_bool() == Some(true) {
        Ok(())
    } else {
        Err(v["error"]
            .as_str()
            .unwrap_or("engine stopped before UI connected")
            .to_string())
    }
}

pub async fn stop(ctl_path: &Path) -> Result<StopResult, String> {
    let v = ctl_rpc(ctl_path, json!({"op": "stop"}), STOP_TIMEOUT)
        .await
        .map_err(|e| format!("stopping engine: {e}"))?;
    if v["ok"].as_bool() == Some(true) {
        serde_json::from_value(v["result"].clone()).map_err(|e| e.to_string())
    } else {
        Err(v["error"]
            .as_str()
            .unwrap_or("failed to stop engine")
            .to_string())
    }
}

/// Skip this process: its control loop may itself be handling a session switch.
/// From the launcher this lists every live engine.
pub async fn others(run_dir: &Path) -> Vec<RunningInfo> {
    let Ok(entries) = std::fs::read_dir(run_dir) else {
        return Vec::new();
    };
    let mut ctls = Vec::new();
    let mut socks = Vec::new();
    let mut locks = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(stem) = name.strip_suffix(".ctl") {
            ctls.push((stem.to_string(), path));
        } else if let Some(stem) = name.strip_suffix(".sock") {
            socks.push((stem.to_string(), path));
        } else if name.starts_with("session-") && name.ends_with(".lock") {
            locks.push(path);
        }
    }

    let mut live = Vec::new();
    let mut live_stems = HashSet::new();
    for (stem, ctl_path) in ctls {
        if stem.parse::<u32>() == Ok(std::process::id()) {
            continue;
        }
        match ctl_rpc(&ctl_path, json!({"op": "status"}), CTL_IO_TIMEOUT).await {
            Ok(v) if v["ok"].as_bool() == Some(true) => {
                if let Ok(info) = serde_json::from_value::<RunningInfo>(v["info"].clone()) {
                    live_stems.insert(stem);
                    live.push(info);
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                let _ = std::fs::remove_file(&ctl_path);
                let _ = std::fs::remove_file(run_dir.join(format!("{stem}.sock")));
            }
            _ => {}
        }
    }

    // Remove orphaned `.sock` files whose `.ctl` is gone.
    for (stem, sock_path) in socks {
        if !live_stems.contains(&stem) && !run_dir.join(format!("{stem}.ctl")).exists() {
            let _ = std::fs::remove_file(&sock_path);
        }
    }

    // Remove stale `session-*.lock` files not held by any live process.
    let live_sessions: HashSet<&str> = live.iter().map(|i| i.session_id.as_str()).collect();
    for lock in locks {
        let id = lock
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("session-"))
            .and_then(|n| n.strip_suffix(".lock"));
        if id.is_some_and(|id| live_sessions.contains(id)) {
            continue;
        }
        cleanup_stale_lock_with_hook(&lock, || {});
    }

    live.sort_by(|a, b| b.session_id.cmp(&a.session_id));
    live
}

fn cleanup_stale_lock_with_hook<F: FnOnce()>(lock: &Path, after_open: F) {
    if let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
    {
        after_open();
        if file.try_lock().is_ok() {
            unlink_if_same_inode(&file, lock);
        }
    }
}

/// A plain interactive launch returns to the last UI left in this project. The lock
/// belongs to the live engine, so saved sessions and other projects never compete.
pub async fn most_recent_detached(run_dir: &Path, cwd: &Path) -> Option<RunningInfo> {
    others(run_dir)
        .await
        .into_iter()
        .filter(|info| !info.attached && info.cwd == cwd)
        .max_by_key(|info| {
            lock_path(run_dir, &info.session_id)
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
        })
}

/// True if `session_id` is currently owned by a running daemon.
pub async fn is_session_running(run_dir: &Path, session_id: &str) -> bool {
    if others(run_dir)
        .await
        .iter()
        .any(|info| info.session_id == session_id)
    {
        return true;
    }
    session_locked(run_dir, session_id)
}

/// Catch engines still starting or temporarily unable to answer status requests.
pub(super) fn session_locked(run_dir: &Path, session_id: &str) -> bool {
    session_locked_with_hook(run_dir, session_id, |_| {})
}

fn session_locked_with_hook<F: FnMut(usize)>(
    run_dir: &Path,
    session_id: &str,
    mut after_open: F,
) -> bool {
    let lock = lock_path(run_dir, session_id);
    for attempt in 0..LOCK_RETRY_LIMIT {
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            // Only report an available session when we can verify it.
            Err(_) => return true,
        };
        after_open(attempt);
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => return true,
            Ok(()) => match path_matches_file(&file, &lock) {
                Ok(PathMatch::Same | PathMatch::Missing) => return false,
                Ok(PathMatch::Replaced) => continue,
                Err(_) => return true,
            },
            Err(TryLockError::Error(_)) => return true,
        }
    }
    true
}

/// Find one running engine by exact session id or unique substring match.
pub async fn find_one(run_dir: &Path, part: &str) -> Result<RunningInfo, String> {
    if part.is_empty() {
        return Err("needs a session id".into());
    }
    let all = others(run_dir).await;
    let exact: Vec<_> = all
        .iter()
        .filter(|i| i.session_id == part)
        .cloned()
        .collect();
    let mut matches = if exact.is_empty() {
        all.into_iter()
            .filter(|i| i.session_id.contains(part))
            .collect()
    } else {
        exact
    };
    match matches.len() {
        0 => Err(format!("no running session matches `{part}`")),
        1 => Ok(matches.remove(0)),
        n => {
            let mut msg = format!("`{part}` matches {n} running sessions; give more of the id:");
            for info in matches.iter().take(SHOWN_MATCHES) {
                msg.push_str(&format!("\n  {}  {}", info.session_id, info.cwd.display()));
            }
            if n > SHOWN_MATCHES {
                msg.push_str(&format!("\n  … and {} more", n - SHOWN_MATCHES));
            }
            Err(msg)
        }
    }
}

/// Print the `--running` table to stdout.
pub async fn print_running(run_dir: &Path) {
    let rows = others(run_dir).await;
    if rows.is_empty() {
        println!("No running sessions.");
        return;
    }
    let clean = |s: &str| s.replace(char::is_control, " ");
    println!(
        "{:<27}  {:>7}  {:<5}  {:<8}  PROJECT",
        "SESSION", "PID", "STATE", "UI"
    );
    for r in rows {
        let state = if r.busy { "busy" } else { "idle" };
        let ui = if r.attached { "attached" } else { "detached" };
        println!(
            "{:<27}  {:>7}  {:<5}  {:<8}  {}",
            clean(&r.session_id),
            r.pid,
            state,
            ui,
            clean(&r.cwd.to_string_lossy())
        );
    }
}

/// Spawn a detached background daemon process (`setsid` + ignore `SIGHUP`) and wait
/// for its startup JSON line on stdout.
pub async fn spawn_daemon(
    cwd: &Path,
    model: Option<&str>,
    resume_path: Option<&Path>,
) -> Result<RunningInfo, String> {
    let exe = std::env::current_exe().map_err(|e| format!("locating runes binary: {e}"))?;
    let mut args = vec![
        "--daemon".to_string(),
        "-C".to_string(),
        cwd.to_string_lossy().into_owned(),
    ];
    if let Some(m) = model {
        args.push("-m".to_string());
        args.push(m.to_string());
    }
    if let Some(p) = resume_path {
        args.push("--daemon-resume".to_string());
        args.push(p.to_string_lossy().into_owned());
    }

    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: `setsid` and `signal` are async-signal-safe POSIX calls.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start background engine: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing daemon stdout".to_string())?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = tokio::time::timeout(STARTUP_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| "background engine did not start in time".to_string())
        .and_then(|r| r.map_err(|e| format!("reading daemon startup: {e}")));

    match read {
        Ok(n) if n > 0 => {
            let v: Value = serde_json::from_str(&line)
                .map_err(|e| format!("invalid daemon startup reply: {e}"))?;
            if v["ok"].as_bool() == Some(true) {
                serde_json::from_value(v["info"].clone()).map_err(|e| e.to_string())
            } else {
                let _ = child.wait().await;
                Err(v["error"]
                    .as_str()
                    .unwrap_or("background engine failed to start")
                    .to_string())
            }
        }
        Ok(_) => {
            let status = child.wait().await.ok();
            let mut err = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut err).await;
            }
            let err = err.trim();
            if !err.is_empty() {
                Err(err.strip_prefix("runes: ").unwrap_or(err).to_string())
            } else {
                Err(format!(
                    "background engine exited during startup ({:?})",
                    status
                ))
            }
        }
        Err(e) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(e)
        }
    }
}

/// Redirect stdin, stdout, and stderr to `/dev/null` once the daemon has written its
/// startup handshake line.
pub fn redirect_stdio_to_devnull() {
    use std::ffi::CString;
    let Ok(path) = CString::new("/dev/null") else {
        return;
    };
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_RDWR);
        if fd >= 0 {
            let _ = libc::dup2(fd, 0);
            let _ = libc::dup2(fd, 1);
            let _ = libc::dup2(fd, 2);
            if fd > 2 {
                let _ = libc::close(fd);
            }
        }
    }
}

#[cfg(test)]
#[path = "daemon_tests.rs"]
mod tests;
