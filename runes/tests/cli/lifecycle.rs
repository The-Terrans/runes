//! Persistent interactive daemon lifecycle tests: detach/reattach, active turns,
//! `--running`, `--attach`, `--stop` (idle only), single client, duplicate engine
//! prevention, session switching, pending UI request replay, and stale socket cleanup.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::{finish, script, Home, FAKE_UI};

#[path = "project.rs"]
mod project;

fn parse_detached_id(stdout: &str) -> String {
    let last = stdout
        .lines()
        .last()
        .unwrap_or_else(|| panic!("empty stdout: {stdout:?}"));
    last.strip_prefix("detached from session ")
        .unwrap_or_else(|| panic!("expected detach line, got: {stdout:?}"))
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

/// Fake OpenAI SSE server: sends `first` chunk, waits until `gate` is true, then sends `second` and finishes.
fn gated_sse_server(first: &'static str, second: &'static str) -> (String, Arc<AtomicBool>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let gate = Arc::new(AtomicBool::new(false));
    let gate_bg = gate.clone();
    std::thread::spawn(move || {
        use std::io::Write;
        for mut sock in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let req = String::from_utf8_lossy(&buf);
            if req.starts_with("GET ") {
                let body = r#"{"data":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
                continue;
            }
            let _ = sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
            );
            let c1 = json!({"choices":[{"delta":{"content": first}}]});
            let _ = write!(sock, "data: {c1}\n\n");
            let _ = sock.flush();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !gate_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let c2 = json!({"choices":[{"delta":{"content": second}}]});
            let _ = write!(sock, "data: {c2}\n\ndata: [DONE]\n\n");
            let _ = sock.flush();
        }
    });
    (url, gate)
}

#[test]
fn durable_private_socket_disconnect_reattach_and_stop_idle() {
    let home = Home::new("lifecycle-basic");
    let ui_drop = script(
        &home,
        "drop_ui.py",
        r#"
import json, os, socket, stat, sys
path = os.environ["RUNES_SOCKET"]
mode = stat.S_IMODE(os.stat(path).st_mode)
assert mode == 0o600, oct(mode)
run_mode = stat.S_IMODE(os.stat(os.path.dirname(path)).st_mode)
assert run_mode == 0o700, oct(run_mode)
s = socket.socket(socket.AF_UNIX)
s.connect(path)
f = s.makefile("rw")
hello = json.loads(f.readline())
assert hello["params"]["type"] == "hello", hello
snap = json.loads(f.readline())
assert snap["params"]["type"] == "snapshot", snap
# Abrupt disconnect without sending quit.
s.close()
print("disconnected")
"#,
    );
    let ui = format!("python3 {ui_drop}");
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
    assert!(stdout.contains("disconnected"), "{stdout}");
    let id = parse_detached_id(&stdout);

    // Reattach using a unique prefix of the session id.
    let prefix = &id[id.len() - 6..];
    let reattach_ui = format!("python3 {}", script(&home, "reattach.py", FAKE_UI));
    let out = finish(
        home.runes(&["--attach", prefix, "--ui", &reattach_ui])
            .spawn()
            .unwrap(),
        Duration::from_secs(10),
    );
    assert!(
        out.status.success(),
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("ui got quit reply"));

    // Stop idle daemon by unique prefix.
    let stopped = finish(
        home.runes(&["--stop", prefix]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );

    let running = finish(
        home.runes(&["--running"]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert!(running.status.success());
    assert_eq!(
        String::from_utf8_lossy(&running.stdout).trim(),
        "No running sessions."
    );
}

#[test]
fn active_turn_survives_detach_stop_refuses_busy_and_reattach_shows_running_snapshot() {
    let home = Home::new("lifecycle-active-turn");
    let (url, gate) = gated_sse_server("hello ", "world");
    home.config(json!({"providers": {"openai": {"base_url": url}}}));

    let ui1 = script(
        &home,
        "ui1.py",
        r#"
import json, os, socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["RUNES_SOCKET"])
f = s.makefile("rw")
assert json.loads(f.readline())["params"]["type"] == "hello"
assert json.loads(f.readline())["params"]["type"] == "snapshot"
f.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "prompt", "params": {"text": "go"}}) + "\n")
f.flush()
for line in f:
    msg = json.loads(line)
    if msg.get("params", {}).get("type") == "text":
        # Detach via quit while the turn is still streaming!
        f.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "quit"}) + "\n")
        f.flush()
    elif msg.get("id") == 2:
        print("detached mid-turn")
        sys.exit(0)
sys.exit(3)
"#,
    );
    let out = finish(
        home.runes(&["-m", "openai/mock", "--ui", &format!("python3 {ui1}")])
            .spawn()
            .unwrap(),
        Duration::from_secs(10),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("detached mid-turn"), "{stdout}");
    let id = parse_detached_id(&stdout);

    // `--running` reports busy + detached.
    let running = finish(
        home.runes(&["--running"]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    let running_out = String::from_utf8_lossy(&running.stdout);
    assert!(running_out.contains(&id), "{running_out}");
    assert!(running_out.contains("busy"), "{running_out}");
    assert!(running_out.contains("detached"), "{running_out}");

    // `--stop` refuses while busy.
    let stop_busy = finish(
        home.runes(&["--stop", &id]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert_eq!(stop_busy.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&stop_busy.stderr).contains("busy"),
        "{}",
        String::from_utf8_lossy(&stop_busy.stderr)
    );

    // No --attach or --resume: even a busy session is eligible for project reuse.
    let quick = script(&home, "quick.py", FAKE_UI);
    let plain = finish(
        home.runes(&["--ui", &format!("python3 {quick}")])
            .spawn()
            .unwrap(),
        Duration::from_secs(5),
    );
    assert_eq!(
        parse_detached_id(&String::from_utf8_lossy(&plain.stdout)),
        id
    );

    // Reattach while turn is still active: snapshot.running must contain prompt + partial text.
    let saw_snapshot = home.0.join("saw_snapshot");
    let ui2 = script(
        &home,
        "ui2.py",
        &format!(
            r#"
import json, os, socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["RUNES_SOCKET"])
f = s.makefile("rw")
assert json.loads(f.readline())["params"]["type"] == "hello"
snap = json.loads(f.readline())
assert snap["params"]["type"] == "snapshot", snap
running = snap["params"]["running"]
assert running is not None, snap
assert running["prompt"] == "go", running
assert running["text"] == "hello ", running
open({:?}, "w").write("ok")
got_world = False
for line in f:
    msg = json.loads(line)
    p = msg.get("params", {{}})
    if p.get("type") == "text" and "world" in p.get("text", ""):
        got_world = True
    elif p.get("type") == "turn_end":
        assert p.get("outcome") == "done", p
        assert got_world, "never saw second chunk"
        f.write(json.dumps({{"jsonrpc": "2.0", "id": 9, "method": "quit"}}) + "\n")
        f.flush()
    elif msg.get("id") == 9:
        print("reattached turn finished")
        sys.exit(0)
sys.exit(3)
"#,
            saw_snapshot.to_string_lossy()
        ),
    );
    let attach_child = home
        .runes(&["--attach", &id, "--ui", &format!("python3 {ui2}")])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_snapshot.exists() {
        assert!(Instant::now() < deadline, "ui2 never saw running snapshot");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Release the provider stream to finish the turn.
    gate.store(true, Ordering::SeqCst);
    let out2 = finish(attach_child, Duration::from_secs(10));
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        out2.status.success(),
        "{stdout2} {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(stdout2.contains("reattached turn finished"), "{stdout2}");

    // Now idle: `--stop` succeeds and preserves the non-empty log.
    let stop_ok = finish(
        home.runes(&["--stop", &id]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert!(
        stop_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&stop_ok.stdout).contains(".jsonl"),
        "{}",
        String::from_utf8_lossy(&stop_ok.stdout)
    );
}

#[test]
fn single_client_and_duplicate_engine_prevention() {
    let home = Home::new("lifecycle-single");
    let sock_file = home.0.join("sock_path");
    let release = home.0.join("release");
    let hold_ui = script(
        &home,
        "hold_ui.py",
        &format!(
            r#"
import json, os, socket, sys, time
path = os.environ["RUNES_SOCKET"]
s = socket.socket(socket.AF_UNIX)
s.connect(path)
f = s.makefile("rw")
hello = json.loads(f.readline())
assert hello["params"]["type"] == "hello"
assert json.loads(f.readline())["params"]["type"] == "snapshot"
open({:?}, "w").write(path + "\n" + hello["params"]["session_id"])
while not os.path.exists({:?}):
    time.sleep(0.02)
f.write(json.dumps({{"jsonrpc": "2.0", "id": 1, "method": "quit"}}) + "\n")
f.flush()
for line in f:
    if json.loads(line).get("id") == 1:
        sys.exit(0)
"#,
            sock_file.to_string_lossy(),
            release.to_string_lossy()
        ),
    );
    let child = home
        .runes(&["--ui", &format!("python3 {hold_ui}")])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock_file.exists() {
        assert!(Instant::now() < deadline, "hold_ui never connected");
        std::thread::sleep(Duration::from_millis(10));
    }
    let meta = std::fs::read_to_string(&sock_file).unwrap();
    let mut parts = meta.lines();
    let socket_path = parts.next().unwrap().to_string();
    let session_id = parts.next().unwrap().to_string();

    // A plain launch must not steal this terminal. With no detached session, start another.
    let ui = script(&home, "second.py", FAKE_UI);
    home.config(json!({"ui": ["python3", ui]}));
    let other = finish(home.runes(&[]).spawn().unwrap(), Duration::from_secs(8));
    let other_id = parse_detached_id(&String::from_utf8_lossy(&other.stdout));
    assert_ne!(other_id, session_id);
    assert!(home
        .runes(&["--stop", &other_id])
        .output()
        .unwrap()
        .status
        .success());

    // 1) `--attach` refuses while already attached.
    let dup_attach = finish(
        home.runes(&["--attach", &session_id, "--ui", "python3 -c pass"])
            .spawn()
            .unwrap(),
        Duration::from_secs(5),
    );
    assert_eq!(dup_attach.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&dup_attach.stderr).contains("already has a UI attached"),
        "{}",
        String::from_utf8_lossy(&dup_attach.stderr)
    );

    // 2) Direct second raw socket connection is rejected immediately.
    let mut second = StdUnixStream::connect(&socket_path).unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut buf = [0u8; 64];
    let n = second.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0, "second client must be closed without receiving hello");

    // 3) `-r <id>` refuses to start a duplicate engine.
    let dup_resume = finish(
        home.runes(&["-r", &session_id, "--ui", "python3 -c pass"])
            .spawn()
            .unwrap(),
        Duration::from_secs(5),
    );
    assert_eq!(dup_resume.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&dup_resume.stderr).contains("already running"),
        "{}",
        String::from_utf8_lossy(&dup_resume.stderr)
    );

    // Release UI and stop daemon.
    std::fs::write(&release, "go").unwrap();
    let out = finish(child, Duration::from_secs(10));
    assert!(out.status.success());

    // Still refused while detached.
    let dup_resume_detached = finish(
        home.runes(&["-r", &session_id, "--ui", "python3 -c pass"])
            .spawn()
            .unwrap(),
        Duration::from_secs(5),
    );
    assert_eq!(dup_resume_detached.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&dup_resume_detached.stderr).contains("already running"),
        "{}",
        String::from_utf8_lossy(&dup_resume_detached.stderr)
    );

    let stopped = finish(
        home.runes(&["--stop", &session_id]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert!(stopped.status.success());
}

#[test]
fn reattach_replays_pending_extension_ui_request() {
    let home = Home::new("lifecycle-ui-replay");
    let ext = script(
        &home,
        "asker.py",
        r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {
                "protocol": 1,
                "name": "asker",
                "commands": [{"name": "ask", "description": "ask a question"}],
            },
        })
    elif m == "command":
        cmd_id = msg["id"]
        send({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "ui/confirm",
            "params": {"text": "Proceed?"},
        })
        for resp_line in sys.stdin:
            resp = json.loads(resp_line)
            if resp.get("id") == 99:
                ok = resp.get("result", {}).get("ok", False)
                send({
                    "jsonrpc": "2.0",
                    "id": cmd_id,
                    "result": {"text": "confirmed" if ok else "declined"},
                })
                break
"#,
    );
    home.config(json!({
        "extensions": [{"name": "asker", "command": ["python3", ext]}]
    }));

    // UI 1 triggers `/ask`, sees `ui/confirm`, then detaches WITHOUT answering.
    let ui1 = script(
        &home,
        "ui1.py",
        r#"
import json, os, socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["RUNES_SOCKET"])
f = s.makefile("rw")
assert json.loads(f.readline())["params"]["type"] == "hello"
assert json.loads(f.readline())["params"]["type"] == "snapshot"
f.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "command", "params": {"name": "ask", "args": ""}}) + "\n")
f.flush()
for line in f:
    msg = json.loads(line)
    if msg.get("method") == "ui/confirm":
        assert msg["params"]["text"] == "Proceed?", msg
        assert msg["params"]["from"] == "asker", msg
        s.close()
        print("detached before answering")
        sys.exit(0)
sys.exit(3)
"#,
    );
    let out1 = finish(
        home.runes(&["--ui", &format!("python3 {ui1}")])
            .spawn()
            .unwrap(),
        Duration::from_secs(10),
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        out1.status.success(),
        "{stdout1} {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(stdout1.contains("detached before answering"), "{stdout1}");
    let id = parse_detached_id(&stdout1);

    // UI 2 reattaches, gets the replayed `ui/confirm`, and answers ok=true.
    let ui2 = script(
        &home,
        "ui2.py",
        r#"
import json, os, socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["RUNES_SOCKET"])
f = s.makefile("rw")
assert json.loads(f.readline())["params"]["type"] == "hello"
assert json.loads(f.readline())["params"]["type"] == "snapshot"
for line in f:
    msg = json.loads(line)
    if msg.get("method") == "ui/confirm":
        assert msg["params"]["text"] == "Proceed?", msg
        assert msg["params"]["from"] == "asker", msg
        f.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"ok": True}}) + "\n")
        f.flush()
        print("answered replayed confirm")
        # Wait briefly for extension command to finish, then quit.
        f.write(json.dumps({"jsonrpc": "2.0", "id": 50, "method": "quit"}) + "\n")
        f.flush()
    elif msg.get("id") == 50:
        sys.exit(0)
sys.exit(3)
"#,
    );
    let out2 = finish(
        home.runes(&["--attach", &id, "--ui", &format!("python3 {ui2}")])
            .spawn()
            .unwrap(),
        Duration::from_secs(10),
    );
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        out2.status.success(),
        "{stdout2} {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(stdout2.contains("answered replayed confirm"), "{stdout2}");

    // Wait briefly for the command to finish and become idle, then stop.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let stop = finish(
            home.runes(&["--stop", &id]).spawn().unwrap(),
            Duration::from_secs(5),
        );
        if stop.status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never became idle: {}",
            String::from_utf8_lossy(&stop.stderr)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn session_switch_updates_running_and_refuses_resuming_another_running_session() {
    let home = Home::new("lifecycle-switch");
    let fake_ui = format!("python3 {}", script(&home, "ui.py", FAKE_UI));

    // Engine 1 starts session A and detaches.
    let out1 = finish(
        home.runes(&["--ui", &fake_ui]).spawn().unwrap(),
        Duration::from_secs(10),
    );
    assert!(out1.status.success());
    let session_a = parse_detached_id(&String::from_utf8_lossy(&out1.stdout));

    // An explicit model starts engine 2 instead of auto-attaching to A. A legacy UI
    // without handoff support still cannot resume A, but can run an idle `/new`.
    let switch_ui = script(
        &home,
        "switch_ui.py",
        &format!(
            r#"
import json, os, socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["RUNES_SOCKET"])
f = s.makefile("rw")
hello1 = json.loads(f.readline())
assert hello1["params"]["type"] == "hello"
assert json.loads(f.readline())["params"]["type"] == "snapshot"
# Try to resume A (running in engine 1).
f.write(json.dumps({{"jsonrpc": "2.0", "id": 1, "method": "command", "params": {{"name": "resume", "args": {:?}}}}}) + "\n")
f.flush()
for line in f:
    msg = json.loads(line)
    if msg.get("id") == 1:
        assert "already running" in msg["error"]["message"], msg
        break
# Switch to a new session C.
f.write(json.dumps({{"jsonrpc": "2.0", "id": 2, "method": "command", "params": {{"name": "new", "args": ""}}}}) + "\n")
f.flush()
new_id = None
for line in f:
    msg = json.loads(line)
    if msg.get("params", {{}}).get("type") == "hello":
        new_id = msg["params"]["session_id"]
    elif msg.get("id") == 2:
        assert new_id and new_id != hello1["params"]["session_id"]
        f.write(json.dumps({{"jsonrpc": "2.0", "id": 3, "method": "quit"}}) + "\n")
        f.flush()
    elif msg.get("id") == 3:
        print("switched to", new_id)
        sys.exit(0)
sys.exit(3)
"#,
            session_a
        ),
    );
    let out2 = finish(
        home.runes(&["-m", "openai/mock", "--ui", &format!("python3 {switch_ui}")])
            .spawn()
            .unwrap(),
        Duration::from_secs(10),
    );
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        out2.status.success(),
        "{stdout2} {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let session_c = parse_detached_id(&stdout2);
    assert_ne!(session_a, session_c);

    let running = finish(
        home.runes(&["--running"]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    let running_out = String::from_utf8_lossy(&running.stdout);
    assert!(running_out.contains(&session_a), "{running_out}");
    assert!(running_out.contains(&session_c), "{running_out}");

    assert!(finish(
        home.runes(&["--stop", &session_a]).spawn().unwrap(),
        Duration::from_secs(5)
    )
    .status
    .success());
    assert!(finish(
        home.runes(&["--stop", &session_c]).spawn().unwrap(),
        Duration::from_secs(5)
    )
    .status
    .success());
}

#[test]
fn stale_sockets_and_locks_are_cleaned_up() {
    let home = Home::new("lifecycle-stale");
    let run_dir = home.0.join(".runes/run");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Create stale sockets (bind then drop listeners so connect gets ECONNREFUSED) and a stale lock.
    let stale_ctl = run_dir.join("999999.ctl");
    let stale_sock = run_dir.join("999999.sock");
    let _l1 = std::os::unix::net::UnixListener::bind(&stale_ctl).unwrap();
    let _l2 = std::os::unix::net::UnixListener::bind(&stale_sock).unwrap();
    drop(_l1);
    drop(_l2);
    let stale_lock = run_dir.join("session-stale123.lock");
    std::fs::write(&stale_lock, "").unwrap();

    let running = finish(
        home.runes(&["--running"]).spawn().unwrap(),
        Duration::from_secs(5),
    );
    assert!(running.status.success());
    assert_eq!(
        String::from_utf8_lossy(&running.stdout).trim(),
        "No running sessions."
    );
    assert!(!stale_ctl.exists(), "stale .ctl was not cleaned up");
    assert!(!stale_sock.exists(), "stale .sock was not cleaned up");
    assert!(!stale_lock.exists(), "stale .lock was not cleaned up");
}
