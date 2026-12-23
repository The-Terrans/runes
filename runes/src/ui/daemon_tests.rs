use std::os::unix::fs::MetadataExt;

use super::*;
use crate::agent::tests::tmp;

fn dev_ino(path: &Path) -> (u64, u64) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    (meta.dev(), meta.ino())
}

#[test]
fn stale_opener_rejected_when_competitor_locks_replacement() {
    let dir = tmp("daemon-lock-stale-rejected");
    let run_dir = dir.join("run");
    let session_id = "sess-race-1";

    let mut owner1 = Some(SessionLock::acquire(&run_dir, session_id).unwrap());
    let mut competitor: Option<SessionLock> = None;

    let res = SessionLock::acquire_with_hook(&run_dir, session_id, |attempt| {
        if attempt == 0 {
            // Previous owner drops and unlinks the old inode, then competitor locks replacement.
            drop(owner1.take());
            competitor = Some(SessionLock::acquire(&run_dir, session_id).unwrap());
        }
    });

    assert!(
        res.is_err(),
        "stale opener must not acquire lock while competitor holds replacement"
    );
    let err = res.err().unwrap();
    assert!(
        err.contains("already running"),
        "expected already-running error, got: {err}"
    );
    let lock_file = lock_path(&run_dir, session_id);
    assert!(lock_file.exists(), "competitor lock file must remain");
    let comp = competitor.as_ref().unwrap();
    let comp_meta = comp.file.metadata().unwrap();
    assert_eq!(dev_ino(&lock_file), (comp_meta.dev(), comp_meta.ino()));

    drop(competitor);
    assert!(
        !lock_file.exists(),
        "dropping competitor should clean up its own lock file"
    );
}

#[test]
fn stale_opener_retries_after_unlink_and_locks_live_inode() {
    let dir = tmp("daemon-lock-stale-retry");
    let run_dir = dir.join("run");
    let session_id = "sess-race-2";
    ensure_run_dir(&run_dir).unwrap();
    let lock_file = lock_path(&run_dir, session_id);
    std::fs::write(&lock_file, "").unwrap();
    let _stale_ref = std::fs::File::open(&lock_file).unwrap();
    let stale_id = dev_ino(&lock_file);

    let mut attempts = 0usize;
    let acquired = SessionLock::acquire_with_hook(&run_dir, session_id, |attempt| {
        attempts += 1;
        if attempt == 0 {
            // Simulate stale cleanup unlinking the pre-existing inode before opener locks it.
            cleanup_stale_lock_with_hook(&lock_file, || {});
            assert!(!lock_file.exists());
        }
    })
    .expect("opener should retry after ENOENT and acquire fresh inode");

    assert!(
        attempts >= 2,
        "expected retry after stale inode was unlinked"
    );
    assert!(lock_file.exists(), "live lock file must exist at path");
    let live_meta = acquired.file.metadata().unwrap();
    let path_id = dev_ino(&lock_file);
    assert_eq!(live_meta.nlink(), 1);
    assert_eq!(path_id, (live_meta.dev(), live_meta.ino()));
    assert_ne!(
        path_id, stale_id,
        "should lock newly created inode, not unlinked one"
    );

    // A competitor must now be rejected.
    assert!(
        SessionLock::acquire(&run_dir, session_id).is_err(),
        "competitor must not acquire lock while retried owner holds it"
    );

    drop(acquired);
    assert!(
        std::fs::read_dir(&run_dir).unwrap().next().is_none(),
        "run dir should be empty after lock drop"
    );
}

#[test]
fn old_owner_drop_does_not_unlink_replacement_lock() {
    let dir = tmp("daemon-lock-drop-no-unlink-replacement");
    let run_dir = dir.join("run");
    let session_id = "sess-race-3";
    let lock_file = lock_path(&run_dir, session_id);

    let owner1 = SessionLock::acquire(&run_dir, session_id).unwrap();
    // Externally unlink owner1's path so a replacement inode is created and locked by owner2.
    std::fs::remove_file(&lock_file).unwrap();
    let owner2 = SessionLock::acquire(&run_dir, session_id).unwrap();
    let owner2_meta = owner2.file.metadata().unwrap();
    let owner2_id = (owner2_meta.dev(), owner2_meta.ino());

    // Dropping owner1 must NOT unlink owner2's replacement lock file.
    drop(owner1);
    assert!(
        lock_file.exists(),
        "old owner drop must not unlink replacement lock file"
    );
    assert_eq!(dev_ino(&lock_file), owner2_id);
    assert!(
        SessionLock::acquire(&run_dir, session_id).is_err(),
        "owner2 lock must still block competitors"
    );

    drop(owner2);
    assert!(
        !lock_file.exists(),
        "owner2 drop should unlink its own lock"
    );
}

#[test]
fn stale_cleanup_does_not_unlink_replacement_lock() {
    let dir = tmp("daemon-lock-cleanup-no-unlink-replacement");
    let run_dir = dir.join("run");
    let session_id = "sess-race-4";
    ensure_run_dir(&run_dir).unwrap();
    let lock_file = lock_path(&run_dir, session_id);
    std::fs::write(&lock_file, "").unwrap();

    let mut replacement: Option<SessionLock> = None;
    cleanup_stale_lock_with_hook(&lock_file, || {
        // Stale file is removed and replaced by a live owner before cleanup calls try_lock.
        std::fs::remove_file(&lock_file).unwrap();
        replacement = Some(SessionLock::acquire(&run_dir, session_id).unwrap());
    });

    assert!(
        lock_file.exists(),
        "stale cleanup must not unlink a live replacement lock"
    );
    let rep = replacement.as_ref().unwrap();
    let rep_meta = rep.file.metadata().unwrap();
    assert_eq!(dev_ino(&lock_file), (rep_meta.dev(), rep_meta.ino()));
    assert!(SessionLock::acquire(&run_dir, session_id).is_err());

    drop(replacement);
    assert!(!lock_file.exists());
}

#[test]
fn session_locked_probe_retries_on_replaced_inode_and_reports_locked() {
    let dir = tmp("daemon-lock-probe-replaced");
    let run_dir = dir.join("run");
    let session_id = "sess-race-5";

    let mut owner1 = Some(SessionLock::acquire(&run_dir, session_id).unwrap());
    let mut owner2: Option<SessionLock> = None;

    let locked = session_locked_with_hook(&run_dir, session_id, |attempt| {
        if attempt == 0 {
            // Previous owner drops and unlinks inode A; owner2 acquires replacement inode B.
            drop(owner1.take());
            owner2 = Some(SessionLock::acquire(&run_dir, session_id).unwrap());
        }
    });

    assert!(
        locked,
        "session_locked must not return false from stale unlinked inode while replacement is locked"
    );

    drop(owner2);
    assert!(!session_locked(&run_dir, session_id));
}

#[tokio::test]
async fn others_cleans_stale_lock_and_keeps_live_lock() {
    let dir = tmp("daemon-lock-others-cleanup");
    let run_dir = dir.join("run");
    ensure_run_dir(&run_dir).unwrap();

    let stale = lock_path(&run_dir, "stale-sess");
    std::fs::write(&stale, "").unwrap();
    let live = SessionLock::acquire(&run_dir, "live-sess").unwrap();
    let live_path = lock_path(&run_dir, "live-sess");

    let running = others(&run_dir).await;
    assert!(running.is_empty());
    assert!(
        !stale.exists(),
        "stale lock should be cleaned up by others()"
    );
    assert!(
        live_path.exists(),
        "live lock must not be removed by others()"
    );

    drop(live);
    assert!(
        std::fs::read_dir(&run_dir).unwrap().next().is_none(),
        "run dir should be empty after live lock drops"
    );
}
