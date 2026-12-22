//! Cross-engine session handoff helpers for persistent daemon UIs.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use runes_protocol::ui::SessionHandoff;
use tokio::task::spawn_blocking;

use super::daemon::{self, RunningInfo};
use crate::session;

pub(super) fn from_info(info: RunningInfo) -> SessionHandoff {
    SessionHandoff {
        socket: info.socket.to_string_lossy().into_owned(),
        session_id: info.session_id,
    }
}

/// Look up an exact live session among other daemons (never querying self).
/// Returns `Err` if the live session is already attached to another UI.
pub(super) async fn find_live_target(
    run_dir: &Path,
    target_id: &str,
) -> Result<Option<SessionHandoff>, String> {
    let Some(info) = daemon::others(run_dir)
        .await
        .into_iter()
        .find(|info| info.session_id == target_id)
    else {
        return Ok(None);
    };
    if info.attached {
        return Err(format!(
            "Session {target_id} is already attached to another UI."
        ));
    }
    Ok(Some(from_info(info)))
}

/// Check whether another process holds `session-<target_id>.lock` without ever touching
/// the current session's lock file.
pub(super) fn is_other_lock_held(run_dir: &Path, current_id: &str, target_id: &str) -> bool {
    if target_id == current_id || target_id.is_empty() {
        return false;
    }
    daemon::session_locked(run_dir, target_id)
}

/// Resolve a stopped session log by exact id and validate its saved project directory,
/// falling back to `default_cwd` for older flat logs that did not record one.
pub(super) async fn resolve_stopped_session(
    runes_dir: &Path,
    default_cwd: &Path,
    id: &str,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let sessions = runes_dir.join("sessions");
    let id_owned = id.to_owned();
    let path = spawn_blocking(move || session::exact(&sessions, &id_owned)).await??;
    let mut cwd = default_cwd.to_path_buf();
    // Old flat logs may not have recorded a working directory.
    if let Some(saved) = session::session_cwd(&path).await.filter(|s| !s.is_empty()) {
        cwd = PathBuf::from(saved);
        if !cwd.is_absolute()
            || !tokio::fs::metadata(&cwd)
                .await
                .with_context(|| format!("opening project {}", cwd.display()))?
                .is_dir()
        {
            bail!("Invalid project directory: {}", cwd.display());
        }
    }
    Ok((path, cwd))
}

/// Spawn a fresh detached daemon in `cwd` using project defaults.
pub(super) async fn spawn_new(cwd: &Path) -> Result<SessionHandoff, String> {
    daemon::spawn_daemon(cwd, None, None).await.map(from_info)
}

/// Resolve a busy `/resume` handoff: reuse an existing detached live daemon if present,
/// otherwise spawn a new detached daemon for the stopped session log.
pub(super) async fn resume_busy(
    runes_dir: &Path,
    run_dir: &Path,
    default_cwd: &Path,
    current_id: &str,
    target_id: &str,
) -> Result<SessionHandoff, String> {
    if let Some(target) = find_live_target(run_dir, target_id).await? {
        return Ok(target);
    }
    if is_other_lock_held(run_dir, current_id, target_id) {
        return Err(format!(
            "Session {target_id} is already running in another engine."
        ));
    }
    let (path, cwd) = resolve_stopped_session(runes_dir, default_cwd, target_id)
        .await
        .map_err(|e| e.to_string())?;
    daemon::spawn_daemon(&cwd, None, Some(&path))
        .await
        .map(from_info)
}

#[cfg(test)]
mod tests {
    use runes_protocol::ui::CommandResult;
    use serde_json::json;

    use super::*;
    use crate::agent::tests::tmp;
    use crate::ui::daemon::SessionLock;

    #[test]
    fn handoff_result_serializes_expected_contract() {
        let result = CommandResult {
            handoff: Some(SessionHandoff {
                socket: "/tmp/runes/123.sock".into(),
                session_id: "sess-1".into(),
            }),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({
                "handoff": {
                    "socket": "/tmp/runes/123.sock",
                    "session_id": "sess-1",
                }
            })
        );
    }

    #[test]
    fn lock_check_skips_self_and_handles_stale_or_held_locks() {
        let dir = tmp("handoff-lock");
        let run_dir = dir.join("run");
        let current_lock = SessionLock::acquire(&run_dir, "self-id").unwrap();

        // Never treat our own session lock as another engine or touch it.
        assert!(!is_other_lock_held(&run_dir, "self-id", "self-id"));
        assert!(run_dir.join("session-self-id.lock").exists());

        // A stale unlocked file is not considered held.
        let stale = run_dir.join("session-stale-id.lock");
        std::fs::write(&stale, "").unwrap();
        assert!(!is_other_lock_held(&run_dir, "self-id", "stale-id"));

        // An actively held lock for another session is detected.
        let other_lock = SessionLock::acquire(&run_dir, "other-id").unwrap();
        assert!(is_other_lock_held(&run_dir, "self-id", "other-id"));

        drop(other_lock);
        drop(current_lock);
    }

    #[tokio::test]
    async fn resolve_stopped_session_uses_saved_cwd_or_default() {
        let dir = tmp("handoff-resolve");
        let runes_dir = dir.join(".runes");
        let sessions = runes_dir.join("sessions");
        let default_cwd = dir.join("default-proj");
        let saved_cwd = dir.join("saved-proj");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&default_cwd).unwrap();
        std::fs::create_dir_all(&saved_cwd).unwrap();

        // Session with recorded cwd uses saved_cwd.
        let with_cwd = sessions.join("sess-saved.jsonl");
        std::fs::write(
            &with_cwd,
            format!("{}\n", json!({"type": "meta", "cwd": saved_cwd})),
        )
        .unwrap();
        let (path, cwd) = resolve_stopped_session(&runes_dir, &default_cwd, "sess-saved")
            .await
            .unwrap();
        assert_eq!(path, with_cwd);
        assert_eq!(cwd, saved_cwd);

        // Old flat log without cwd falls back to default_cwd.
        let flat = sessions.join("sess-flat.jsonl");
        std::fs::write(&flat, format!("{}\n", json!({"type": "meta"}))).unwrap();
        let (path, cwd) = resolve_stopped_session(&runes_dir, &default_cwd, "sess-flat")
            .await
            .unwrap();
        assert_eq!(path, flat);
        assert_eq!(cwd, default_cwd);

        // Invalid recorded cwd is rejected.
        let bad = sessions.join("sess-bad.jsonl");
        std::fs::write(
            &bad,
            format!(
                "{}\n",
                json!({"type": "meta", "cwd": dir.join("missing-dir")})
            ),
        )
        .unwrap();
        assert!(
            resolve_stopped_session(&runes_dir, &default_cwd, "sess-bad")
                .await
                .is_err()
        );
    }

    #[test]
    fn engine_command_preserves_handoff_flag() {
        let params = json!({"name": "new", "args": "", "handoff": true});
        let (m, out) = crate::ui::engine_command("command", params.clone());
        assert_eq!(m, "command");
        assert_eq!(out, params);

        let params = json!({"name": "resume", "args": "sess-1", "handoff": true});
        let (m, out) = crate::ui::engine_command("command", params.clone());
        assert_eq!(m, "command");
        assert_eq!(out, params);
    }

    #[tokio::test]
    async fn find_live_target_requires_exact_id_and_rejects_attached() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        async fn spawn_fake_ctl(
            run_dir: &Path,
            pid: u32,
            info: RunningInfo,
        ) -> tokio::task::JoinHandle<()> {
            let ctl = run_dir.join(format!("{pid}.ctl"));
            let listener = UnixListener::bind(&ctl).unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let info = info.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut line = String::new();
                        let _ = BufReader::new(r).read_line(&mut line).await;
                        let resp = format!("{}\n", json!({"ok": true, "info": info}));
                        let _ = w.write_all(resp.as_bytes()).await;
                        let _ = w.flush().await;
                    });
                }
            })
        }

        let dir = tmp("handoff-live");
        let run_dir = dir.join("run");
        std::fs::create_dir_all(&run_dir).unwrap();

        let pid_detached = std::process::id().wrapping_add(10_000);
        let pid_attached = std::process::id().wrapping_add(10_001);
        let detached_sock = run_dir.join(format!("{pid_detached}.sock"));
        let attached_sock = run_dir.join(format!("{pid_attached}.sock"));

        let t1 = spawn_fake_ctl(
            &run_dir,
            pid_detached,
            RunningInfo {
                pid: pid_detached,
                session_id: "sess-detached-1".into(),
                session_path: dir.join("a.jsonl"),
                cwd: dir.clone(),
                model: "mock".into(),
                busy: true,
                attached: false,
                attach_seq: 1,
                socket: detached_sock.clone(),
                ctl: run_dir.join(format!("{pid_detached}.ctl")),
            },
        )
        .await;
        let t2 = spawn_fake_ctl(
            &run_dir,
            pid_attached,
            RunningInfo {
                pid: pid_attached,
                session_id: "sess-attached-2".into(),
                session_path: dir.join("b.jsonl"),
                cwd: dir.clone(),
                model: "mock".into(),
                busy: false,
                attached: true,
                attach_seq: 1,
                socket: attached_sock,
                ctl: run_dir.join(format!("{pid_attached}.ctl")),
            },
        )
        .await;

        // Exact detached match succeeds.
        let found = find_live_target(&run_dir, "sess-detached-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.session_id, "sess-detached-1");
        assert_eq!(found.socket, detached_sock.to_string_lossy());

        // Partial id does not match live daemon.
        assert_eq!(
            find_live_target(&run_dir, "sess-detached").await.unwrap(),
            None
        );

        // Attached daemon is rejected.
        let err = find_live_target(&run_dir, "sess-attached-2")
            .await
            .unwrap_err();
        assert!(err.contains("attached"), "{err}");

        t1.abort();
        t2.abort();
    }
}
