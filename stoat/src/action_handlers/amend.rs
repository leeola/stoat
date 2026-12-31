//! Moving a hunk in or out of the commit the working tree sits on.
//!
//! A walk or a rebase edit stop checks a commit out and points `:diff-files` at
//! its parent, which makes the commit itself the staged side of every hunk on
//! screen. The keys that cross that line are the same `s` and `S` that drive
//! the git index elsewhere, so this is where they go instead.

use super::review::{self, StageOutcome};
use crate::{
    app::Stoat,
    diff_map::line_starts,
    host::GitRepo,
    rebase::RebasePause,
    review_apply::base_line_range,
    review_walk::ReturnRef,
    workspace::diff::{self, DiffBase, RevOrigin},
};
use std::{ops::Range, path::Path};

/// What the transport is allowed to rewrite, read once before any hunk is.
pub(super) struct AmendTarget {
    /// The review base the commit sits over, `None` for a root commit's empty
    /// tree.
    base_sha: Option<String>,
    /// The commit being rewritten, which is what the tree is checked out to.
    head_sha: String,
    /// The branch to carry onto the rewritten commit, `None` when no branch
    /// stands on it.
    ///
    /// A walk checks its commit out detached, so the amend writes HEAD and
    /// leaves the branch on the commit it replaced. `:done` returns by name, so
    /// a branch left behind takes the user back to the commit the amend
    /// replaced and the work is gone.
    branch: Option<String>,
}

/// Where `s` sends a hunk, given what the workspace diffs against.
pub(super) enum AmendRoute {
    /// The workspace diffs against its own HEAD-plus-index, so the keys drive
    /// the index the way they do in any ordinary buffer.
    Index,
    /// The tree sits on a commit the user is free to rewrite.
    Commit(AmendTarget),
    /// The workspace runs a range review, whose base no commit sits over. The
    /// keys mark the rows approved rather than write git.
    Approve,
    /// No transport fits the installed base. The text is what the staging keys
    /// report.
    Refused(&'static str),
}

/// What every staging key says when [`AmendRoute::Refused`] closes the
/// transport over a commit that is not safe to rewrite, or over an agent
/// proposal, which has no commit. Both funnels that read the route share it,
/// so their wording stays in step.
pub const REFUSED_BADGE: &str =
    "amend needs HEAD on the reviewed commit; use :rebase edit for older commits";

/// What every staging key says under a pair base. A hunk measured against
/// another file fits neither the index nor a commit.
pub(super) const PAIR_REFUSED: &str = "no staging while the diff compares two files";

/// Whether `s` rewrites the checked-out commit rather than the index.
///
/// The commit is rewritable only where nothing is built on it yet. That means
/// a rebase edit stop, where the stepper replays whatever follows the rewrite,
/// or a walk standing on the tip it started from, where nothing follows at
/// all. An amend anywhere else orphans the commits sitting on top, which is
/// work the user never asked to lose.
///
/// A press on `path` refuses while `path` measures against another file,
/// whatever the workspace's base.
pub(super) fn amend_route(stoat: &Stoat, repo: &dyn GitRepo, path: &Path) -> AmendRoute {
    let ws = stoat.active_workspace();
    // The hunks measure one file against another, which no index or commit
    // holds.
    if ws.pair_for(path).is_some() {
        return AmendRoute::Refused(PAIR_REFUSED);
    }
    let base_sha = match ws.diff_base() {
        None | Some(DiffBase::Head) => return AmendRoute::Index,
        Some(DiffBase::Rev {
            origin: RevOrigin::Review { .. },
            ..
        }) => return AmendRoute::Approve,
        Some(DiffBase::Rev { sha, .. }) => sha.clone(),
        // An agent's proposal sits under no commit, so there is nothing to
        // amend it into.
        Some(DiffBase::Memory { .. }) => return AmendRoute::Refused(REFUSED_BADGE),
        Some(DiffBase::Pair { .. }) => return AmendRoute::Refused(PAIR_REFUSED),
    };
    let Some(head_sha) = repo.resolve_rev("HEAD") else {
        return AmendRoute::Refused(REFUSED_BADGE);
    };

    let paused = ws
        .rebase_active
        .as_ref()
        .and_then(|active| active.pause.as_ref())
        .is_some_and(|pause| matches!(pause, RebasePause::Edit { .. }));
    // An amend pressed before `:review-done` starts after that press ends the
    // walk. The walk whose return is still out then answers for it.
    let walk_ref = ws
        .review_walk
        .as_ref()
        .or(ws.ending_walk.as_ref())
        .map(|walk| &walk.return_ref);
    let at_tip = match walk_ref {
        Some(ReturnRef::Detached(sha)) => sha == &head_sha,
        Some(ReturnRef::Branch(name)) => repo
            .local_branches()
            .iter()
            .any(|(branch, tip)| branch == name && *tip == head_sha),
        None => false,
    };
    let branch = match (at_tip, walk_ref) {
        (true, Some(ReturnRef::Branch(name))) => Some(name.clone()),
        _ => None,
    };

    match paused || at_tip {
        true => AmendRoute::Commit(AmendTarget {
            base_sha,
            head_sha,
            branch,
        }),
        false => AmendRoute::Refused(REFUSED_BADGE),
    }
}

/// The text `path` holds in the commit once the hunk, run, or line under the
/// cursor crosses the line the commit draws, with the status that names the
/// move.
///
/// Staging amends in. The hunk is a worktree-only edit sitting between the
/// commit and the buffer, and folding it in makes the commit say what the file
/// already says. Unstaging amends out. The hunk is the commit's own, sitting
/// between the base and the commit, and taking it out leaves it on disk as an
/// unstaged change.
///
/// The press has no staged-state signal to read, so the cursor's hunk picks the
/// direction. The amend goes in when that hunk is the working tree's, and out
/// when it is the commit's own. The amend-in direction goes first, as the index
/// path tries the forward patch before the reverse one.
///
/// Neither direction writes the working tree, which is what makes an
/// amended-out hunk read as unstaged rather than disappear.
///
/// The commit stops holding the file, which answers `None` for its text, when
/// the last line goes in of a file that is `removed` from the working tree, or
/// out of a file that the commit adds.
///
/// A cursor on no change returns `Err` with the status that says so. So does a
/// file that neither the commit nor its base holds and that is no new work,
/// see [`diff::is_new_work`]. It has no diff on screen either.
pub(super) fn amended_file(
    repo: &dyn GitRepo,
    target: &AmendTarget,
    path: &Path,
    buffer_text: &str,
    removed: bool,
    cursor_row: u32,
    unit: AmendUnit,
) -> Result<(Option<String>, &'static str), &'static str> {
    let (into, out_of, nothing) = unit.messages();

    // Read from the commit rather than from HEAD. They name the same content
    // while the tree stands here, but the amend rewrites one particular commit,
    // and reading it by sha is what keeps those two from drifting apart.
    let head = repo.content_at(&target.head_sha, path);
    let parent = target
        .base_sha
        .as_ref()
        .and_then(|sha| repo.content_at(sha, path));
    if head.is_none() && parent.is_none() && !diff::is_new_work(repo, path) {
        return Err(nothing);
    }
    let added = parent.is_none();
    let head = head.unwrap_or_default();
    let parent = parent.unwrap_or_default();

    let post_image = review::stage_post_image(buffer_text, removed);
    let amend_in = || amended_content(&head, post_image, &head, cursor_row, true, &unit);
    // Amending out diffs the parent against the commit, so it reads the
    // commit's rows. An edit above the hunk moves the buffer rows off those.
    let amend_out = || {
        let head_row = |row| review::map_buffer_row_to_index(&head, buffer_text, row);
        let head_unit = match &unit {
            AmendUnit::Rows(rows) => {
                AmendUnit::Rows(head_row(rows.start)..head_row(rows.end.saturating_sub(1)) + 1)
            },
            unit => unit.clone(),
        };
        amended_content(
            &parent,
            &head,
            &head,
            head_row(cursor_row),
            false,
            &head_unit,
        )
    };
    // Empty text does not tell a file that is gone from one that holds zero
    // bytes, so the side the text comes from decides.
    let held = |text: String, gone: bool| Some(text).filter(|text| !gone || !text.is_empty());
    amend_in()
        .map(|text| (held(text, removed), into))
        .or_else(|| amend_out().map(|text| (held(text, added), out_of)))
        .ok_or(nothing)
}

/// Write `amended` into the commit at `rel`, or take `rel` out of it for a
/// `None`, rewrite the commit, and carry the walk's branch onto the result.
///
/// A walk that stands on a branch carries that branch onto the rewritten
/// commit. The walk reached the commit by detaching HEAD, so the amend writes
/// HEAD alone, and `:done` returns by name.
///
/// The commit is rewritten even when the branch move fails. The status then
/// names the stale branch, not an amend that never happened.
pub(super) fn write_amend(
    repo: &dyn GitRepo,
    target: &AmendTarget,
    rel: &Path,
    amended: Option<String>,
    message: &'static str,
) -> StageOutcome {
    // One path, so every other blob in the commit keeps the entry it had.
    let updates = [(rel.to_path_buf(), amended)];
    let tree = match repo.tree_with_updates(&target.head_sha, &updates) {
        Ok(tree) => tree,
        Err(err) => {
            return StageOutcome::Unchanged(format!("could not build the amended tree: {err}"));
        },
    };
    let new_sha = match repo.amend_head(&tree, None) {
        Ok(new_sha) => new_sha,
        Err(err) => return StageOutcome::Unchanged(format!("could not amend: {err}")),
    };

    let status = match &target.branch {
        Some(branch) => match repo.set_branch_target(branch, &new_sha) {
            Ok(()) => message.to_string(),
            Err(err) => format!("amended, but {branch} stayed behind: {err}"),
        },
        None => message.to_string(),
    };
    StageOutcome::Amended {
        old_sha: target.head_sha.clone(),
        new_sha,
        status,
    }
}

/// The content `commit` holds once the change at `cursor_row` in the diff from
/// `from` to `to` moves across the line the commit draws, or `None` when no
/// hunk sits at that row.
///
/// The two directions read different diffs, because the hunk each moves lives
/// between a different pair of texts. Amending in diffs the commit against the
/// buffer and takes the buffer's text. Amending out diffs the base against the
/// commit and takes the base's text. Either way the result lands in `commit`,
/// which is why it is passed separately from the pair being diffed.
///
/// The hunk's lines pair the way
/// [`align_lines`](stoat_language::structural_diff::align_lines) pairs them. A
/// pair that moves takes the side the move goes to, and every other pair keeps
/// the line the commit already holds, so a line amend leaves the rest of its
/// hunk alone. A reindent pairs each moved line with its old self, so an
/// amended line that the reindent added goes in as an insertion rather than
/// over a neighbor.
fn amended_content(
    from: &str,
    to: &str,
    commit: &str,
    cursor_row: u32,
    stage: bool,
    unit: &AmendUnit,
) -> Option<String> {
    let (from_rows, to_rows) = hunk_rows_at(from, to, cursor_row)?;
    let from_lines = row_lines(from, from_rows.clone());
    let to_lines = row_lines(to, to_rows.clone());
    let pairs = stoat_language::structural_diff::align_lines(&from_lines, &to_lines);

    let cursor = cursor_row.saturating_sub(to_rows.start) as usize;
    let moves = |at: usize, to_line: Option<usize>| match unit {
        AmendUnit::Hunk => true,
        // A deletion covers no `to` row for the cursor to pick, so each press
        // moves its first remaining line, which walks it one press at a time.
        AmendUnit::Line if to_lines.is_empty() => at == 0,
        AmendUnit::Line => to_line == Some(cursor),
        AmendUnit::Rows(rows) => {
            to_line.is_some_and(|i| rows.contains(&(to_rows.start + i as u32)))
        },
    };

    let mut region = String::new();
    for (at, &(from_line, to_line)) in pairs.iter().enumerate() {
        let line = match moves(at, to_line) == stage {
            true => to_line.map(|i| to_lines[i]),
            false => from_line.map(|i| from_lines[i]),
        };
        if let Some(line) = line {
            region.push_str(line);
        }
    }

    let rows = match stage {
        true => from_rows,
        false => to_rows,
    };
    let mut amended = commit.to_string();
    amended.replace_range(line_span(commit, rows), &region);
    Some(amended)
}

/// How much of the hunk under the cursor one keypress moves.
#[derive(Clone, Debug)]
pub(super) enum AmendUnit {
    /// The whole hunk, which is what `s` moves.
    Hunk,
    /// The cursor's line alone, which is what `S` moves.
    Line,
    /// The live buffer rows of the marked run under the cursor, which is what
    /// `s` moves inside a hunk the tree pass narrowed.
    Rows(Range<u32>),
}

impl AmendUnit {
    /// What the badge says about this unit, as
    /// `(amended in, amended out, nothing under the cursor)`.
    ///
    /// The unit is the whole point of the two key pairs, so it is the word the
    /// user needs back to know which pair they just pressed. A run answers as
    /// a hunk, since the reader pressed the hunk keys.
    pub(super) fn messages(&self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Hunk | Self::Rows(_) => (
                "amended hunk into the commit",
                "amended hunk out of the commit",
                "no hunk under the cursor",
            ),
            Self::Line => (
                "amended line into the commit",
                "amended line out of the commit",
                "no line change under the cursor",
            ),
        }
    }
}

/// The line ranges the hunk covering `cursor_row` occupies on each side of the
/// diff from `from` to `to`, as `(from rows, to rows)`.
///
/// The row is a `to`-side row, since that is the text on screen. A hunk that
/// deletes covers no `to` row, so it is found by the anchor the gutter marks it
/// at rather than by containment. Its `to` rows are empty and anchored where
/// the deletion sat, which is where the gutter marks it.
///
/// The `from` rows come from the line ranges rather than from the hunk's raw
/// base bytes. A hunk records which base bytes it replaces but not which base
/// line they start on, so the two sides are only aligned once that anchor is
/// derived, which is what [`base_line_range`] does.
fn hunk_rows_at(from: &str, to: &str, cursor_row: u32) -> Option<(Range<u32>, Range<u32>)> {
    let result = stoat_language::structural_diff::diff(from, to);
    let hunks = crate::diff_map::changes_to_hunks(&result.changes, from, to);
    let k = hunks.iter().position(|hunk| {
        let rows = &hunk.buffer_line_range;
        match rows.is_empty() {
            true => rows.start == cursor_row,
            false => rows.contains(&cursor_row),
        }
    })?;

    Some((
        base_line_range(from, &hunks, k),
        hunks[k].buffer_line_range.clone(),
    ))
}

/// The lines `rows` covers in `text`, each with its terminator.
fn row_lines(text: &str, rows: Range<u32>) -> Vec<&str> {
    let starts = line_starts(text);
    let byte_at = |row: u32| starts.get(row as usize).copied().unwrap_or(text.len());
    rows.map(|row| &text[byte_at(row)..byte_at(row + 1)])
        .collect()
}

/// The bytes `rows` covers in `text`, from the start of the first row to the
/// start of the row after the last.
fn line_span(text: &str, rows: Range<u32>) -> Range<usize> {
    let starts = line_starts(text);
    let byte_at = |row: u32| starts.get(row as usize).copied().unwrap_or(text.len());
    byte_at(rows.start)..byte_at(rows.end)
}

/// Move the walk off `old_sha` and onto `new_sha`, so stepping on and returning
/// stay anchored to the commit the amend just replaced.
///
/// This finds the commit by `old_sha`, not at the cursor. A step pressed while
/// the amend waits in the git queue moves the cursor before the amend lands.
///
/// A detached return ref names the commit by sha, so it moves too when it named
/// the rewritten one. Left alone it reports a tip the amended commit no longer
/// sits on, which reads as a walk standing below the tip and refuses every hunk
/// after the first. A branch return ref needs nothing: the amend writes the ref
/// HEAD is on, so the branch already names the new commit.
///
/// An ended walk whose return still waits in the git queue moves too. That
/// return checks out what its ref names at its turn, which is then the amended
/// commit.
pub(super) fn anchor_walk_to(stoat: &mut Stoat, old_sha: &str, new_sha: &str) {
    let ws = stoat.active_workspace_mut();
    for walk in [ws.review_walk.as_mut(), ws.ending_walk.as_mut()]
        .into_iter()
        .flatten()
    {
        if let Some(commit) = walk.commits.iter_mut().find(|commit| commit.sha == old_sha) {
            commit.sha = new_sha.to_string();
            commit.short_sha = new_sha.chars().take(7).collect();
        }
        if matches!(&walk.return_ref, ReturnRef::Detached(sha) if sha == old_sha) {
            walk.return_ref = ReturnRef::Detached(new_sha.to_string());
        }
    }
}
