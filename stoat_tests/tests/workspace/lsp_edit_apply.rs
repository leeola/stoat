// The `HashMap<Uri, _>` keys come from `lsp_types::WorkspaceEdit::changes` and
// are built then consumed without mutation, so `mutable_key_type` is a false
// positive here.
#![allow(clippy::mutable_key_type)]

use lsp_types::{
    CreateFile, DeleteFile, DocumentChangeOperation, DocumentChanges, OneOf,
    OptionalVersionedTextDocumentIdentifier, Position, Range, RenameFile, ResourceOp,
    TextDocumentEdit, TextEdit, Uri, WorkspaceEdit,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    str::FromStr,
};
use stoat::{
    buffer_registry::ReadOnly,
    host::{FsHost, OffsetEncoding},
    lsp::edit_apply::{WorkspaceEditError, apply_workspace_edit},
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
