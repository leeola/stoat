// The `HashMap<Uri, _>` keys come from `lsp_types::WorkspaceEdit::changes` and
// are built then consumed without mutation, so `mutable_key_type` is a false
// positive here.
#![allow(clippy::mutable_key_type)]

use lsp_types::{
    CreateFile, CreateFileOptions, DeleteFile, DocumentChangeOperation, DocumentChanges, OneOf,
    OptionalVersionedTextDocumentIdentifier, Position, Range, RenameFile, RenameFileOptions,
    ResourceOp, TextDocumentEdit, TextDocumentSyncKind, TextEdit, Uri, WorkspaceEdit,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use stoat::{
    buffer_registry::ReadOnly,
    host::{FsHost, LocalFs, OffsetEncoding},
    lsp::edit_apply::{WorkspaceEditError, apply_workspace_edit},
    test_fixture::{open_buffer, seed},
    test_harness,
    test_harness::TestHarness,
};
use stoat_text::LineEnding;

fn file_uri(path: &Path) -> Uri {
    Uri::from_str(&format!("file://{}", path.display())).expect("valid file uri")
}

fn point(line: u32, character: u32) -> Position {
    Position::new(line, character)
}

fn text_edit(line: u32, sc: u32, ec: u32, text: &str) -> TextEdit {
    TextEdit {
        range: Range::new(point(line, sc), point(line, ec)),
        new_text: text.to_string(),
    }
}

fn open_buffer_with_text(h: &mut TestHarness, path: &Path, text: &str) {
    h.fake_fs().insert_file(path, text.as_bytes());
    let workspace = h.stoat.active_workspace_mut();
    workspace.buffers.open(path, text);
}

#[test]
fn applies_changes_map_to_open_buffer() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abcde\n");
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(file_uri(&path), vec![text_edit(0, 1, 4, "X")]);
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };
    let outcome = apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    assert_eq!(outcome.buffers_edited.len(), 1);
    assert_eq!(h.buffer_text_at(&path), "aXe\n");
}

#[test]
fn applies_text_edits_right_to_left() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abcdef\n");
    let edits = vec![text_edit(0, 1, 2, "B"), text_edit(0, 4, 5, "E")];
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(file_uri(&path), edits);
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };
    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    assert_eq!(h.buffer_text_at(&path), "aBcdEf\n");
}

/// Apply `edits` to `path` through the changes map, which is the carrier
/// with no versioning to get in the way of what is under test.
fn apply_edits(h: &mut TestHarness, path: &Path, edits: Vec<TextEdit>) {
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(file_uri(path), edits);
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };
    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
}

fn undo(h: &mut TestHarness, path: &Path) {
    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(path)
        .expect("buffer open");
    let buffer = h.stoat.active_workspace().buffers.get(id).expect("buffer");
    assert!(
        buffer.write().expect("poisoned").undo().is_some(),
        "there was a step to undo",
    );
}

fn redo(h: &mut TestHarness, path: &Path) {
    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(path)
        .expect("buffer open");
    let buffer = h.stoat.active_workspace().buffers.get(id).expect("buffer");
    assert!(
        buffer.write().expect("poisoned").redo().is_some(),
        "there was a step to redo",
    );
}

/// One server operation is one step for the reader, however many edits it
/// took. A format returning thirty of them is not thirty presses of undo.
#[test]
fn a_batch_of_server_edits_undoes_and_redoes_in_one_step() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abcdef\n");

    apply_edits(
        &mut h,
        &path,
        vec![text_edit(0, 1, 2, "B"), text_edit(0, 4, 5, "E")],
    );
    assert_eq!(h.buffer_text_at(&path), "aBcdEf\n");

    undo(&mut h, &path);
    assert_eq!(h.buffer_text_at(&path), "abcdef\n");

    redo(&mut h, &path);
    assert_eq!(h.buffer_text_at(&path), "aBcdEf\n");
}

/// A rename spanning files is one step per file, since undo is per buffer
/// and a step covering only part of one buffer's edits would leave it in a
/// state the server never produced.
#[test]
fn a_cross_file_edit_groups_each_buffer_on_its_own() {
    let mut h = TestHarness::with_size(80, 24);
    let a = PathBuf::from("/ws/a.rs");
    let b = PathBuf::from("/ws/b.rs");
    open_buffer_with_text(&mut h, &a, "abcdef\n");
    open_buffer_with_text(&mut h, &b, "uvwxyz\n");

    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(
        file_uri(&a),
        vec![text_edit(0, 1, 2, "B"), text_edit(0, 4, 5, "E")],
    );
    changes.insert(
        file_uri(&b),
        vec![text_edit(0, 1, 2, "V"), text_edit(0, 4, 5, "Y")],
    );
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };
    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    assert_eq!(h.buffer_text_at(&a), "aBcdEf\n");
    assert_eq!(h.buffer_text_at(&b), "uVwxYz\n");

    undo(&mut h, &a);
    assert_eq!(h.buffer_text_at(&a), "abcdef\n");
    assert_eq!(
        h.buffer_text_at(&b),
        "uVwxYz\n",
        "the other file is untouched"
    );
}

#[test]
fn inserts_at_one_position_keep_the_order_the_server_sent() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "fn main() {}\n");

    // The shape a code action adding two imports takes.
    apply_edits(
        &mut h,
        &path,
        vec![
            text_edit(0, 0, 0, "use a;\n"),
            text_edit(0, 0, 0, "use b;\n"),
        ],
    );

    assert_eq!(
        h.buffer_text_at(&path),
        "use a;\nuse b;\nfn main() {}\n",
        "the second insert landed ahead of the first"
    );
}

#[test]
fn an_insert_sharing_a_start_with_a_replace_measures_the_original() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abcdef\n");

    apply_edits(
        &mut h,
        &path,
        vec![text_edit(0, 0, 0, "X"), text_edit(0, 0, 3, "Y")],
    );

    assert_eq!(
        h.buffer_text_at(&path),
        "XYdef\n",
        "the replace was measured against text the insert had already moved"
    );
}

#[test]
fn a_replace_listed_before_the_insert_sharing_its_start_keeps_both() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abcdef\n");

    // The two overlap at the start, which the spec forbids, so no array
    // order settles which comes first. What can be promised either way is
    // that neither edit is consumed by the other.
    apply_edits(
        &mut h,
        &path,
        vec![text_edit(0, 0, 3, "Y"), text_edit(0, 0, 0, "X")],
    );

    assert_eq!(
        h.buffer_text_at(&path),
        "XYdef\n",
        "the insert landed inside the span the replace then consumed"
    );
}

/// An insert at the end of a replace lands after the replacement, even when
/// the server lists the insert first.
///
/// Both edits end at the insert's offset. Applied first, the replace
/// shortens the text before that offset and puts the insert a byte too far
/// on.
#[test]
fn an_insert_listed_before_the_replace_ending_at_it_lands_after_it() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abcdef\n");

    apply_edits(
        &mut h,
        &path,
        vec![text_edit(0, 3, 3, "X"), text_edit(0, 1, 3, "Y")],
    );
    assert_eq!(h.buffer_text_at(&path), "aYXdef\n");

    undo(&mut h, &path);
    assert_eq!(h.buffer_text_at(&path), "abcdef\n", "one undo step");
}

/// Replaces and an insert touching one of them land as the server listed
/// them, in one undo step.
#[test]
fn replaces_and_an_insert_at_a_replace_end_land_in_one_step() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abcdefghij\n");

    apply_edits(
        &mut h,
        &path,
        vec![
            text_edit(0, 5, 5, "X"),
            text_edit(0, 0, 2, "A"),
            text_edit(0, 3, 5, "B"),
            text_edit(0, 6, 8, "C"),
        ],
    );
    assert_eq!(h.buffer_text_at(&path), "AcBXfCij\n");

    undo(&mut h, &path);
    assert_eq!(h.buffer_text_at(&path), "abcdefghij\n", "one undo step");
}

/// A set holding an insert at a replace's start still lands whole, in one
/// undo step.
///
/// That shape is one a single pass over the buffer refuses, so this set
/// also covers the insert at the other replace's end on the edit-by-edit
/// path.
#[test]
fn an_insert_at_a_replace_start_keeps_every_edit_in_one_step() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abcdef\n");

    apply_edits(
        &mut h,
        &path,
        vec![
            text_edit(0, 0, 0, "X"),
            text_edit(0, 0, 2, "Y"),
            text_edit(0, 4, 4, "Z"),
            text_edit(0, 2, 4, "W"),
        ],
    );
    assert_eq!(h.buffer_text_at(&path), "XYWZef\n");

    undo(&mut h, &path);
    assert_eq!(h.buffer_text_at(&path), "abcdef\n", "one undo step");
}

#[test]
fn applies_document_changes_edits_variant() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abc\n");
    let tde = TextDocumentEdit {
        text_document: OptionalVersionedTextDocumentIdentifier {
            uri: file_uri(&path),
            version: None,
        },
        edits: vec![OneOf::Left(text_edit(0, 0, 0, "X"))],
    };
    let edit = WorkspaceEdit {
        changes: None,
        document_changes: Some(DocumentChanges::Edits(vec![tde])),
        change_annotations: None,
    };
    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    assert_eq!(h.buffer_text_at(&path), "Xabc\n");
}

/// `edit` as a single versioned document change over `path`.
fn versioned_edit(path: &Path, version: Option<i32>) -> WorkspaceEdit {
    WorkspaceEdit {
        changes: None,
        document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier {
                uri: file_uri(path),
                version,
            },
            edits: vec![OneOf::Left(text_edit(0, 0, 0, "X"))],
        }])),
        change_annotations: None,
    }
}

#[test]
fn an_edit_converts_in_the_encoding_it_was_applied_with() {
    let path = PathBuf::from("/ws/a.rs");
    // é is two UTF-8 bytes and one UTF-16 unit. Character 1 counted in bytes
    // lands inside it and clips back to the start; counted in UTF-16 units it
    // lands just past it, at byte 2.
    let edit_at_char_one = |path: &Path| {
        let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        changes.insert(file_uri(path), vec![text_edit(0, 1, 1, "X")]);
        WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }
    };

    let mut h = TestHarness::with_size(80, 24);
    open_buffer_with_text(&mut h, &path, "\u{e9}ab\n");
    apply_workspace_edit(&mut h.stoat, edit_at_char_one(&path), OffsetEncoding::Utf8)
        .expect("apply");
    assert_eq!(
        h.buffer_text_at(&path),
        "X\u{e9}ab\n",
        "utf-8 char 1 falls inside the character and clips back to its start"
    );

    let mut h = TestHarness::with_size(80, 24);
    open_buffer_with_text(&mut h, &path, "\u{e9}ab\n");
    apply_workspace_edit(&mut h.stoat, edit_at_char_one(&path), OffsetEncoding::Utf16)
        .expect("apply");
    assert_eq!(
        h.buffer_text_at(&path),
        "\u{e9}Xab\n",
        "utf-16 char 1 is past the whole character, at byte 2"
    );
}

#[test]
fn a_document_edit_naming_a_passed_version_is_skipped() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abc\n");
    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&path)
        .unwrap();
    h.stoat.lsp_doc_versions.insert(id, 7);

    let outcome = apply_workspace_edit(
        &mut h.stoat,
        versioned_edit(&path, Some(3)),
        OffsetEncoding::Utf16,
    )
    .expect("apply");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
    assert_eq!(outcome.buffers_stale, vec![id]);
    assert!(outcome.buffers_edited.is_empty());
}

#[test]
fn a_document_edit_naming_the_current_version_applies() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abc\n");
    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&path)
        .unwrap();
    h.stoat.lsp_doc_versions.insert(id, 7);

    let outcome = apply_workspace_edit(
        &mut h.stoat,
        versioned_edit(&path, Some(7)),
        OffsetEncoding::Utf16,
    )
    .expect("apply");
    assert_eq!(h.buffer_text_at(&path), "Xabc\n");
    assert_eq!(outcome.buffers_edited, vec![id]);
    assert!(outcome.buffers_stale.is_empty());
}

#[test]
fn loads_unopened_file_via_fs_host() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/closed.rs");
    h.fake_fs().insert_file(&path, b"hello\n");
    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&path)
            .is_none()
    );
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(file_uri(&path), vec![text_edit(0, 5, 5, "!")]);
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };
    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&path)
            .is_some()
    );
    assert_eq!(h.buffer_text_at(&path), "hello!\n");
}

/// An edit into a closed CRLF file opens it the way an ordinary open does.
/// The buffer holds LF text and remembers CRLF for the save, and the server
/// hears a didOpen of the text the edit then lands in.
#[test]
fn an_edit_opens_a_closed_file_like_an_ordinary_open() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/closed.rs");
    h.fake_fs().insert_file(&path, b"hello\r\nworld\r\n");
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(file_uri(&path), vec![text_edit(0, 5, 5, "!")]);
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };

    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    h.settle();

    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&path)
        .expect("buffer open");
    let opens: Vec<(Uri, String)> = h
        .fake_lsp()
        .observed_opens()
        .into_iter()
        .map(|open| (open.text_document.uri, open.text_document.text))
        .collect();
    assert_eq!(
        (
            opens,
            h.stoat.lsp_opened.contains(&id),
            h.buffer_text_at(&path),
            h.stoat.active_workspace().buffers.line_ending(id),
        ),
        (
            vec![(file_uri(&path), "hello\nworld\n".to_string())],
            true,
            "hello!\nworld\n".to_string(),
            LineEnding::Crlf,
        ),
    );
}

/// An edit into a closed file the process lacks write access to tags the
/// buffer it opens with the permission.
#[test]
fn an_edit_into_a_read_only_file_tags_its_buffer() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/locked.rs");
    h.fake_fs().insert_file(&path, b"hello\n");
    h.fake_fs().set_read_only(&path, true);
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(file_uri(&path), vec![text_edit(0, 5, 5, "!")]);
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };

    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");

    let buffers = &h.stoat.active_workspace().buffers;
    let id = buffers.id_for_path(&path).expect("buffer open");
    assert_eq!(buffers.read_only(id), Some(ReadOnly::Permission));
}

/// A gzip file's text exists only in memory, so an edit into it fails
/// before it opens a buffer.
#[test]
fn an_edit_into_a_gzip_file_fails_and_opens_nothing() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/closed.rs.gz");
    h.fake_fs()
        .insert_file(&path, test_harness::gzip(b"hello\n"));
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(file_uri(&path), vec![text_edit(0, 5, 5, "!")]);
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };

    let failed = match apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16) {
        Err(WorkspaceEditError::PathReadFailed {
            path: read, source, ..
        }) => Some((read, source.kind())),
        _ => None,
    };

    assert_eq!(
        (
            failed,
            h.stoat.active_workspace().buffers.id_for_path(&path)
        ),
        (Some((path.clone(), std::io::ErrorKind::InvalidData)), None),
    );
}

#[test]
fn applies_create_file_resource_op() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/new.rs");
    let op = DocumentChangeOperation::Op(ResourceOp::Create(CreateFile {
        uri: file_uri(&path),
        options: None,
        annotation_id: None,
    }));
    let edit = WorkspaceEdit {
        changes: None,
        document_changes: Some(DocumentChanges::Operations(vec![op])),
        change_annotations: None,
    };
    let outcome = apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    assert_eq!(outcome.files_created, vec![path.clone()]);
    assert!(h.fake_fs().exists(&path));
}

#[test]
fn applies_rename_file_resource_op() {
    let mut h = TestHarness::with_size(80, 24);
    let from = PathBuf::from("/ws/old.rs");
    let to = PathBuf::from("/ws/new.rs");
    open_buffer_with_text(&mut h, &from, "x\n");
    let op = DocumentChangeOperation::Op(ResourceOp::Rename(RenameFile {
        old_uri: file_uri(&from),
        new_uri: file_uri(&to),
        options: None,
        annotation_id: None,
    }));
    let edit = WorkspaceEdit {
        changes: None,
        document_changes: Some(DocumentChanges::Operations(vec![op])),
        change_annotations: None,
    };
    let outcome = apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    assert_eq!(outcome.files_renamed, vec![(from.clone(), to.clone())]);
    assert!(!h.fake_fs().exists(&from));
    assert!(h.fake_fs().exists(&to));
    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&to)
            .is_some()
    );
    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&from)
            .is_none()
    );
}

/// A server knows a document by its path, so a document that moves closes under
/// the old name and opens under the new one, and the next edit is told of that.
///
/// A gzip file reaches no server, since its text is not what the file holds.
#[test]
fn a_moved_file_moves_its_document() {
    let told = |file: &str, from: &str, to: &str| {
        let mut h = TestHarness::with_size(80, 24);
        h.fake_lsp()
            .set_text_document_sync(TextDocumentSyncKind::FULL);
        let root = seed(&mut h, &[]);
        let text = b"fn a() {}\n";
        let bytes = match file.ends_with(".gz") {
            true => test_harness::gzip(text),
            false => text.to_vec(),
        };
        h.fake_fs().insert_file(root.join(file), bytes);
        h.open_file(&root.join(file));

        run_operations(&mut h, vec![rename(&root.join(from), &root.join(to), None)]).expect("runs");
        h.type_keys("i x escape");
        h.advance_clock(Duration::from_millis(60));

        let base = file_uri(&root);
        let name = |uri: &Uri| uri.as_str().replacen(base.as_str(), "", 1);
        let held = h.stoat.active_workspace().buffers.open_paths();
        let held = held.iter().map(|path| name(&file_uri(path)));
        let server = h.fake_lsp();
        let opens = server.observed_opens().into_iter().map(|open| {
            let document = open.text_document;
            format!("{} {}", document.language_id, name(&document.uri))
        });
        let closes = server.observed_closes();
        let closes = closes.iter().map(|close| name(&close.text_document.uri));
        let changes = server.observed_changes();
        let changes = changes.iter().map(|change| name(&change.text_document.uri));
        [
            held.collect(),
            opens.collect(),
            closes.collect(),
            changes.collect::<Vec<_>>(),
        ]
    };
    assert_eq!(
        [
            told("old.rs", "old.rs", "new.rs"),
            told("old/a.rs", "old", "new"),
            told("old.txt", "old.txt", "new.rs"),
            told("old.rs", "old.rs", "new.bak"),
            told("old/a.rs.gz", "old", "new"),
        ],
        [
            [
                vec!["/new.rs"],
                vec!["rust /old.rs", "rust /new.rs"],
                vec!["/old.rs"],
                vec!["/new.rs"]
            ],
            [
                vec!["/new/a.rs"],
                vec!["rust /old/a.rs", "rust /new/a.rs"],
                vec!["/old/a.rs"],
                vec!["/new/a.rs"]
            ],
            [
                vec!["/new.rs"],
                vec!["plaintext /old.txt", "rust /new.rs"],
                vec!["/old.txt"],
                vec!["/new.rs"]
            ],
            [
                vec!["/new.bak"],
                vec!["rust /old.rs", "rust /new.bak"],
                vec!["/old.rs"],
                vec!["/new.bak"]
            ],
            [vec!["/new/a.rs.gz"], vec![], vec![], vec![]],
        ]
    );
}

/// Two buffers of one path would each write over the other's text.
#[test]
fn a_moved_file_closes_the_document_it_replaces() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("old.rs", "old\n"), ("new.rs", "new\n")]);
    let (old, new) = (root.join("old.rs"), root.join("new.rs"));
    open_buffer(&mut h, new.clone());
    open_buffer(&mut h, old.clone());

    let options = RenameFileOptions {
        overwrite: Some(true),
        ignore_if_exists: None,
    };
    run_operations(&mut h, vec![rename(&old, &new, Some(options))]).expect("runs");
    h.settle();

    let closes = h.fake_lsp().observed_closes();
    let closes: Vec<Uri> = closes
        .into_iter()
        .map(|close| close.text_document.uri)
        .collect();
    let text = h.buffer_text_at(&new);
    assert_eq!(
        (
            h.stoat.active_workspace().buffers.open_paths(),
            text.as_str(),
            closes
        ),
        (
            vec![new.clone()],
            "old\n",
            vec![file_uri(&new), file_uri(&old)]
        ),
    );
}

/// Only `overwrite` lets an operation take the place of a file. One that says
/// nothing about it fails the whole edit, and every text stays as it was.
#[test]
fn an_operation_onto_an_existing_file_follows_its_options() {
    let (old, new) = (PathBuf::from("/ws/old.rs"), PathBuf::from("/ws/new.rs"));
    let landed = |op: &dyn Fn(Option<bool>, Option<bool>) -> ResourceOp, overwrite, ignore| {
        let mut h = TestHarness::with_size(80, 24);
        let main = PathBuf::from("/ws/main.rs");
        open_buffer_with_text(&mut h, &main, "mod old;\n");
        h.fake_fs().insert_files([(&old, "old\n"), (&new, "new\n")]);
        let text = DocumentChangeOperation::Edit(TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier {
                uri: file_uri(&main),
                version: None,
            },
            edits: vec![OneOf::Left(text_edit(0, 4, 7, "new"))],
        });
        let ops = vec![text, DocumentChangeOperation::Op(op(overwrite, ignore))];
        let edit = WorkspaceEdit {
            document_changes: Some(DocumentChanges::Operations(ops)),
            ..Default::default()
        };

        let failure = apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16)
            .err()
            .map(|err| err.to_string());
        let mut file = Vec::new();
        h.fake_fs().read(&new, &mut file).expect("the target");
        let file = String::from_utf8(file).expect("utf-8");
        [failure.unwrap_or_default(), h.buffer_text_at(&main), file]
    };

    let moves = |overwrite, ignore_if_exists| {
        let options = RenameFileOptions {
            overwrite,
            ignore_if_exists,
        };
        rename(&old, &new, Some(options))
    };
    let creates = |overwrite, ignore_if_exists| {
        create(
            &new,
            Some(CreateFileOptions {
                overwrite,
                ignore_if_exists,
            }),
        )
    };
    let refused = ["/ws/new.rs exists", "mod old;\n", "new\n"];
    let kept = ["", "mod new;\n", "new\n"];
    assert_eq!(
        [
            landed(&moves, None, None),
            landed(&moves, None, Some(true)),
            landed(&moves, Some(true), Some(true)),
            landed(&creates, None, None),
            landed(&creates, None, Some(true)),
            landed(&creates, Some(true), Some(true)),
        ],
        [
            refused,
            kept,
            ["", "mod new;\n", "old\n"],
            refused,
            kept,
            ["", "mod new;\n", ""],
        ]
    );
}

/// The operations of one edit run in order, so a path is free once an earlier
/// one empties it and taken once an earlier one fills it.
#[test]
fn an_operation_meets_what_the_earlier_ones_leave() {
    let path = |name: &str| Path::new("/ws").join(name);
    let failure = |ops: Vec<ResourceOp>| {
        let mut h = TestHarness::with_size(80, 24);
        let files = ["a.rs", "b.rs", "dir/c.rs"].map(|name| (path(name), "text\n"));
        h.fake_fs().insert_files(files);
        run_operations(&mut h, ops).err()
    };
    let moves = |from: &str, to: &str| rename(&path(from), &path(to), None);
    let gives_way = RenameFileOptions {
        overwrite: None,
        ignore_if_exists: Some(true),
    };

    let taken = |name: &str| Some(format!("{} exists", path(name).display()));
    assert_eq!(
        [
            failure(vec![delete(&path("b.rs")), moves("a.rs", "b.rs")]),
            failure(vec![moves("dir", "new"), create(&path("dir/c.rs"), None)]),
            failure(vec![moves("a.rs", "new.rs"), moves("b.rs", "new.rs")]),
            failure(vec![
                rename(&path("a.rs"), &path("b.rs"), Some(gives_way)),
                create(&path("a.rs"), None),
            ]),
        ],
        [None, None, taken("new.rs"), taken("a.rs")]
    );
}

/// The link stands in for a file system that ignores case, where `Old.rs` is
/// there under the name `old.rs` too. A link that moves onto the file it leads
/// to would leave a link to itself and no file.
#[test]
fn a_file_that_takes_another_name_of_its_own_moves() {
    let (file, link) = (PathBuf::from("/ws/Old.rs"), PathBuf::from("/ws/old.rs"));
    let failure = |from: &Path, to: &Path| {
        let mut h = TestHarness::with_size(80, 24);
        h.fake_fs().insert_file(&file, b"text\n");
        h.fake_fs().insert_symlink(&link, &file);
        run_operations(&mut h, vec![rename(from, to, None)]).err()
    };
    assert_eq!(
        [failure(&file, &link), failure(&link, &file)],
        [None, Some("/ws/Old.rs exists".to_string())]
    );
}

/// Text that was never saved stands for the file that it will be. So nothing
/// takes its place, and it moves with nothing on disk to move.
#[test]
fn a_file_that_was_never_saved_moves_as_a_file_does() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("saved/a.rs", "a\n")]);
    let [saved, typed, moved] = ["saved", "typed", "moved"].map(|name| root.join(name));
    open_buffer(&mut h, typed.join("b.rs"));
    h.type_keys("i x escape");

    let failures = [(&saved, &typed), (&typed, &moved)]
        .map(|(from, to)| run_operations(&mut h, vec![rename(from, to, None)]).err());
    assert_eq!(
        (failures, h.stoat.active_workspace().buffers.open_paths()),
        (
            [Some(format!("{} exists", typed.display())), None],
            vec![moved.join("b.rs")]
        )
    );
}

/// The protocol has no operation for a folder. The fake file system makes a
/// missing one by itself, so only a real one shows that the editor has to.
#[test]
fn an_operation_makes_the_folder_that_its_file_goes_into() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    h.stoat.set_fs_host(Arc::new(LocalFs));
    let root = tempfile::tempdir().expect("a folder");
    let path = |name: &str| root.path().join(name);
    LocalFs.write(&path("a.rs"), b"text\n").expect("a file");

    let ops = vec![
        rename(&path("a.rs"), &path("a/mod.rs"), None),
        create(&path("a/b/c.rs"), None),
    ];
    run_operations(&mut h, ops).expect("runs");

    let stands = ["a.rs", "a/mod.rs", "a/b/c.rs"].map(|name| LocalFs.exists(&path(name)));
    assert_eq!(stands, [false, true, true]);
}

/// The status row cuts a long message at its end, so the row gets the files
/// without their folders.
#[test]
fn a_failed_operation_gives_the_cause() {
    let mut h = TestHarness::with_size(80, 24);
    let (old, new) = (Path::new("/ws/old.rs"), Path::new("/ws/new.rs"));
    h.fake_fs().insert_file(old, b"x\n");
    h.fake_fs()
        .fail_next_rename(old, std::io::ErrorKind::PermissionDenied);

    let op = DocumentChangeOperation::Op(rename(old, new, None));
    let edit = WorkspaceEdit {
        document_changes: Some(DocumentChanges::Operations(vec![op])),
        ..Default::default()
    };
    let failure = apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16)
        .expect_err("the move fails the edit");

    assert_eq!(
        [failure.to_string(), failure.status_text()],
        [
            "Failed to rename /ws/old.rs -> /ws/new.rs: /ws/old.rs -> /ws/new.rs: injected rename failure",
            "Failed to rename old.rs -> new.rs: old.rs -> new.rs: injected rename failure",
        ]
    );
}

fn create(path: &Path, options: Option<CreateFileOptions>) -> ResourceOp {
    ResourceOp::Create(CreateFile {
        uri: file_uri(path),
        options,
        annotation_id: None,
    })
}

fn rename(from: &Path, to: &Path, options: Option<RenameFileOptions>) -> ResourceOp {
    ResourceOp::Rename(RenameFile {
        old_uri: file_uri(from),
        new_uri: file_uri(to),
        options,
        annotation_id: None,
    })
}

fn delete(path: &Path) -> ResourceOp {
    ResourceOp::Delete(DeleteFile {
        uri: file_uri(path),
        options: None,
    })
}

/// Apply `ops` as one edit, or answer the message it fails with.
fn run_operations(h: &mut TestHarness, ops: Vec<ResourceOp>) -> Result<(), String> {
    let ops = ops.into_iter().map(DocumentChangeOperation::Op).collect();
    let edit = WorkspaceEdit {
        document_changes: Some(DocumentChanges::Operations(ops)),
        ..Default::default()
    };
    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

#[test]
fn applies_delete_file_resource_op() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/gone.rs");
    h.fake_fs().insert_file(&path, b"x\n");
    let op = DocumentChangeOperation::Op(ResourceOp::Delete(DeleteFile {
        uri: file_uri(&path),
        options: None,
    }));
    let edit = WorkspaceEdit {
        changes: None,
        document_changes: Some(DocumentChanges::Operations(vec![op])),
        change_annotations: None,
    };
    let outcome = apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");
    assert_eq!(outcome.files_deleted, vec![path.clone()]);
    assert!(!h.fake_fs().exists(&path));
}

#[test]
fn errors_on_non_file_uri() {
    let mut h = TestHarness::with_size(80, 24);
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(
        Uri::from_str("https://example.com/a.rs").expect("uri"),
        vec![text_edit(0, 0, 0, "X")],
    );
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };
    let err = apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16)
        .expect_err("expected error");
    assert!(matches!(err, WorkspaceEditError::UriNotFile { .. }));
}

/// A server's own terminators never reach the rope.
///
/// A formatter echoes the document's endings, so one run over a CRLF file
/// hands back `\r\n` pairs. The buffer holds LF and the save restores the
/// file's terminator from it, so a pair landing in the rope grows another
/// `\r` on every save after.
#[test]
fn a_server_edit_carrying_crlf_lands_as_lf() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/ws/a.rs");
    open_buffer_with_text(&mut h, &path, "abc\n");

    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(file_uri(&path), vec![text_edit(0, 3, 3, "\r\nd\r\ne")]);
    let edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };
    apply_workspace_edit(&mut h.stoat, edit, OffsetEncoding::Utf16).expect("apply");

    assert_eq!(
        h.buffer_text_at(&path),
        "abc\nd\ne\n",
        "the server's terminators arrive as the buffer's own",
    );
}
