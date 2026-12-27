//! Hot reload of the `groups/` policy.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokenmeter::ActivePolicy;
use tokenmeter::active_policy::{self, Reloaded};

const QUIET: Duration = Duration::from_millis(100);

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("has parent")).expect("create dirs");
    fs::write(path, contents).expect("write");
}

/// The spec section 2 `cp` group with one member.
fn cp_tree() -> TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    write(
        dir.path(),
        "cp/config.yaml",
        "priority: 5\nslot_quota: '30%'\n",
    );
    write(dir.path(), "cp/alon.yaml", "name: ns1234354\npriority: 2\n");
    dir
}

fn alon_priority(policy: &ActivePolicy) -> Option<u32> {
    policy
        .current()
        .lookup("ns1234354")
        .map(|(_, member)| member.priority())
}

#[test]
fn reload_activates_a_valid_change() {
    let dir = cp_tree();
    let policy = ActivePolicy::load(dir.path()).expect("valid");
    write(dir.path(), "cp/alon.yaml", "name: ns1234354\npriority: 7\n");
    assert_eq!(policy.reload().expect("valid"), Reloaded::Changed);
    assert_eq!(alon_priority(&policy), Some(7));
}

#[test]
fn reload_without_changes_reports_unchanged() {
    let dir = cp_tree();
    let policy = ActivePolicy::load(dir.path()).expect("valid");
    assert_eq!(policy.reload().expect("valid"), Reloaded::Unchanged);
}

#[test]
fn invalid_change_keeps_the_previous_policy() {
    let dir = cp_tree();
    let policy = ActivePolicy::load(dir.path()).expect("valid");
    let before = policy.current();
    // Valid YAML for one file, but the whole policy is now over 100%.
    write(
        dir.path(),
        "cp/config.yaml",
        "priority: 5\nslot_quota: '60%'\n",
    );
    write(
        dir.path(),
        "other/config.yaml",
        "priority: 1\nslot_quota: '50%'\n",
    );
    write(dir.path(), "other/m.yaml", "name: user-b\npriority: 1\n");
    assert!(policy.reload().is_err());
    assert!(
        Arc::ptr_eq(&before, &policy.current()),
        "old policy stays active"
    );
    assert!(policy.current().lookup("user-b").is_none());
}

#[test]
fn snapshots_survive_a_reload() {
    let dir = cp_tree();
    let policy = ActivePolicy::load(dir.path()).expect("valid");
    let snapshot = policy.current();
    write(dir.path(), "cp/alon.yaml", "name: ns1234354\npriority: 7\n");
    policy.reload().expect("valid");
    let old = snapshot.lookup("ns1234354").map(|(_, m)| m.priority());
    assert_eq!(old, Some(2), "a reader's snapshot is not changed under it");
}

/// Polls `condition` until it holds or 10 seconds pass.
async fn eventually(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    condition()
}

#[tokio::test]
async fn watcher_applies_edits_and_rejects_invalid_ones() {
    let dir = cp_tree();
    let policy = Arc::new(ActivePolicy::load(dir.path()).expect("valid"));
    let task = active_policy::watch(Arc::clone(&policy), QUIET).expect("watch");

    // An edit is picked up.
    write(dir.path(), "cp/alon.yaml", "name: ns1234354\npriority: 3\n");
    assert!(eventually(|| alon_priority(&policy) == Some(3)).await);

    // A new group directory is picked up.
    write(
        dir.path(),
        "eplan/config.yaml",
        "priority: 1\nslot_quota: '0%'\n",
    );
    write(dir.path(), "eplan/b.yaml", "name: user-b\npriority: 1\n");
    assert!(eventually(|| policy.current().lookup("user-b").is_some()).await);

    // A broken file is rejected; the last good policy stays.
    write(
        dir.path(),
        "cp/alon.yaml",
        "name: ns1234354\npriority: high\n",
    );
    tokio::time::sleep(QUIET * 5).await;
    assert_eq!(alon_priority(&policy), Some(3));

    // Fixing it applies the fix.
    write(dir.path(), "cp/alon.yaml", "name: ns1234354\npriority: 4\n");
    assert!(eventually(|| alon_priority(&policy) == Some(4)).await);

    task.abort();
}
