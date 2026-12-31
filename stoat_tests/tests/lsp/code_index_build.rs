use std::path::{Path, PathBuf};
use stoat::{
    EventLoop,
    code_index::nav::goto_callee,
    debounce::INDEX_EDIT_DEBOUNCE,
    test_harness::{TestHarness, editor},
};

/// A session in the repository `/proj`, where `caller` in `caller.rs` calls
/// `callee` in `callee.rs`.
fn session() -> TestHarness {
    let mut h = TestHarness::default();
    h.fake_git().add_repo("/proj");
    h.seed_fixture("/proj/callee.rs", "fn callee() {}\n");
    h.seed_fixture("/proj/caller.rs", "fn caller() {\n    callee();\n}\n");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/proj");
    h
}

/// Let the index take what its builds and the open buffers have for it.
fn settle_index(h: &mut TestHarness) {
    for _ in 0..2 {
        h.stoat.drive_background();
        h.settle();
    }
    h.advance_clock(INDEX_EDIT_DEBOUNCE);
    h.stoat.drive_background();
    h.settle();
    h.stoat.drain_index_updates();
}

/// Where the hop to the callee of the first function in `path` ends.
fn callee_of(h: &mut TestHarness, path: &str) -> (PathBuf, usize) {
    h.open_file(Path::new(path));
    h.type_keys("g g");
    goto_callee(&mut h.stoat);
    (
        editor::focused_buffer_path(&h.stoat),
        h.primary_head_offset(),
    )
}

/// A build reads the disk, and it can get to the file of an open buffer after
/// the buffer did.
#[test]
fn a_build_leaves_a_file_as_its_open_buffer_indexed_it() {
    let mut h = session();
    h.open_file(Path::new("/proj/callee.rs"));
    h.type_keys("O");
    h.type_text("// one");
    h.type_keys("escape");
    settle_index(&mut h);

    h.stoat.start_index_build();
    settle_index(&mut h);

    assert_eq!(
        callee_of(&mut h, "/proj/caller.rs"),
        (PathBuf::from("/proj/callee.rs"), 7),
        "the hop should land below the unsaved comment",
    );
}
