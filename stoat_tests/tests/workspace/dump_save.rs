use stoat::{
    diff_changes::DiffChangesState, dump::save::dropped_fields_for, test_harness::TestHarness,
};

#[test]
fn an_open_changes_view_counts_among_the_dropped_fields() {
    let mut h = TestHarness::with_size(80, 24);
    let mut expected = dropped_fields_for(h.stoat.active_workspace());
    expected.push("diff_changes".to_string());
    h.stoat
        .active_workspace_mut()
        .diff_changes_views
        .insert(DiffChangesState::default());
    assert_eq!(dropped_fields_for(h.stoat.active_workspace()), expected);
}
