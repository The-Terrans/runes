//! Plain launches and UI handoffs share the same live session registry.
use super::*;

fn launch(home: &Home, args: &[&str]) -> String {
    let out = finish(home.runes(args).spawn().unwrap(), Duration::from_secs(12));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    parse_detached_id(&stdout)
}

#[test]
fn plain_launch_prefers_last_detach_over_creation_time_and_scopes_to_canonical_project() {
    let home = Home::new("project-reuse");
    let ui = script(&home, "ui.py", FAKE_UI);
    home.config(json!({"ui": ["python3", ui]}));
    let first = launch(&home, &[]);
    let second = launch(&home, &["-m", "openai/mock"]);
    assert_ne!(first, second);
    assert_eq!(launch(&home, &[]), second);
    assert_eq!(launch(&home, &["--attach", &first]), first);
    let alias = home.0.join("alias");
    std::os::unix::fs::symlink(home.0.join("work"), &alias).unwrap();
    assert_eq!(launch(&home, &["-C", alias.to_str().unwrap()]), first);
    let other = launch(&home, &["-C", ".."]);
    assert_ne!(other, first);
    assert_ne!(other, second);
    assert_eq!(launch(&home, &[]), first);
    for id in [first, second, other] {
        assert!(home
            .runes(&["--stop", &id])
            .output()
            .unwrap()
            .status
            .success());
    }
}

#[test]
fn new_leaves_streaming_engine_running_and_sessions_switches_back_to_it() {
    let home = Home::new("project-handoff");
    let (url, gate) = gated_sse_server("working", "done");
    let ui = script(
        &home,
        "switch.py",
        r#"
import json, os, pathlib, socket
old = pathlib.Path('original')
def connect(path):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(5)
    s.connect(path)
    f = s.makefile('rb')
    h = json.loads(f.readline())['params']
    assert h['type'] == 'hello', h
    snap = json.loads(f.readline())['params']
    assert snap['type'] == 'snapshot', snap
    return s, f, h['session_id'], snap['running']
def until(check):
    for line in f:
        m = json.loads(line)
        if check(m): return m
    raise AssertionError('engine disconnected')
def call(i, method, **params):
    s.sendall((json.dumps(dict(jsonrpc='2.0',id=i,method=method,params=params))+'\n').encode())
    r = until(lambda m: m.get('id') == i and 'method' not in m)
    assert 'result' in r, r
    return r['result']
s, f, current, running = connect(os.environ['RUNES_SOCKET'])
if not old.exists():
    old.write_text(current)
    call(1, 'prompt', text='keep working')
    until(lambda m: m.get('params',{}).get('type') == 'text')
    target = call(2, 'command', name='new', args='', handoff=True)['handoff']
else:
    assert current == pathlib.Path('fresh').read_text(), current
    rows = call(1, 'sessions/list')
    by_id = {r['id']: r for r in rows}
    old_row = by_id[old.read_text()]
    assert old_row.get('running') is True and old_row.get('busy') is True and not old_row.get('attached'), old_row
    cur_row = by_id[current]
    assert cur_row.get('running') is True and cur_row.get('attached') is True and not cur_row.get('busy'), cur_row
    target = call(2, 'command', name='resume', args=old.read_text(), handoff=True)['handoff']
next_s, next_f, sid, running = connect(target['socket'])
assert sid == target['session_id'] and sid != current
f.close(); s.close()
s, f = next_s, next_f
socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM).sendto(target['socket'].encode(), os.environ['RUNES_LAUNCHER'])
if sid == old.read_text():
    assert running and running['text'] == 'working', running
    call(3, 'cancel')
    until(lambda m: m.get('params',{}).get('type') == 'turn_end')
    pathlib.Path('returned').touch()
else:
    assert running is None
    pathlib.Path('fresh').write_text(sid)
call(4, 'quit')
"#,
    );
    home.config(json!({"ui": ["python3", ui], "providers": {"openai": {"base_url": url}}}));
    let fresh = launch(&home, &["-m", "openai/mock"]);
    let work = home.0.join("work");
    assert_eq!(fresh, std::fs::read_to_string(work.join("fresh")).unwrap());
    let original = launch(&home, &[]);
    gate.store(true, Ordering::SeqCst);
    assert!(work.join("returned").exists());
    assert_eq!(
        original,
        std::fs::read_to_string(work.join("original")).unwrap()
    );
    for id in [original, fresh] {
        assert!(home
            .runes(&["--stop", &id])
            .output()
            .unwrap()
            .status
            .success());
    }
}

#[test]
fn sessions_list_reports_idle_detached_and_stopped_sessions() {
    let home = Home::new("project-list-status");
    let ui = script(&home, "ui.py", FAKE_UI);
    home.config(json!({"ui": ["python3", ui]}));
    let stopped = "stopped-1";
    let sessions_dir = home.0.join(".runes/sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::write(
        sessions_dir.join(format!("{stopped}.jsonl")),
        format!(
            "{}\n{}\n",
            json!({"type": "meta", "created": stopped, "cwd": home.0.join("work")}),
            json!({"type": "title", "title": "Stopped"})
        ),
    )
    .unwrap();
    let idle = launch(&home, &["-m", "openai/mock"]);
    let check_ui = script(
        &home,
        "list.py",
        &format!(
            r#"
import json, os, socket
s = socket.socket(socket.AF_UNIX)
s.settimeout(5)
s.connect(os.environ['RUNES_SOCKET'])
f = s.makefile('rb')
hello = json.loads(f.readline())['params']
cur = hello['session_id']
json.loads(f.readline())
s.sendall((json.dumps(dict(jsonrpc='2.0', id=1, method='sessions/list', params={{}})) + '\n').encode())
for line in f:
    m = json.loads(line)
    if m.get('id') == 1:
        rows = {{r['id']: r for r in m['result']}}
        break
assert rows[cur].get('running') is True and rows[cur].get('attached') is True and not rows[cur].get('busy'), rows[cur]
assert rows['{idle}'].get('running') is True and not rows['{idle}'].get('busy') and not rows['{idle}'].get('attached'), rows['{idle}']
assert not rows['{stopped}'].get('running') and not rows['{stopped}'].get('busy') and not rows['{stopped}'].get('attached'), rows['{stopped}']
s.sendall((json.dumps(dict(jsonrpc='2.0', id=2, method='quit', params={{}})) + '\n').encode())
"#
        ),
    );
    home.config(json!({"ui": ["python3", check_ui]}));
    let current = launch(&home, &["-m", "openai/mock"]);
    for id in [idle, current] {
        assert!(home
            .runes(&["--stop", &id])
            .output()
            .unwrap()
            .status
            .success());
    }
}
