use self::ast::ast_scan_file;
use crate::{
    app::Stoat,
    host::FsHost,
    input_view::{InputView, SubmitTarget},
    picker::{Preview, PreviewSource},
    workspace::Workspace,
};
use ast_grep_core::Pattern;
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};
use stoat_host::fs::WALK_BATCH_SIZE;
use stoat_language::Language;
use stoat_scheduler::{Executor, Task};
use tokio::sync::{
    Notify,
    mpsc::{UnboundedReceiver, UnboundedSender},
};

pub mod ast;

/// Match sites the live scan streams before it stops, so a pattern matching most
/// of the workspace never overruns the list or the preview.
pub const MATCH_CAP: usize = 500;

/// How the code-search query is interpreted.
///
/// [`SearchMode::Regex`] is the default. [`SearchMode::Ast`] parses the query as
/// an ast-grep pattern and matches it against files of the finder's target
/// language, reached by Shift-Tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Regex,
    Ast,
}

/// One match site surfaced by the workspace scan.
///
/// Carries the file, the match's byte offset, its 1-based line and column, and a
/// trimmed snippet of the matched line.
#[derive(Debug, Clone)]
pub struct SearchMatch {
    /// Shared rather than owned, because every match in a file names that same
    /// file and a dense one runs to [`MATCH_CAP`] of them.
    pub path: Arc<Path>,
    pub offset: usize,
    pub line: u32,
    pub column: u32,
    pub snippet: String,
}

/// Live workspace code-search modal.
///
/// Typing streams regex matches into `matches` from a debounced blocking scan.
/// A preview pane shows the selected match's file scrolled to its line. Enter
/// opens the file at the match, Escape closes.
pub struct CodeSearchFinder {
    pub input: InputView,
    pub matches: Vec<SearchMatch>,
    pub selected: usize,
    pub preview: Preview,
    /// The query the current match set was scanned for. A render tick re-arms the
    /// scan only when the typed text differs from this, so a stable query never
    /// re-scans the workspace.
    pub last_query: Option<String>,
    pub mode: SearchMode,
    /// The language AST mode matches against, resolved from the focused buffer at
    /// open. `None` when that buffer has no language, which leaves AST mode
    /// unavailable and its toggle a no-op.
    pub target_lang: Option<Arc<Language>>,
    /// Set when the current AST query fails to parse, so the render shows a
    /// placeholder rather than a silently empty list.
    pub invalid_pattern: bool,
    /// Rows the match list rendered last, driving the page step. `None` until
    /// the first render lays the pane out.
    pub viewport_rows: Option<usize>,
    /// Rows the preview pane rendered last, driving where a match line sits
    /// in it. `None` until the first render lays the pane out.
    pub preview_rows: Option<usize>,
    /// Selection, source, line, and pane height the preview pane was last
    /// scrolled for, or `None` while no match is selected.
    ///
    /// The selection belongs in it because several matches can share a line,
    /// and the source because a file that opens under the search shows its
    /// buffer.
    preview_for: Option<(usize, PreviewSource, u32, usize)>,
    /// Parses the AST scan reuses while this modal is open, shared with the
    /// scan task. Held here so closing the finder drops a workspace's worth of
    /// syntax trees rather than leaving them for the process's lifetime.
    ///
    /// Sharded because a parse is read through a `&mut` borrow of its cache, so
    /// one cache hands the whole scan back to a single thread.
    /// [`ast::parse_cache_shard`] routes a path, always to the same shard.
    pub(crate) parse_cache: Arc<[Mutex<ast::AstParseCache>; ast::PARSE_CACHE_SHARDS]>,
    /// Every file the workspace walk found, published by the first scan that
    /// completed one and read by every scan after it.
    ///
    /// Refining a query re-scans the same unchanged tree, and traversing it
    /// while matching gitignore rules per entry is the fixed cost that
    /// dominates on a repo of many small files. Shared with the scan task,
    /// which is what lets a blocking walk publish to a finder it cannot reach.
    ///
    /// Written once, so two scans racing to fill it settle on whichever
    /// finished first. A scan cut short by the match cap or by the user typing
    /// again leaves it empty rather than publishing the part of the tree it
    /// reached, which would silently shrink every later query.
    ///
    /// Seeded from [`crate::app::Stoat::finder_path_cache`] when that holds
    /// this root's tree, and published back into it once a walk completes, so
    /// the file finder and this modal walk the tree once between them.
    ///
    /// A file created or deleted while the modal is open stays invisible to
    /// every query after the first, since this is written once. Reopening the
    /// modal reads the cache again, which the watch events keep current.
    pub walked: Arc<OnceLock<Arc<Vec<PathBuf>>>>,
    /// The [`crate::app::Stoat::finder_path_epoch`] this modal opened under,
    /// which stamps the cache a completed walk publishes.
    ///
    /// Read at open rather than when a walk starts, because a walk starts at or
    /// after that moment. An event arriving during one leaves the stamp behind
    /// the epoch, and the next finder open walks rather than trusting a list
    /// the event already moved past.
    ///
    /// `None` where [`crate::app::Stoat::walk_epoch`] had no stamp at open. The
    /// walk then publishes nothing.
    pub walk_epoch: Option<u64>,
}

impl CodeSearchFinder {
    pub fn new(
        ws: &mut Workspace,
        executor: Executor,
        target_lang: Option<Arc<Language>>,
        walked: Option<Arc<Vec<PathBuf>>>,
        walk_epoch: Option<u64>,
    ) -> Self {
        let input = InputView::create(ws, executor.clone(), SubmitTarget::CodeSearch, "", "insert");
        let preview = Preview::new(ws, executor);
        Self {
            input,
            matches: Vec::new(),
            selected: 0,
            preview,
            last_query: None,
            mode: SearchMode::Regex,
            target_lang,
            invalid_pattern: false,
            viewport_rows: None,
            preview_rows: None,
            preview_for: None,
            parse_cache: Arc::new(std::array::from_fn(|_| {
                Mutex::new(ast::AstParseCache::new(ast::PARSE_CACHE_SHARD_CAP))
            })),
            walked: Arc::new(match walked {
                Some(paths) => OnceLock::from(paths),
                None => OnceLock::new(),
            }),
            walk_epoch,
        }
    }

    /// Whether `query` compiles under the current mode.
    ///
    /// An empty query is never valid (an empty regex would match every
    /// position). AST mode needs a resolved target language and a query that
    /// parses as an ast-grep pattern.
    pub(crate) fn pattern_valid(&self, query: &str) -> bool {
        if query.is_empty() {
            return false;
        }
        match self.mode {
            SearchMode::Regex => Regex::new(query).is_ok(),
            SearchMode::Ast => match &self.target_lang {
                Some(lang) => Pattern::try_new(query, ast::AstLang::new(lang.clone())).is_ok(),
                None => false,
            },
        }
    }

    pub fn selected_match(&self) -> Option<&SearchMatch> {
        self.matches.get(self.selected)
    }

    /// Whether the preview pane has to scroll to the selected match, on `line`
    /// of `source` in a pane `rows` tall, and record that it did.
    ///
    /// True once per match, source, and pane height, so a pane that the reader
    /// pages away from its match stays there while the run loop turns and more
    /// matches stream in.
    pub fn preview_needs_sync(&mut self, source: &PreviewSource, line: u32, rows: usize) -> bool {
        let key = Some((self.selected, source.clone(), line, rows));
        if self.preview_for == key {
            return false;
        }
        self.preview_for = key;
        true
    }

    /// Blank the preview pane, and have the next match scroll it even when it
    /// is the match that the pane showed last.
    pub fn clear_preview(&mut self, ws: &mut Workspace) {
        self.preview_for = None;
        self.preview.clear(ws);
    }

    /// Append a streamed batch, leaving the selection where it is so results
    /// filling in never move the highlight under the user.
    pub fn push_matches(&mut self, mut more: Vec<SearchMatch>) {
        self.matches.append(&mut more);
    }

    /// Adjust the selection cursor by `delta`, saturating at list bounds.
    pub fn move_selection(&mut self, delta: i32) {
        crate::picker::nav_move(self.matches.len(), &mut self.selected, delta);
    }

    /// Page the selection by half the rendered list height in `dir` (negative
    /// up, positive down). Falls back to a single row before the first render
    /// sets [`Self::viewport_rows`].
    pub fn page(&mut self, dir: i32) {
        self.move_selection(dir * crate::picker::nav_page_step(self.viewport_rows));
    }

    pub fn dispose(&self, ws: &mut Workspace) {
        self.input.dispose(ws);
        self.preview.dispose(ws);
    }
}

/// An in-flight code-search scan streaming match batches from the blocking pool.
///
/// Dropping this cancels the walk, since the streaming walker stops via
/// [`ControlFlow::Break`] once its receiver is gone.
pub struct PendingCodeSearch {
    pub rx: UnboundedReceiver<Vec<SearchMatch>>,
    pub(crate) _task: Task<()>,
}

/// Collects the paths a walk offers, so the rest of the modal session can scan
/// them without walking again.
///
/// Recording is all-or-nothing. A scan stops its walk as soon as its receiver
/// goes, which happens whenever the match cap truncates the list or the user
/// types again, and such a walk has seen only part of the tree. Publishing that
/// part would silently shrink every later query in the session, so a walk that
/// broke publishes nothing and the next query walks for real.
struct WalkRecorder {
    paths: Option<Vec<PathBuf>>,
}

impl WalkRecorder {
    fn new() -> Self {
        Self {
            paths: Some(Vec::new()),
        }
    }

    /// Fold `batch` into the recording, or abandon the recording if `flow` says
    /// the scan that just read `batch` gave up.
    fn record(&mut self, batch: Vec<PathBuf>, flow: ControlFlow<()>) {
        match flow {
            ControlFlow::Continue(()) => {
                if let Some(paths) = self.paths.as_mut() {
                    paths.extend(batch);
                }
            },
            ControlFlow::Break(()) => self.paths = None,
        }
    }

    /// Publish a completed walk into `cache`, leaving a broken one unpublished.
    ///
    /// Losing the race to another scan is not an error. Both walked the same
    /// tree, so either answer serves.
    fn publish(self, cache: &OnceLock<Arc<Vec<PathBuf>>>) {
        if let Some(paths) = self.paths {
            let _ = cache.set(Arc::new(paths));
        }
    }
}

/// Spawn the streaming workspace scan for `query` under the finder's current
/// mode, rooted at `git_root`.
///
/// Returns `None` when no finder is open or the pattern does not compile, so an
/// invalid pattern never starts a walk. Regex mode scans every file; AST mode
/// scans only files of the finder's target language. Each non-empty batch pings
/// the redraw notifier so the open modal repaints as matches stream in.
///
/// The tree is walked only until one scan finishes walking it. After that the
/// session scans the files that walk found, which is why refining a query is
/// cheaper than the query before it and why a file created since then does not
/// match. See [`CodeSearchFinder::walked`].
pub fn spawn_code_search(
    stoat: &Stoat,
    git_root: PathBuf,
    query: &str,
) -> Option<PendingCodeSearch> {
    let finder = stoat.code_search.as_ref()?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let fs_host = stoat.fs_host.clone();
    let redraw_notify = stoat.redraw_notify.clone();
    let overlay = dirty_buffer_overlay(stoat);

    let walked = finder.walked.clone();

    let task = match finder.mode {
        SearchMode::Regex => {
            let regex = crate::search_state::compile_search_regex(
                query,
                crate::search_state::smart_case(stoat),
            )
            .ok()?;
            stoat.executor.spawn_blocking(move || {
                let overlaid_seen: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::new());

                {
                    let scan_batch = |batch: &[PathBuf]| {
                        // Cloned per batch rather than shared across the
                        // scanning threads, which keeps them off one internal
                        // cache pool. The clone shares the compiled program, so
                        // it costs a refcount and amortises over the batch.
                        let regex = regex.clone();

                        // One buffer for the batch rather than one per file. The
                        // callback is shared across the scanning threads, so it
                        // cannot hold state between calls and this is as long as
                        // a buffer can live.
                        let mut read_buf = Vec::new();

                        let mut matches = Vec::new();
                        let mut overlaid = Vec::new();
                        for path in batch {
                            match overlay.get(path) {
                                Some(text) => {
                                    overlaid.push(path.clone());
                                    scan_text(&regex, text, path, &mut matches);
                                },
                                None => {
                                    scan_file(&*fs_host, &regex, path, &mut read_buf, &mut matches)
                                },
                            }
                        }

                        flush_batch(matches, overlaid, &overlaid_seen, &tx, &redraw_notify)
                    };

                    scan_walk(&*fs_host, &git_root, &walked, &scan_batch);
                }

                let overlaid_seen = overlaid_seen.into_inner().expect("overlaid set poisoned");

                // A buffer the scan never offered is one the workspace does not
                // have on disk yet, or one its ignore rules skip. It is still
                // open and still edited, so it still matches.
                let mut matches = Vec::new();
                for (path, text) in overlay.iter() {
                    if !overlaid_seen.contains(path) {
                        scan_text(&regex, text, path, &mut matches);
                    }
                }
                if !matches.is_empty() && tx.send(matches).is_ok() {
                    redraw_notify.notify_one();
                }
            })
        },
        SearchMode::Ast => {
            let lang = finder.target_lang.as_ref()?.clone();
            let ast_lang = ast::AstLang::new(lang.clone());
            let pattern = Pattern::try_new(query, ast_lang.clone()).ok()?;
            let language_registry = stoat.language_registry.clone();
            let target_name = lang.name;
            let parse_cache = finder.parse_cache.clone();
            stoat.executor.spawn_blocking(move || {
                // Every file locks only the shard its path hashes to, so files
                // that hash apart parse at the same time while a refined query
                // still finds the parse the last one left.
                let scan = |path: &Path, text: &str, matches: &mut Vec<_>| {
                    let shard = &parse_cache[ast::parse_cache_shard(path)];
                    let mut cache = shard.lock().expect("parse cache poisoned");
                    ast_scan_file(text, &ast_lang, &pattern, path, &mut cache, matches);
                };

                let overlaid_seen: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::new());

                {
                    let scan_batch = |batch: &[PathBuf]| {
                        // One buffer for the batch rather than one per file. The
                        // callback is shared across the scanning threads, so it
                        // cannot hold state between calls and this is as long as
                        // a buffer can live.
                        let mut read_buf = Vec::new();

                        let mut matches = Vec::new();
                        let mut overlaid = Vec::new();
                        for path in batch {
                            if language_registry.for_path(path).map(|l| l.name) != Some(target_name)
                            {
                                continue;
                            }
                            match overlay.get(path) {
                                Some(text) => {
                                    overlaid.push(path.clone());
                                    scan(path, text, &mut matches);
                                },
                                None => {
                                    if let Some(text) = read_text(&*fs_host, path, &mut read_buf) {
                                        scan(path, text, &mut matches);
                                    }
                                },
                            }
                        }

                        flush_batch(matches, overlaid, &overlaid_seen, &tx, &redraw_notify)
                    };

                    scan_walk(&*fs_host, &git_root, &walked, &scan_batch);
                }

                let overlaid_seen = overlaid_seen.into_inner().expect("overlaid set poisoned");

                // A buffer the scan never offered is one the workspace does not
                // have on disk yet, or one its ignore rules skip. It is still
                // open and still edited, so it still matches.
                let mut matches = Vec::new();
                for (path, text) in overlay.iter() {
                    if !overlaid_seen.contains(path)
                        && language_registry.for_path(path).map(|l| l.name) == Some(target_name)
                    {
                        scan(path, text, &mut matches);
                    }
                }
                if !matches.is_empty() && tx.send(matches).is_ok() {
                    redraw_notify.notify_one();
                }
            })
        },
    };
    Some(PendingCodeSearch { rx, _task: task })
}

/// The unsaved text of every dirty file-backed buffer, keyed by its path.
///
/// A search reads these instead of the files behind them, so a match reflects
/// what the user is looking at and its offset indexes that same text. Clean
/// buffers are left out because they equal their files, and scratch buffers
/// because they have no path a walked one could equal.
///
/// Taken once per query rather than read per file, so one scan sees one
/// consistent state of the workspace even while the user keeps typing.
fn dirty_buffer_overlay(stoat: &Stoat) -> Arc<HashMap<PathBuf, Arc<str>>> {
    let buffers = &stoat.active_workspace().buffers;
    let overlay = buffers
        .dirty_buffers()
        .into_iter()
        .filter_map(|dirty| {
            let path = dirty.path?;
            let buffer = buffers.get(dirty.id)?;
            let text = buffer
                .read()
                .expect("buffer poisoned")
                .snapshot
                .visible_text
                .to_string();
            Some((path, Arc::from(text.as_str())))
        })
        .collect();

    Arc::new(overlay)
}

/// Run `scan_batch` on the workspace files under `git_root`.
///
/// The paths that an earlier scan in the session published into `walked` stand
/// in for the tree. Without them, the scan walks the tree. A walk that reaches
/// its end publishes its paths into `walked` for the scans after it.
fn scan_walk(
    fs_host: &dyn FsHost,
    git_root: &Path,
    walked: &OnceLock<Arc<Vec<PathBuf>>>,
    scan_batch: &(dyn Fn(&[PathBuf]) -> ControlFlow<()> + Sync),
) {
    match walked.get() {
        Some(paths) => scan_paths_parallel(paths, scan_batch),
        None => {
            let recorder = Mutex::new(WalkRecorder::new());
            fs_host.walk_workspace_files_parallel(git_root, &|batch| {
                let flow = scan_batch(&batch);
                recorder
                    .lock()
                    .expect("walk recorder poisoned")
                    .record(batch, flow);
                flow
            });
            recorder
                .into_inner()
                .expect("walk recorder poisoned")
                .publish(walked);
        },
    }
}

/// Send a batch's matches to the modal and add its overlaid paths to
/// `overlaid_seen`.
///
/// Returns [`ControlFlow::Break`] when the receiver of `tx` is gone. A batch
/// without matches checks too, so a walk through files that do not match still
/// stops.
fn flush_batch(
    matches: Vec<SearchMatch>,
    overlaid: Vec<PathBuf>,
    overlaid_seen: &Mutex<HashSet<PathBuf>>,
    tx: &UnboundedSender<Vec<SearchMatch>>,
    redraw_notify: &Notify,
) -> ControlFlow<()> {
    // Recorded per batch rather than per path, so the shared set is touched
    // once by a thread that saw an overlaid file and not at all by one that
    // did not.
    if !overlaid.is_empty() {
        overlaid_seen
            .lock()
            .expect("overlaid set poisoned")
            .extend(overlaid);
    }

    if !matches.is_empty() {
        if tx.send(matches).is_err() {
            return ControlFlow::Break(());
        }
        redraw_notify.notify_one();
    } else if tx.is_closed() {
        return ControlFlow::Break(());
    }
    ControlFlow::Continue(())
}

const SNIPPET_MAX_CHARS: usize = 80;

/// Call `on_batch` with every path in `paths`, spreading the batches across the
/// machine's cores.
///
/// The counterpart to [`FsHost::walk_workspace_files_parallel`] for a scan that
/// already holds its paths. Such a scan has no walker threads to do its work
/// on, and would otherwise read and match every file on the one thread it was
/// spawned on.
///
/// Batches are [`WALK_BATCH_SIZE`] paths, matching the walk, so a modal streams
/// its matches at the same granularity whether or not it walked.
///
/// Returning [`ControlFlow::Break`] stops the remaining threads before their
/// next batch, though one already inside a batch finishes it.
pub(crate) fn scan_paths_parallel(
    paths: &[PathBuf],
    on_batch: &(dyn Fn(&[PathBuf]) -> ControlFlow<()> + Sync),
) {
    let batches = paths.len().div_ceil(WALK_BATCH_SIZE);
    if batches == 0 {
        return;
    }

    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let next = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for _ in 0..threads.min(batches) {
            scope.spawn(|| {
                loop {
                    let start = next.fetch_add(WALK_BATCH_SIZE, Ordering::Relaxed);
                    if start >= paths.len() {
                        return;
                    }
                    let end = (start + WALK_BATCH_SIZE).min(paths.len());

                    if on_batch(&paths[start..end]).is_break() {
                        // Parking the cursor past the end is what stops the other
                        // threads. A caller that has stopped reading wants the rest
                        // of the list abandoned, not just this thread's share.
                        next.store(paths.len(), Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
}

/// Read `path` through `fs_host`, scan its text for `regex`, and push one
/// [`SearchMatch`] per match site onto `out`.
///
/// `read_buf` is the caller's, so a walk hands the same one to every file it
/// visits rather than sizing a fresh buffer per file. Its contents afterwards
/// are the last file read and are not otherwise meaningful.
///
/// Anything [`read_text`] does not call text contributes nothing, so the scan
/// is total over an arbitrary workspace tree.
pub(crate) fn scan_file(
    fs_host: &dyn FsHost,
    regex: &Regex,
    path: &Path,
    read_buf: &mut Vec<u8>,
    out: &mut Vec<SearchMatch>,
) {
    let Some(text) = read_text(fs_host, path, read_buf) else {
        return;
    };
    scan_text(regex, text, path, out);
}

/// How much of a file's head is examined for the NUL byte that says it is not
/// text.
///
/// A binary essentially always has one in its header. Reading further to be
/// surer would cost the scan more than the rare miss does, and a file that
/// reaches this far without one is treated as text and left to UTF-8
/// validation.
const BINARY_SNIFF_BYTES: usize = 8192;

/// Read `path` into `read_buf` and return it as text, or [`None`] when it is
/// not text at all.
///
/// `read_buf` is the caller's so a walk can reuse one allocation across the
/// files it visits rather than sizing a fresh one per file.
///
/// A NUL near the start ends it before UTF-8 validation, which is what keeps a
/// large binary from being validated end to end only to be thrown away. Files
/// that fail to read contribute nothing either, so a scan is total over an
/// arbitrary tree.
pub(crate) fn read_text<'a>(
    fs_host: &dyn FsHost,
    path: &Path,
    read_buf: &'a mut Vec<u8>,
) -> Option<&'a str> {
    fs_host.read(path, read_buf).ok()?;

    let head = &read_buf[..read_buf.len().min(BINARY_SNIFF_BYTES)];
    if head.contains(&0) {
        return None;
    }

    std::str::from_utf8(read_buf).ok()
}

/// Scan `text` for `regex`, pushing one [`SearchMatch`] per match site onto
/// `out`, each reporting `path` as where it was found.
///
/// The text is the caller's, which is what lets a search read an edited buffer
/// rather than the file behind it. Offsets are into `text`, so a caller
/// supplying buffer text gets offsets that index that buffer.
pub(crate) fn scan_text(regex: &Regex, text: &str, path: &Path, out: &mut Vec<SearchMatch>) {
    let path: Arc<Path> = Arc::from(path);

    // Matches arrive in ascending order, so each one's position is the last
    // one's plus what lies between them. Recomputing from the start of the file
    // each time would walk the file once per match.
    let mut counted_to = 0usize;
    let mut line = 1u32;
    let mut line_start = 0usize;

    for m in regex.find_iter(text).take(MATCH_CAP) {
        let start = m.start();

        let since = &text[counted_to..start];
        line += since.bytes().filter(|&b| b == b'\n').count() as u32;
        if let Some(last) = since.rfind('\n') {
            line_start = counted_to + last + 1;
        }
        counted_to = start;

        out.push(SearchMatch {
            path: path.clone(),
            offset: start,
            line,
            column: text[line_start..start].chars().count() as u32 + 1,
            snippet: line_snippet(text, line_start, start),
        });
    }
}

/// Convert a byte offset into a `(line, column)` pair, both 1-based, counting
/// characters (not bytes) for the column. Out-of-range `offset` clamps to the
/// text length.
///
/// Walks from the start of `text`, so a caller with several ascending offsets
/// carries its own state instead, as [`scan_file`] does.
pub(crate) fn offset_to_line_column(text: &str, offset: usize) -> (u32, u32) {
    let clipped = offset.min(text.len());
    let preceding = &text[..clipped];
    let line = preceding.bytes().filter(|&b| b == b'\n').count() as u32 + 1;
    let column = text[line_start_at(text, clipped)..clipped].chars().count() as u32 + 1;
    (line, column)
}

/// Where the line containing `offset` begins, by searching back for the
/// newline before it.
///
/// For a caller holding one offset. One walking ascending offsets carries the
/// line start forward instead, as [`scan_file`] does.
pub(crate) fn line_start_at(text: &str, offset: usize) -> usize {
    let clipped = offset.min(text.len());
    text[..clipped].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

/// Extract the line starting at `line_start` and containing `offset`, trim
/// leading whitespace, and cap at [`SNIPPET_MAX_CHARS`] for compact display.
///
/// The line start is passed rather than searched for, the caller already
/// knowing it from the position it computed.
fn line_snippet(text: &str, line_start: usize, offset: usize) -> String {
    let clipped = offset.min(text.len());
    let line_end = text[clipped..]
        .find('\n')
        .map(|i| clipped + i)
        .unwrap_or(text.len());
    let raw = &text[line_start..line_end];
    raw.trim_start().chars().take(SNIPPET_MAX_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        MATCH_CAP, SearchMatch, WALK_BATCH_SIZE, line_snippet, line_start_at,
        offset_to_line_column, scan_file, scan_paths_parallel,
    };
    use crate::host::{FakeFs, FsHost};
    use regex::Regex;
    use std::{
        cell::Cell,
        ops::ControlFlow,
        path::{Path, PathBuf},
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    #[test]
    fn scan_paths_parallel_delivers_every_path_once() {
        let paths: Vec<PathBuf> = (0..2000)
            .map(|i| PathBuf::from(format!("/repo/f{i}.rs")))
            .collect();
        let seen = Mutex::new(Vec::new());

        scan_paths_parallel(&paths, &|batch| {
            seen.lock().expect("seen poisoned").extend_from_slice(batch);
            ControlFlow::Continue(())
        });

        let mut seen = seen.into_inner().expect("seen poisoned");
        seen.sort();
        let mut expected = paths;
        expected.sort();
        assert_eq!(seen, expected, "every path delivered exactly once");
    }

    /// One break has to stop the threads that did not break, not only the one
    /// that did. Exactly one batch breaks here, so a run that abandons the rest
    /// of the list looks nothing like one where the other threads carry on and
    /// finish all of it.
    ///
    /// The other threads stop at their first claim after the breaking thread
    /// parks the cursor. A scheduler pause between the break and the park lets
    /// them claim the whole list first, so every other batch holds its thread
    /// until the breaking thread exits, which comes after the park. A
    /// thread-local value on the breaking thread opens the gate when its drop
    /// runs at that exit.
    #[test]
    fn scan_paths_parallel_stops_on_break() {
        struct OpenOnExit(Arc<(Mutex<bool>, Condvar)>);

        impl Drop for OpenOnExit {
            fn drop(&mut self) {
                let (open, opened) = &*self.0;
                *open.lock().expect("gate poisoned") = true;
                opened.notify_all();
            }
        }

        thread_local! {
            static GATE: Cell<Option<OpenOnExit>> = const { Cell::new(None) };
        }

        let paths: Vec<PathBuf> = (0..40_000)
            .map(|i| PathBuf::from(format!("/repo/f{i}.rs")))
            .collect();
        let batches = AtomicUsize::new(0);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));

        scan_paths_parallel(&paths, &|_| {
            if batches.fetch_add(1, Ordering::Relaxed) == 0 {
                GATE.set(Some(OpenOnExit(gate.clone())));
                return ControlFlow::Break(());
            }
            let (open, opened) = &*gate;
            let closed = open.lock().expect("gate poisoned");
            drop(
                opened
                    .wait_while(closed, |open| !*open)
                    .expect("gate poisoned"),
            );
            ControlFlow::Continue(())
        });

        let batches = batches.into_inner();
        let total = paths.len().div_ceil(WALK_BATCH_SIZE);
        assert!(
            batches < total,
            "the break abandoned the rest of the list, rather than running all {total} batches"
        );
    }

    fn fake_with(files: &[(&str, &str)]) -> (FakeFs, PathBuf) {
        let fs = FakeFs::new();
        let root = PathBuf::from("/repo");
        fs.insert_files(
            files
                .iter()
                .map(|(rel, content)| (root.join(rel), content.as_bytes())),
        );
        (fs, root)
    }

    /// Non-streaming reference for [`scan_file`], scanning every workspace file
    /// in one pass so the per-file scan can be exercised over a whole tree.
    fn perform_search(
        fs_host: &dyn FsHost,
        git_root: &Path,
        pattern: &str,
    ) -> Result<Vec<SearchMatch>, regex::Error> {
        let regex = Regex::new(pattern)?;
        let mut matches = Vec::new();
        let mut read_buf = Vec::new();
        for path in fs_host.walk_workspace_files(git_root) {
            scan_file(fs_host, &regex, &path, &mut read_buf, &mut matches);
        }
        Ok(matches)
    }

    #[test]
    fn offset_to_line_column_first_line() {
        assert_eq!(offset_to_line_column("hello\nworld\n", 0), (1, 1));
        assert_eq!(offset_to_line_column("hello\nworld\n", 3), (1, 4));
    }

    #[test]
    fn offset_to_line_column_second_line() {
        assert_eq!(offset_to_line_column("hello\nworld\n", 6), (2, 1));
        assert_eq!(offset_to_line_column("hello\nworld\n", 8), (2, 3));
    }

    #[test]
    fn offset_to_line_column_counts_characters_for_column() {
        // "café" has c-a-f-é where é is 2 bytes (\xc3\xa9). Offset 5 is
        // after é, which is the 4th character on the line.
        assert_eq!(offset_to_line_column("café\n", 5), (1, 5));
    }

    /// A file with matches spread across many lines, at varying distances and
    /// with multi-byte characters between them, which is the shape a carried
    /// position drifts on.
    fn dense_matches() -> String {
        let mut text = String::new();
        for row in 0..200 {
            match row % 4 {
                0 => text.push_str("needle at the start\n"),
                1 => text.push_str("    caf\u{e9} indented needle here\n"),
                2 => text.push_str("no match on this line at all\n"),
                _ => text.push_str("needle needle twice\n"),
            }
        }
        text
    }

    #[test]
    fn carrying_the_position_lands_where_recomputing_would() {
        let text = dense_matches();
        let (fs, root) = fake_with(&[("dense.rs", text.as_str())]);

        let regex = Regex::new("needle").expect("the pattern compiles");
        let mut found = Vec::new();
        scan_file(
            &fs,
            &regex,
            &root.join("dense.rs"),
            &mut Vec::new(),
            &mut found,
        );

        assert!(
            found.len() > 100,
            "the fixture has to carry far enough to drift: {}",
            found.len()
        );

        for m in &found {
            let (line, column) = offset_to_line_column(&text, m.offset);
            assert_eq!(
                (m.line, m.column),
                (line, column),
                "carried position differs at offset {}",
                m.offset
            );
            assert_eq!(
                m.snippet,
                line_snippet(&text, line_start_at(&text, m.offset), m.offset),
                "carried snippet differs at offset {}",
                m.offset
            );
        }
    }

    #[test]
    fn one_file_yields_no_more_than_the_cap() {
        let text = "needle\n".repeat(MATCH_CAP + 50);
        let (fs, root) = fake_with(&[("many.rs", text.as_str())]);

        let regex = Regex::new("needle").expect("the pattern compiles");
        let mut found = Vec::new();
        scan_file(
            &fs,
            &regex,
            &root.join("many.rs"),
            &mut Vec::new(),
            &mut found,
        );

        assert_eq!(
            found.len(),
            MATCH_CAP,
            "nothing downstream can show more, so the file stops there"
        );
        assert_eq!(found[0].line, 1, "and it stops at the end, not the start");
    }

    #[test]
    fn line_snippet_returns_full_line_trimmed() {
        assert_eq!(line_snippet("    hello\nbeta\n", 0, 4), "hello");
        assert_eq!(line_snippet("alpha\n  beta\n", 6, 8), "beta");
    }

    #[test]
    fn perform_search_finds_matches_across_files() {
        let (fs, root) = fake_with(&[
            ("a.rs", "fn alpha() {}\nfn beta() {}\n"),
            ("b.rs", "fn alpha() {}\n"),
        ]);
        let matches = perform_search(&fs, &root, "alpha").unwrap();
        assert_eq!(matches.len(), 2);
        let paths: Vec<&str> = matches
            .iter()
            .map(|m| m.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert!(paths.contains(&"a.rs"));
        assert!(paths.contains(&"b.rs"));
        for m in &matches {
            assert_eq!(m.line, 1);
            assert_eq!(m.column, 4);
            assert_eq!(m.snippet, "fn alpha() {}");
        }
    }

    #[test]
    fn perform_search_with_invalid_regex_returns_err() {
        let (fs, root) = fake_with(&[("a.rs", "x")]);
        assert!(perform_search(&fs, &root, "[unclosed").is_err());
    }

    #[test]
    fn perform_search_skips_non_utf8_files() {
        let fs = FakeFs::new();
        let root = PathBuf::from("/repo");
        fs.insert_file(root.join("good.rs"), b"hello");
        fs.insert_file(root.join("bad.bin"), [0xff, 0xfe, 0xfd]);
        let matches = perform_search(&fs, &root, "hello").unwrap();
        assert_eq!(matches.len(), 1);
        assert!(matches[0].path.ends_with("good.rs"));
    }

    /// A NUL in the sniffed head rejects the file before UTF-8 validation, and
    /// one past the head does not, which pins the window rather than only the
    /// rule. A file whose NUL sits beyond it is still rejected, just later, by
    /// the UTF-8 check that a NUL alone would pass.
    #[test]
    fn a_nul_in_the_head_rejects_the_file_before_validating_it() {
        use super::BINARY_SNIFF_BYTES;

        let fs = FakeFs::new();
        let root = PathBuf::from("/repo");

        let mut early = b"needle ".to_vec();
        early.push(0);
        fs.insert_file(root.join("early.bin"), early);

        // Text right up to the window, then a NUL past it. Valid UTF-8
        // throughout, so only the sniff decides, and only where it looks.
        let mut late = vec![b'x'; BINARY_SNIFF_BYTES];
        late.extend_from_slice(b" needle ");
        late.push(0);
        fs.insert_file(root.join("late.bin"), late);

        let matches = perform_search(&fs, &root, "needle").unwrap();
        let found: Vec<_> = matches
            .iter()
            .map(|m| m.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            found,
            ["late.bin"],
            "only the file whose NUL sits past the sniff window is scanned",
        );
    }

    #[test]
    fn perform_search_empty_pattern_compiles_and_matches_every_position() {
        let (fs, root) = fake_with(&[("a.rs", "ab")]);
        let matches = perform_search(&fs, &root, "").unwrap();
        assert!(!matches.is_empty(), "empty regex should match");
    }
}

/// A walk that breaks is unreachable through the modal, since a scan under the
/// test scheduler runs inline while its receiver is still alive. Neither the
/// match cap nor a re-typed query can cut one short there, so the rule that
/// keeps a partial tree out of the cache is pinned on the recorder directly.
#[cfg(test)]
mod walk_recorder_tests {
    use super::WalkRecorder;
    use std::{
        ops::ControlFlow,
        path::PathBuf,
        sync::{Arc, OnceLock},
    };

    fn batch(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_completed_walk_publishes_every_batch() {
        let mut recorder = WalkRecorder::new();
        recorder.record(batch(&["/repo/a.rs"]), ControlFlow::Continue(()));
        recorder.record(batch(&["/repo/b.rs"]), ControlFlow::Continue(()));

        let cache = OnceLock::new();
        recorder.publish(&cache);
        assert_eq!(
            cache.get().map(|held| &**held),
            Some(&batch(&["/repo/a.rs", "/repo/b.rs"])),
        );
    }

    #[test]
    fn a_broken_walk_publishes_nothing() {
        let mut recorder = WalkRecorder::new();
        recorder.record(batch(&["/repo/a.rs"]), ControlFlow::Continue(()));
        recorder.record(batch(&["/repo/b.rs"]), ControlFlow::Break(()));

        let cache = OnceLock::new();
        recorder.publish(&cache);
        assert_eq!(cache.get(), None, "half a tree is worse than none");
    }

    /// The parallel walker's other threads finish the batch they are inside
    /// when one of them breaks, so batches keep arriving after the break.
    #[test]
    fn a_batch_after_the_break_does_not_revive_the_recording() {
        let mut recorder = WalkRecorder::new();
        recorder.record(batch(&["/repo/a.rs"]), ControlFlow::Break(()));
        recorder.record(batch(&["/repo/b.rs"]), ControlFlow::Continue(()));

        let cache = OnceLock::new();
        recorder.publish(&cache);
        assert_eq!(cache.get(), None);
    }

    #[test]
    fn publishing_into_a_filled_cache_leaves_it_alone() {
        let cache = OnceLock::new();
        let _ = cache.set(Arc::new(batch(&["/repo/a.rs"])));

        let mut recorder = WalkRecorder::new();
        recorder.record(batch(&["/repo/b.rs"]), ControlFlow::Continue(()));
        recorder.publish(&cache);

        assert_eq!(
            cache.get().map(|held| &**held),
            Some(&batch(&["/repo/a.rs"])),
            "the first walk to finish is the one the session keeps"
        );
    }
}
