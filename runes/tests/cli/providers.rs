//! Exercise auth and routing through the actual CLI, with an offline provider.

use super::*;

const PROVIDER: &str = r#"
import json, os, sys

def send(**msg):
    print(json.dumps(dict(jsonrpc='2.0', **msg)), flush=True)

for line in sys.stdin:
    msg = json.loads(line)
    method, i = msg['method'], msg.get('id')
    p = msg.get('params', {})
    if method == 'initialize':
        if p.get('mode') == 'auth':
            assert 'session_id' not in p and 'model' not in p
            progress = p.get('login_progress', False)
        reg = dict(name='mock', models=[dict(id='a/b', context_tokens=128000)])
        if not os.getenv('NO_AUTH'):
            reg['auth'] = 'browser'
        send(id=i, result=dict(protocol=1, providers=[reg]))
    elif method == 'provider/login':
        assert p == {'provider': 'mock'}
        print('private diagnostic', file=sys.stderr)
        url = os.getenv('URL', 'https://example.org/authorize?state=private')
        send(method='provider/login_url', params=dict(id=i+100, url='https://wrong.example'))
        send(method='provider/login_url', params=dict(id=i, url=url))
        if os.getenv('LOGIN_STAGES'):
            assert progress is True
            send(method='provider/login_progress', params=dict(id=i+1, stage='saving_credentials'))
            for stage in ['callback_validated', 'exchanging_code_for_key', 'private\x1b[2J',
                          'fetching_models', 'fetching_models', 'filtering_models', 'saving_credentials']:
                send(method='provider/login_progress', params=dict(id=i, stage=stage, message='secret'))
        if os.getenv('DENIED'):
            send(id=i, error=dict(code=-32000, message='private error'))
        else:
            send(id=i, result=dict(model_ids=['fresh']) if os.getenv('CATALOG') else {})
    elif method == 'provider/logout':
        assert not progress
        if p.get('revoke'):
            send(id=i, result=dict(revoked=not os.getenv('OFFLINE')))
        else:
            assert p == {'provider': 'mock'}
            send(id=i, result={})
    elif method == 'provider/stream':
        assert p['model'] == 'a/b' and p['provider'] == 'mock'
        assert 'private-key' not in line and p['tools']
        for word in ['a', 'b', 'c']:
            send(method='provider/text', params=dict(id=i, text=word))
        send(id=i, result=dict(calls=[]))
    elif method == 'shutdown':
        break
"#;

fn setup(test: &str) -> Home {
    let home = Home::new(test);
    let provider = script(&home, "provider.py", PROVIDER);
    home.config(json!({"extensions": [
        {"name":"unrelated", "command":["touch", "started"]},
        {"name":"mock", "command":["python3", provider]},
        {"name":"off", "command":["touch", "started"], "enabled":false}
    ]}));
    home
}

fn run(cmd: &mut Command) -> Output {
    finish(cmd.spawn().unwrap(), Duration::from_secs(8))
}

#[test]
fn browser_login_and_logout_start_only_the_named_child_without_a_ui() {
    let home = setup("ext-auth");
    let out = run(&mut home.runes(&["login", "mock"]));
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("https://example.org/authorize") && stdout.contains("mock/a/b"));
    assert!(!stdout.contains("wrong.example"));
    for _ in 0..2 {
        assert!(run(&mut home.runes(&["logout", "mock"])).status.success());
    }
    assert_eq!(home.sessions(), 0);
    assert!(!home.0.join("work/started").exists());
    assert!(!home.0.join(".runes/logs").exists());
}

#[test]
fn login_shows_only_known_stages_in_order_and_waits_for_success() {
    let home = setup("ext-progress");
    for failed in [false, true] {
        let mut cmd = home.runes(&["login", "mock"]);
        cmd.env("LOGIN_STAGES", "yes");
        if failed {
            cmd.env("DENIED", "yes");
        }
        let out = run(&mut cmd);
        assert_eq!(out.status.success(), !failed);
        let stdout = String::from_utf8(out.stdout).unwrap();
        let mut expected = vec![
            "Authorization callback validated.",
            "Exchanging authorization code for an API key…",
            "Fetching available models…",
            "Filtering unsupported models…",
            "Saving credentials and models…",
        ];
        if !failed {
            expected.extend(["Signed in to mock.", "mock/a/b"]);
        }
        assert_eq!(stdout.lines().skip(2).collect::<Vec<_>>(), expected);
        assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
    }
    assert!(!home.0.join(".runes/logs").exists());
}

#[test]
fn post_login_models_and_optional_revocation_are_explicit() {
    let home = setup("ext-revoke");
    let out = run(home.runes(&["login", "mock"]).env("CATALOG", "yes"));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("mock/fresh") && !stdout.contains("mock/a/b"));
    let args = &["logout", "mock", "--revoke"];
    let out = run(&mut home.runes(args));
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("revoked"));
    let out = run(home.runes(args).env("OFFLINE", "yes"));
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not confirmed"));
    assert!(!run(&mut home.runes(&["login", "mock", "--revoke"]))
        .status
        .success());
}

#[test]
fn auth_errors_do_not_echo_credentials_or_unsafe_links() {
    let home = setup("ext-denied");
    for (key, value) in [
        ("URL", "http://example.org"),
        ("URL", "https://example.org/\x1b[2J"),
        ("DENIED", "yes"),
        ("NO_AUTH", "yes"),
    ] {
        let out = run(home.runes(&["login", "mock"]).env(key, value));
        assert!(!out.status.success(), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private"));
        if key == "URL" {
            assert!(out.stdout.is_empty());
        }
    }
    for args in [
        &["login"][..],
        &["logout", "missing"],
        &["login", "off"],
        &["login", "mock", "--rpc"],
    ] {
        assert!(!run(&mut home.runes(args)).status.success());
    }
    assert_eq!(home.sessions(), 0);
    assert!(!home.0.join("work/started").exists());
}

#[test]
fn a_configured_api_cannot_shadow_the_selected_extension() {
    let home = Home::new("ext-clash");
    home.config(json!({
        "extensions":[{"name":"mock", "command":["touch", "started"]}],
        "providers":{"mock":{"kind":"openai", "base_url":"http://127.0.0.1:9"}}
    }));
    for args in [&["--rpc", "-m", "mock/a"][..], &["login", "mock"]] {
        assert!(!run(&mut home.runes(args)).status.success());
    }
    assert!(!home.0.join("work/started").exists());
    assert_eq!(home.sessions(), 0);
}

#[test]
fn cold_start_and_resume_route_to_live_registration_not_an_api_key() {
    let home = Home::new("ext-catalog");
    let path = script(&home, "provider.py", PROVIDER);
    home.config(json!({"extensions":[{"name":"mock", "command":["python3", path]}]}));
    let cache = home.0.join(".runes/cache/models.json");
    for args in [&["--rpc", "-m", "mock/a/b"][..], &["--rpc", "--continue"]] {
        let mut child = home
            .runes(args)
            .env("OPENAI_API_KEY", "private-key")
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"prompt","params":{"text":"hello"}})
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        let mut text = String::new();
        loop {
            let msg = rx.recv_timeout(Duration::from_secs(8)).unwrap();
            let p = &msg["params"];
            match p["type"].as_str() {
                Some("error") => panic!("{p}"),
                Some("text") => text.push_str(p["text"].as_str().unwrap()),
                Some("turn_end") => break,
                _ => {}
            }
        }
        assert_eq!(text, "abc");
        writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":2,"method":"quit"})).unwrap();
        assert!(finish(child, Duration::from_secs(5)).status.success());
        let saved: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        assert_eq!(saved["mock/a/b"]["source"], "extension:mock");
        assert_eq!(saved["mock/a/b"]["context_tokens"], 128000);
    }
    home.config(json!({}));
    let out = run(&mut home.runes(&["--rpc", "--continue"]));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown provider"));
}
