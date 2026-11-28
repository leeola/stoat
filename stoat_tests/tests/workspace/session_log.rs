use std::path::{Path, PathBuf};
use stoat::{
    auto_reload,
    buffer::BufferId,
    host::{FakeFsOp, FsHost},
    session_log::sync,
    test_harness::TestHarness,
};

#[test]
fn sync_renames_the_log_as_the_workspace_name_changes() {
    let mut h = TestHarness::default();
    let base = PathBuf::from("/logs/headless-stoat-1.log");
    h.fake_fs().insert_file(&base, b"line\n");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/logs");
    h.stoat.set_session_log(base.clone());
    h.stoat.active_workspace_mut().name = "brave otter".to_string();
    sync(&mut h.stoat);
    assert_eq!(
        log_names(&h),
        ["headless-stoat-1.log"],
        "a fresh workspace renames nothing"
    );

    auto_reload::open_log_buffer(&mut h.stoat, &base);
    let id = h.stoat.focused_editor_ids().expect("the log is open").1;
    sync(&mut h.stoat);
    let renamed = Path::new("/logs/headless-stoat-1-brave-otter.log");
    assert_eq!(
        log_state(&h, renamed),
        (
            vec!["headless-stoat-1-brave-otter.log".to_string()],
            Some(renamed.to_path_buf()),
            Some(id)
        ),
    );

    h.stoat.active_workspace_mut().name = "fix/login bug!".to_string();
    sync(&mut h.stoat);
    let renamed = Path::new("/logs/headless-stoat-1-fix-login-bug.log");
    assert_eq!(
        log_state(&h, renamed),
        (
            vec!["headless-stoat-1-fix-login-bug.log".to_string()],
            Some(renamed.to_path_buf()),
            Some(id)
        ),
        "the second name derives from the base, not from the first name",
    );
}

#[test]
fn sync_keeps_the_path_when_the_rename_fails() {
    let mut h = TestHarness::default();
    h.fake_fs().insert_file("/logs/notes.txt", b"notes\n");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/logs");
    h.open_file(Path::new("/logs/notes.txt"));
    let base = PathBuf::from("/logs/headless-stoat-1.log");
    h.stoat.set_session_log(base.clone());
    h.stoat.active_workspace_mut().name = "brave otter".to_string();

    sync(&mut h.stoat);
    sync(&mut h.stoat);

    let renames = h
        .fake_fs()
        .ops()
        .iter()
        .filter(|op| matches!(op, FakeFsOp::Rename { .. }))
        .count();
    assert_eq!(
        (
            h.stoat.session_log.as_ref().map(|log| log.path.clone()),
            renames
        ),
        (Some(base), 1),
        "the failed rename keeps the path and is not tried again",
    );
}

/// The names of the files in `/logs`.
fn log_names(h: &TestHarness) -> Vec<String> {
    h.fake_fs()
        .list_dir(Path::new("/logs"))
        .expect("the log directory exists")
        .into_iter()
        .map(|entry| entry.name.to_string())
        .collect()
}

/// The log directory's file names, the session log's path, and the buffer
/// open on `path`.
fn log_state(h: &TestHarness, path: &Path) -> (Vec<String>, Option<PathBuf>, Option<BufferId>) {
    (
        log_names(h),
        h.stoat.session_log.as_ref().map(|log| log.path.clone()),
        h.stoat.active_workspace().buffers.id_for_path(path),
    )
}
