mod agent;
mod commands;
mod compact;
mod config;
mod ext;
mod models;
mod provider;
mod queue;
mod runtime;
mod session;
mod settings;
mod tools;
mod ui;

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde_json::json;

const NO_UI: &str = "runes: no UI configured. Add this to ~/.runes/config.json:
  { \"ui\": [\"runes-tui\"] }
or run `runes --ui runes-tui`.";

#[tokio::main]
async fn main() -> Result<()> {
    let mut model_flag: Option<String> = None;
    let mut cwd = std::env::current_dir()?;
    let mut cwd_flag = false;
    let mut resume: Option<String> = None;
    let mut cont = false;
    let mut list = false;
    let mut running = false;
    let mut attach: Option<String> = None;
    let mut stop: Option<String> = None;
    let mut rpc = false;
    let mut daemon = false;
    let mut daemon_resume: Option<PathBuf> = None;
    let mut ui_flag: Option<String> = None;

    let runes_dir = settings::runes_dir();
    let run_dir = runes_dir.join("run");
    let config_path = runes_dir.join("config.json");
    let ensure_config = || {
        settings::ensure_config(&config_path)
            .unwrap_or_else(|e| fail(&format!("{}: {e}", config_path.display())));
    };
    let mut args = std::env::args().skip(1).peekable();
    if matches!(args.peek().map(String::as_str), Some("login" | "logout")) {
        let action = args.next().unwrap();
        let usage = if action == "logout" {
            "usage: runes logout <provider> [--revoke]"
        } else {
            "usage: runes login <provider>"
        };
        let Some(name) = args.next().filter(|n| !n.starts_with('-')) else {
            fail(usage);
        };
        let revoke = match args.next().as_deref() {
            None => false,
            Some("--revoke") if action == "logout" && args.next().is_none() => true,
            _ => fail(usage),
        };
        ensure_config();
        ext::auth::run(&runes_dir, &action, &name, revoke)
            .await
            .unwrap_or_else(|e| fail(&e.to_string()));
        return Ok(());
    }
    while let Some(arg) = args.next() {
        let mut value =
            || -> Result<String> { args.next().ok_or_else(|| anyhow!("{arg} needs a value")) };
        match arg.as_str() {
            "-m" | "--model" => model_flag = Some(value()?),
            "-r" | "--resume" => resume = Some(value()?),
            "-c" | "--continue" => cont = true,
            "--list" => list = true,
            "--running" => running = true,
            "--attach" => attach = Some(value()?),
            "--stop" => stop = Some(value()?),
            "-C" | "--cwd" => {
                cwd = PathBuf::from(value()?);
                cwd_flag = true;
            }
            "--rpc" => rpc = true,
            "--ui" => ui_flag = Some(value()?),
            "--daemon" => daemon = true,
            "--daemon-resume" => daemon_resume = Some(PathBuf::from(value()?)),
            "-h" | "--help" => {
                println!("{}", commands::HELP);
                return Ok(());
            }
            other => anyhow::bail!("unknown argument `{other}` (try --help)"),
        }
    }

    let has_start_opts = rpc
        || cont
        || resume.is_some()
        || model_flag.is_some()
        || ui_flag.is_some()
        || daemon
        || daemon_resume.is_some();

    if list {
        if has_start_opts || running || attach.is_some() || stop.is_some() {
            fail("--list cannot be combined with session startup options");
        }
        return commands::list_sessions(&runes_dir.join("sessions"));
    }

    if running {
        if has_start_opts || attach.is_some() || stop.is_some() || cwd_flag {
            fail("--running cannot be combined with other options");
        }
        ui::daemon::print_running(&run_dir).await;
        return Ok(());
    }

    if let Some(id) = stop {
        if has_start_opts || attach.is_some() || cwd_flag {
            fail("--stop cannot be combined with other options");
        }
        let info = ui::daemon::find_one(&run_dir, &id)
            .await
            .unwrap_or_else(|e| fail(&e));
        let res = ui::daemon::stop(&info.ctl)
            .await
            .unwrap_or_else(|e| fail(&e));
        if let Some(path) = res.saved_path {
            println!("stopped session {} · {}", res.session_id, path.display());
        } else {
            println!("stopped session {} · empty log removed", res.session_id);
        }
        return Ok(());
    }

    if let Some(id) = attach {
        if rpc
            || cont
            || resume.is_some()
            || model_flag.is_some()
            || cwd_flag
            || daemon
            || daemon_resume.is_some()
        {
            fail("--attach cannot be combined with session startup options");
        }
        ensure_config();
        let cmd = resolve_ui_cmd(&config_path, ui_flag)?;
        let info = ui::daemon::find_one(&run_dir, &id)
            .await
            .unwrap_or_else(|e| fail(&e));
        if info.attached {
            fail(&format!(
                "session {} already has a UI attached",
                info.session_id
            ));
        }
        attach_and_run(&cmd, &run_dir, &info, false).await;
    }

    if daemon {
        run_daemon(&runes_dir, &run_dir, cwd, model_flag, daemon_resume).await;
        std::process::exit(0);
    }

    ensure_config();
    let ui_cmd = if rpc {
        None
    } else {
        Some(resolve_ui_cmd(&config_path, ui_flag)?)
    };

    let cwd = std::fs::canonicalize(&cwd).with_context(|| format!("cwd {}", cwd.display()))?;
    if !rpc && model_flag.is_none() && resume.is_none() && !cont {
        if let Some(info) = ui::daemon::most_recent_detached(&run_dir, &cwd).await {
            attach_and_run(ui_cmd.as_ref().unwrap(), &run_dir, &info, false).await;
        }
    }
    let resume_path = match (resume, cont) {
        (Some(part), _) => Some(session::Session::find(&part).await?),
        (None, true) => session::Session::latest(&cwd).await?,
        (None, false) => None,
    };
    let resumed = match &resume_path {
        Some(path) => Some(session::Session::resume(path).await?),
        None => None,
    };
    if let Some((ref s, _)) = resumed {
        if ui::daemon::is_session_running(&run_dir, &s.id).await {
            fail(&format!(
                "session {} is already running (use `runes --attach {}`)",
                s.id, s.id
            ));
        }
    }
    let setup = runtime::Setup::load(
        &runes_dir,
        model_flag.clone(),
        resumed.as_ref().map(|r| &r.0),
    )
    .unwrap_or_else(|e| fail(&e));

    if rpc {
        let engine = setup.open(cwd, resumed).await?.start();
        ui::serve(
            engine,
            tokio::io::stdin(),
            tokio::io::stdout(),
            std::future::pending(),
        )
        .await;
        std::process::exit(0);
    }

    // Drop the validation handle before the daemon opens and locks the session.
    drop(setup);
    drop(resumed);

    let cmd = ui_cmd.unwrap();
    let info = ui::daemon::spawn_daemon(&cwd, model_flag.as_deref(), resume_path.as_deref())
        .await
        .unwrap_or_else(|e| fail(&e));

    attach_and_run(&cmd, &run_dir, &info, true).await;
}

async fn run_daemon(
    runes_dir: &Path,
    run_dir: &Path,
    cwd: PathBuf,
    model_flag: Option<String>,
    resume_path: Option<PathBuf>,
) {
    let startup = async {
        let cwd = std::fs::canonicalize(&cwd).map_err(|e| format!("cwd {}: {e}", cwd.display()))?;
        let resumed = match resume_path {
            Some(path) => Some(
                session::Session::resume(&path)
                    .await
                    .map_err(|e| e.to_string())?,
            ),
            None => None,
        };
        let setup = runtime::Setup::load(runes_dir, model_flag, resumed.as_ref().map(|r| &r.0))?;
        let ready = setup.open(cwd, resumed).await.map_err(|e| e.to_string())?;
        let session_lock = ui::daemon::SessionLock::acquire(run_dir, ready.session_id())?;
        let sockets = ui::daemon::DaemonSockets::bind(run_dir)?;
        let engine = ready.start();
        let info = ui::daemon::RunningInfo {
            pid: std::process::id(),
            session_id: engine.session_id.clone(),
            session_path: engine.session_path.clone(),
            cwd: engine.cwd.clone(),
            model: engine.model.clone(),
            busy: false,
            attached: false,
            attach_seq: 0,
            socket: sockets.sock_path.clone(),
            ctl: sockets.ctl_path.clone(),
        };
        Ok::<_, String>((engine, sockets, session_lock, info))
    }
    .await;

    let (engine, sockets, session_lock, info) = match startup {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(std::io::stdout(), "{}", json!({ "ok": false, "error": e }));
            let _ = std::io::stdout().flush();
            std::process::exit(1);
        }
    };

    let _ = writeln!(std::io::stdout(), "{}", json!({ "ok": true, "info": info }));
    let _ = std::io::stdout().flush();
    ui::daemon::redirect_stdio_to_devnull();

    ui::serve_daemon(engine, run_dir.to_path_buf(), sockets, session_lock).await;
}

fn resolve_ui_cmd(config_path: &Path, ui_flag: Option<String>) -> Result<Vec<String>> {
    let flag = ui_flag.map(|u| {
        let words: Vec<String> = u.split_whitespace().map(String::from).collect();
        settings::expand_all(&words)
    });
    let configured = match flag {
        Some(cmd) if !cmd.is_empty() => Some(cmd),
        Some(_) => anyhow::bail!("--ui needs a command"),
        None => settings::load_ui(config_path).map_err(|e| anyhow!(e))?,
    };
    match configured {
        Some(cmd) => Ok(cmd),
        None => {
            eprintln!("{NO_UI}");
            std::process::exit(1);
        }
    }
}

struct LauncherNotify {
    path: PathBuf,
    socket: tokio::net::UnixDatagram,
}

impl LauncherNotify {
    fn bind(run_dir: &Path) -> Result<Self, String> {
        ui::daemon::ensure_run_dir(run_dir)?;
        let path = run_dir.join(format!("{}.notify", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let socket = tokio::net::UnixDatagram::bind(&path)
            .map_err(|e| format!("bind launcher notify {}: {e}", path.display()))?;
        Ok(Self { path, socket })
    }
}

impl Drop for LauncherNotify {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn parse_switched_ctl(run_dir: &Path, buf: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(buf).ok()?.trim();
    let path = Path::new(text);
    if path.parent() != Some(run_dir) {
        return None;
    }
    if path.extension().and_then(|e| e.to_str()) != Some("sock") {
        return None;
    }
    let stem = path.file_stem().and_then(|e| e.to_str())?;
    if stem.is_empty() || !stem.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(path.with_extension("ctl"))
}

async fn wait_for_ui(
    mut child: tokio::process::Child,
    notify: &tokio::net::UnixDatagram,
    run_dir: &Path,
    initial_ctl: &Path,
) -> PathBuf {
    let mut last_ctl = initial_ctl.to_path_buf();
    let mut buf = [0u8; 4096];
    loop {
        tokio::select! {
            _ = child.wait() => break,
            res = notify.recv(&mut buf) => match res {
                Ok(n) => {
                    if let Some(ctl) = parse_switched_ctl(run_dir, &buf[..n]) {
                        last_ctl = ctl;
                    }
                }
                Err(_) => {
                    let _ = child.wait().await;
                    break;
                }
            }
        }
    }
    while let Ok(n) = notify.try_recv(&mut buf) {
        if let Some(ctl) = parse_switched_ctl(run_dir, &buf[..n]) {
            last_ctl = ctl;
        }
    }
    last_ctl
}

async fn attach_and_run(
    cmd: &[String],
    run_dir: &Path,
    info: &ui::daemon::RunningInfo,
    stop_on_fail: bool,
) -> ! {
    let run = async {
        let notify = LauncherNotify::bind(run_dir)?;
        let child = ui::launch(
            cmd,
            &info.socket,
            &notify.path,
            ui::daemon::wait_attach(&info.ctl, info.attach_seq),
        )
        .await?;
        Ok::<_, String>(wait_for_ui(child, &notify.socket, run_dir, &info.ctl).await)
    };
    match run.await {
        Ok(ctl) => report_detach(&ctl).await,
        Err(e) => {
            if stop_on_fail {
                // UI never connected: stop the freshly started engine so nothing is left behind.
                let _ = ui::daemon::stop(&info.ctl).await;
            }
            fail(&e);
        }
    }
    std::process::exit(0);
}

async fn report_detach(ctl: &Path) {
    if let Ok(info) = ui::daemon::status(ctl).await {
        println!(
            "detached from session {} · runes --attach {}",
            info.session_id, info.session_id
        );
    }
}

/// Print one `runes: ...` line and exit, for a startup problem the user has to fix.
fn fail(msg: &str) -> ! {
    eprintln!("runes: {msg}");
    std::process::exit(1)
}
