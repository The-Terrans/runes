//! Queues and writers, bad output, and shutdown.

use super::*;

/// Subscribes to every streamed word, then never reads stdin again.
const STOPS_READING: &str = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["text"])
        time.sleep(60)
"#;

#[tokio::test]
async fn a_slow_reader_does_not_stall_the_engine() {
    // ~600 KB of reply: far more than a pipe holds.
    let chunk = "x".repeat(1000);
    let frames = (0..600).map(|_| text(&chunk)).collect();
    let (url, _) = fake_provider(vec![frames]).await;
    let mut r = rig(&url, "slow-reader", vec![fake("sleepy", STOPS_READING)]).await;

    let started = Instant::now();
    r.agent.prompt("go", never_cancel()).await;
    let elapsed = started.elapsed();

    let events = drain(&mut r.rx);
    assert_eq!(outcome(&events), Outcome::Done);
    assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    assert!(errors(&events).is_empty(), "still under 10 MB: {events:?}");
    r.finish().await;
}

#[tokio::test]
async fn a_queue_past_10_mb_disables_the_extension() {
    let chunk = "y".repeat(1024 * 1024);
    let frames = (0..11).map(|_| text(&chunk)).collect();
    let (url, _) = fake_provider(vec![frames]).await;
    let mut r = rig(&url, "overflow", vec![fake("sleepy", STOPS_READING)]).await;

    r.agent.prompt("go", never_cancel()).await;
    let events = drain(&mut r.rx);
    assert_eq!(outcome(&events), Outcome::Done);
    let errs = errors(&events);
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert!(
        errs[0].contains("sleepy") && errs[0].contains("10 MB"),
        "{errs:?}"
    );
    r.finish().await;
}

#[tokio::test]
async fn bad_json_is_logged_then_disables_after_ten_lines() {
    let (url, _) = fake_provider(vec![]).await;
    let body = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m)
        send({"id": 999, "result": {}})  # nobody asked
        for i in range(10):
            sys.stdout.write("not json %d\n" % i)
        sys.stdout.flush()
"#;
    let mut r = rig(&url, "bad-json", vec![fake("noisy", body)]).await;

    let dir = r.dir.clone();
    let log = dir.join(".runes/logs/noisy.log");
    eventually("disabled", || {
        std::fs::read_to_string(&log).is_ok_and(|l| l.contains("disabled"))
    })
    .await;
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.contains("reply with unknown id 999"), "{log}");
    assert!(
        log.contains("invalid JSON on stdout, ignored: not json 0"),
        "{log}"
    );
    assert!(
        log.contains("disabled: 10 invalid lines on stdout"),
        "{log}"
    );
    assert!(errors(&drain(&mut r.rx))
        .iter()
        .any(|e| e.contains("noisy")));
    r.finish().await;
}

#[tokio::test]
async fn stderr_goes_to_the_log_file() {
    let (url, _) = fake_provider(vec![]).await;
    let body = r#"
sys.stderr.write("hello from stderr\n")
sys.stderr.flush()
for m in messages():
    if m.get("method") == "initialize":
        init(m)
"#;
    let r = rig(&url, "stderr", vec![fake("talky", body)]).await;
    let log = r.dir.join(".runes/logs/talky.log");
    eventually("stderr in log", || {
        std::fs::read_to_string(&log).is_ok_and(|l| l.contains("hello from stderr"))
    })
    .await;
    r.finish().await;
}

#[tokio::test]
async fn shutdown_sends_session_end_then_shutdown_and_kills_after_1s() {
    let (url, _) = fake_provider(vec![]).await;
    let body = r#"
with open(os.environ["EXT_LOG"] + ".pid", "w") as f:
    f.write(str(os.getpid()))
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["session_end"])
    elif m.get("method") == "shutdown":
        time.sleep(30)  # ignores it
"#;
    let r = rig(&url, "shutdown", vec![fake("stubborn", body)]).await;
    let pid: i32 =
        std::fs::read_to_string(super::log_path(&r.dir, "stubborn").with_extension("jsonl.pid"))
            .unwrap()
            .parse()
            .unwrap();

    let started = Instant::now();
    r.host.shutdown().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(3),
        "took {elapsed:?}"
    );
    let methods: Vec<_> = received(&r.dir, "stubborn")
        .iter()
        .map(|m| {
            m["params"]["event"]
                .as_str()
                .or(m["method"].as_str())
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(methods, ["initialize", "session_end", "shutdown"]);
    // SAFETY: signal 0 only checks whether the process exists.
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "process {pid} still alive"
    );
    r.finish().await;
}

#[tokio::test]
async fn shutdown_is_quick_when_the_extension_exits() {
    let (url, _) = fake_provider(vec![]).await;
    let body = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m)
    elif m.get("method") == "shutdown":
        break
"#;
    let r = rig(&url, "shutdown-quick", vec![fake("polite", body)]).await;
    let started = Instant::now();
    r.host.shutdown().await;
    assert!(started.elapsed() < Duration::from_millis(500));
    r.finish().await;
}
