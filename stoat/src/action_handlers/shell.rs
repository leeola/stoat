use crate::{
    app::{Stoat, UpdateEffect},
    editor_state::EditorState,
    input_view::{InputView, SubmitTarget},
};
use std::ops::Range;
use stoat_text::{Anchor, Bias, LineEnding, Selection, SelectionGoal};

/// Which shell-integration operation the input modal will perform on
/// submit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellAction {
    Pipe,
    PipeTo,
    InsertOutput,
    AppendOutput,
    KeepPipe,
}

/// Active state while the user is typing the shell command.
pub struct ShellInputState {
    pub(crate) input: InputView,
    pub action: ShellAction,
}

pub(super) fn open_pipe(stoat: &mut Stoat) -> UpdateEffect {
    open_with(stoat, ShellAction::Pipe)
}

pub(super) fn open_pipe_to(stoat: &mut Stoat) -> UpdateEffect {
    open_with(stoat, ShellAction::PipeTo)
}

pub(super) fn open_insert_output(stoat: &mut Stoat) -> UpdateEffect {
    open_with(stoat, ShellAction::InsertOutput)
}

pub(super) fn open_append_output(stoat: &mut Stoat) -> UpdateEffect {
    open_with(stoat, ShellAction::AppendOutput)
}

pub(super) fn open_keep_pipe(stoat: &mut Stoat) -> UpdateEffect {
    open_with(stoat, ShellAction::KeepPipe)
}

fn open_with(stoat: &mut Stoat, action: ShellAction) -> UpdateEffect {
    if stoat.shell_input.is_some() {
        return UpdateEffect::None;
    }
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let input = InputView::create(ws, executor, SubmitTarget::Shell, "", "insert");
    stoat.shell_input = Some(ShellInputState { input, action });
    UpdateEffect::Redraw
}

/// Submit the shell command. Reads the typed command, then runs it
/// per-selection (or once for InsertOutput) via
/// [`crate::host::ShellHost`] and applies the operation. Returns
/// `true` when the input modal was open.
pub(crate) fn submit(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.shell_input.take() else {
        return false;
    };
    let cmd = state.input.text(stoat.active_workspace());
    let action = state.action;
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);
    if cmd.is_empty() {
        return true;
    }
    tracing::info!(target: "stoat::run", cmd = %cmd, ?action, "shell pipe");
    let shell_host = stoat.shell_host.clone();
    match action {
        ShellAction::Pipe => apply_pipe(stoat, &*shell_host, &cmd),
        ShellAction::PipeTo => apply_pipe_to(stoat, &*shell_host, &cmd),
        ShellAction::InsertOutput => apply_insert_output(stoat, &*shell_host, &cmd),
        ShellAction::AppendOutput => apply_append_output(stoat, &*shell_host, &cmd),
        ShellAction::KeepPipe => apply_keep_pipe(stoat, &*shell_host, &cmd),
    }
    true
}

/// Cancel the input modal without running the command.
pub(crate) fn cancel(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.shell_input.take() else {
        return false;
    };
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);
    true
}

/// Run `cmd` with `stdin`, answering the text it produced or why it failed.
///
/// Stderr is the output whenever the command wrote any, whatever it exited
/// with, on the reading that a command with something to say about its work
/// said it there. Only a non-zero exit that wrote **nothing** to stderr is a
/// failure, since then there is no output to take and no message to show.
///
/// `selection` is the text the op runs over. A command that ends its output
/// with a newline the selection lacked added that newline itself, so it comes
/// off along with a carriage return before it. Insert and append pipe nothing
/// but still measure against their selection.
///
/// The answer has LF line endings, the form the buffer holds, so a piece that
/// an op sizes by it matches the text that lands.
fn run_shell(
    host: &dyn crate::host::ShellHost,
    cmd: &str,
    stdin: &str,
    selection: &str,
    diff: &[(String, Option<String>)],
) -> Result<String, String> {
    let out = host
        .run(cmd, stdin.as_bytes(), None, diff)
        .map_err(|err| format!("Shell command failed: {err}"))?;
    tracing::debug!(
        target: "stoat::run",
        exit_code = out.exit_code,
        stderr_len = out.stderr.len(),
        "shell pipe finished"
    );

    let mut text = match (out.exit_code == 0, out.stderr.is_empty()) {
        (false, true) => {
            return Err(format!("Shell command failed: status {}", out.exit_code));
        },
        (_, false) => String::from_utf8_lossy(&out.stderr).into_owned(),
        (true, true) => String::from_utf8_lossy(&out.stdout).into_owned(),
    };

    if !selection.ends_with('\n') && text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    Ok(LineEnding::normalize(&text).into_owned())
}

/// Text the first selection covers.
///
/// Insert and append pipe nothing, so this is the selection their trailing
/// newline is measured against. One run feeds every selection, so one of them
/// has to set the trim, and the first in the document is the one the user
/// reads the result from. The primary is wherever a multi-cursor gesture
/// happened to leave it, which the output has nothing to do with.
fn first_selection_text(editor: &mut EditorState) -> String {
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let Some(first) = editor.selections.all_anchors().first() else {
        return String::new();
    };
    let start = buffer_snapshot.resolve_anchor(&first.start);
    let end = buffer_snapshot.resolve_anchor(&first.end);
    buffer_snapshot.rope().chunks_in_range(start..end).collect()
}

/// Where one op writes its output for one selection, and what it replaces.
///
/// The three editing ops differ in nothing else. Pipe covers the range and
/// consumes it, insert writes at the range's start and consumes nothing, and
/// append writes at its end.
struct EditSpan {
    from: usize,
    to: usize,
    deleted: usize,
    reversed: bool,
}

/// Apply `outputs` at `spans` and leave each selection over what it wrote.
///
/// The spans arrive in document order, one output apiece. Each new selection
/// runs from the edit point to the end of its output, so an op that wrote
/// nothing leaves a collapsed cursor there rather than the selection it
/// started with. The source range's direction carries over.
///
/// `primary_index` names the span whose piece takes the primary, which keeps
/// the primary on the same selection the user had rather than moving it to an
/// end of the set.
///
/// The whole set of edits is one undo step, and undoing it puts back the
/// selections the op ran over. The dispatch that opened the prompt grouped
/// against the prompt's own scratch buffer, which is gone by the time this
/// runs, so the group is opened here instead.
fn reshape(stoat: &mut Stoat, spans: Vec<EditSpan>, outputs: Vec<String>, primary_index: usize) {
    let Some(editor) = super::focused_editor_mut(stoat) else {
        return;
    };
    let buffer_id = editor.buffer_id;
    let before = editor.selections.shared_anchors();
    let Some(buffer) = stoat.active_workspace().buffers.get(buffer_id) else {
        return;
    };

    {
        // Descending, so each edit lands before the offsets of the ones still
        // to come move under it.
        let mut guard = buffer.write().expect("buffer poisoned");
        guard.begin_group(before);
        let batch: Vec<(Range<usize>, &str)> = spans
            .iter()
            .zip(&outputs)
            .rev()
            .map(|(span, out)| (span.from..span.to, out.as_str()))
            .collect();
        guard.edit_batch(&batch);
    }

    let Some(editor) = super::focused_editor_mut(stoat) else {
        return;
    };
    let new_display = editor.display_map.snapshot();
    let new_buf = new_display.buffer_snapshot();
    // Ascending this time, since the shift each piece sits at is the sum of
    // what every earlier edit added and removed.
    let pieces: Vec<Selection<Anchor>> = spans
        .iter()
        .zip(&outputs)
        .scan(0i64, |delta, (span, out)| {
            let start = (span.to as i64 + *delta) as usize - span.deleted;
            let end = start + out.len();
            *delta += out.len() as i64 - span.deleted as i64;
            Some(Selection {
                id: 0,
                start: new_buf.anchor_at(start, Bias::Right),
                end: new_buf.anchor_at(end, Bias::Right),
                reversed: span.reversed,
                goal: SelectionGoal::None,
            })
        })
        .collect();
    if pieces.is_empty() {
        return;
    }
    editor
        .selections
        .replace_with_fresh_ids_primary(pieces, primary_index, new_buf);

    // Sealed after the pieces install, so a redo lands on the selections the op
    // produced rather than the ones it started from.
    let after = editor.selections.shared_anchors();
    if let Some(buffer) = stoat.active_workspace().buffers.get(buffer_id) {
        buffer.write().expect("buffer poisoned").seal_group(after);
    }
}

fn apply_pipe(stoat: &mut Stoat, shell_host: &dyn crate::host::ShellHost, cmd: &str) {
    let diff = stoat.active_workspace().env.diff.clone();
    let Some(editor) = super::focused_editor_mut(stoat) else {
        return;
    };
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let outputs: Result<Vec<String>, String> = editor
        .selections
        .all_anchors()
        .iter()
        .map(|sel| {
            let start = buffer_snapshot.resolve_anchor(&sel.start);
            let end = buffer_snapshot.resolve_anchor(&sel.end);
            let stdin: String = rope.chunks_in_range(start..end).collect();
            run_shell(shell_host, cmd, &stdin, &stdin, &diff)
        })
        .collect();
    // The first failure ends the op before any edit, so a command that fails
    // partway leaves the buffer as it was rather than half rewritten.
    let outputs = match outputs {
        Ok(outputs) => outputs,
        Err(message) => {
            stoat.set_status(message);
            return;
        },
    };
    let Some((spans, primary_index)) =
        super::focused_editor_mut(stoat).map(|editor| edit_spans(editor, Shape::Replace))
    else {
        return;
    };
    reshape(stoat, spans, outputs, primary_index);
}

/// Which of the three shapes an op writes with.
#[derive(Copy, Clone)]
enum Shape {
    Replace,
    Insert,
    Append,
}

/// Every selection as an [`EditSpan`] under `shape`, with the primary's index.
///
/// Ordered by position, which is the order [`reshape`] reads them in and the
/// order the selections already hold.
fn edit_spans(editor: &mut EditorState, shape: Shape) -> (Vec<EditSpan>, usize) {
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let primary_index = editor.selections.primary_index();
    let spans = editor
        .selections
        .all_anchors()
        .iter()
        .map(|sel| {
            let start = buffer_snapshot.resolve_anchor(&sel.start);
            let end = buffer_snapshot.resolve_anchor(&sel.end);
            match shape {
                Shape::Replace => EditSpan {
                    from: start,
                    to: end,
                    deleted: end - start,
                    reversed: sel.reversed,
                },
                Shape::Insert => EditSpan {
                    from: start,
                    to: start,
                    deleted: 0,
                    reversed: sel.reversed,
                },
                Shape::Append => EditSpan {
                    from: end,
                    to: end,
                    deleted: 0,
                    reversed: sel.reversed,
                },
            }
        })
        .collect();
    (spans, primary_index)
}

fn apply_pipe_to(stoat: &mut Stoat, shell_host: &dyn crate::host::ShellHost, cmd: &str) {
    let diff = stoat.active_workspace().env.diff.clone();
    let Some(editor) = super::focused_editor_mut(stoat) else {
        return;
    };
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    // Pipe-to keeps no output, so the run matters only for whether it failed.
    // Stopping at the first failure leaves the rest of the selections unrun,
    // which is what tells the user the command is broken rather than the input.
    for sel in editor.selections.all_anchors() {
        let start = buffer_snapshot.resolve_anchor(&sel.start);
        let end = buffer_snapshot.resolve_anchor(&sel.end);
        let stdin: String = rope.chunks_in_range(start..end).collect();
        if let Err(message) = run_shell(shell_host, cmd, &stdin, &stdin, &diff) {
            stoat.set_status(message);
            return;
        }
    }
}

fn apply_insert_output(stoat: &mut Stoat, shell_host: &dyn crate::host::ShellHost, cmd: &str) {
    let diff = stoat.active_workspace().env.diff.clone();
    let selected = super::focused_editor_mut(stoat)
        .map(first_selection_text)
        .unwrap_or_default();
    let output = match run_shell(shell_host, cmd, "", &selected, &diff) {
        Ok(output) => output,
        Err(message) => {
            stoat.set_status(message);
            return;
        },
    };
    let Some((spans, primary_index)) =
        super::focused_editor_mut(stoat).map(|editor| edit_spans(editor, Shape::Insert))
    else {
        return;
    };
    // One run feeds every selection, so each takes a copy of the same output.
    let outputs = vec![output; spans.len()];
    reshape(stoat, spans, outputs, primary_index);
}

fn apply_append_output(stoat: &mut Stoat, shell_host: &dyn crate::host::ShellHost, cmd: &str) {
    let diff = stoat.active_workspace().env.diff.clone();
    let selected = super::focused_editor_mut(stoat)
        .map(first_selection_text)
        .unwrap_or_default();
    let output = match run_shell(shell_host, cmd, "", &selected, &diff) {
        Ok(output) => output,
        Err(message) => {
            stoat.set_status(message);
            return;
        },
    };
    let Some((spans, primary_index)) =
        super::focused_editor_mut(stoat).map(|editor| edit_spans(editor, Shape::Append))
    else {
        return;
    };
    let outputs = vec![output; spans.len()];
    reshape(stoat, spans, outputs, primary_index);
}

fn apply_keep_pipe(stoat: &mut Stoat, shell_host: &dyn crate::host::ShellHost, cmd: &str) {
    let diff = stoat.active_workspace().env.diff.clone();
    let Some(editor) = super::focused_editor_mut(stoat) else {
        return;
    };
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let old_primary = editor.selections.primary_index();
    let kept: Vec<(usize, Selection<Anchor>)> = editor
        .selections
        .all_anchors()
        .iter()
        .enumerate()
        // A selection survives whenever its run produced output, which a
        // command that exits non-zero but writes to stderr still does. The exit
        // code alone drops those, where the command did have something to say.
        .filter(|(_, sel)| {
            let start = buffer_snapshot.resolve_anchor(&sel.start);
            let end = buffer_snapshot.resolve_anchor(&sel.end);
            let stdin: String = rope.chunks_in_range(start..end).collect();
            run_shell(shell_host, cmd, &stdin, &stdin, &diff).is_ok()
        })
        .map(|(index, sel)| (index, sel.clone()))
        .collect();

    // Keeping nothing leaves no cursor at all, so the filter is refused. In
    // silence that press is indistinguishable from one that dropped nothing
    // because every selection survived.
    let Some(last) = kept.last() else {
        stoat.set_status("no selections remaining");
        return;
    };

    // The primary moves forward to the nearest survivor rather than back, so it
    // stays near where the user left it. Where every survivor sits before the
    // old primary there is nothing ahead to move to, and the last one is the
    // nearest.
    let promoted = kept
        .iter()
        .find(|(index, _)| *index >= old_primary)
        .unwrap_or(last)
        .1
        .id;

    let kept: Vec<Selection<Anchor>> = kept.into_iter().map(|(_, sel)| sel).collect();
    editor.selections.replace_with(kept, buffer_snapshot);
    editor.selections.make_primary(promoted);
}
