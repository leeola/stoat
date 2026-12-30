//! Per-keystroke completion trigger pipeline.
//!
//! [`trigger`] runs after every event in [`crate::app::Stoat::update`].
//! In insert mode with a focused editor pane it computes the cursor
//! context, decides which sources apply, and spawns a debounced
//! task on the stored [`stoat_scheduler::Executor`]. Replacing the
//! prior in-flight task drops it -- async-task cancels the dropped
//! future before its debounce timer or downstream LSP request can
//! land, which is what keeps stale responses from painting over
//! fresh ones.
//!
//! [`pump`] polls the in-flight task each render tick and writes
//! resolved [`CompletionPopup`] results onto
//! [`crate::app::Stoat::pending_completion`]. The hover pipeline
//! at `pump_lsp_hover` is the
//! local reference shape; the broader design follows
//! `references/helix/helix-term/src/handlers/completion/request.rs`.
//!
//! Suppression: pressing `Esc` while a popup is open clears the
//! popup, cancels the in-flight task, and stamps
//! [`crate::app::Stoat::last_completion_signature`] to the current
//! buffer version so the very-next [`trigger`] returns early instead
//! of immediately re-arming the request from the unchanged buffer.
//! Any actual edit bumps the buffer version, the signature mismatch
//! re-fires the trigger, and the popup comes back on the next
//! response.

use crate::{
    app::Stoat,
    buffer::{BufferId, TextBufferSnapshot},
    completion::{
        CompletionContext, CompletionItem, CompletionPopup, CompletionSource, applicable_sources,
    },
    fuzzy,
    host::{FsHost, LanguageServerFeature, LspHost, OffsetEncoding},
    keymap_state, kit_syntax,
    lsp::util,
    pane::{FocusTarget, View},
};
use lsp_types::{
    CompletionContext as LspCompletionContext, CompletionParams, CompletionTriggerKind,
    PartialResultParams, TextDocumentIdentifier, TextDocumentPositionParams,
    WorkDoneProgressParams,
};
use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat_scheduler::Task;
use stoat_text::{Point, Rope, char_is_mark, char_is_word, patch::Patch};

/// Quiet window from the most recent keystroke before a completion
/// request is dispatched. Each new keystroke replaces the in-flight
/// task and restarts the timer.
pub const COMPLETION_DEBOUNCE: Duration = Duration::from_millis(150);

/// Rows a narrow scores where it stands rather than on the blocking pool.
///
/// A narrow off the loop lands a pump later, so the keystroke that asked for it
/// paints the rows it replaces once first. Scoring a few thousand rows costs
/// less than that frame, which is what sizes this: a server answering a short
/// prefix runs to a few thousand rows, and the hop is worth arranging only for
/// a list past anything one sends.
pub const NARROW_INLINE_MAX: usize = 4_096;

/// Owned snapshot of [`CompletionContext`] for a spawned task. The
/// public context borrows from the rope and prefix; this struct
/// holds owned strings so it can outlive the trigger frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContextOwned {
    pub cursor_offset: usize,
    pub prefix: String,
    pub prefix_range: Range<usize>,
    pub path: String,
    pub text_before_cursor: String,
}

impl ContextOwned {
    pub(crate) fn as_borrowed(&self) -> CompletionContext<'_> {
        CompletionContext {
            cursor_offset: self.cursor_offset,
            prefix: &self.prefix,
            prefix_range: self.prefix_range.clone(),
            path: &self.path,
        }
    }

    /// The text from `start` to the cursor, `None` unless all of it is part of
    /// one name.
    ///
    /// A name can hold a `.` or a `-`, so it can be more than the word at the
    /// cursor. A `/` begins the name of another folder's entry.
    fn typed_from(&self, start: usize) -> Option<&str> {
        let name = self.path.rsplit('/').next()?;
        let ahead = start.checked_sub(self.cursor_offset - name.len())?;
        name.get(ahead..)
    }
}

/// Compute the cursor's completion context from a rope plus byte
/// offset. Walks back from the cursor through identifier-or-path
/// characters (alphanumeric, `_`, `/`, `.`, `-`, `~`) to determine
/// the path, whose last word is the prefix. A combining mark goes with
/// the character in front of it.
///
/// [`ContextOwned::text_before_cursor`] is the path plus the one
/// character preceding it, not the whole line. That character is what a
/// caller reads to spot a trigger character, since those (`(`, `,`, `:`)
/// are never path characters and so sit just outside it. The window stops
/// at the line start, so it never reports text from the line above.
///
/// Bounded rather than sliced from the line start because this runs on
/// every insert-mode keystroke, and a long line would otherwise cost a
/// copy of everything left of the cursor to answer a question about the
/// few characters beside it.
pub(crate) fn compute_context(rope: &Rope, cursor_offset: usize) -> ContextOwned {
    let cursor_offset = cursor_offset.min(rope.len());
    let row = rope.offset_to_point(cursor_offset).row;
    let line_start = rope.point_to_offset(Point::new(row, 0));

    let mut path_start = cursor_offset;
    let mut window_start = cursor_offset;
    for ch in rope.reversed_chars_at(cursor_offset) {
        if window_start <= line_start {
            break;
        }
        window_start -= ch.len_utf8();
        if is_word_or_path_char(ch) {
            path_start = window_start;
        } else if !char_is_mark(ch) {
            // Kept by the window so a trigger character is readable, but not
            // by the path, which is what it terminates.
            break;
        }
    }

    let path = rope.slice(path_start..cursor_offset).to_string();
    let prefix = last_word(&path).to_string();
    ContextOwned {
        cursor_offset,
        prefix_range: cursor_offset - prefix.len()..cursor_offset,
        prefix,
        path,
        text_before_cursor: rope.slice(window_start..cursor_offset).to_string(),
    }
}

/// The word that ends `path`, which is empty behind a `.`, a `-` or a `/`.
fn last_word(path: &str) -> &str {
    let ahead = path.trim_end_matches(|ch| char_is_word(ch) || char_is_mark(ch));
    path[ahead.len()..].trim_start_matches(char_is_mark)
}

fn is_word_or_path_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '/' | '.' | '-' | '~')
}

/// Stamp [`Stoat::last_completion_signature`] with the focused editor's
/// current buffer signature, so the very-next [`trigger`] sees an
/// unchanged signature and returns early instead of re-arming a request.
///
/// Called after a completion is accepted, so the text the accept just
/// inserted does not immediately reopen the popup on the next event. An
/// [`abort`] calls it too, so the popup stays closed until the next edit.
pub fn record_dismiss(stoat: &mut Stoat) {
    let Some((buffer_id, version)) = focused_buffer_signature(stoat) else {
        return;
    };
    stoat.last_completion_signature = Some((buffer_id, version));
}

/// Close the completion popup at the reader's request, as Ctrl-c does.
///
/// A live preview reverts first, so the text the reader typed comes back. The
/// request in flight goes with the popup, so its answer does not reopen it.
/// The popup returns on the next edit, as it does after an accept.
pub fn abort(stoat: &mut Stoat) {
    crate::completion::preview::revert(stoat);
    stoat.pending_completion = None;
    stoat.pending_completion_request.clear();
    stoat.pending_narrow = None;
    stoat.pending_completion_resolve.clear();
    record_dismiss(stoat);
}

/// Drop the completion state of an insert session that has ended.
///
/// The request in flight, the popup, and the tabstops of an accepted snippet
/// go. A previewed row stays in the buffer as typed text. The suppression
/// signature goes too, so the next insert session starts from a clean slate.
///
/// See also:
/// - [`abort`], which closes the popup while the session goes on.
pub(crate) fn end_session(stoat: &mut Stoat) {
    stoat.pending_completion_request.clear();
    stoat.pending_completion = None;
    stoat.completion_preview = None;
    stoat.last_completion_signature = None;
    stoat.active_snippet = None;
}

/// Per-event entry point. In insert mode with a focused
/// [`View::Editor`] pane and no modal open, computes the cursor
/// context and arms a debounced completion request. Outside that gate,
/// clears any in-flight request, the popup, and the suppression
/// signature so re-entering insert mode starts from a clean slate.
///
/// A modal input (finder, palette, isearch, ...) owns the keystream
/// while open, so completion never triggers beneath one: opening a
/// modal flows through the clearing branch and dismisses any live
/// popup.
pub fn trigger(stoat: &mut Stoat) {
    if !insert_mode_in_editor_pane(stoat) {
        end_session(stoat);
        return;
    }

    // Probed before the full snapshot, which clones the rope and allocates two
    // paths that an unchanged buffer would throw away. The popup check still
    // runs first, since a motion moves the cursor out of range without touching
    // the version the dedupe reads.
    let Some((buffer_id, buffer_version, cursor_offset)) = focused_buffer_probe(stoat) else {
        return;
    };

    let signature = (buffer_id, buffer_version);
    let seen = stoat.last_completion_signature;
    let edited = seen != Some(signature);

    // A motion moves the cursor without touching the version, so the popup has
    // to notice the cursor leaving the range it was filtered for. An edit is
    // not that case. It moves the cursor by construction, and typing on is the
    // very thing the refine below answers, so the check waits until that has
    // declined. A live preview puts the cursor past the prefix range by design.
    if !edited {
        if let Some(popup) = &stoat.pending_completion
            && cursor_left_popup(popup, cursor_offset)
            && !crate::completion::preview::is_live(stoat)
        {
            stoat.pending_completion = None;
        }
        return;
    }
    stoat.last_completion_signature = Some(signature);

    let snapshot = match focused_editor_snapshot(stoat) {
        Some(s) => s,
        None => return,
    };

    if let Some(popup) = &mut stoat.pending_completion
        && let Some((_, version)) = seen.filter(|&(id, _)| id == buffer_id)
    {
        follow_edits(popup, &snapshot.buffer.edits_since(version));
    }

    let owned = compute_context(&snapshot.buffer.visible_text, snapshot.cursor_offset);
    // Signature help asks the same question on this same event, so it reads
    // this rather than walking the rope again.
    stoat.completion_context = Some((
        (
            snapshot.buffer_id,
            snapshot.buffer_version,
            snapshot.cursor_offset,
        ),
        owned.clone(),
    ));

    let completion_hosts = crate::lsp::hosts::feature_hosts(
        stoat,
        snapshot.buffer_id,
        LanguageServerFeature::Completion,
    );

    // Any server that declared the character wants to answer it, so the
    // immediate path is open even when the language's primary server has no
    // interest in it.
    let trigger_char = owned.text_before_cursor.chars().last();
    let is_trigger_char = trigger_char.is_some_and(|ch| {
        completion_hosts
            .iter()
            .any(|(_, host)| declares_trigger(host.as_ref(), ch))
    });

    // The question of a narrow that is still on the pool was for the text before
    // this edit.
    stoat.pending_narrow = None;

    // A server that declared the character wants to answer it, so the request
    // below goes out even where the open popup has rows for the text. Until the
    // answer lands, the popup closes or narrows as it does at any other
    // character.
    match refine_open_popup(stoat, &snapshot.buffer.visible_text, &owned) {
        Refine::Fresh => {
            // The edit moved the cursor somewhere the open popup was never
            // filtered for, so it goes now rather than lingering until the
            // request it triggers lands.
            if let Some(popup) = &stoat.pending_completion
                && cursor_left_popup(popup, owned.cursor_offset)
            {
                stoat.pending_completion = None;
            }
        },
        Refine::Done(popup) => {
            stoat.pending_completion_request.clear();
            install_popup(stoat, popup);
            if !is_trigger_char {
                return;
            }
        },
        Refine::Ask { servers } if !is_trigger_char => {
            ask_again(stoat, &snapshot, owned, servers);
            return;
        },
        // The narrow is armed and the popup keeps painting what it holds until
        // it lands, which is what the pool costs.
        Refine::Narrowing if !is_trigger_char => return,
        // The request below takes the place of the narrow. The question stays,
        // so that a key that selects a row does not wait for the servers.
        Refine::Ask { .. } | Refine::Narrowing => {},
    }

    let mut sources = applicable_sources(&owned.as_borrowed());
    if is_trigger_char && !sources.contains(&CompletionSource::Lsp) {
        let at = sources
            .iter()
            .position(|s| matches!(s, CompletionSource::Word))
            .unwrap_or(sources.len());
        sources.insert(at, CompletionSource::Lsp);
    }
    if sources.is_empty() {
        stoat.pending_completion_request.clear();
        stoat.pending_completion = None;
        return;
    }

    let fs_host = stoat.fs_host.clone();
    let executor = stoat.executor.clone();
    let source_path = snapshot.source_path.as_deref();
    let home_dir = home_dir_for(source_path, stoat.env_host.var("HOME"));
    let base_dir = base_dir_for(source_path, &snapshot.git_root);

    let trigger = match trigger_char.filter(|_| is_trigger_char) {
        Some(ch) => LspTrigger::Typed(ch),
        None => LspTrigger::Invoked,
    };

    // The pieces a position is built from rather than a built one, since each
    // host needs the position in the encoding it negotiated.
    let lsp_request = (sources.contains(&CompletionSource::Lsp) && !completion_hosts.is_empty())
        .then(|| LspRequest {
            source_path: snapshot.source_path.clone(),
            cursor_offset: snapshot.cursor_offset,
            trigger,
        });

    // A trigger character skips the completion debounce, so without this the
    // position it carries would reach a server whose document is still waiting
    // on the change debounce and does not have that character yet. A debounced
    // request waits long enough that the change has already gone out, and
    // forcing it there would only defeat the quiet window.
    let pending_change = is_trigger_char
        .then(|| crate::lsp::sync::flush_pending_did_change(stoat, snapshot.buffer_id))
        .flatten();

    let task = stoat.spawn_woken(run_request(
        executor,
        owned,
        sources,
        completion_hosts,
        fs_host,
        snapshot.buffer,
        base_dir,
        home_dir,
        lsp_request,
        is_trigger_char,
        pending_change,
    ));
    stoat.pending_completion_request.arm(task);
}

/// Move `popup` by what `edits` changed in front of it, such as the letters that
/// the cursors ahead of the newest one typed.
///
/// An edit right where the popup stands is not in front of it. The first letter
/// behind a `.` goes in there, and the items are matched by it.
fn follow_edits(popup: &mut CompletionPopup, edits: &Patch<usize>) {
    let edits = edits.edits().iter();
    let ahead = edits.take_while(|edit| edit.old.end < popup.anchor_offset);
    if let Some(edit) = ahead.last() {
        popup.move_with_text(edit.old.end, edit.new.end);
    }
}

/// Whether the cursor has left the text that the items of `popup` are matched
/// by.
fn cursor_left_popup(popup: &CompletionPopup, cursor_offset: usize) -> bool {
    cursor_offset < popup.anchor_offset || cursor_offset > popup.prefix_range.end
}

/// What an open popup can do for a prefix that has grown since it was filled.
enum Refine {
    /// Nothing cached applies, so ask every source afresh.
    Fresh,
    /// The cached items answer this prefix outright.
    Done(CompletionPopup),
    /// These servers stopped early last time and are asked again. Everything
    /// else stays on the open popup and is merged back when the answer lands.
    Ask { servers: Vec<String> },
    /// The narrow was too large to score here and runs on the blocking pool.
    /// The popup stays as it is until [`pump`] installs the result.
    Narrowing,
}

/// What a landed completion request means for the open popup.
///
/// A re-ask is not a whole answer, so it cannot simply be installed. Keeping
/// the two apart is what lets the popup's own items stay where they are for the
/// whole debounce window instead of being copied out of it per keystroke.
pub enum RequestOutcome {
    /// A full fetch, which stands alone and replaces whatever is open.
    Replace(CompletionPopup),
    /// Answers from the servers that stopped early last time, already merged
    /// with what the popup held and ranked.
    Refill(Refill),
    /// The open popup's own rows, narrowed to a longer prefix.
    ///
    /// Carries no items, because the popup it was computed for still holds
    /// them. `generation` names that popup, so a narrow landing after
    /// something else installed is dropped rather than pinning rows to a list
    /// they were never scored against.
    Narrow {
        matches: Vec<(u32, u32)>,
        prefix: String,
        prefix_range: Range<usize>,
        generation: u64,
    },
}

/// A landed re-ask, as the whole list the popup takes from it.
///
/// The first `survivors` items came off the popup when the ask was armed, and
/// the rest are what the re-asked servers answered. `matches` ranks the two
/// together, on the pool, so the run loop installs rows rather than scoring
/// them.
///
/// `generation` names the popup the survivors came from. A popup gone or
/// replaced since means they describe a list that is no longer there.
pub struct Refill {
    pub items: Vec<CompletionItem>,
    pub matches: Vec<(u32, u32)>,
    pub survivors: usize,
    pub prefix: String,
    pub prefix_range: Range<usize>,
    pub incomplete: Vec<String>,
    pub generation: u64,
}

/// A narrow armed onto the blocking pool, as the question that armed it.
///
/// Held beside the task because a caller that must not wait for the pool
/// answers the question itself rather than blocking on the thread that has it.
/// The task's own answer is then redundant.
pub(crate) struct NarrowRequest {
    prefix: String,
    prefix_range: Range<usize>,
    /// The popup the narrow reads, so an answer arriving after something else
    /// installed is recognized as describing a list that is no longer there.
    generation: u64,
}

/// Decide what the open popup can do for the text in front of `owned`'s cursor.
///
/// The cached items only answer a question narrower than the one they were
/// fetched for, so the text has to have grown from the same place and to still
/// start with what it grew from. A text that shrank, moved, or diverged can
/// match items that were never fetched.
///
/// The text in front of that place has to be the same as well where an item
/// replaces it. The popup stays open while the cursor is in there, so the reader
/// can have changed it.
///
/// The text can grow past the word that the items were fetched for, as from
/// `map` to `map-in`. An item that still matches has a name of both words.
/// Without one the popup has nothing to say about the word at the cursor, which
/// is a new question.
///
/// The items are filtered as well as re-ranked, which the install path
/// deliberately does not do. A server filters for itself and its list is
/// authoritative at the moment it answered, but between answers the client is
/// what narrows, so a cached item the prefix no longer matches goes rather than
/// sinking down the list.
fn refine_open_popup(stoat: &mut Stoat, rope: &Rope, owned: &ContextOwned) -> Refine {
    let Some(popup) = &stoat.pending_completion else {
        return Refine::Fresh;
    };

    let start = popup.prefix_range.start;
    let grown = owned
        .typed_from(start)
        .filter(|typed| typed.len() > popup.prefix.len() && typed.starts_with(&popup.prefix))
        .filter(|_| is_in_front_of(rope, start, longest_lead(&popup.items)));
    let Some(typed) = grown else {
        return Refine::Fresh;
    };
    let same_word = start == owned.prefix_range.start;

    // A large narrow scores every row through nucleo, so it goes to the pool.
    // The items are shared and the index is a pair of `u32`s per row, so what
    // crosses is a refcount bump and a small vector.
    //
    // Whether any row still matches shows only once that lands. Past the end of
    // the word that is too late to ask for the word at the cursor, so there the
    // sources are asked right away.
    if popup.incomplete.is_empty() && popup.matches.len() > NARROW_INLINE_MAX {
        if !same_word {
            return Refine::Fresh;
        }
        arm_narrow(stoat, owned);
        return Refine::Narrowing;
    }

    let matches = narrowed(&popup.items, &popup.matches, typed);
    if matches.is_empty() && !same_word {
        return Refine::Fresh;
    }

    // The items carry over untouched. Only which of them match, and in what
    // order, has moved.
    let servers = popup.incomplete.clone();
    let popup = stoat
        .pending_completion
        .as_mut()
        .expect("borrowed one just above");
    popup.matches = matches;
    popup.selected_idx = None;
    popup.prefix_range = start..owned.cursor_offset;
    popup.prefix = typed.to_string();

    // A server that stopped early is re-asked, and `ask_again` does not replace
    // the popup until its request lands a debounce later, so the popup keeps its
    // items through that window. Taking it would blank the popup on most
    // keystrokes, since servers mark their lists incomplete routinely.
    //
    // Its rows narrow to what the reader has typed by now, rather than standing
    // at the prefix they were fetched for until the answer lands. The items and
    // the generation are untouched, so the landing refill still recognizes the
    // popup its survivors came from.
    if !servers.is_empty() {
        return Refine::Ask { servers };
    }
    Refine::Done(
        stoat
            .pending_completion
            .take()
            .expect("narrowed just above"),
    )
}

/// Whether `text` stands right in front of `offset`, a char boundary of `rope`.
fn is_in_front_of(rope: &Rope, offset: usize, text: &str) -> bool {
    let mut ahead = rope.reversed_chars_at(offset);
    text.chars().rev().all(|ch| ahead.next() == Some(ch))
}

/// The rows of `matches` that `prefix` still matches, ranked.
///
/// Pure and self-contained, which is what lets a caller run it on the blocking
/// pool. Nothing here reads the app or awaits.
fn narrowed(items: &[CompletionItem], matches: &[(u32, u32)], prefix: &str) -> Vec<(u32, u32)> {
    let mut narrowed = surviving(items, matches, &[], prefix);
    rank_scored(items, &mut narrowed);
    narrowed
}

/// Spawn the open popup's narrow onto the blocking pool.
///
/// Stamped with the generation of the popup it reads, which is how [`pump`]
/// tells whether the rows it comes back with still describe what is open.
///
/// Stored in the request slot like any other in-flight answer, so the next
/// keystroke replaces it and the one it supersedes is dropped rather than
/// installed.
fn arm_narrow(stoat: &mut Stoat, owned: &ContextOwned) {
    let Some(popup) = &stoat.pending_completion else {
        return;
    };
    let items = popup.items.clone();
    let matches = popup.matches.clone();
    let generation = stoat.completion_generation;
    let prefix = owned.prefix.clone();
    let prefix_range = owned.prefix_range.clone();

    let task = stoat.executor.spawn_blocking({
        let prefix = prefix.clone();
        let prefix_range = prefix_range.clone();
        move || RequestOutcome::Narrow {
            matches: narrowed(&items, &matches, &prefix),
            prefix,
            prefix_range,
            generation,
        }
    });
    stoat.pending_completion_request.arm(task);
    stoat.pending_narrow = Some(NarrowRequest {
        prefix,
        prefix_range,
        generation,
    });
}

/// The rows of `matches` that `prefix` still matches, in the order they were
/// given, rescored against it.
///
/// Rows naming a server in `stale` are dropped whatever they score. That server
/// is being asked again, and its own answer supersedes what it said before.
///
/// Scoring and filtering are the same pass because the score is what decides
/// the match. A caller that ranks what comes back therefore has its scores
/// already and does not go over the haystacks twice.
///
/// Narrows the index rather than the items, so a keystroke over a large popup
/// moves a pair of `u32`s per row rather than a struct of four `String`s.
fn surviving(
    items: &[CompletionItem],
    matches: &[(u32, u32)],
    stale: &[String],
    prefix: &str,
) -> Vec<(u32, u32)> {
    let fresh = without_stale(items, matches, stale);

    let rows: Vec<&CompletionItem> = fresh
        .iter()
        .map(|&(index, _)| &items[index as usize])
        .collect();

    scores_for(&rows, prefix)
        .into_iter()
        .zip(&fresh)
        .filter_map(|(score, &(index, _))| Some((index, score?)))
        .collect()
}

/// The rows of `matches` whose item names no server in `stale`, in the order
/// they were given and with the scores they came with.
///
/// For a caller whose rows already answer the prefix, where [`surviving`] scores
/// them against it as it filters.
fn without_stale(
    items: &[CompletionItem],
    matches: &[(u32, u32)],
    stale: &[String],
) -> Vec<(u32, u32)> {
    matches
        .iter()
        .copied()
        .filter(|&(index, _)| {
            items[index as usize]
                .server
                .as_deref()
                .is_none_or(|name| !stale.iter().any(|s| s == name))
        })
        .collect()
}

/// Every item as a match row, scored against `prefix`, keeping the ones it does
/// not match at zero.
///
/// A fresh popup shows everything its sources answered. A server filters for
/// itself and offers items whose labels the prefix does not match, so dropping
/// them here would hide answers it meant the reader to see. Narrowing a popup
/// already open is [`surviving`], which does drop them.
fn all_matches(items: &[CompletionItem], prefix: &str) -> Vec<(u32, u32)> {
    let rows: Vec<&CompletionItem> = items.iter().collect();
    scores_for(&rows, prefix)
        .into_iter()
        .enumerate()
        .map(|(index, score)| (index as u32, score.unwrap_or(0)))
        .collect()
}

/// Ask `servers` again for a prefix they answered incompletely, leaving the
/// items held from everywhere else on the open popup until the answer lands.
///
/// Re-requesting everything would throw away answers that are still good, and
/// leaving the server out would leave the popup permanently short of what it
/// has to offer. The debounce stays, so typing through several characters asks
/// once rather than once a keystroke.
fn ask_again(
    stoat: &mut Stoat,
    snapshot: &EditorSnapshot,
    owned: ContextOwned,
    servers: Vec<String>,
) {
    let hosts: Vec<(String, Arc<dyn LspHost>)> = crate::lsp::hosts::feature_hosts(
        stoat,
        snapshot.buffer_id,
        LanguageServerFeature::Completion,
    )
    .into_iter()
    .filter(|(name, _)| servers.iter().any(|wanted| wanted == name))
    .collect();

    // Unbuilt, so each host is asked in the encoding it negotiated rather than
    // in whatever the first of them uses.
    let request = LspRequest {
        source_path: snapshot.source_path.clone(),
        cursor_offset: snapshot.cursor_offset,
        trigger: LspTrigger::Incomplete,
    };

    let Some(request) = (!hosts.is_empty() && snapshot.source_path.is_some()).then_some(request)
    else {
        // The server is no longer there to ask, so the popup's own items are all
        // of it. Its rows already answer the grown prefix, and what its answer
        // would have superseded goes with it. The items carry over as they are.
        stoat.pending_completion_request.clear();
        if let Some(mut popup) = stoat.pending_completion.take() {
            popup.matches = without_stale(&popup.items, &popup.matches, &servers);
            popup.incomplete.clear();
            install_popup(stoat, popup);
        }
        return;
    };

    // Taken here rather than where the answer lands, so the clone covers the
    // rows the re-ask does not replace instead of every item, and falls outside
    // the turn that paints them. The items travel owned, leaving the popup the
    // only holder of its `Arc`, which is what lets a resolve landing inside the
    // window edit the list in place.
    //
    // The rows already answer this prefix, since `refine_open_popup` narrowed
    // them to it, so what is left is dropping the servers being asked again.
    let survivors: Vec<CompletionItem> = match &stoat.pending_completion {
        Some(popup) => without_stale(&popup.items, &popup.matches, &servers)
            .into_iter()
            .map(|(index, _)| popup.items[index as usize].clone())
            .map(|item| behind_word_of(popup, item, &owned.prefix))
            .collect(),
        None => Vec::new(),
    };
    let generation = stoat.completion_generation;

    let executor = stoat.executor.clone();
    let buffer = snapshot.buffer.clone();
    let task = stoat.spawn_woken(async move {
        executor.timer(COMPLETION_DEBOUNCE).await;

        let mut fresh: Vec<CompletionItem> = Vec::new();
        let mut incomplete = Vec::new();
        for (name, host) in &hosts {
            let encoding = host.offset_encoding();
            let Some(params) = build_lsp_params(
                request.source_path.as_deref(),
                &buffer.visible_text,
                request.cursor_offset,
                encoding,
                Some(host_context(host.as_ref(), request.trigger)),
            ) else {
                continue;
            };
            let (raw, complete) = crate::completion::lsp::fetch(host.as_ref(), params).await;

            if !complete {
                incomplete.push(name.clone());
            }

            let server: Arc<str> = Arc::from(name.as_str());
            fresh.extend(
                executor
                    .spawn_blocking({
                        let owned = owned.clone();
                        let buffer = buffer.clone();
                        move || {
                            let ctx = owned.as_borrowed();
                            crate::completion::lsp::translate_all(
                                raw, &ctx, &buffer, &server, encoding,
                            )
                        }
                    })
                    .await,
            );
        }

        // Ranked here, where the first answer ranks too, so what reaches the run
        // loop is a list and its order rather than a list to score.
        let survivor_count = survivors.len();
        let (items, matches) = executor
            .spawn_blocking({
                let prefix = owned.prefix.clone();
                move || {
                    let mut items = survivors;
                    items.extend(fresh);
                    let matches = rank_by_prefix(&items, &prefix);
                    (items, matches)
                }
            })
            .await;

        RequestOutcome::Refill(Refill {
            items,
            matches,
            survivors: survivor_count,
            prefix: owned.prefix,
            prefix_range: owned.prefix_range,
            incomplete,
            generation,
        })
    });
    stoat.pending_completion_request.arm(task);
}

/// `item` of `popup`, for a popup whose prefix is `word`, the word at the
/// cursor.
///
/// The prefix of `popup` can hold a word in front of that one, as the `map-` of
/// `map-in`. The item is still matched by it, so it goes to the item's lead.
fn behind_word_of(popup: &CompletionPopup, mut item: CompletionItem, word: &str) -> CompletionItem {
    let ahead = popup.prefix.strip_suffix(word).unwrap_or_default();
    if !ahead.is_empty() {
        item.lead.get_or_insert_default().push_str(ahead);
    }
    item
}

/// Where a popup of `items` stands when its prefix starts at `prefix_start`,
/// which is the start of the text that they are matched by.
fn anchor_of(items: &[CompletionItem], prefix_start: usize) -> usize {
    prefix_start.saturating_sub(longest_lead(items).len())
}

/// The longest lead of `items`. The others are the end of it, since all of them
/// stop at the same prefix.
fn longest_lead(items: &[CompletionItem]) -> &str {
    let leads = items.iter().filter_map(|item| item.lead.as_deref());
    leads.max_by_key(|lead| lead.len()).unwrap_or_default()
}

/// Install `popup` as the current one, or clear the popup when it came out
/// empty, the way a landed request does.
///
/// Empty means it shows no rows, not that it holds no items. A narrowed popup
/// keeps every item it was fetched with and shows only the ones the prefix
/// still matches, so a prefix that matches none of them is what closes it.
fn install_popup(stoat: &mut Stoat, popup: CompletionPopup) {
    if popup.is_empty() {
        stoat.pending_completion = None;
    } else {
        stoat.completion_generation = stoat.completion_generation.wrapping_add(1);
        stoat.pending_completion = Some(popup);
    }
    crate::completion::resolve::arm_completion_resolve(stoat);
}

/// Install a re-ask's answer over the popup it was asked for.
///
/// The answer arrives ranked, so nothing is scored here. A popup gone or
/// replaced while the ask was in flight leaves its survivors describing a list
/// that is no longer there, and only the fresh rows install. Reviving the rest
/// would undo an accept or a dismissal.
pub fn install_refill(stoat: &mut Stoat, refill: Refill) {
    let Refill {
        items,
        matches,
        survivors,
        prefix,
        prefix_range,
        incomplete,
        generation,
    } = refill;

    let held =
        stoat.pending_completion.take().is_some() && stoat.completion_generation == generation;
    let (items, matches) = match held {
        true => (items, matches),
        false => fresh_alone(items, matches, survivors),
    };

    install_popup(
        stoat,
        CompletionPopup {
            anchor_offset: anchor_of(&items, prefix_range.start),
            items: items.into(),
            matches,
            selected_idx: None,
            prefix_range,
            prefix,
            incomplete,
        },
    );
}

/// The fresh half of a ranked refill, with its rows re-based onto it.
///
/// A ranking is a total order, so dropping the survivors leaves what is left in
/// the order the pool put it in and nothing needs scoring again.
fn fresh_alone(
    mut items: Vec<CompletionItem>,
    matches: Vec<(u32, u32)>,
    survivors: usize,
) -> (Vec<CompletionItem>, Vec<(u32, u32)>) {
    let fresh = items.split_off(survivors.min(items.len()));
    let rows = matches
        .into_iter()
        .filter_map(|(index, score)| Some(((index as usize).checked_sub(survivors)? as u32, score)))
        .collect();
    (fresh, rows)
}

/// Show the rows a narrow came back with, provided they still describe the
/// open popup. Returns `true` when the popup changed.
///
/// `generation` names the popup the rows were scored against. Anything
/// installed since gave the popup a different item list, and rows indexing the
/// old one name whatever now sits at those positions. The keystroke that
/// asked for this narrow has already asked for another against the popup that
/// replaced it.
fn install_narrow(
    stoat: &mut Stoat,
    matches: Vec<(u32, u32)>,
    prefix: String,
    prefix_range: Range<usize>,
    generation: u64,
) -> bool {
    if stoat.completion_generation != generation {
        return false;
    }
    // Answered, so nothing is left for a keystroke to answer itself.
    stoat.pending_narrow = None;
    let Some(popup) = stoat.pending_completion.take() else {
        return false;
    };

    install_popup(
        stoat,
        CompletionPopup {
            matches,
            selected_idx: None,
            prefix_range,
            prefix,
            ..popup
        },
    );
    true
}

/// Land an in-flight narrow before something reads the popup's rows.
///
/// A narrow on the pool lands a pump later, so a keystroke that arrives inside
/// that window reads the rows it replaces. This does the narrow here instead,
/// which is cheaper than the wait and is why the request is kept beside the
/// task.
///
/// Nothing happens without a narrow to land. A fetch is a server round trip, and
/// no keystroke waits on one.
pub fn settle_pending_narrow(stoat: &mut Stoat) {
    let Some(request) = stoat.pending_narrow.take() else {
        return;
    };
    if stoat.completion_generation != request.generation {
        return;
    }
    let Some(popup) = stoat.pending_completion.take() else {
        return;
    };

    // An armed narrow answers the same question, so its answer is redundant. A
    // request to the servers in its place would replace the rows that the
    // keystroke reads.
    stoat.pending_completion_request.clear();

    install_popup(
        stoat,
        CompletionPopup {
            matches: narrowed(&popup.items, &popup.matches, &request.prefix),
            selected_idx: None,
            prefix_range: request.prefix_range,
            prefix: request.prefix,
            ..popup
        },
    );
}

/// Apply a landed outcome to the open popup.
fn resolve_outcome(stoat: &mut Stoat, outcome: RequestOutcome) -> bool {
    match outcome {
        RequestOutcome::Replace(popup) => {
            install_popup(stoat, popup);
            true
        },
        RequestOutcome::Refill(refill) => {
            install_refill(stoat, refill);
            true
        },
        RequestOutcome::Narrow {
            matches,
            prefix,
            prefix_range,
            generation,
        } => install_narrow(stoat, matches, prefix, prefix_range, generation),
    }
}

/// Poll the in-flight completion task. On `Ready` resolves its
/// [`RequestOutcome`] against [`Stoat::pending_completion`], installing a full
/// answer outright and merging a re-ask into what is open. Returns `true` when
/// the popup state changed, mirroring the convention used by the
/// other LSP pumps so the render loop can drive both for free.
pub fn pump(stoat: &mut Stoat) -> bool {
    let Some(outcome) = stoat.pending_completion_request.poll(&stoat.redraw_notify) else {
        return false;
    };
    resolve_outcome(stoat, outcome)
}

/// The focused editor's buffer and cursor, read in one pass.
pub(crate) struct EditorSnapshot {
    /// The whole snapshot rather than its rope, since the sources anchor their
    /// replace ranges against the fragment tree they read them off.
    pub(crate) buffer: TextBufferSnapshot,
    cursor_offset: usize,
    buffer_id: BufferId,
    buffer_version: u64,
    source_path: Option<PathBuf>,
    git_root: PathBuf,
}

/// Whether what is typed goes into the text that the focused split pane shows.
///
/// A popup that no key asks for opens at the cursor of that text, so it asks this
/// first. A prompt, a query or a grid can take the keys in insert mode while the
/// pane still shows the text.
pub(crate) fn insert_mode_in_editor_pane(stoat: &Stoat) -> bool {
    if stoat.focused_mode() != "insert" {
        return false;
    }
    // A modal input (finder, palette, isearch, rename, ...) is an off-pane
    // InputView that leaves `ws.focus` on the editor, so the mode and focus
    // checks below still pass while one is open. It owns the keystream, so no
    // popup must arm from the editor's cursor beneath it.
    if keymap_state::modal_predicate(stoat).is_some() {
        return false;
    }
    let ws = stoat.active_workspace();
    let FocusTarget::SplitPane = ws.focus else {
        return false;
    };
    let pane_id = ws.panes.focus();
    // A query hosted behind a Structured Text pane takes the keys while the
    // pane still shows the text, and completion reads the pane's editor, so a
    // popup arms only where the two agree, as a table view's query arms none.
    match ws.panes.pane(pane_id).view {
        View::Editor(editor_id) => ws.pane_editor(editor_id) == Some(editor_id),
        _ => false,
    }
}

/// The focused editor's [`EditorSnapshot`], or `None` when the focus is not an
/// editor pane.
pub(crate) fn focused_editor_snapshot(stoat: &Stoat) -> Option<EditorSnapshot> {
    let ws = stoat.active_workspace();
    let FocusTarget::SplitPane = ws.focus else {
        return None;
    };
    let pane_id = ws.panes.focus();
    let View::Editor(editor_id) = ws.panes.pane(pane_id).view else {
        return None;
    };
    let editor = ws.editors.get(editor_id)?;
    let sel = editor.selections.newest_anchor();
    let buffer_id = editor.buffer_id;
    let buffer = ws.buffers.get(buffer_id)?;
    let guard = buffer.read().expect("buffer lock");
    let tail_off = guard.resolve_anchor(&sel.tail());
    let head_off = guard.resolve_anchor(&sel.head());
    let cursor_offset = stoat_text::cursor_offset(guard.rope(), tail_off, head_off);
    let buffer_snapshot = guard.snapshot.clone();
    let buffer_version = guard.version();
    drop(guard);
    let source_path = ws.buffers.path_for(buffer_id).map(Path::to_path_buf);
    Some(EditorSnapshot {
        buffer: buffer_snapshot,
        cursor_offset,
        buffer_id,
        buffer_version,
        source_path,
        git_root: ws.git_root.clone(),
    })
}

fn focused_buffer_signature(stoat: &Stoat) -> Option<(BufferId, u64)> {
    let (buffer_id, version, _) = focused_buffer_probe(stoat)?;
    Some((buffer_id, version))
}

/// The focused editor's `(buffer_id, version, cursor_offset)`.
///
/// What [`focused_editor_snapshot`] reads to decide whether the event is worth
/// answering at all, without the rope clone and two path allocations it also
/// makes. Runs on every insert-mode keystroke, most of which the dedupe it
/// feeds discards.
pub(crate) fn focused_buffer_probe(stoat: &Stoat) -> Option<(BufferId, u64, usize)> {
    let ws = stoat.active_workspace();
    let FocusTarget::SplitPane = ws.focus else {
        return None;
    };
    let pane_id = ws.panes.focus();
    let View::Editor(editor_id) = ws.panes.pane(pane_id).view else {
        return None;
    };
    let editor = ws.editors.get(editor_id)?;
    let sel = editor.selections.newest_anchor();
    let buffer = ws.buffers.get(editor.buffer_id)?;
    let guard = buffer.read().expect("buffer lock");
    let tail_off = guard.resolve_anchor(&sel.tail());
    let head_off = guard.resolve_anchor(&sel.head());
    Some((
        editor.buffer_id,
        guard.version(),
        stoat_text::cursor_offset(guard.rope(), tail_off, head_off),
    ))
}

/// The context the completion trigger computed for this event, when the buffer
/// and cursor have not moved since.
///
/// Both triggers run on the same event and ask the same question, so the second
/// one walking the rope again is pure repetition.
pub(crate) fn cached_context(
    stoat: &Stoat,
    buffer_id: BufferId,
    version: u64,
    cursor_offset: usize,
) -> Option<ContextOwned> {
    let (key, context) = stoat.completion_context.as_ref()?;
    (*key == (buffer_id, version, cursor_offset)).then(|| context.clone())
}

/// The folder a relative path in the file at `source_path` is completed from,
/// which is `git_root` for a buffer with no file.
///
/// A Kit query reads its paths from the workspace root wherever the query is
/// stored, so a Kit file's paths start at `git_root` as well.
fn base_dir_for(source_path: Option<&Path>, git_root: &Path) -> PathBuf {
    source_path
        .filter(|path| !kit_syntax::is_kit_path(path))
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| git_root.to_path_buf())
}

/// The folder `~/` stands for in the file at `source_path`, where `home` is the
/// user's.
///
/// A Kit query reads `~/` as a folder of the workspace root, so a Kit file has
/// no home folder to complete from.
fn home_dir_for(source_path: Option<&Path>, home: Option<String>) -> Option<PathBuf> {
    home.filter(|_| !source_path.is_some_and(kit_syntax::is_kit_path))
        .map(PathBuf::from)
}

/// Whether `host` declared `ch` among its completion trigger characters.
///
/// Typing one fires completion immediately instead of waiting out the prefix
/// debounce. Each declared trigger is a single character (`.`, `:`), so a
/// longer one matches nothing.
fn declares_trigger(host: &dyn LspHost, ch: char) -> bool {
    host.capabilities()
        .completion_provider
        .as_ref()
        .and_then(|provider| provider.trigger_characters.as_ref())
        .is_some_and(|triggers| {
            triggers
                .iter()
                .any(|trigger| trigger.len() == ch.len_utf8() && trigger.starts_with(ch))
        })
}

/// Why a completion request went out.
///
/// Left unresolved because the answer is per server. The same keystroke is a
/// trigger character to a server that declared it and a plain invocation to one
/// that did not. Telling a server it triggered on a character it never asked
/// for invites an answer it withholds otherwise.
#[derive(Clone, Copy)]
enum LspTrigger {
    /// Nothing a server declared was typed, so every server is asked outright.
    Invoked,
    /// This character was typed and at least one server declared it.
    Typed(char),
    /// A re-ask of the servers that stopped early on the last answer.
    Incomplete,
}

/// The context `host` is asked with, resolved against its own declarations.
fn host_context(host: &dyn LspHost, trigger: LspTrigger) -> LspCompletionContext {
    let invoked = LspCompletionContext {
        trigger_kind: CompletionTriggerKind::INVOKED,
        trigger_character: None,
    };
    match trigger {
        LspTrigger::Invoked => invoked,
        LspTrigger::Incomplete => LspCompletionContext {
            trigger_kind: CompletionTriggerKind::TRIGGER_FOR_INCOMPLETE_COMPLETIONS,
            trigger_character: None,
        },
        LspTrigger::Typed(ch) if declares_trigger(host, ch) => LspCompletionContext {
            trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
            trigger_character: Some(ch.to_string()),
        },
        LspTrigger::Typed(_) => invoked,
    }
}

/// What a completion request needs to build its position, held unbuilt so each
/// host can have it in the encoding that host negotiated.
struct LspRequest {
    source_path: Option<PathBuf>,
    cursor_offset: usize,
    trigger: LspTrigger,
}

fn build_lsp_params(
    source_path: Option<&Path>,
    rope: &Rope,
    cursor_offset: usize,
    encoding: OffsetEncoding,
    context: Option<LspCompletionContext>,
) -> Option<CompletionParams> {
    let path = source_path?;
    let uri = util::path_to_uri(path)?;
    let position = util::byte_offset_to_lsp_pos(rope, cursor_offset, encoding);
    Some(CompletionParams {
        text_document_position: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri },
            position,
        },
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: PartialResultParams::default(),
        context,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_request(
    executor: stoat_scheduler::Executor,
    owned: ContextOwned,
    sources: Vec<CompletionSource>,
    completion_hosts: Vec<(String, Arc<dyn LspHost>)>,
    fs_host: Arc<dyn FsHost>,
    buffer: TextBufferSnapshot,
    base_dir: PathBuf,
    home_dir: Option<PathBuf>,
    lsp_request: Option<LspRequest>,
    immediate: bool,
    pending_change: Option<Task<()>>,
) -> RequestOutcome {
    // The server has to have the edit this position was measured after before
    // the request naming that position goes out.
    if let Some(pending_change) = pending_change {
        pending_change.await;
    }
    if !immediate {
        executor.timer(COMPLETION_DEBOUNCE).await;
    }

    // Started before the sources are walked, so the whole-rope scan runs beside
    // the LSP round trips rather than after the last of them has landed. Word is
    // the last source when it applies, so appending its items once the loop is
    // done leaves them exactly where walking in order would have put them.
    //
    // A request the next keystroke replaces may now have started a scan whose
    // answer nobody reads. That is the cost of taking the scan off the critical
    // path of every request that does complete.
    debug_assert!(
        sources.last() == Some(&CompletionSource::Word)
            || !sources.contains(&CompletionSource::Word),
        "word items are appended after the loop, so word has to be the last source",
    );
    let words = sources.contains(&CompletionSource::Word).then(|| {
        executor.spawn_blocking({
            let owned = owned.clone();
            let buffer = buffer.clone();
            move || {
                let ctx = owned.as_borrowed();
                crate::completion::word::fetch(&ctx, &buffer)
            }
        })
    });

    let mut items: Vec<CompletionItem> = Vec::new();
    let mut incomplete: Vec<String> = Vec::new();
    for source in &sources {
        match source {
            CompletionSource::Path => {
                // A `read_dir` and a `file_type` per entry, which is tens of
                // milliseconds over a directory holding a build's output and
                // longer against a cold cache or a network mount. The
                // scheduler pumps this future on the run-loop thread, so the
                // listing goes to the pool as the word scan does.
                //
                // Awaited in place rather than started early, since the items
                // belong where the source order puts them.
                items.extend(
                    executor
                        .spawn_blocking({
                            let owned = owned.clone();
                            let buffer = buffer.clone();
                            let fs_host = fs_host.clone();
                            let base_dir = base_dir.clone();
                            let home_dir = home_dir.clone();
                            move || {
                                let ctx = owned.as_borrowed();
                                crate::completion::path::fetch(
                                    &ctx,
                                    &buffer,
                                    fs_host.as_ref(),
                                    &base_dir,
                                    home_dir.as_deref(),
                                )
                            }
                        })
                        .await,
                );
            },
            CompletionSource::Lsp => {
                if let Some(request) = &lsp_request {
                    for (name, host) in &completion_hosts {
                        // Built per host: the position and the edits that come
                        // back are both in the encoding this host negotiated.
                        let encoding = host.offset_encoding();
                        let Some(params) = build_lsp_params(
                            request.source_path.as_deref(),
                            &buffer.visible_text,
                            request.cursor_offset,
                            encoding,
                            Some(host_context(host.as_ref(), request.trigger)),
                        ) else {
                            continue;
                        };
                        let (raw, complete) =
                            crate::completion::lsp::fetch(host.as_ref(), params).await;

                        if !complete {
                            incomplete.push(name.clone());
                        }

                        // Translating a large answer costs several string
                        // clones, two anchors, and two rope descents per item.
                        // The scheduler pumps this future on the run-loop
                        // thread, so the walk goes to the pool as the word
                        // source above already does.
                        let server: Arc<str> = Arc::from(name.as_str());
                        items.extend(
                            executor
                                .spawn_blocking({
                                    let owned = owned.clone();
                                    let buffer = buffer.clone();
                                    move || {
                                        let ctx = owned.as_borrowed();
                                        crate::completion::lsp::translate_all(
                                            raw, &ctx, &buffer, &server, encoding,
                                        )
                                    }
                                })
                                .await,
                        );
                    }
                }
            },
            // Spawned ahead of this loop and collected below.
            CompletionSource::Word => {},
        }
    }

    if let Some(words) = words {
        items.extend(words.await);
    }

    // Scores every item against the prefix and sorts, so it follows the size of
    // the whole answer rather than what the popup shows. The last stretch of
    // work here, and the last one that belonged on the run loop.
    let (items, matches) = executor
        .spawn_blocking({
            let prefix = owned.prefix.clone();
            move || {
                let matches = rank_by_prefix(&items, &prefix);
                (items, matches)
            }
        })
        .await;

    RequestOutcome::Replace(CompletionPopup {
        anchor_offset: anchor_of(&items, owned.prefix_range.start),
        items: items.into(),
        matches,
        selected_idx: None,
        prefix_range: owned.prefix_range,
        prefix: owned.prefix,
        incomplete,
    })
}

/// Order `items` by how well each answers `prefix`.
///
/// Sources are fetched one after another and concatenated, so left alone the
/// popup leads with whichever source happened to run first rather than with
/// whatever best matches what the reader typed.
///
/// Items are scored on their `filterText` where a server gave one and their
/// label otherwise, that field existing precisely for servers that want
/// matching done against something other than what they display.
///
/// Nothing is dropped. A server filters for itself and can offer an item whose
/// label the prefix does not match, so the ones that do not score keep their
/// order behind the ones that do rather than disappearing.
///
/// An empty prefix scores nothing, as behind the `.` of a member access. The
/// servers' `sortText` alone then orders their items.
pub fn rank_by_prefix(items: &[CompletionItem], prefix: &str) -> Vec<(u32, u32)> {
    let mut matches = all_matches(items, prefix);
    rank_scored(items, &mut matches);
    matches
}

/// Order `matches` by their servers' sort text, then by score descending.
///
/// The score rides in the match rows, so scoring happens before the ordering
/// rather than between its two passes. A caller that already knows what its
/// candidates scored does not have to score them again to rank them.
fn rank_scored(items: &[CompletionItem], matches: &mut [(u32, u32)]) {
    sort_by_sort_text(items, matches);

    // Stable, so rows the score cannot separate keep what the sort-text pass
    // left them in, and everything else keeps the order its source produced.
    matches.sort_by_key(|&(_, score)| std::cmp::Reverse(score));
}

/// What each item scores against `prefix`, `None` where it does not match.
///
/// A match scoring zero and no match at all are different answers, and the
/// refine path drops on the second, so they stay apart here rather than
/// collapsing onto zero.
fn scores_for(items: &[&CompletionItem], prefix: &str) -> Vec<Option<u32>> {
    // Items of one source and one lead share their pattern, and a large answer
    // has few leads.
    let mut groups: HashMap<_, Vec<usize>> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        let group = groups.entry((item.source, item.lead.as_deref()));
        group.or_default().push(index);
    }

    let mut out = vec![None; items.len()];
    for group in groups.into_values() {
        // Without usable atoms nothing is being asked and nothing is rejected.
        let Some(pattern) = items[group[0]].pattern(prefix) else {
            for index in group {
                out[index] = Some(0);
            }
            continue;
        };
        let texts = group
            .iter()
            .map(|&index| (index, items[index].match_text()));
        for (index, score) in fuzzy::score_only(&pattern, texts) {
            out[index] = Some(score);
        }
    }
    out
}

/// Put the rows carrying a `sortText` in that order among themselves, leaving
/// every other row where it is.
///
/// Only LSP items have one, so ordering the whole list by it would have to
/// decide how an item with a sort text ranks against an item without, and any
/// answer to that shuffles items across sources for no reason. Confining the
/// reorder to the rows that have one asks no such question.
fn sort_by_sort_text(items: &[CompletionItem], matches: &mut [(u32, u32)]) {
    let slots: Vec<usize> = (0..matches.len())
        .filter(|&slot| sort_text(&items[matches[slot].0 as usize]).is_some())
        .collect();
    if slots.len() < 2 {
        return;
    }

    let mut sorted: Vec<(u32, u32)> = slots.iter().map(|&slot| matches[slot]).collect();
    sorted.sort_by(|a, b| {
        sort_text(&items[a.0 as usize])
            .cmp(&sort_text(&items[b.0 as usize]))
            .then(a.0.cmp(&b.0))
    });

    for (slot, row) in slots.into_iter().zip(sorted) {
        matches[slot] = row;
    }
}

fn sort_text(item: &CompletionItem) -> Option<&str> {
    item.lsp_item
        .as_ref()
        .and_then(|lsp| lsp.sort_text.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rope(s: &str) -> Rope {
        Rope::from(s)
    }

    #[test]
    fn empty_buffer_yields_empty_prefix() {
        let r = rope("");
        let ctx = compute_context(&r, 0);
        assert_eq!(ctx.prefix, "");
        assert_eq!(ctx.prefix_range, 0..0);
        assert_eq!(ctx.text_before_cursor, "");
    }

    #[test]
    fn identifier_prefix_at_end_of_line() {
        let r = rope("let foo");
        let ctx = compute_context(&r, 7);
        assert_eq!(ctx.prefix, "foo");
        assert_eq!(ctx.prefix_range, 4..7);
        assert_eq!(
            ctx.text_before_cursor, " foo",
            "the window is the prefix plus the character that ended it",
        );
    }

    /// The character before an empty prefix is the one a caller reads to spot a
    /// trigger character, and trigger characters are exactly the ones a prefix
    /// stops at, so the window has to reach one past it.
    #[test]
    fn a_trigger_character_is_inside_the_window_past_an_empty_prefix() {
        let r = rope("foo(");
        let ctx = compute_context(&r, 4);
        assert_eq!(ctx.prefix, "");
        assert_eq!(ctx.text_before_cursor, "(");
        assert_eq!(ctx.text_before_cursor.chars().last(), Some('('));
    }

    /// The walk stops with the path, so the cost of a keystroke does not grow
    /// with how far along the line the cursor sits.
    #[test]
    fn a_long_line_does_not_widen_the_window() {
        let mut line = "x".repeat(10_000);
        line.push_str(" foo");
        let r = rope(&line);
        let ctx = compute_context(&r, r.len());
        assert_eq!(ctx.prefix, "foo");
        assert_eq!(ctx.text_before_cursor, " foo");
    }

    #[test]
    fn path_shaped_prefix_walks_back_through_slashes_and_dots() {
        let r = rope("let p = ./src/lib");
        let ctx = compute_context(&r, r.len());
        assert_eq!(ctx.path, "./src/lib");
        assert_eq!((ctx.prefix.as_str(), ctx.prefix_range), ("lib", 14..17));
    }

    #[test]
    fn dot_slash_prefix_is_path_shaped() {
        let r = rope("./");
        let ctx = compute_context(&r, 2);
        assert_eq!(ctx.path, "./");
        assert_eq!((ctx.prefix.as_str(), ctx.prefix_range), ("", 2..2));
    }

    #[test]
    fn the_prefix_is_the_last_word_of_the_path() {
        for (path, word) in [
            ("foo.ba", "ba"),
            ("foo.", ""),
            ("well-kn", "kn"),
            ("~fl", "fl"),
            ("x.\u{301}ba", "ba"),
            ("a.b/my-file.tx", "tx"),
        ] {
            assert_eq!(last_word(path), word, "{path} should end in {word:?}");
        }
    }

    #[test]
    fn the_text_typed_from_an_offset_stays_in_one_name() {
        let r = rope("a b/my-file.tx");
        let ctx = compute_context(&r, r.len());
        assert_eq!(
            [4, 7, 12, 14, 3, 1, 15].map(|start| ctx.typed_from(start)),
            [
                Some("my-file.tx"),
                Some("file.tx"),
                Some("tx"),
                Some(""),
                None,
                None,
                None
            ],
        );
    }

    #[test]
    fn cursor_at_buffer_start_yields_empty_prefix() {
        let r = rope("foo");
        let ctx = compute_context(&r, 0);
        assert_eq!(ctx.prefix, "");
        assert_eq!(ctx.prefix_range, 0..0);
    }

    #[test]
    fn cursor_after_whitespace_yields_empty_prefix() {
        let r = rope("foo ");
        let ctx = compute_context(&r, 4);
        assert_eq!(ctx.prefix, "");
        assert_eq!(ctx.prefix_range, 4..4);
    }

    #[test]
    fn second_line_uses_line_relative_text_before_cursor() {
        let r = rope("first line\nsecond foo");
        let cursor = r.len();
        let ctx = compute_context(&r, cursor);
        assert_eq!(ctx.prefix, "foo");
        assert_eq!(ctx.text_before_cursor, " foo");
        let prefix_byte_len = "foo".len();
        assert_eq!(ctx.prefix_range, (cursor - prefix_byte_len)..cursor);

        // At column zero the window has nowhere on this line to reach, and it
        // must not reach into the line above.
        let start_of_second = "first line\n".len();
        let at_line_start = compute_context(&r, start_of_second);
        assert_eq!(at_line_start.prefix, "");
        assert_eq!(at_line_start.text_before_cursor, "");
    }

    #[test]
    fn multibyte_chars_keep_prefix_on_codepoint_boundaries() {
        let r = rope("résumé");
        let ctx = compute_context(&r, r.len());
        assert_eq!(ctx.prefix, "résumé");
        assert_eq!(ctx.prefix_range, 0..r.len());
    }

    #[test]
    fn a_combining_mark_goes_with_the_character_in_front_of_it() {
        let context = |text: &str| {
            let ctx = compute_context(&rope(text), text.len());
            (ctx.path, ctx.text_before_cursor)
        };

        assert_eq!(
            context("(e\u{301}/a\u{301}"),
            ("e\u{301}/a\u{301}".into(), "(e\u{301}/a\u{301}".into()),
            "a mark on a path character should stay in the path"
        );
        assert_eq!(
            context("x(\u{301}foo"),
            ("foo".into(), "(\u{301}foo".into()),
            "a mark on any other character should end the path with it"
        );
    }

    #[test]
    fn cursor_past_end_clamps_to_buffer_length() {
        let r = rope("foo");
        let ctx = compute_context(&r, 99);
        assert_eq!(ctx.cursor_offset, 3);
        assert_eq!(ctx.prefix, "foo");
    }

    #[test]
    fn a_kit_files_paths_start_at_the_root() {
        let files = [Some("/w/src/main.rs"), Some("/w/queries/q.kit"), None]
            .map(|path| path.map(Path::new));
        assert_eq!(
            files.map(|path| base_dir_for(path, Path::new("/w"))),
            ["/w/src", "/w", "/w"].map(PathBuf::from),
        );

        let home = || Some("/home/u".to_string());
        assert_eq!(
            files.map(|path| home_dir_for(path, home())),
            [home(), None, home()].map(|home| home.map(PathBuf::from)),
        );
    }

    #[test]
    fn applicable_sources_picks_path_for_path_shaped_prefix() {
        let r = rope("./");
        let ctx_owned = compute_context(&r, 2);
        let sources = applicable_sources(&ctx_owned.as_borrowed());
        assert_eq!(sources, vec![CompletionSource::Path]);
    }

    #[test]
    fn applicable_sources_picks_lsp_word_for_identifier_prefix() {
        let r = rope("foo");
        let ctx_owned = compute_context(&r, 3);
        let sources = applicable_sources(&ctx_owned.as_borrowed());
        assert_eq!(sources, vec![CompletionSource::Lsp, CompletionSource::Word]);
    }
}

#[cfg(test)]
mod harness_tests {
    use super::*;
    use crate::test_fixture::completion_request::{popup_over, served, word};

    /// The labels `matches` names, in the order it names them.
    fn ranked(items: &[CompletionItem], matches: &[(u32, u32)]) -> Vec<String> {
        matches
            .iter()
            .map(|&(index, _)| items[index as usize].label.clone())
            .collect()
    }

    /// A re-ask answers for one server, so everything the popup holds from
    /// elsewhere has to come through with it rather than being asked for again.
    /// The re-asked server's own earlier items do not come through however well
    /// they still match, since its new answer supersedes them.
    #[test]
    fn a_re_ask_keeps_what_the_popup_holds_from_elsewhere() {
        let popup = popup_over(
            vec![
                word("appleseed"),
                served("apply_theme", None, None),
                word("zebra"),
            ],
            "app",
        );

        let kept = surviving(&popup.items, &popup.matches, &["test".to_string()], "app");

        assert_eq!(
            ranked(&popup.items, &kept),
            ["appleseed"],
            "the surviving word stays, while the re-asked server's item and the \
             word the prefix no longer matches both go",
        );
    }

    /// The rows a ranking leaves for the fresh half name positions in the whole
    /// merge, so dropping the survivors moves what every one of them points at.
    #[test]
    fn the_fresh_half_of_a_refill_re_bases_its_rows() {
        let items = vec![word("a"), word("b"), word("c"), word("d")];
        // Not the order the items sit in, so a row read at the wrong index
        // names the wrong item rather than the same one.
        let matches = vec![(3, 90), (1, 80), (2, 70), (0, 60)];

        let (fresh, rows) = fresh_alone(items, matches, 2);

        assert_eq!(
            (
                fresh
                    .iter()
                    .map(|item| item.label.as_str())
                    .collect::<Vec<_>>(),
                rows,
            ),
            (vec!["c", "d"], vec![(1, 90), (0, 70)]),
            "what is left keeps the order it was ranked in, over its own indexes",
        );
    }

    #[test]
    fn ranking_leads_with_what_answers_the_prefix_not_its_source() {
        // Interleaved as the sources produce them, with the run of characters
        // the reader typed scattered through the first and contiguous in the
        // second. The scorer separates those. It does not separate a match from
        // a longer haystack around the same match.
        let items = vec![
            word("a_pretty_pear"),
            served("apply_theme", None, None),
            word("zebra_handler"),
        ];

        let matches = rank_by_prefix(&items, "app");

        assert_eq!(
            ranked(&items, &matches),
            ["apply_theme", "a_pretty_pear", "zebra_handler"],
            "the popup leads with the best answer whichever source produced it"
        );
    }

    #[test]
    fn an_item_the_prefix_cannot_match_stays_in_the_list() {
        let items = vec![served("unrelated", None, None), word("apply")];

        let matches = rank_by_prefix(&items, "app");

        assert_eq!(
            ranked(&items, &matches),
            ["apply", "unrelated"],
            "a server filters for itself, so what it offered is kept rather than dropped"
        );
    }

    /// A server's edit can start ahead of the word at the cursor, as one over
    /// the whole of a typed `background-c` does.
    #[test]
    fn an_item_is_matched_by_all_the_text_it_replaces() {
        let behind = |lead: &str, label: &str| CompletionItem {
            lead: Some(lead.to_string()),
            ..served(label, None, None)
        };
        let narrow = |items: &[CompletionItem], prefix: &str| {
            let matches = rank_by_prefix(items, "");
            ranked(items, &narrowed(items, &matches, prefix))
        };

        let names = [
            behind("background-", "clear"),
            behind("background-", "background-color"),
            word("cyan"),
        ];
        assert_eq!(
            ranked(&names, &rank_by_prefix(&names, "")),
            ["background-color", "clear", "cyan"],
            "a lead should rank an item before a word is typed behind it"
        );
        assert_eq!(narrow(&names, "c"), ["background-color", "cyan"]);

        let marks = [behind("!", "inherit"), behind("!", "!important")];
        assert_eq!(narrow(&marks, "i"), ["!important"]);
    }

    #[test]
    fn a_path_item_is_matched_in_any_case() {
        let entry = |label: &str| CompletionItem {
            source: CompletionSource::Path,
            ..word(label)
        };
        let items = [entry("readme.md"), entry("src/"), word("readme")];

        let matches = rank_by_prefix(&items, "");
        assert_eq!(
            ranked(&items, &narrowed(&items, &matches, "READ")),
            ["readme.md"]
        );
    }

    #[test]
    fn an_empty_prefix_leaves_the_order_to_the_servers_sort_text() {
        let items = vec![
            word("zebra"),
            served("beta", None, Some("0001")),
            served("alpha", None, Some("0000")),
        ];

        let matches = rank_by_prefix(&items, "");

        assert_eq!(
            ranked(&items, &matches),
            ["zebra", "alpha", "beta"],
            "a member list should stand in its server's order before a letter is typed"
        );
    }

    #[test]
    fn equal_scores_fall_back_to_the_servers_sort_text() {
        // Identical labels score identically, so only the sort text separates
        // them, and the word item has none to be judged by.
        let items = vec![
            served("item", Some("app"), Some("0002")),
            word("app"),
            served("item", Some("app"), Some("0001")),
        ];

        let matches = rank_by_prefix(&items, "app");

        let ordering: Vec<Option<&str>> = matches
            .iter()
            .map(|&(index, _)| sort_text(&items[index as usize]))
            .collect();
        assert_eq!(
            ordering,
            [Some("0001"), None, Some("0002")],
            "the two server items take the server's order between them, and the \
             word item they straddle keeps the position its source gave it"
        );
    }

    #[test]
    fn matching_uses_the_filter_text_a_server_supplies() {
        // The label alone would put the word item first, its characters being
        // findable in order where the server's label's are not.
        let items = vec![
            word("a_p_p_lication"),
            served("unhelpful label", Some("app"), None),
        ];

        let matches = rank_by_prefix(&items, "app");

        assert_eq!(
            ranked(&items, &matches),
            ["unhelpful label", "a_p_p_lication"],
            "a server asking to be matched on something else is matched on it"
        );
    }
}
