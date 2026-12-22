use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use runes_protocol::ui::TitleSource;
use serde_json::json;

use crate::compact::SUMMARY_HEADER;
use crate::provider::Msg;

use super::{delete, exact, list, remove_if_empty, rename, session_cwd, Session, Summary};

/// 2026-12-10T14:32:05Z
const T: u64 = 1_796_913_125;

fn tmp(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("runes-store-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn write_log(
    d: &Path,
    folder: &str,
    stem: &str,
    lines: &[serde_json::Value],
    mtime_secs: u64,
) -> PathBuf {
    let dir = d.join(folder);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{stem}.jsonl"));
    let body: String = lines.iter().map(|v| format!("{v}\n")).collect();
    fs::write(&path, body).unwrap();
    fs::File::options()
        .append(true)
        .open(&path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(mtime_secs))
        .unwrap();
    path
}

#[test]
fn list_returns_empty_for_missing_dir() {
    let d = std::env::temp_dir().join(format!("runes-store-missing-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    assert_eq!(list(&d).unwrap(), Vec::<Summary>::new());
}

#[test]
fn list_orders_newest_first_and_resolves_titles() {
    let d = tmp("list-order");
    let id_renamed = "2026-12-10T10-00-00Z-aaaaaa";
    let id_prompt = "2026-12-10T11-00-00Z-bbbbbb";
    let id_untitled = "2026-12-10T12-00-00Z-cccccc";
    let id_legacy = "1700000000";

    write_log(
        &d,
        "work-a",
        id_renamed,
        &[
            json!({"type": "meta", "model": "m", "cwd": "/work/a", "created": id_renamed}),
            json!({"type": "message", "message": {"role": "user", "content": "initial prompt"}}),
            json!({"type": "title", "title": "First name", "ts": 1}),
            json!({"type": "clear"}),
            json!({"type": "title", "title": "  Final\n  Name  ", "ts": 2}),
        ],
        T + 300,
    );

    let long_prompt = "  Fix   the\nparser when handling very long UTF-8 inputs like café and 日本語 beyond sixty chars  ";
    write_log(
        &d,
        "work-b",
        id_prompt,
        &[
            json!({"type": "meta", "model": "m", "cwd": "/work/b", "created": id_prompt}),
            json!({"type": "message", "message": {"role": "user", "content": format!("{SUMMARY_HEADER}\n\nsummary")}}),
            json!({"type": "message", "message": {"role": "user", "content": long_prompt}}),
            json!({"type": "message", "message": {"role": "user", "content": "second prompt"}}),
        ],
        T + 200,
    );

    write_log(
        &d,
        "work-c",
        id_untitled,
        &[
            json!({"type": "meta", "model": "m", "cwd": "/work/c", "created": id_untitled}),
            json!({"type": "message", "message": {"role": "assistant", "content": "hello"}}),
        ],
        T + 100,
    );

    write_log(
        &d,
        "",
        id_legacy,
        &[
            json!({"type": "meta", "model": "m", "cwd": "/old", "created": id_legacy}),
            json!({"type": "message", "message": {"role": "user", "content": "legacy question"}}),
        ],
        T + 50,
    );

    // Non-jsonl files are ignored.
    fs::write(d.join("work-a").join("notes.txt"), "ignore me").unwrap();

    let items = list(&d).unwrap();
    let ids: Vec<&str> = items.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [id_renamed, id_prompt, id_untitled, id_legacy]);

    assert_eq!(items[0].cwd, "/work/a");
    assert_eq!(items[0].title, "Final Name");
    assert_eq!(items[0].title_source, TitleSource::Named);
    assert_eq!(items[0].updated, (T + 300) * 1000);

    assert_eq!(items[1].cwd, "/work/b");
    assert_eq!(items[1].title_source, TitleSource::Prompt);
    assert!(items[1].title.ends_with('…'), "{}", items[1].title);
    assert!(items[1].title.chars().count() <= 60, "{}", items[1].title);
    assert!(
        items[1]
            .title
            .starts_with("Fix the parser when handling very long UTF-8 inputs"),
        "{}",
        items[1].title
    );

    assert_eq!(items[2].title, "No prompt yet");
    assert_eq!(items[2].title_source, TitleSource::Empty);
    assert_eq!(items[3].title, "legacy question");
    assert_eq!(items[3].cwd, "/old");

    // Verify Summary implements serde::Serialize with the expected fields.
    let v = serde_json::to_value(&items[0]).unwrap();
    assert_eq!(v["id"], id_renamed);
    assert_eq!(v["cwd"], "/work/a");
    assert_eq!(v["title"], "Final Name");
    assert_eq!(v["title_source"], "named");
    assert_eq!(v["updated"], (T + 300) * 1000);

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn list_handles_malformed_logs_and_invalid_utf8_gracefully() {
    let d = tmp("malformed");
    let dir = d.join("work-a");
    fs::create_dir_all(&dir).unwrap();

    // Partially corrupted log: valid meta + garbage line + valid user prompt + truncated JSON.
    let partial = dir.join("2026-12-10T10-00-00Z-111111.jsonl");
    let mut raw = Vec::new();
    raw.extend_from_slice(
        br#"{"type":"meta","model":"m","cwd":"/work/a","created":"2026-12-10T10-00-00Z-111111"}"#,
    );
    raw.push(b'\n');
    raw.extend_from_slice(&[0xff, 0xfe, b'b', b'a', b'd', b'\n']);
    raw.extend_from_slice(
        br#"{"type":"message","message":{"role":"user","content":"still works"}}"#,
    );
    raw.push(b'\n');
    raw.extend_from_slice(br#"{"type":"title","title":"truncated"#);
    fs::write(&partial, raw).unwrap();

    // Completely corrupted log.
    let broken = dir.join("2026-12-10T09-00-00Z-222222.jsonl");
    fs::write(&broken, b"not json at all\n\xff\xfe\n").unwrap();

    let items = list(&d).unwrap();
    assert_eq!(items.len(), 2);

    let p = items
        .iter()
        .find(|s| s.id == "2026-12-10T10-00-00Z-111111")
        .unwrap();
    assert_eq!(p.cwd, "/work/a");
    assert_eq!(p.title, "still works");

    let b = items
        .iter()
        .find(|s| s.id == "2026-12-10T09-00-00Z-222222")
        .unwrap();
    assert_eq!(b.cwd, "");
    assert_eq!(b.title, "No prompt yet");
    assert_eq!(b.title_source, TitleSource::Empty);

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn title_uses_first_prompt_without_extension_context_even_after_clear() {
    let d = tmp("first-prompt");
    let text = "<extension name=\"notes\">context</extension>\n\nCheck the parser";
    write_log(
        &d,
        "work",
        "abc",
        &[
            json!({"type": "meta", "cwd": "/work"}),
            json!({"type": "message", "message": Msg::user(text)}),
            json!({"type": "clear"}),
            json!({"type": "message", "message": Msg::user("Next topic")}),
        ],
        T,
    );
    let row = list(&d).unwrap().pop().unwrap();
    assert_eq!(row.title, "Check the parser");
    assert_eq!(row.title_source, TitleSource::Prompt);
    rename(&d, "abc", "Check the parser").unwrap();
    assert_eq!(list(&d).unwrap()[0].title_source, TitleSource::Named);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn exact_matches_exact_id_only_and_rejects_unsafe_ids() {
    let d = tmp("exact");
    let id = "2026-12-10T14-32-05Z-a7f3c1";
    let path = write_log(
        &d,
        "work-a",
        id,
        &[json!({"type": "meta", "model": "m", "cwd": "/work/a", "created": id})],
        T,
    );

    assert_eq!(exact(&d, id).unwrap(), path);

    // Partial suffix must NOT match.
    assert!(exact(&d, "a7f3c1").is_err());
    // Missing id must fail.
    assert!(exact(&d, "2026-12-10T14-32-05Z-000000").is_err());

    // Traversal and unsafe ids must be rejected.
    for bad in [
        "",
        ".",
        "..",
        "../outside",
        "work-a/2026-12-10T14-32-05Z-a7f3c1",
        "a\\b",
        "2026-12-10T14-32-05Z-a7f3c1.jsonl",
        "bad id",
        "bad\0id",
    ] {
        assert!(exact(&d, bad).is_err(), "expected error for `{bad:?}`");
    }

    // Duplicate exact id across two project folders must fail.
    write_log(
        &d,
        "work-b",
        id,
        &[json!({"type": "meta", "model": "m", "cwd": "/work/b", "created": id})],
        T,
    );
    assert!(exact(&d, id).is_err());

    let _ = fs::remove_dir_all(&d);
}

#[tokio::test]
async fn rename_appends_safely_to_active_session_and_preserves_replay() {
    let d = tmp("rename-active");
    let mut active = Session::create_in(&d, "openai/gpt-4o", Path::new("/work/a"))
        .await
        .unwrap();
    let id = active.id.clone();
    active.append(&Msg::user("first prompt")).await.unwrap();

    // Rename while the session file is actively open.
    rename(&d, &id, "  Release 0.7 prep  ").unwrap();
    active
        .append(&Msg::assistant("on it".into(), Vec::new()))
        .await
        .unwrap();

    let items = list(&d).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, id);
    assert_eq!(items[0].title, "Release 0.7 prep");
    assert_eq!(session_cwd(active.path()).await.as_deref(), Some("/work/a"));

    // Resuming replays both messages intact despite the interleaved title event.
    let (_resumed, msgs) = Session::resume(active.path()).await.unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].content.as_deref(), Some("first prompt"));
    assert_eq!(msgs[1].content.as_deref(), Some("on it"));

    // Empty/whitespace name and partial/unsafe ids are rejected.
    assert!(rename(&d, &id, "   \n\t ").is_err());
    assert!(rename(&d, &id[..10], "nope").is_err());
    assert!(rename(&d, "../escape", "nope").is_err());

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn delete_removes_exact_id_only_and_protects_outside_paths() {
    let d = tmp("delete");
    let id_a = "2026-12-10T14-32-05Z-a7f3c1";
    let id_b = "1700000000";
    let path_a = write_log(
        &d,
        "work-a",
        id_a,
        &[json!({"type": "meta", "model": "m", "cwd": "/work/a", "created": id_a})],
        T,
    );
    let path_b = write_log(
        &d,
        "",
        id_b,
        &[json!({"type": "meta", "model": "m", "cwd": "/work/b", "created": id_b})],
        T,
    );

    // Partial id does not delete.
    assert!(delete(&d, "a7f3c1").is_err());
    assert!(path_a.exists());

    // Traversal id does not delete.
    assert!(delete(&d, "../outside").is_err());

    // Exact delete removes only the targeted session.
    delete(&d, id_a).unwrap();
    assert!(!path_a.exists());
    assert!(path_b.exists());

    // Deleting again fails.
    assert!(delete(&d, id_a).is_err());

    // Flat legacy session can be deleted by exact id.
    delete(&d, id_b).unwrap();
    assert!(!path_b.exists());

    let _ = fs::remove_dir_all(&d);
}

#[cfg(unix)]
#[test]
fn symlinks_are_ignored_by_list_exact_and_delete() {
    use std::os::unix::fs::symlink;

    let d = tmp("symlinks");
    let outside = tmp("symlinks-outside");
    let target = outside.join("secret.jsonl");
    fs::write(
        &target,
        r#"{"type":"meta","model":"m","cwd":"/secret","created":"secret"}"#,
    )
    .unwrap();

    symlink(&target, d.join("2026-12-10T14-32-05Z-deadbe.jsonl")).unwrap();
    symlink(&outside, d.join("linked-dir")).unwrap();

    assert!(list(&d).unwrap().is_empty());
    assert!(exact(&d, "2026-12-10T14-32-05Z-deadbe").is_err());
    assert!(exact(&d, "secret").is_err());
    assert!(delete(&d, "2026-12-10T14-32-05Z-deadbe").is_err());
    assert!(delete(&d, "secret").is_err());
    assert!(target.exists(), "outside target must remain untouched");

    let _ = fs::remove_dir_all(&d);
    let _ = fs::remove_dir_all(&outside);
}

#[tokio::test]
async fn cleanup_keeps_names_history_and_unrecognized_logs() {
    let d = tmp("cleanup");
    let cwd = Path::new("/work/a");
    let mut empty = Session::create_in(&d, "", cwd).await.unwrap();
    empty.append_model("openai/mock").await.unwrap();
    empty
        .append_thinking(crate::provider::ThinkingLevel::High)
        .await
        .unwrap();
    let path = empty.path().to_owned();
    assert!(!remove_if_empty(&path).unwrap(), "open session");
    drop(empty);
    assert!(remove_if_empty(&path).unwrap());
    assert!(!path.exists());

    let named = Session::create_in(&d, "", cwd).await.unwrap();
    rename(&d, &named.id, "Later").unwrap();
    let path = named.path().to_owned();
    drop(named);
    assert!(!remove_if_empty(&path).unwrap());

    let mut used = Session::create_in(&d, "", cwd).await.unwrap();
    used.append(&Msg::user("Keep this")).await.unwrap();
    used.append_clear().await.unwrap();
    let path = used.path().to_owned();
    drop(used);
    assert!(!remove_if_empty(&path).unwrap());
    assert!(fs::read_to_string(path).unwrap().contains("Keep this"));

    let meta = json!({"type":"meta", "created":"uncertain"});
    let path = write_log(
        &d,
        "project",
        "uncertain",
        &[meta.clone(), json!({"type":"future"})],
        T,
    );
    assert!(!remove_if_empty(&path).unwrap());
    fs::write(&path, format!("{meta}\n{{bad")).unwrap();
    assert!(remove_if_empty(&path).is_err());
    assert!(path.exists());
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn delete_rejects_open_session_until_all_handles_drop() {
    let d = tmp("delete-locked");
    let s1 = Session::create_in(&d, "openai/gpt-4o", Path::new("/work/a"))
        .await
        .unwrap();
    let id = s1.id.clone();
    let path = s1.path().to_path_buf();

    // Multiple concurrent resumes/handles on the same session succeed (shared lock).
    let (s2, _) = Session::resume(&path).await.unwrap();

    // Deleting while open fails with a clear error and leaves the file intact.
    let err = delete(&d, &id).unwrap_err().to_string();
    assert!(err.contains("currently open"), "{err}");
    assert!(path.exists());

    // Dropping one handle is not enough while another handle still holds the shared lock.
    drop(s1);
    assert!(delete(&d, &id).is_err());
    assert!(path.exists());

    // Once all handles are dropped, delete succeeds.
    drop(s2);
    delete(&d, &id).unwrap();
    assert!(!path.exists());

    let _ = fs::remove_dir_all(&d);
}
