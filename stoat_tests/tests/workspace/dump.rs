use std::path::PathBuf;
use stoat::{
    dump::{hydrate, meta::DumpMeta, snapshot},
    test_harness::draw_type_at_full_cell,
};

#[test]
fn hydrate_applies_rebase_state_and_rewrites_workdir() {
    use std::sync::Arc;
    use stoat::{app::Stoat, host::FakeFs, rebase::RebaseState};
    use stoat_config::Settings;
    use stoat_scheduler::TestScheduler;

    draw_type_at_full_cell();
    let fake = FakeFs::new();
    let meta_path = PathBuf::from("/dump/dump.ron");

    let original_workdir = PathBuf::from("/original/repo");
    let meta = DumpMeta {
        created_at: time::macros::datetime!(2026-04-19 14:23:11 UTC),
        name: "test".to_string(),
        stoat_version: "0.1.0".to_string(),
        git_root: original_workdir.clone(),
        dropped_fields: vec![],
        workspace: snapshot::WorkspaceSnapshot {
            rebase: Some(RebaseState {
                workdir: original_workdir.clone(),
                todo: vec![],
                selected: 2,
                onto: "abc123".to_string(),
                scroll_top: 0,
                viewport_rows: 0,
            }),
            rebase_active: None,
            mode: "rebase".to_string(),
        },
    };
    fake.insert_file(&meta_path, meta.to_ron().unwrap());

    let new_git_root = PathBuf::from("/extracted");
    let scheduler = Arc::new(TestScheduler::new());
    let executor = scheduler.executor();
    let mut stoat = Stoat::new(executor, Settings::default(), new_git_root.clone());

    hydrate(&mut stoat, &meta_path, &fake).unwrap();

    assert_eq!(stoat.focused_mode(), "rebase");
    let rebase = stoat
        .active_workspace()
        .rebase
        .as_ref()
        .expect("rebase state restored");
    assert_eq!(
        rebase.workdir, new_git_root,
        "workdir rewritten to new git root"
    );
    assert_eq!(rebase.onto, "abc123");
    assert_eq!(rebase.selected, 2);
}
