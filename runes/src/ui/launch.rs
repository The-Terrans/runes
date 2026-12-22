//! Starting a UI from config: it gets the terminal, and talks to a running engine
//! daemon through its durable Unix socket named in `RUNES_SOCKET`.

use std::future::Future;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Start `cmd` with this terminal pointed at `socket` and wait until `connected`
/// resolves (meaning the engine accepted the UI's connection).
pub async fn launch<F>(
    cmd: &[String],
    socket: &Path,
    launcher_notify: &Path,
    connected: F,
) -> Result<Child, String>
where
    F: Future<Output = Result<(), String>>,
{
    let shown = cmd.join(" ");
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .env("RUNES_SOCKET", socket)
        .env("RUNES_LAUNCHER", launcher_notify)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("UI `{shown}` failed to start: {e}"))?;

    tokio::pin!(connected);
    let result = tokio::select! {
        biased;
        res = &mut connected => res,
        status = child.wait() => {
            // A short-lived UI can detach before the control socket reports its connection.
            // Do not mistake that for a failed launch and stop the new engine.
            match tokio::time::timeout(Duration::from_millis(250), &mut connected).await {
                Ok(Ok(())) => Ok(()),
                _ => Err(match status {
                    Ok(s) => format!("UI `{shown}` exited before connecting ({s})"),
                    Err(e) => format!("UI `{shown}`: {e}"),
                }),
            }
        },
        _ = tokio::time::sleep(CONNECT_TIMEOUT) => Err(format!(
            "UI `{shown}` didn't connect within {} s",
            CONNECT_TIMEOUT.as_secs()
        )),
    };
    match result {
        Ok(()) => Ok(child),
        Err(e) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(e)
        }
    }
}
