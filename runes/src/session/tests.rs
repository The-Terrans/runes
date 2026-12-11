use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;

use super::{find, id, Session};

/// 2026-12-10T14:32:05Z
const T: u64 = 1_796_913_125;

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// A fresh, empty temp dir for one test.
fn tmp(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("runes-session-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Write a log at `d/<folder>/<stem>.jsonl` (`folder` "" = flat) whose meta says `cwd`.
fn log(d: &Path, folder: &str, stem: &str, cwd: &str) -> PathBuf {
    let dir = d.join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{stem}.jsonl"));
    let meta = json!({"type": "meta", "model": "m", "cwd": cwd, "created": stem});
    std::fs::write(&path, format!("{meta}\n")).unwrap();
    path
}

/// A random source that returns `seq` in order, then repeats its last value.
fn fixed(seq: Vec<[u8; 3]>) -> impl FnMut() -> std::io::Result<[u8; 3]> {
    let mut i = 0;
    move || {
        let v = seq[i.min(seq.len() - 1)];
        i += 1;
        Ok(v)
    }
}

#[test]
fn id_is_utc_time_then_six_hex_chars() {
    assert_eq!(
        id::make(at(T), [0xa7, 0xf3, 0xc1]).unwrap(),
        "2026-12-10T14-32-05Z-a7f3c1"
    );
    assert_eq!(
        id::make(at(0), [0, 0, 0x0f]).unwrap(),
        "1970-01-01T00-00-00Z-00000f"
    );
    assert_eq!(
        id::make(at(1_709_251_199), [0xff; 3]).unwrap(),
        "2024-02-29T23-59-59Z-ffffff"
    );
    assert_eq!(
        id::make(at(951_868_800), [1, 2, 3]).unwrap(),
        "2000-03-01T00-00-00Z-010203"
    );

    assert!(id::is_id("2026-12-10T14-32-05Z-a7f3c1"));
    assert!(!id::is_id("1796913125"), "an old flat id");
    assert!(!id::is_id("2026-12-10T14-32-05Z-A7F3C1"), "upper-case hex");
    assert!(!id::is_id("2026-12-10T14:32:05Z-a7f3c1"), "colons");

    let a = id::make(at(T), [0xff; 3]).unwrap();
    let b = id::make(at(T + 1), [0; 3]).unwrap();
    assert!(a < b, "ids sort by time as plain strings");
}

#[test]
fn slug_flattens_the_path() {
    assert_eq!(
        id::slug(Path::new("/home/user/pria-random/rust-harness")),
        "home-user-pria-random-rust-harness"
    );
    assert_eq!(id::slug(Path::new("/")), "root");
}

#[tokio::test]
async fn two_sessions_in_the_same_second_get_their_own_files() {
    let d = tmp("same-second");
    let mut random = id::random_suffix;
    let a = Session::create_with(&d, "m", Path::new("/work/a"), at(T), &mut random)
        .await
        .unwrap();
    let b = Session::create_with(&d, "m", Path::new("/work/a"), at(T), &mut random)
        .await
        .unwrap();

    assert_ne!(a.path(), b.path());
    assert!(
        a.id.starts_with("2026-12-10T14-32-05Z-") && id::is_id(&a.id),
        "{}",
        a.id
    );
    assert_eq!(a.path(), d.join("work-a").join(format!("{}.jsonl", a.id)));
    for s in [&a, &b] {
        let raw = std::fs::read_to_string(s.path()).unwrap();
        assert_eq!(raw.lines().count(), 1, "only its own meta line: {raw}");
        assert!(raw.contains(&s.id));
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test]
async fn a_taken_suffix_is_retried_and_never_overwritten() {
    let d = tmp("collision");
    let cwd = Path::new("/work/a");
    let first = Session::create_with(&d, "m", cwd, at(T), &mut fixed(vec![[1; 3]]))
        .await
        .unwrap();
    let before = std::fs::read_to_string(first.path()).unwrap();

    let second = Session::create_with(&d, "m", cwd, at(T), &mut fixed(vec![[1; 3], [2; 3]]))
        .await
        .unwrap();
    assert_eq!(first.id, "2026-12-10T14-32-05Z-010101");
    assert_eq!(second.id, "2026-12-10T14-32-05Z-020202");
    assert_eq!(std::fs::read_to_string(first.path()).unwrap(), before);
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test]
async fn five_collisions_fail_with_a_clear_error() {
    let d = tmp("five-collisions");
    let cwd = Path::new("/work/a");
    let first = Session::create_with(&d, "m", cwd, at(T), &mut fixed(vec![[1; 3]]))
        .await
        .unwrap();
    let before = std::fs::read_to_string(first.path()).unwrap();

    let mut calls = 0;
    let mut random = || {
        calls += 1;
        Ok([1; 3])
    };
    let err = match Session::create_with(&d, "m", cwd, at(T), &mut random).await {
        Ok(_) => panic!("created a session over a taken id"),
        Err(e) => e.to_string(),
    };
    assert_eq!(calls, 5);
    assert!(err.contains("5 random ids were all taken"), "{err}");
    assert_eq!(std::fs::read_to_string(first.path()).unwrap(), before);
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test]
async fn continue_picks_the_newest_session_of_this_project() {
    let d = tmp("continue");
    let cwd = "/a-b/c";
    let slug = "a-b-c";
    log(&d, slug, "2026-12-09T10-00-00Z-aaaaaa", cwd);
    let want = log(&d, slug, "2026-12-10T09-00-00Z-bbbbbb", cwd);
    // Newer, but another project.
    log(&d, "work-b", "2026-12-10T12-00-00Z-cccccc", "/work/b");
    // Newer and in the same folder, but /a/b-c has the same slug: skipped by its meta cwd.
    log(&d, slug, "2026-12-10T11-00-00Z-dddddd", "/a/b-c");
    // Not a session log, or no meta: skipped.
    std::fs::write(
        d.join(slug).join("2026-12-10T13-00-00Z-eeeeee.jsonl"),
        "not json\n",
    )
    .unwrap();
    std::fs::write(d.join(slug).join("notes.jsonl"), "").unwrap();
    // An old flat log for the same cwd, with a bigger number: ignored.
    log(&d, "", "9999999999", cwd);

    let latest = |cwd: &'static str| find::latest_in(&d, Path::new(cwd));
    assert_eq!(latest(cwd).await.unwrap(), Some(want));
    assert_eq!(
        latest("/a/b-c").await.unwrap(),
        Some(d.join(slug).join("2026-12-10T11-00-00Z-dddddd.jsonl"))
    );
    assert_eq!(
        latest("/work/c").await.unwrap(),
        None,
        "no match: start a new session"
    );
    assert_eq!(
        latest("/a-b").await.unwrap(),
        None,
        "a parent directory is not a match"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test]
async fn continue_breaks_a_same_second_tie_by_last_write() {
    let d = tmp("continue-tie");
    let older = log(&d, "w", "2026-12-10T09-00-00Z-ffffff", "/w");
    let newer = log(&d, "w", "2026-12-10T09-00-00Z-000000", "/w");
    let touch = |p: &Path, secs: u64| {
        std::fs::File::options()
            .append(true)
            .open(p)
            .unwrap()
            .set_modified(at(secs))
            .unwrap()
    };
    touch(&older, T);
    touch(&newer, T + 60);
    assert_eq!(
        find::latest_in(&d, Path::new("/w")).await.unwrap(),
        Some(newer.clone())
    );
    touch(&older, T + 120);
    assert_eq!(
        find::latest_in(&d, Path::new("/w")).await.unwrap(),
        Some(older)
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test]
async fn resume_finds_a_session_by_any_unique_part_of_its_id() {
    let d = tmp("resume");
    let a = log(&d, "work-a", "2026-12-10T14-32-05Z-a7f3c1", "/work/a");
    log(&d, "work-b", "2026-12-10T14-40-00Z-b00000", "/work/b");
    log(&d, "work-b", "2026-12-11T08-00-00Z-c00000", "/work/b");
    let old = log(&d, "", "1700000000", "/work/a");
    let by = |part: &'static str| find::by_id_in(&d, part);

    assert_eq!(
        by("2026-12-10T14-32-05Z-a7f3c1").await.unwrap(),
        a,
        "full id"
    );
    assert_eq!(by("a7f3c1").await.unwrap(), a, "unique suffix");
    assert_eq!(by("1700000000").await.unwrap(), old, "old flat id");
    let (session, msgs) = Session::resume(&old).await.unwrap();
    assert_eq!(session.id, "1700000000");
    assert!(msgs.is_empty());

    let err = by("2026-12-10T14").await.unwrap_err().to_string();
    assert!(err.contains("matches 2 sessions"), "{err}");
    assert!(
        err.contains("2026-12-10T14-32-05Z-a7f3c1  /work/a"),
        "{err}"
    );
    assert!(
        err.contains("2026-12-10T14-40-00Z-b00000  /work/b"),
        "{err}"
    );

    let err = by("zzz").await.unwrap_err().to_string();
    assert!(err.contains("no session matches `zzz`"), "{err}");
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test]
async fn an_ambiguous_resume_lists_at_most_five() {
    let d = tmp("resume-many");
    for i in 0..7 {
        log(&d, "w", &format!("2026-12-10T14-00-0{i}Z-00000{i}"), "/w");
    }
    let err = find::by_id_in(&d, "2026").await.unwrap_err().to_string();
    assert!(err.contains("matches 7 sessions"), "{err}");
    assert_eq!(
        err.lines().filter(|l| l.ends_with("  /w")).count(),
        5,
        "{err}"
    );
    assert!(err.contains("and 2 more"), "{err}");
    let _ = std::fs::remove_dir_all(&d);
}
