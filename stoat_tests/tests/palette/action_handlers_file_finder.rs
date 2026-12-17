use std::{path::PathBuf, time::UNIX_EPOCH};
use stoat::{
    action_handlers::workspace,
    test_harness::TestHarness,
    workspace::{
        WorkspaceUid,
        registry::{RegistryEntry, WorkspaceMeta},
    },
};

/// A bare launch at `/home` enters a saved session through the picker, and
/// the cross-workspace walk then covers the session's root alone.
#[test]
fn the_all_workspaces_walk_skips_a_launch_workspace_a_session_replaced() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().git_root = PathBuf::from("/home");
    let session = RegistryEntry {
        meta: WorkspaceMeta {
            uid: WorkspaceUid(424242),
            name: "proj".to_string(),
            git_root: PathBuf::from("/proj"),
            buffer_count: 1,
            remote_host: None,
            parent: None,
        },
        state_path: PathBuf::from("/state/hash/1.ron"),
        mtime: UNIX_EPOCH,
    };

    workspace::open_workspace_picker_over(&mut harness.stoat, vec![session]);
    workspace::workspace_picker_select(&mut harness.stoat);

    assert_eq!(
        stoat::action_handlers::file_finder::collect_workspace_roots(&harness.stoat),
        [PathBuf::from("/proj")]
    );
}

/// A session that moves to another root leaves the holder of Global Panes on
/// the root it was created under, and the cross-workspace walk covers the
/// session's root alone.
#[test]
fn the_all_workspaces_walk_skips_the_global_holder() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().git_root = PathBuf::from("/held");
    let holder = harness.stoat.ensure_global_holder();
    harness.stoat.active_workspace_mut().git_root = PathBuf::from("/proj");

    assert_eq!(
        (
            stoat::action_handlers::file_finder::collect_workspace_roots(&harness.stoat),
            harness.stoat.workspaces[holder].git_root.clone(),
        ),
        (vec![PathBuf::from("/proj")], PathBuf::from("/held")),
        "the walk should cover the session's root alone",
    );
}
