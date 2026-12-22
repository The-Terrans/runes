//! The `runes` binary: how it finds its UI, `--rpc`, and launching a UI. Each test
//! uses its own temporary HOME, so nothing touches `~/.runes`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[path = "cli/lifecycle.rs"]
mod lifecycle;
#[path = "cli/providers.rs"]
mod providers;

struct Home(PathBuf);

impl Home {
    fn new(test: &str) -> Home {
        let dir = std::env::temp_dir().join(format!("runes-cli-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let home = Home(dir);
        home.config(json!({}));
        home
    }

    /// Write `~/.runes/config.json`. Unless `v` sets its own providers, `openai` points
    /// at a closed local port, so no test ever reaches the real API.
    fn config(&self, mut v: Value) {
        if v.get("providers").is_none() {
            v["providers"] = json!({"openai": {"base_url": "http://127.0.0.1:9/v1"}});
        }
        std::fs::create_dir_all(self.0.join(".runes")).unwrap();
        std::fs::write(self.0.join(".runes/config.json"), v.to_string()).unwrap();
    }

    fn runes(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_runes"));
        cmd.args(args)
            .current_dir(self.0.join("work"))
            .env("HOME", &self.0)
            .env_remove("RUNES_BASE_URL")
            .env_remove("OPENAI_API_KEY")
            .env_remove("RUNES_MODEL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn sessions(&self) -> usize {
        std::fs::read_dir(self.0.join(".runes/sessions")).map_or(0, |d| d.count())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let run_dir = self.0.join(".runes/run");
        if let Ok(entries) = std::fs::read_dir(&run_dir) {
            // Talk only to this test's engines. A stale socket name is not proof of PID ownership.
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "ctl") {
                    if let Ok(mut socket) = std::os::unix::net::UnixStream::connect(path) {
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = socket.write_all(b"{\"op\":\"stop\"}\n");
                        let _ = BufReader::new(socket).read_line(&mut String::new());
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Wait for exit, killing the process after `limit`.
fn finish(mut child: Child, limit: Duration) -> Output {
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > limit {
            let _ = child.kill();
            panic!("runes didn't exit within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn startup_creates_an_empty_config_only_when_missing_or_blank() {
    let home = Home::new("first-run");
    let dir = home.0.join(".runes");
    let path = dir.join("config.json");
    std::fs::remove_dir_all(&dir).unwrap();
    let help = finish(
        home.runes(&["--help"]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert!(help.status.success() && !dir.exists());

    for initial in [None, Some(""), Some(" \n\t ")] {
        if let Some(text) = initial {
            std::fs::write(&path, text).unwrap();
        }
        let out = finish(home.runes(&[]).spawn().unwrap(), Duration::from_secs(5));
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1));
        assert!(err.contains("runes --ui runes-tui"), "{err}");
        assert_eq!(home.sessions(), 0);
        let config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            config,
            json!({
                "ui": [], "model": "", "extensions": [],
                "providers": {}, "cache": null, "compaction": {}
            })
        );
    }
}

#[test]
fn startup_preserves_nonempty_configs_even_when_invalid() {
    let home = Home::new("keep-config");
    let path = home.0.join(".runes/config.json");
    for text in [r#"{ "extensions": [] }"#, "{unfinished"] {
        std::fs::write(&path, text).unwrap();
        let out = finish(home.runes(&[]).spawn().unwrap(), Duration::from_secs(5));
        assert!(!out.status.success());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn list_reads_history_without_a_ui_or_valid_config_and_never_starts_a_session() {
    let home = Home::new("list");
    std::fs::write(home.0.join(".runes/config.json"), "{unfinished").unwrap();
    let list = || {
        let out = finish(
            home.runes(&["--list"]).spawn().unwrap(),
            Duration::from_secs(5),
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(list().contains("No saved sessions"));
    assert_eq!(home.sessions(), 0);
    let dir = home.0.join(".runes/sessions");
    std::fs::create_dir(&dir).unwrap();
    let meta = json!({"type":"meta", "cwd":"/other", "model":""});
    let title = json!({"type":"title", "title":"Review changes"});
    std::fs::write(dir.join("1234567890.jsonl"), format!("{meta}\n{title}\n")).unwrap();
    let out = list();
    assert!(out.contains("1234567890") && out.contains("Review changes") && out.contains("/other"));
    assert_eq!(home.sessions(), 1);
}

#[test]
fn without_a_ui_it_explains_and_starts_nothing() {
    let home = Home::new("no-ui");
    let out = finish(home.runes(&[]).spawn().unwrap(), Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(r#"{ "ui": ["runes-tui"] }"#), "{err}");
    assert!(err.contains("runes --ui runes-tui"), "{err}");
    assert_eq!(home.sessions(), 0);
}

#[test]
fn a_bad_model_fails_in_one_line_before_the_ui_starts() {
    let home = Home::new("bad-model");
    let marker = home.0.join("ui-started");
    let ui = format!("touch {}", marker.display());
    let child = home.runes(&["-m", "gemni/x", "--ui", &ui]).spawn().unwrap();
    let out = finish(child, Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        err.trim(),
        r#"runes: unknown provider "gemni". Known: openai, anthropic, gemini"#
    );
    assert!(!marker.exists(), "the UI must not start");
    assert_eq!(home.sessions(), 0);
}

#[test]
fn explicit_model_without_key_still_fails_before_the_ui_starts() {
    let home = Home::new("missing-key");
    home.config(json!({"providers": {}}));
    let marker = home.0.join("ui-started");
    let ui = format!("touch {}", marker.display());
    let child = home
        .runes(&["-m", "openai/gpt-4o", "--ui", &ui])
        .spawn()
        .unwrap();
    let out = finish(child, Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        err.trim(),
        r#"runes: no API key for "openai". Set OPENAI_API_KEY or add it to ~/.runes/auth.json"#
    );
    assert!(!marker.exists(), "the UI must not start");
    assert_eq!(home.sessions(), 0);
}

#[test]
fn broken_providers_still_fail_even_without_a_model() {
    let home = Home::new("bad-providers-no-model");
    home.config(json!({"providers": {"x": {"base_url": "http://x"}}}));
    let out = finish(
        home.runes(&["--rpc"]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(r#"needs "kind": "openai""#), "{err}");
    assert_eq!(home.sessions(), 0);
}

#[test]
fn starting_without_a_model_opens_the_ui_and_notifies_there() {
    let home = Home::new("no-model-ui");
    // No OpenAI key, no local provider override, and no default model.
    home.config(json!({"providers": {}}));
    let mut child = home.runes(&["--rpc"]).spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = || {
        let mut l = String::new();
        stdout.read_line(&mut l).unwrap();
        serde_json::from_str::<Value>(&l).unwrap_or_else(|e| panic!("not JSON: {l:?}: {e}"))
    };
    let hello = line();
    assert_eq!(hello["params"]["type"], "hello");
    assert_eq!(hello["params"]["model"], "");
    assert_eq!(line()["params"]["type"], "snapshot");
    let notice = line();
    assert_eq!(notice["params"]["type"], "notice");
    assert!(notice["params"]["text"]
        .as_str()
        .unwrap()
        .contains("/model"));

    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "prompt", "params": {"text": "hi"}})
    )
    .unwrap();
    let mut saw_error = false;
    loop {
        let msg = line();
        if msg["params"]["type"] == "error" {
            assert!(msg["params"]["text"].as_str().unwrap().contains("/model"));
            saw_error = true;
        }
        if msg["params"]["type"] == "turn_end" {
            assert_eq!(msg["params"]["outcome"], "failed");
            break;
        }
    }
    assert!(saw_error);

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 2, "method": "quit"})
    )
    .unwrap();
    assert_eq!(line(), json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
    let out = finish(child, Duration::from_secs(5));
    assert!(out.status.success());
}

#[test]
fn rpc_mode_speaks_the_protocol_on_stdio() {
    let home = Home::new("rpc");
    let mut child = home.runes(&["--rpc", "-m", "openai/mock"]).spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = || {
        let mut l = String::new();
        stdout.read_line(&mut l).unwrap();
        serde_json::from_str::<Value>(&l).unwrap_or_else(|e| panic!("not JSON: {l:?}: {e}"))
    };
    assert_eq!(line()["params"]["type"], "hello");
    assert_eq!(line()["params"]["type"], "snapshot");

    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "quit"})
    )
    .unwrap();
    // The reply must make it out even though runes exits right after.
    assert_eq!(line(), json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
    let out = finish(child, Duration::from_secs(5));
    assert!(out.status.success());
    // Nothing after the reply: no "session ..." line in rpc mode, stdout is protocol only.
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    assert_eq!(rest, "");
    let list = home.runes(&["--list"]).output().unwrap();
    assert!(list.status.success());
    assert_eq!(
        String::from_utf8_lossy(&list.stdout).trim(),
        "No saved sessions."
    );
}

/// A UI that connects to `RUNES_SOCKET`, checks hello and durable socket, and quits (detaches).
const FAKE_UI: &str = r#"
import json, os, socket, sys
path = os.environ["RUNES_SOCKET"]
s = socket.socket(socket.AF_UNIX)
s.connect(path)
f = s.makefile("rw")
hello = json.loads(f.readline())
assert hello["params"]["type"] == "hello", hello
assert os.path.exists(path), "durable socket should remain after connecting"
f.write(json.dumps({"jsonrpc": "2.0", "id": 7, "method": "quit"}) + "\n")
f.flush()
for line in f:
    if json.loads(line).get("id") == 7:
        print("ui got quit reply")
        sys.exit(0)
sys.exit(3)
"#;

fn script(home: &Home, name: &str, body: &str) -> String {
    let path = home.0.join(name);
    std::fs::write(&path, body).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn it_starts_the_ui_and_detaches_when_the_ui_quits() {
    let home = Home::new("launch");
    let ui = format!("python3 {}", script(&home, "ui.py", FAKE_UI));
    let out = finish(
        home.runes(&["--ui", &ui]).spawn().unwrap(),
        Duration::from_secs(10),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("ui got quit reply"), "{stdout}");
    let last = stdout.lines().last().unwrap_or("");
    assert!(last.starts_with("detached from session "), "{stdout}");
    let session_id = last
        .strip_prefix("detached from session ")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();

    let running = finish(
        home.runes(&["--running"]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert!(running.status.success());
    let running_out = String::from_utf8_lossy(&running.stdout);
    assert!(running_out.contains(session_id), "{running_out}");
    assert!(running_out.contains("detached"), "{running_out}");

    let stopped = finish(
        home.runes(&["--stop", session_id]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("empty log removed"),
        "{}",
        String::from_utf8_lossy(&stopped.stdout)
    );
    assert_eq!(
        std::fs::read_dir(home.0.join(".runes/run"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn the_configured_ui_is_used_and_tilde_is_expanded() {
    let home = Home::new("config-ui");
    script(&home, "ui.py", FAKE_UI);
    home.config(json!({"ui": ["python3", "~/ui.py"]}));
    let out = finish(home.runes(&[]).spawn().unwrap(), Duration::from_secs(10));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("ui got quit reply"));
}

#[test]
fn a_ui_that_exits_or_fails_before_connecting_leaves_nothing_behind() {
    let home = Home::new("ui-fails");
    for (ui, expect) in [
        ("python3 -c pass", "exited before connecting"),
        ("/nonexistent/ui", "failed to start"),
    ] {
        let out = finish(
            home.runes(&["--ui", ui]).spawn().unwrap(),
            Duration::from_secs(10),
        );
        assert_eq!(out.status.code(), Some(1));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(expect), "{ui}: {err}");
    }
    assert_eq!(
        home.sessions(),
        0,
        "no session for a UI that never connected"
    );
    assert!(!Path::new(&home.0.join(".runes/run"))
        .read_dir()
        .is_ok_and(|mut d| d.next().is_some()));
}

/// A models API on a local port that counts its requests.
fn models_api(body: &'static str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::Read;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            counter.fetch_add(1, Ordering::SeqCst);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
        }
    });
    (url, hits)
}

#[test]
fn the_second_start_reads_the_model_cache_instead_of_the_network() {
    use std::sync::atomic::Ordering;
    let home = Home::new("model-cache");
    let (url, hits) = models_api(r#"{"data": [{"id": "mock", "context_length": 1000}]}"#);
    let cache = home.0.join(".runes/cache/models.json");
    home.config(json!({"providers": {"openai": {"base_url": url}}}));

    // First start: no entry, so runes asks in the background and saves the answer.
    let mut child = home.runes(&["--rpc", "-m", "openai/mock"]).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&cache).is_ok_and(|c| c.contains("\"context_tokens\": 1000")) {
        assert!(Instant::now() < deadline, "cache never written");
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
    assert_eq!(saved["openai/mock"]["source"], "api");

    // Second start: the entry is fresh, so no request at all.
    let mut child = home.runes(&["--rpc", "-m", "openai/mock"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(hits.load(Ordering::SeqCst), 1, "no second lookup");
}
