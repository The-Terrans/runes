//! Starting a UI from config: it gets the terminal, and talks to runes through a
//! Unix socket named in `RUNES_SOCKET`.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Launched {
    pub stream: UnixStream,
    pub child: Child,
}

/// Start `cmd` with this terminal and wait until it connects. The socket file is
/// removed once connected, so no other program can connect later.
pub async fn launch(cmd: &[String], run_dir: &Path) -> Result<Launched, String> {
    std::fs::create_dir_all(run_dir).map_err(|e| format!("{}: {e}", run_dir.display()))?;
    let _ = std::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o700));
    let path = run_dir.join(format!("{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path); // left over from a crashed run with this pid
    let listener =
        UnixListener::bind(&path).map_err(|e| format!("socket {}: {e}", path.display()))?;

    let shown = cmd.join(" ");
    let spawned = Command::new(&cmd[0])
        .args(&cmd[1..])
        .env("RUNES_SOCKET", &path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            return Err(format!("UI `{shown}` failed to start: {e}"));
        }
    };

    let result = tokio::select! {
        conn = listener.accept() => conn
            .map(|(stream, _)| stream)
            .map_err(|e| format!("accepting the UI's connection: {e}")),
        status = child.wait() => Err(match status {
            Ok(s) => format!("UI `{shown}` exited before connecting ({s})"),
            Err(e) => format!("UI `{shown}`: {e}"),
        }),
        _ = tokio::time::sleep(CONNECT_TIMEOUT) => Err(format!(
            "UI `{shown}` didn't connect within {} s",
            CONNECT_TIMEOUT.as_secs()
        )),
    };
    let _ = std::fs::remove_file(&path);
    match result {
        Ok(stream) => Ok(Launched { stream, child }),
        Err(e) => {
            let _ = child.kill().await;
            Err(e)
        }
    }
}
