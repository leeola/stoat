use crate::{
    alloc_trim,
    buffer::BufferId,
    buffer_lifecycle::OPEN_SYNC_MAX_BYTES,
    editor_state::{EditorId, EditorState, ScrollGlide},
    editor_view,
    file_content::GZIP_MAGIC,
    fuzzy,
    host::FsHost,
    input_view::InputView,
    paths, sanitize,
    term_session::TermId,
    workspace::Workspace,
};
use ratatui::{buffer::Buffer, layout::Rect};
use std::{
    collections::{HashMap, VecDeque},
    io::Read,
    mem,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use stoat_language::LanguageRegistry;
use stoat_scheduler::{Executor, Task};
use stoat_text::{Bias, SelectionGoal};
use tokio::sync::{
    Notify,
    mpsc::{UnboundedReceiver, UnboundedSender, error::TryRecvError},
};

/// Preview content cap. Keeps preview reads bounded so a stray large or binary
/// file never stalls the render thread.
///
/// [`Preview::sync_at_line`] reads further into a file for a line past the cap.
pub const PREVIEW_BYTE_LIMIT: usize = 128 * 1024;

/// How much of a file a preview reads for a line that [`PREVIEW_BYTE_LIMIT`]
/// leaves out.
///
/// The read runs on the run loop, so it takes no more than an open reads there.
const PREVIEW_LINE_BYTE_LIMIT: usize = OPEN_SYNC_MAX_BYTES as usize;

/// How far down a filtered list matched indices are derived eagerly.
///
/// Deriving them is the expensive half of matching, and a list this deep is
/// already far past what a viewport shows or a reader pages through. Rows below
/// it derive theirs when something actually paints them.
pub const INDEXED_ROWS: usize = 512;

/// How many candidates a scan needs before it splits across cores.
///
/// A split costs a thread spawn and a join per core, and below a list this size
/// the scoring it saves is smaller than that. A repository large enough for a
/// keystroke to be felt is far past it.
const PARALLEL_SCAN_MIN: usize = 4_096;

/// How many entries a [`TargetPicker`] ranks inside the update path before a
/// query goes to the pool.
///
/// A rank of this many rows takes under 3 ms, which a frame absorbs. A rank on
/// the pool paints its rows a frame later, so a shorter list stays inline.
const INLINE_RANK_MAX: usize = 2_000;

/// The 256ths of the grid cell that a cell of a preview at Preview Scale takes.
///
/// 154 is the step nearest the boards' 0.6, and gives a 5 by 11 pixel cell at
/// the 9 by 18 pixel grid cell, the boards' 11 px row.
pub const PREVIEW_SCALE: u16 = 154;

/// The fewest digits a preview's number column holds.
///
/// Four digits and the cell before the text are the board's 44 px column, so
/// a short file's text starts where a long file's does.
pub const PREVIEW_NUMBER_DIGITS: u16 = 4;

/// Cells a scaled preview's number column takes past its digits, which hold
/// its rule and the gap from the rule to the text.
pub const PREVIEW_RULE_CELLS: u16 = 2;

/// The units of a list pane's share of its body, which ten thousand of make
/// the whole body.
///
/// A dragged separator stores the share its pointer lands on, and the layout
/// reads it back as columns. A unit finer than one column of the widest body
/// lets the layout recover the exact column the pointer left. A whole percent
/// is coarser than a column on a body wider than 100 columns, so it moves the
/// separator a column off the pointer there.
pub const SHARE_SCALE: u32 = 10_000;

/// Share of a modal's body its list pane takes, in [`SHARE_SCALE`] units,
/// before the user drags the separator to a share of their own.
///
/// One value for the whole modal family, so an untouched finder, symbol list,
/// code search, and commit picker all divide their body the same way.
pub const DEFAULT_LIST_SHARE: u16 = 4_000;

/// The logical px over and under the lines of a row.
pub const ROW_PAD: u16 = 1;

/// The logical px between two rows.
pub const ROW_GAP: u16 = 1;

/// Source of process-unique content-version stamps, shared by every pool that
/// versions its content by a monotonic generation instead of a content hash.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Next process-unique generation, bumped past every prior stamp.
pub fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Step a list cursor by `delta`, saturating at both ends of a `len`-long list.
///
/// Every modal list moves its cursor this way. The cursor is passed in rather
/// than reached for through a trait, because the pickers keep it in unrelated
/// places -- some beside a plain `Vec`, some inside a struct that gates writes
/// to it -- and a caller that has both numbers can always call this.
///
/// An empty list parks the cursor at 0, which is where a list that later gains
/// entries expects to find it.
pub fn nav_move(len: usize, selected: &mut usize, delta: i32) {
    if len == 0 {
        *selected = 0;
        return;
    }
    let max = (len - 1) as i32;
    // A typed count steps by any delta up to `i32::MAX`, so the sum saturates
    // rather than overflowing.
    *selected = (*selected as i32).saturating_add(delta).clamp(0, max) as usize;
}

/// Rows a page key should move the cursor, given the list's rendered height.
///
/// Half a viewport keeps some of the previous screen in view, so the reader
/// keeps their place across the jump. `viewport_rows` is `None` until the first
/// render measures the list, and a page before then moves a single row rather
/// than guessing at a height.
pub fn nav_page_step(viewport_rows: Option<usize>) -> i32 {
    viewport_rows
        .map(|rows| rows.div_ceil(2).max(1))
        .unwrap_or(1) as i32
}

/// Pull a cursor back inside a `len`-long list that may have shrunk under it.
///
/// Filtering is what makes this necessary. A cursor resting on row 40 is
/// meaningless the moment a keystroke narrows the list to 3, so every refilter
/// ends here.
pub(crate) fn nav_clamp(len: usize, selected: &mut usize) {
    if len == 0 {
        *selected = 0;
    } else if *selected >= len {
        *selected = len - 1;
    }
}

/// Rank `items` for `query` into the parallel `filtered` and `match_indices`
/// vectors every modal list paints from.
///
/// `items` pairs each candidate's index with the text the query matches
/// against. `filtered` comes back holding the indices that matched, best first,
/// and `match_indices` the matched character offsets into each one's haystack.
/// Both are cleared first.
///
/// A query with no usable atoms is not a filter at all, so every candidate is
/// listed in index order with no highlights, which is what an empty input box
/// shows. `len` is how many there are, since an empty query never walks
/// `items`.
///
/// **`match_indices` is shorter than `filtered` after a real query.** Deriving
/// an offset list is the expensive half of a match, so only the leading
/// [`INDEXED_ROWS`] rows get one. The returned parse is what a painter reaching
/// past them hands [`row_indices`] to derive the rest. `None` for the empty
/// query, where every row's offsets are stored and empty.
///
/// Ties break alphabetically by haystack, through [`fuzzy::sort_ranked`].
pub(crate) fn rank_into<'a>(
    query: &str,
    items: impl IntoIterator<Item = (usize, &'a str)>,
    len: usize,
    filtered: &mut Vec<usize>,
    match_indices: &mut Vec<Vec<u32>>,
) -> Option<fuzzy::Pattern> {
    filtered.clear();
    match_indices.clear();

    let Some(ranked) = fuzzy::rank_indexing_best(query, items, INDEXED_ROWS) else {
        filtered.extend(0..len);
        match_indices.resize(len, Vec::new());
        return None;
    };

    fill_ranked(ranked, filtered, match_indices);
    fuzzy::parse_query(query)
}

/// Spill `ranked` into the parallel `filtered` and `match_indices` vectors
/// [`rank_into`] fills, which are empty on entry.
fn fill_ranked(
    ranked: fuzzy::Ranked<'_, usize>,
    filtered: &mut Vec<usize>,
    match_indices: &mut Vec<Vec<u32>>,
) {
    filtered.reserve(ranked.matches.len());
    match_indices.reserve(ranked.indexed);
    for (row, m) in ranked.matches.into_iter().enumerate() {
        filtered.push(m.item);
        if row < ranked.indexed {
            match_indices.push(m.matched_indices);
        }
    }
}

/// Matched offsets for filtered `row`, stored when [`rank_into`] indexed it and
/// derived from `haystack` when it did not.
///
/// `scratch` holds a derived list, and a caller painting a window reuses one
/// across its rows rather than allocating per row. `matching` is working memory
/// for the same window and holds nothing the caller reads.
pub(crate) fn row_indices<'a>(
    stored: &'a [Vec<u32>],
    pattern: Option<&fuzzy::Pattern>,
    row: usize,
    haystack: &str,
    scratch: &'a mut Vec<u32>,
    matching: &mut fuzzy::Scratch,
) -> &'a [u32] {
    if let Some(indices) = stored.get(row) {
        return indices;
    }

    scratch.clear();
    if let Some(pattern) = pattern {
        fuzzy::indices_of_parsed(pattern, haystack, scratch, matching);
    }
    scratch
}

/// Query-driven fuzzy result list over a fixed `base` set of paths, decoupled
/// from any input widget.
///
/// The file finder and the palette's inline pickers drive the same list from a
/// query string. The owner sets `base`, calls [`PickList::refilter`] with the
/// query, and reads `filtered`/`match_indices`/`selected` to render.
pub struct PickList {
    /// Candidate paths the query filters over.
    ///
    /// Owned rather than shared so a streaming walk can append to it, which is
    /// what lets the display strings and the current match survive a batch.
    /// Move it through [`Self::set_base`] or [`Self::extend_base`]. Replacing it
    /// by hand leaves [`Self::base_generation`] behind, and the display cache
    /// would then read stale rows as a prefix of the new set.
    pub base: Vec<PathBuf>,
    /// Bumped whenever [`Self::base`] is replaced, and deliberately not when it
    /// is extended.
    ///
    /// This is what makes a shorter display cache safe to treat as a prefix of
    /// a longer base rather than as something built from other paths entirely.
    pub base_generation: u64,
    /// Indices into `base`, after filtering, in display order.
    pub filtered: Vec<usize>,
    /// Per-row matched character offsets into the row's display string, for the
    /// leading [`Self::indexed`] rows of `filtered`. A listing's row holds only
    /// the offsets of its `./` anchor, and is empty with no anchor. The offsets
    /// are sorted and deduplicated, so the renderer searches them with no
    /// further work.
    ///
    /// Read it through [`Self::row_indices`], which covers the rows past the
    /// end of this.
    pub match_indices: Vec<Vec<u32>>,
    /// How many leading rows of `filtered` are ranked and have their offsets in
    /// [`Self::match_indices`].
    ///
    /// Deriving offsets costs more than deciding what matched, so a list far
    /// longer than any viewport derives them only as deep as something
    /// plausibly paints. Rows below derive theirs on demand.
    ///
    /// After a scan, those rows are also in no particular order. Finding this
    /// many best rows is a partition, which leaves the rest where it happens to
    /// leave them, and ordering tens of thousands of matches nothing paints is
    /// what that spares. A row past here is a match, not a rank.
    ///
    /// A listing ranks nothing, so its rows past here keep listing order, and
    /// each derives the offsets of its `./` anchor on demand.
    pub indexed: usize,
    pub selected: usize,
    /// The count of results that the rendered list shows whole, refreshed each
    /// frame by the owner's render so [`PickList::page`] steps by results.
    ///
    /// A wrapped label takes more than one row, so this counts results and not
    /// rows. `None` before the first render, where the step falls back to a
    /// single result.
    pub viewport_rows: Option<usize>,
    /// The document rows of the results that a pool has measured, or `None`
    /// before a pool asks.
    ///
    /// Derived state. `render::picker::ensure_row_tops` builds and extends it,
    /// and `render::picker::row_tops` answers it only while its key holds.
    pub row_tops: Option<RowTops>,
    /// Process-monotonic stamp bumped on construction and every refilter, so a
    /// render pool versions the filter state in O(1) instead of hashing the
    /// whole filtered index.
    pub filter_generation: u64,
    /// When set, rows and fuzzy haystacks render as `<owning-root basename>/<path
    /// relative to that root>` by longest-prefix match instead of relative to a
    /// single `git_root`. Set for the cross-workspace scope. `None` leaves every
    /// existing finder git-root-relative.
    pub display_roots: Option<Vec<PathBuf>>,
    /// Whether a query with no pattern lists [`Self::base`] in its own order
    /// rather than alphabetically.
    ///
    /// For a candidate set whose order carries meaning, such as branches with
    /// HEAD's first, where Enter on an empty query takes the first row. A
    /// pattern still ranks by score.
    pub keeps_base_order: bool,
    /// Rendered display string per base path, or `None` before the first
    /// [`Self::refilter`].
    ///
    /// Derived state. [`Self::refilter`] rebuilds it whenever its inputs move,
    /// so clearing it is safe and setting it is not possible from outside this
    /// module.
    pub display: Option<DisplayCache>,
    /// The query [`Self::filtered`] holds the matches for, and how much of the
    /// base it had seen at the time.
    ///
    /// A longer query starts from those rows rather than the whole base, and a
    /// base that has since grown contributes only its tail, so the two compose
    /// into one candidate set.
    ///
    /// `None` wherever the rows stopped meaning anything. That is before the
    /// first refilter, once the base was replaced under them, and once a caller
    /// dropped the results outright.
    ///
    /// Derived state, like [`Self::display`]. [`Self::refilter`] maintains it
    /// against the rows it produces, and [`Self::clear_results`] is how an
    /// owner drops both together.
    pub last_filter: Option<(String, usize)>,
    /// The pattern half of [`Self::last_filter`], already parsed.
    ///
    /// A row below [`Self::indexed`] derives its own highlight offsets while
    /// painting, and every row of a painted window derives them against this
    /// same query, so parsing it there would be the identical parse per row per
    /// frame.
    ///
    /// `None` wherever `last_filter` is, and also where the query holds no
    /// atoms to match on. Maintained only by [`Self::remember_filter`] and
    /// [`Self::forget_filter`], which is what keeps it from drifting away from
    /// the query it stands for.
    pub last_pattern: Option<fuzzy::Pattern>,
    /// How many candidates the last [`Self::refilter`] handed the matcher.
    ///
    /// A query that extends its predecessor scores only the rows that already
    /// matched, so this falls away from the base length as a query grows. It is
    /// the only outward sign that the narrowing happened, results being
    /// identical either way.
    pub scored: usize,
}

/// One query's scan over a pick list's display rows, carrying everything it
/// needs so it can run away from the list it came from.
///
/// [`PickList::begin_refilter`] produces one, [`Self::run`] does the matching,
/// and [`PickList::apply_scan`] takes the result. A caller wanting the scan off
/// its own thread puts `run` on a worker. One that does not simply calls it.
pub struct Scan {
    /// The whole query, kept so the result can say what it answers.
    query: String,
    /// The query with its `./` anchor removed, which is what actually matches.
    pattern: String,
    anchor: Option<String>,
    anchor_len: u32,
    rows: Arc<Vec<Arc<str>>>,
    candidates: Candidates,
    /// How much of the base the rows covered when this was prepared.
    covered: usize,
    /// Set by the picker once a later query supersedes this one, which
    /// [`Self::run`] reads as it scores and answers by giving up.
    ///
    /// `None` for a scan the caller runs to completion on its own thread, which
    /// has nothing to be superseded by.
    cancel: Option<Arc<AtomicBool>>,
}

/// Which rows a [`Scan`] offers to the matcher.
enum Candidates {
    /// Every row, for a query that cannot narrow a previous result.
    Every,
    /// The rows a shorter query already matched, plus whatever a walk appended
    /// since it ran. Everything else was offered to that shorter query and
    /// rejected, and a longer one cannot revive it.
    Narrowed {
        previous: Vec<usize>,
        arrived: Range<usize>,
    },
}

/// What a [`Scan`] produced, in the shape [`PickList`] keeps it.
pub struct ScanOutcome {
    query: String,
    covered: usize,
    filtered: Vec<usize>,
    match_indices: Vec<Vec<u32>>,
    indexed: usize,
    pub scored: usize,
}

/// Which of an owner's two pickers a [`PendingScan`] reports back to.
///
/// A file-opening picker shows its list, or a fallback of ignored files while
/// that list holds no match. Both refilter on the same keystroke, so each scan
/// names the picker whose sink takes its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanTarget {
    List,
    Fallback,
}

impl ScanTarget {
    /// Tag a scan from [`PathPicker::begin_scan`] as one this picker takes back.
    pub(crate) fn tag(self, begun: Option<(u64, Scan)>) -> Option<PendingScan> {
        begun.map(|(generation, scan)| PendingScan {
            target: self,
            generation,
            scan,
        })
    }
}

/// A scan [`PathPicker::begin_scan`] handed back, for the owner to run on a
/// worker against the picker that `target` names.
pub struct PendingScan {
    pub target: ScanTarget,
    pub generation: u64,
    pub scan: Scan,
}

impl Scan {
    /// Match and rank, which is the expensive half and touches nothing but this.
    ///
    /// `None` means a later query superseded this one while it scored. The
    /// caller drops it rather than reporting it, since the rows it answers for
    /// are a query the user has already typed past.
    pub fn run(self) -> Option<ScanOutcome> {
        let anchor = self.anchor.as_deref();
        let keeps = |display: &str| anchor.is_none_or(|a| display.starts_with(a));

        let scored = match &self.candidates {
            Candidates::Every => self.rows.len(),
            Candidates::Narrowed { previous, arrived } => previous.len() + arrived.len(),
        };

        let mut outcome = ScanOutcome {
            query: self.query.clone(),
            covered: self.covered,
            filtered: Vec::new(),
            match_indices: Vec::new(),
            indexed: 0,
            scored,
        };

        // `begin_refilter` only builds a scan for a query with atoms, so this
        // holds for every scan that reaches a worker.
        let Some(pattern) = fuzzy::parse_query(&self.pattern) else {
            return Some(outcome);
        };

        // Materialized rather than streamed, because a split hands each thread a
        // contiguous share and an iterator has no shares to hand out.
        let candidates: Vec<usize> = match &self.candidates {
            Candidates::Every => (0..self.rows.len())
                .filter(|&idx| keeps(&self.rows[idx]))
                .collect(),
            Candidates::Narrowed { previous, arrived } => previous
                .iter()
                .copied()
                .chain(arrived.clone())
                .filter(|&idx| keeps(&self.rows[idx]))
                .collect(),
        };

        let cancel = self.cancel.as_deref();
        let matched = match candidates.len() >= PARALLEL_SCAN_MIN {
            true => self.score_across_cores(&pattern, &candidates, cancel)?,
            false => fuzzy::score_candidates(
                &pattern,
                candidates.iter().map(|&idx| (idx, &*self.rows[idx])),
                cancel,
            )?,
        };

        let ranked = fuzzy::rank_scored(&pattern, matched, INDEXED_ROWS);

        outcome.indexed = ranked.indexed;
        for (row, m) in ranked.matches.into_iter().enumerate() {
            outcome.filtered.push(m.item);
            if row < ranked.indexed {
                outcome
                    .match_indices
                    .push(prepend_anchor(self.anchor_len, m.matched_indices));
            }
        }

        Some(outcome)
    }

    /// Score `candidates` on one thread per core, concatenated in chunk order.
    ///
    /// Chunks are contiguous and rejoin in the order they were cut, so the list
    /// this hands back is the one a single pass builds, and the rank derived
    /// from it is byte-identical. A thread that finds the cancel flag
    /// set abandons its chunk, and its `None` is the whole scan's answer.
    fn score_across_cores<'a>(
        &'a self,
        pattern: &fuzzy::Pattern,
        candidates: &[usize],
        cancel: Option<&AtomicBool>,
    ) -> Option<Vec<fuzzy::RankedMatch<'a, usize>>> {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let chunk = candidates.len().div_ceil(threads);

        let chunks: Vec<Option<Vec<fuzzy::RankedMatch<'a, usize>>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = candidates
                .chunks(chunk)
                .map(|share| {
                    scope.spawn(move || {
                        fuzzy::score_candidates(
                            pattern,
                            share.iter().map(|&idx| (idx, &*self.rows[idx])),
                            cancel,
                        )
                    })
                })
                .collect();

            handles
                .into_iter()
                .map(|h| h.join().expect("a scoring thread panicked"))
                .collect()
        });

        let mut matched = Vec::new();
        for share in chunks {
            matched.extend(share?);
        }

        Some(matched)
    }
}

/// The display string of every base path, and the order an unfiltered list
/// shows them in.
///
/// Deriving one relativizes the path, substitutes the home directory, and
/// builds a `String`. The filter needs all of them on every keystroke while the
/// renderer formats only the rows on screen, so a large repo would spend most
/// of a keystroke rebuilding strings that did not change.
pub struct DisplayCache {
    /// Which candidate set these rows describe. Everything else here is what
    /// [`row_display`] reads, so a cache hit is equivalent to deriving the
    /// strings again.
    base_generation: u64,
    git_root: PathBuf,
    display_roots: Option<Vec<PathBuf>>,
    home: Option<PathBuf>,
    /// One string per base entry, in the same order, covering a prefix of the
    /// base. A walk that appended since this was built leaves the tail
    /// uncovered, and its length is what says where that tail starts.
    ///
    /// Shared rather than owned so a background scan can read the haystacks
    /// without a copy of them. Each row is itself shared, so the copy
    /// [`Arc::make_mut`] makes when a scan is in flight moves pointers rather
    /// than the strings, and appending a walk batch stays proportional to the
    /// batch.
    pub rows: Arc<Vec<Arc<str>>>,
    /// Indices into [`Self::rows`], ordered by the string each names, which is
    /// the order an empty query lists them in.
    ///
    /// It orders a prefix of the rows. The rows that a walk appended past its
    /// length stay unordered until a listing orders them through
    /// [`PickList::order_display`].
    sorted: Vec<usize>,
    /// Bumped on each rebuild, so a test can tell a reuse from a rebuild.
    pub generation: u64,
}

impl DisplayCache {
    /// Derive and order the display string of every path in `base`.
    ///
    /// `base_generation` and `generation` come back at 0. The list that
    /// installs the cache stamps them, since only it knows which base the rows
    /// describe.
    ///
    /// Costs a string per path and a sort, so a caller off the loop derives
    /// ahead for a list the loop is about to show.
    pub(crate) fn derive(
        base: &[PathBuf],
        git_root: &Path,
        display_roots: Option<&[PathBuf]>,
        home: Option<PathBuf>,
    ) -> DisplayCache {
        let rows: Vec<Arc<str>> = base
            .iter()
            .map(|path| Arc::from(row_display(path, git_root, display_roots, home.as_deref())))
            .collect();

        let mut sorted: Vec<usize> = (0..rows.len()).collect();
        sorted.sort_by(|&a, &b| rows[a].cmp(&rows[b]));

        DisplayCache {
            base_generation: 0,
            git_root: git_root.to_path_buf(),
            display_roots: display_roots.map(<[PathBuf]>::to_vec),
            home,
            rows: Arc::new(rows),
            sorted,
            generation: 0,
        }
    }

    /// The rows, for a test outside this module that tells a reuse from a
    /// rebuild by their allocation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rows(&self) -> &Arc<Vec<Arc<str>>> {
        &self.rows
    }
}

/// Which caller-owned candidate set a [`PathPicker::refilter_with_base`] is over.
///
/// `identity` names the set. Two calls carrying the same one are over a base
/// that has only been appended to since, which is what lets the rows already
/// derived for it stand. Anything that can reorder or replace entries has to
/// change it.
///
/// `len` is how long the set was, so the append is a tail to derive rather than
/// a list to rebuild.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BaseId {
    pub identity: u64,
    pub len: usize,
}

/// The document row that each result of a [`PickList`] starts on in a list of
/// one width, measured as far as a pool has asked.
///
/// A wrapped label takes more than one row, so a pool that pages the list needs
/// the sum of the heights before each result. The key names what those heights
/// depend on, which is the rows of a filter, the list width, and the browse
/// prefix. A change to any of them starts the table over.
pub struct RowTops {
    pub generation: u64,
    pub len: usize,
    pub width: u16,
    pub prefix: String,
    /// The row that result `i` starts on at index `i`, then the row after the
    /// last measured result.
    pub tops: Vec<u32>,
}

impl RowTops {
    /// Whether the table holds for the rows of filter `generation`, `len`
    /// results long, in a list `width` cells wide whose labels start with
    /// `prefix`.
    pub fn holds(&self, generation: u64, len: usize, width: u16, prefix: &str) -> bool {
        (self.generation, self.len, self.width) == (generation, len, width) && self.prefix == prefix
    }
}

/// The cell and the display scale that a pixel list lays its rows out by.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowMetrics {
    /// The grid cell in physical px, width then height.
    pub cell: [u16; 2],
    /// The physical px of one logical px.
    pub scale: f32,
}

impl RowMetrics {
    /// The physical px of `logical` board px, rounded.
    pub fn px(&self, logical: u16) -> u32 {
        (f32::from(logical) * self.scale).round() as u32
    }

    /// The physical px of the box of a row of `lines` lines, which holds the
    /// lines and the pad over and under them.
    pub fn box_height(&self, lines: u32) -> u32 {
        lines * self.line_height() + 2 * self.px(ROW_PAD)
    }

    /// The physical px from the top of a row of `lines` lines to the top of the
    /// row after it.
    pub fn pitch(&self, lines: u32) -> u32 {
        self.box_height(lines) + self.px(ROW_GAP)
    }

    /// The physical px that a list `rows` cells tall gives its rows.
    ///
    /// The gap after the last row stands past the list, so the budget counts
    /// one gap more than the cells hold.
    pub fn extent(&self, rows: u16) -> u32 {
        u32::from(rows) * self.line_height() + self.px(ROW_GAP)
    }

    /// The one-line rows whose boxes fit whole in a list `rows` cells tall, at
    /// least one.
    ///
    /// A list of one-line rows steps its window and its page keys by this, so
    /// the selection never stands in a box that the list cuts.
    pub fn fit(&self, rows: u16) -> usize {
        (self.extent(rows) / self.pitch(1)).max(1) as usize
    }

    /// The physical px from the list's top to the top of result `result`, from
    /// `tops`, the line that each result starts on as [`RowTops`] sums them.
    ///
    /// [`RowTops`]: crate::picker::RowTops
    pub fn top(&self, tops: &[u32], result: usize) -> u32 {
        let spacing = 2 * self.px(ROW_PAD) + self.px(ROW_GAP);
        tops[result] * self.line_height() + result as u32 * spacing
    }

    /// Where a paint whose first physical px row is `at` starts, from `tops` as
    /// [`Self::top`] reads them, or `None` at or past the top of the entry
    /// after the last measured result.
    ///
    /// The paint starts on the last result whose top is at most `at`, with the
    /// px of that result above `at` skipped.
    pub fn start(&self, tops: &[u32], at: u32) -> Option<RowStart> {
        let end = tops.len().checked_sub(1)?;
        if at >= self.top(tops, end) {
            return None;
        }
        let (mut low, mut high) = (0, end - 1);
        while low < high {
            let middle = (low + high).div_ceil(2);
            match self.top(tops, middle) <= at {
                true => low = middle,
                false => high = middle - 1,
            }
        }
        Some(RowStart {
            result: low,
            skip: (at - self.top(tops, low)) as u16,
        })
    }

    /// The cell row that holds physical px row `y`, and the nudge in logical
    /// px that sets a line's top on `y` from that row's top.
    pub fn place(&self, y: u32) -> (u16, i16) {
        let height = self.line_height();
        let offset = (y % height) as f32 / self.scale;
        ((y / height) as u16, offset.round() as i16)
    }

    /// The sixteenths of a cell's width nearest `logical` board px.
    pub fn cols(&self, logical: u16) -> u16 {
        self.px_cols(self.px(logical))
    }

    /// The sixteenths of a cell's width nearest `px` physical px.
    pub fn px_cols(&self, px: u32) -> u16 {
        let width = u32::from(self.cell[0]);
        ((px * 16 + width / 2) / width) as u16
    }

    /// The sixteenths of a cell's height nearest `logical` board px.
    pub fn rows16(&self, logical: u16) -> u16 {
        self.px_rows16(self.px(logical))
    }

    /// The sixteenths of a cell's height nearest `px` physical px.
    pub fn px_rows16(&self, px: u32) -> u16 {
        let height = self.line_height();
        ((px * 16 + height / 2) / height) as u16
    }

    /// The sixteenths of a cell's height that the box of a row of `lines`
    /// lines takes.
    pub fn box16(&self, lines: u16) -> u16 {
        lines * 16 + self.rows16(2 * ROW_PAD)
    }

    fn line_height(&self) -> u32 {
        u32::from(self.cell[1])
    }
}

/// The first result that a paint of a path list shows, with the count of that
/// result's cell rows above the paint's area, or of its physical px in a pixel
/// list.
///
/// The live list starts on a whole result. A pooled page starts wherever its
/// first document row falls, and that row is partway through a label when the
/// label wraps across the page's top edge.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RowStart {
    pub result: usize,
    pub skip: u16,
}

/// The list columns and the preview text of a fitted plate, measured when the
/// rows of its list change.
///
/// A fit holds until the list refilters or its window holds another count of
/// results, so a selection move never moves the plate. A label that a
/// selection scrolls into view wider than the list wraps at `/`, as a label
/// past the plate's cap does.
pub struct PlateFit {
    /// The [`PickList::filter_generation`] of the rows the fit measured.
    pub generation: u64,
    /// The results of the window the fit measured.
    pub list_rows: u16,
    /// The list's columns, as render's `list_columns` gives them.
    pub list: u16,
    /// The columns of text the preview takes, the typical line of the widest
    /// file in the window, from render's `PREVIEW_TEXT_MIN` to
    /// `PREVIEW_TEXT_COLUMNS`.
    pub preview_text: u16,
    /// The typical line of each file the fits of this list have sampled, by
    /// path.
    ///
    /// A refit keeps these, so a filter change reads only the files that no
    /// earlier window showed.
    pub samples: HashMap<PathBuf, u16>,
}

impl Default for PickList {
    fn default() -> Self {
        Self {
            base: Vec::new(),
            base_generation: next_generation(),
            filtered: Vec::new(),
            match_indices: Vec::new(),
            indexed: 0,
            selected: 0,
            viewport_rows: None,
            row_tops: None,
            filter_generation: next_generation(),
            display_roots: None,
            keeps_base_order: false,
            display: None,
            last_filter: None,
            last_pattern: None,
            scored: 0,
        }
    }
}

impl PickList {
    /// Absolute path of the currently selected filtered row, if any.
    pub(crate) fn selected_path(&self) -> Option<&Path> {
        self.filtered
            .get(self.selected)
            .and_then(|i| self.base.get(*i))
            .map(|p| p.as_path())
    }

    /// Adjust the selection cursor by `delta`, saturating at list bounds.
    pub fn move_selection(&mut self, delta: i32) {
        nav_move(self.filtered.len(), &mut self.selected, delta);
    }

    /// Page the selection in `dir` (negative up, positive down) by half the
    /// results that the rendered list shows whole. Before the first render sets
    /// [`Self::viewport_rows`] the step falls back to a single result.
    pub(crate) fn page(&mut self, dir: i32) {
        self.move_selection(dir * nav_page_step(self.viewport_rows));
    }

    /// Re-run the matcher over `base` for `query` via
    /// [`crate::fuzzy::match_and_rank`], ordering matches by score descending,
    /// ties alphabetical. Empty or whitespace-only input lists every candidate
    /// alphabetically, or in base order under [`Self::keeps_base_order`].
    ///
    /// A leading `./` token anchors to the workspace root. Candidates are first
    /// restricted to those whose display path starts with the token's prefix,
    /// and the rest of the query fuzzy-matches within them. The anchored prefix
    /// is highlighted on every surviving row. See [`split_root_anchor`].
    ///
    /// `match_indices` is rebuilt in parallel to `filtered`. Each element is the
    /// sorted, deduplicated set of matched character offsets in that row's
    /// display string, or empty when no pattern or anchor is active.
    pub fn refilter(&mut self, query: &str, git_root: &Path) {
        if let Some(scan) = self.begin_refilter(query, git_root)
            && let Some(outcome) = scan.run()
        {
            self.apply_scan(outcome);
        }
    }

    /// Refilter as far as this thread has to, handing back the scan when one is
    /// left to run.
    ///
    /// Everything needing the pick list itself happens here. The display strings
    /// are brought up to date against the base, and a query with no pattern is
    /// listed outright, that being a walk of an order already built rather than
    /// a scan. A query with a pattern yields a [`Scan`], which carries what it
    /// needs and so can run anywhere, and whose result goes to
    /// [`Self::apply_scan`].
    ///
    /// The results on display are left alone until then, so a caller running the
    /// scan elsewhere keeps painting the previous query's rows rather than
    /// blanking the list while it waits.
    pub(crate) fn begin_refilter(&mut self, query: &str, git_root: &Path) -> Option<Scan> {
        let (anchor, pattern) = split_root_anchor(query);
        let anchor_len = anchor.map_or(0, |a| a.chars().count()) as u32;

        // Before the rows are read, since a rebuild here is what makes the
        // previous result meaningless.
        self.ensure_display(git_root);

        // A grown base contributes only what arrived after the previous result,
        // every row before that having already been offered to the same query.
        let arrived = match self.narrows_previous(query, anchor, pattern) {
            true => self.last_filter.as_ref().map(|&(_, covered)| covered),
            false => None,
        };

        if fuzzy::parse_query(pattern).is_none() {
            // The rows ordered at cache build and by earlier listings stay
            // ordered, so this sorts only what a walk appended since.
            self.order_display();
            let cache = self.display.as_ref().expect("ensure_display builds one");

            let listed: Vec<usize> = if self.keeps_base_order {
                (0..cache.rows.len())
                    .filter(|&idx| anchor.is_none_or(|prefix| cache.rows[idx].starts_with(prefix)))
                    .collect()
            } else {
                // Byte-lexicographic order keeps every row that shares a prefix
                // contiguous, so the anchor's rows are one range of the order.
                let (start, end) = match anchor {
                    None => (0, cache.sorted.len()),
                    Some(prefix) => {
                        let start = cache
                            .sorted
                            .partition_point(|&idx| &*cache.rows[idx] < prefix);
                        let len = cache.sorted[start..]
                            .partition_point(|&idx| cache.rows[idx].starts_with(prefix));
                        (start, start + len)
                    },
                };
                cache.sorted[start..end].to_vec()
            };

            self.match_indices = vec![(0..anchor_len).collect(); listed.len().min(INDEXED_ROWS)];
            self.indexed = self.match_indices.len();
            self.scored = 0;
            self.filtered = listed;
            let covered = self.base.len();
            self.remember_filter(query.to_string(), covered);
            self.clamp_selected();
            self.filter_generation = next_generation();
            return None;
        }

        let cache = self.display.as_ref().expect("ensure_display builds one");
        let candidates = match arrived {
            Some(covered) => Candidates::Narrowed {
                previous: self.filtered.clone(),
                arrived: covered..cache.rows.len(),
            },
            None => Candidates::Every,
        };

        Some(Scan {
            query: query.to_string(),
            pattern: pattern.to_string(),
            anchor: anchor.map(str::to_string),
            anchor_len,
            rows: Arc::clone(&cache.rows),
            candidates,
            covered: self.base.len(),
            cancel: None,
        })
    }

    /// Take the rows a [`Scan`] produced as the current result.
    pub(crate) fn apply_scan(&mut self, outcome: ScanOutcome) {
        self.filtered = outcome.filtered;
        self.match_indices = outcome.match_indices;
        self.indexed = outcome.indexed;
        self.scored = outcome.scored;
        self.remember_filter(outcome.query, outcome.covered);
        self.clamp_selected();
        self.filter_generation = next_generation();
    }

    /// Record `query` as the filter [`Self::filtered`] holds, over a base of
    /// `covered` paths, parsing its pattern half for the highlight derivation.
    fn remember_filter(&mut self, query: String, covered: usize) {
        self.last_pattern = fuzzy::parse_query(split_root_anchor(&query).1);
        self.last_filter = Some((query, covered));
    }

    /// Drop the record of what [`Self::filtered`] matched, for a caller whose
    /// rows have stopped standing for anything.
    fn forget_filter(&mut self) {
        self.last_filter = None;
        self.last_pattern = None;
    }

    /// Highlight offsets for filtered row `row`.
    ///
    /// A row the refilter indexed returns its stored offsets. A row past that
    /// block was never indexed, so it is derived now into `scratch`, which a
    /// caller painting a window reuses across its rows. `matching` is working
    /// memory for the same window, and holds nothing the caller needs to read.
    pub fn row_indices<'a>(
        &'a self,
        row: usize,
        scratch: &'a mut Vec<u32>,
        matching: &mut fuzzy::Scratch,
    ) -> &'a [u32] {
        if let Some(indices) = self.match_indices.get(row) {
            return indices;
        }

        scratch.clear();
        let Some((query, _)) = self.last_filter.as_ref() else {
            return scratch;
        };
        let (Some(cache), Some(&idx)) = (self.display.as_ref(), self.filtered.get(row)) else {
            return scratch;
        };

        let anchor_len = split_root_anchor(query)
            .0
            .map_or(0, |anchor| anchor.chars().count()) as u32;
        if let Some(pattern) = self.last_pattern.as_ref() {
            fuzzy::indices_of_parsed(pattern, &cache.rows[idx], scratch, matching);
        }

        *scratch = prepend_anchor(anchor_len, mem::take(scratch));
        scratch
    }

    /// Whether `query` only narrows what [`Self::last_filter`] already matched,
    /// so the matcher can be handed [`Self::filtered`] instead of the whole
    /// base.
    ///
    /// The rows survive three separate conditions. The query has to extend the
    /// one behind them, since a shorter or divergent one can match rows they
    /// dropped. The `./` anchor has to have stayed absent or grown, a longer
    /// root prefix keeping strictly fewer rows. The pattern after the anchor
    /// has to extend the previous pattern in a way that narrows at all, which
    /// [`fuzzy::extension_narrows`] decides.
    fn narrows_previous(&self, query: &str, anchor: Option<&str>, pattern: &str) -> bool {
        let Some((previous, _)) = self.last_filter.as_ref() else {
            return false;
        };
        if !query.starts_with(previous) {
            return false;
        }

        let (previous_anchor, previous_pattern) = split_root_anchor(previous);
        let anchor_narrows = match (previous_anchor, anchor) {
            (None, None) => true,
            (Some(was), Some(now)) => now.starts_with(was),
            _ => false,
        };

        anchor_narrows && fuzzy::extension_narrows(previous_pattern, pattern)
    }

    /// Point the list at a different candidate set, so the next
    /// [`Self::refilter`] derives its display strings afresh.
    pub fn set_base(&mut self, base: Vec<PathBuf>) {
        self.base = base;
        self.base_generation = next_generation();
    }

    /// Take the display rows out of the list, for a caller that switches to
    /// another base and returns to this one later.
    ///
    /// The results go with them, since they index the rows being taken.
    fn take_display(&mut self) -> Option<DisplayCache> {
        self.clear_results();
        self.display.take()
    }

    /// [`Self::set_base`], with `display` as the rows already derived for a
    /// prefix of `base`.
    ///
    /// A display with more rows than `base` describes some other list, so it
    /// is dropped. The next [`Self::refilter`] still checks the root, the
    /// display roots, and the home against it, and derives only the tail it
    /// does not cover.
    fn set_base_with_display(&mut self, base: Vec<PathBuf>, display: Option<DisplayCache>) {
        self.set_base(base);
        self.clear_results();
        if let Some(mut display) = display.filter(|display| display.rows.len() <= self.base.len()) {
            display.base_generation = self.base_generation;
            self.display = Some(display);
        }
    }

    /// Append candidates, leaving the ones already there in place.
    ///
    /// The display strings already built stay valid, and so does the current
    /// match, so a streaming walk costs a batch rather than the whole set it
    /// has collected so far.
    pub(crate) fn extend_base(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        self.base.extend(paths);
    }

    /// Build the display strings for the current base, reusing what still
    /// describes it.
    ///
    /// A walk that only appended leaves every row it already built valid, so
    /// only the tail is derived, and it joins the order when a listing reads
    /// it. Anything [`row_display`] reads moving, or the base being replaced
    /// outright, still rebuilds and orders every row.
    fn ensure_display(&mut self, git_root: &Path) {
        // Resolved once for the whole list rather than per path, since
        // `row_display`'s git-root-relative branch would otherwise hit the env
        // for every candidate.
        let home = paths::home_dir();

        let describes_base = self.display.as_ref().is_some_and(|cache| {
            cache.base_generation == self.base_generation
                && cache.git_root == git_root
                && cache.display_roots == self.display_roots
                && cache.home == home
                && cache.rows.len() <= self.base.len()
        });

        if describes_base {
            let covered = self
                .display
                .as_ref()
                .expect("describes_base implies a cache")
                .rows
                .len();
            if covered < self.base.len() {
                self.extend_display(covered, git_root, home.as_deref());
            }
            return;
        }

        // The remembered rows are indices into the base being replaced, so they
        // name different paths on the other side of this rebuild.
        self.forget_filter();

        let generation = self
            .display
            .as_ref()
            .map_or(0, |cache| cache.generation + 1);
        let mut cache =
            DisplayCache::derive(&self.base, git_root, self.display_roots.as_deref(), home);
        cache.base_generation = self.base_generation;
        cache.generation = generation;
        self.display = Some(cache);
    }

    /// Derive display strings for `base[from..]`, leaving them out of the order.
    ///
    /// A walk appends a batch per turn, and only a listing reads the order. A
    /// merge per batch is a pass over every row for each turn, and a pattern
    /// query reads none of it, so [`Self::order_display`] merges on read.
    fn extend_display(&mut self, from: usize, git_root: &Path, home: Option<&Path>) {
        let display_roots = self.display_roots.as_deref();
        let tail: Vec<Arc<str>> = self.base[from..]
            .iter()
            .map(|path| Arc::from(row_display(path, git_root, display_roots, home)))
            .collect();

        let cache = self.display.as_mut().expect("the caller found a cache");
        Arc::make_mut(&mut cache.rows).extend(tail);
    }

    /// Fold the rows past the end of [`DisplayCache::sorted`] into the order.
    ///
    /// The unordered tail is sorted on its own and merged against the rows
    /// already ordered. Ties take from the ordered side, and every tail index is
    /// the larger, so the result is the order a full stable sort produces.
    fn order_display(&mut self) {
        let Some(cache) = self.display.as_mut() else {
            return;
        };
        let from = cache.sorted.len();
        if from == cache.rows.len() {
            return;
        }

        let rows = &cache.rows;
        let mut tail_order: Vec<usize> = (from..rows.len()).collect();
        tail_order.sort_by(|&a, &b| rows[a].cmp(&rows[b]));

        let mut merged = Vec::with_capacity(rows.len());
        let mut order = cache.sorted.iter().copied().peekable();
        let mut arriving = tail_order.into_iter().peekable();
        loop {
            match (order.peek(), arriving.peek()) {
                (Some(&held), Some(&new)) => {
                    if rows[held] <= rows[new] {
                        merged.push(held);
                        order.next();
                    } else {
                        merged.push(new);
                        arriving.next();
                    }
                },
                (Some(_), None) => merged.extend(order.by_ref()),
                (None, Some(_)) => merged.extend(arriving.by_ref()),
                (None, None) => break,
            }
        }
        cache.sorted = merged;
    }

    /// Drop the current results, so the next [`Self::refilter`] starts from the
    /// whole base rather than narrowing rows that no longer stand for anything.
    pub(crate) fn clear_results(&mut self) {
        self.filtered.clear();
        self.match_indices.clear();
        self.forget_filter();
    }

    fn clamp_selected(&mut self) {
        nav_clamp(self.filtered.len(), &mut self.selected);
    }
}

/// Split a leading `./` workspace-root anchor off `query`.
///
/// When the first whitespace-delimited token starts with `./`, returns that
/// token minus the `./` as a root-relative path prefix, plus the rest of the
/// query as the fuzzy pattern. A bare `./` yields an empty prefix, which every
/// path matches, so the finder lists all. A `./` in any but the first token is
/// ordinary fuzzy text and yields `(None, query)`.
fn split_root_anchor(query: &str) -> (Option<&str>, &str) {
    let after_ws = query.trim_start();
    let leading = query.len() - after_ws.len();
    let first_len = after_ws.find(char::is_whitespace).unwrap_or(after_ws.len());
    let Some(anchor) = after_ws[..first_len].strip_prefix("./") else {
        return (None, query);
    };
    (Some(anchor), query[leading + first_len..].trim_start())
}

/// Merge the `0..anchor_len` anchored-prefix character offsets into `matched`,
/// returning the sorted, deduplicated union so the renderer highlights the
/// pinned prefix alongside the fuzzy matches.
fn prepend_anchor(anchor_len: u32, matched: Vec<u32>) -> Vec<u32> {
    if anchor_len == 0 {
        return matched;
    }
    let mut indices: Vec<u32> = (0..anchor_len).chain(matched).collect();
    indices.sort_unstable();
    indices.dedup();
    indices
}

/// The display string for a candidate path, used both as the fuzzy haystack and
/// the rendered row so the two never drift.
///
/// With `display_roots` set the path renders as `<owning-root basename>/<path
/// relative to that root>`, distinguishing same-named files across the
/// cross-workspace list. Otherwise it renders relative to the single `git_root`.
pub fn row_display(
    path: &Path,
    git_root: &Path,
    display_roots: Option<&[PathBuf]>,
    home: Option<&Path>,
) -> String {
    let mut out = String::new();
    write_row_display(&mut out, path, git_root, display_roots, home);
    out
}

/// Append [`row_display`]'s text for `path` to `out`.
///
/// For the row paint, which draws one candidate per visible row every frame and
/// would otherwise allocate a fresh string for each.
pub fn write_row_display(
    out: &mut String,
    path: &Path,
    git_root: &Path,
    display_roots: Option<&[PathBuf]>,
    home: Option<&Path>,
) {
    match display_roots {
        Some(roots) => out.push_str(&workspace_rooted_display(path, roots)),
        None => paths::write_display_relative_with_home(out, path, git_root, home),
    }
}

/// Render `path` under its owning workspace root as `<root basename>/<relative>`.
///
/// The owning root is the prefix of `path` with the longest path, so a nested
/// workspace root wins over an ancestor. Falls back to the path's own display
/// when no root contains it.
fn workspace_rooted_display(path: &Path, roots: &[PathBuf]) -> String {
    let owning = roots
        .iter()
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.as_os_str().len());

    let Some(root) = owning else {
        return path.to_string_lossy().into_owned();
    };

    let base = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => base.to_string(),
        Ok(rel) => format!("{base}/{}", rel.to_string_lossy()),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// How a [`PathPicker`] previews its current selection.
pub enum PreviewPolicy {
    /// Read the selected path from disk.
    File,
    /// Preview the live in-memory buffer when the path has one open, else the
    /// disk file. The finder's Buffers scope and the palette's buffer picker.
    LiveBufferThenFile,
    /// List the selected directory's immediate children.
    Directory,
    /// No preview, for a source whose rows name no path at all.
    NoPreview,
}

/// A walk-fed path list, its fuzzy [`PickList`], and a [`Preview`] pane.
///
/// Drives both the file finder and the palette's inline argument picker, so a
/// fix to walk draining, the refilter text-cache, or preview syncing reaches
/// both instead of only the copy it was written against.
pub struct PathPicker {
    pub git_root: PathBuf,
    /// Every candidate path. Grows as walk batches arrive via
    /// [`PathPicker::pump_walk`] for a walked source. A caller-fed source leaves
    /// it empty and drives [`PathPicker::refilter_with_base`] instead.
    pub all_paths: Vec<PathBuf>,
    walk_rx: Option<UnboundedReceiver<Vec<PathBuf>>>,
    _walk_task: Option<Task<()>>,
    pub picklist: PickList,
    /// Last query run through the matcher, so a render tick with no typing
    /// short-circuits. Cleared by [`PathPicker::invalidate`] when the base set
    /// changes under a stable query.
    pub last_filter_text: String,
    /// Whether [`Self::picklist`] reflects the current base and query. Set by a
    /// refilter, cleared by [`PathPicker::invalidate`]. Gating on this rather
    /// than a non-empty result keeps a zero-match query cached instead of
    /// refiltering the whole list every render tick.
    pub filter_valid: bool,
    /// Results from scans running elsewhere, each tagged with the generation it
    /// was started at.
    scan_rx: UnboundedReceiver<(u64, ScanOutcome)>,
    scan_tx: UnboundedSender<(u64, ScanOutcome)>,
    /// The generation that a scan result must carry to land.
    ///
    /// A result arriving under any other generation answers a query the user
    /// has since typed past, so it is dropped rather than painted. That is what
    /// keeps a burst of keystrokes from showing its own history in order.
    scan_generation: u64,
    /// Whether a scan is out and has not reported back yet.
    scan_pending: bool,
    /// The flag the scan started at [`Self::scan_generation`] reads.
    ///
    /// The generation alone drops a superseded result on arrival, which spares
    /// the paint but not the scoring. A burst of K keystrokes over a large
    /// repository is K full scans of it, all but one for a query nobody is
    /// waiting on. Setting this stops those where they stand.
    scan_cancel: Arc<AtomicBool>,
    /// Held so dropping the picker cancels a scan still running for it.
    _scan_task: Option<Task<()>>,
    /// How much of [`Self::all_paths`] the pick list's base already holds, so a
    /// refilter hands it only what arrived since.
    ///
    /// Dropped by [`PathPicker::invalidate`], which every caller that replaces
    /// [`Self::all_paths`] already goes through. The callers that only truncate
    /// it are covered without that, the length no longer agreeing.
    synced_paths: Option<usize>,
    /// The caller-owned base the last [`PathPicker::refilter_with_base`] was
    /// over, so the next one can tell whether it is the same set.
    ///
    /// Dropped by [`PathPicker::invalidate`], which is what a scope flip and
    /// every other real base change already go through, so a base swapped
    /// underneath a stable identity cannot read as unchanged.
    last_base: Option<BaseId>,
    /// The display rows derived for [`Self::all_paths`], held while the pick
    /// list shows a caller's base instead, or handed in with a seeded list.
    ///
    /// A scope flip away from the walk and back again otherwise derives and
    /// sorts a row per walked path on the return, and so does every open over
    /// a cached list. The rows cover a prefix of the walk, because the walk
    /// only appends, and [`Self::reset_walk`], which starts a different list,
    /// drops them.
    pub(crate) walk_display: Option<DisplayCache>,
    /// Whether the pick list's base is [`Self::all_paths`], so a caller's base
    /// that replaces it knows the display it takes belongs to the walk.
    on_walk_base: bool,
    pub preview: Preview,
}

impl PathPicker {
    /// Create a picker over `git_root`. `walk` is the streaming walker for a
    /// file source, or `None` for a caller-fed fixed set.
    pub fn new(
        ws: &mut Workspace,
        executor: Executor,
        git_root: PathBuf,
        walk: Option<(UnboundedReceiver<Vec<PathBuf>>, Task<()>)>,
    ) -> Self {
        let (walk_rx, walk_task) = match walk {
            Some((rx, task)) => (Some(rx), Some(task)),
            None => (None, None),
        };
        let (scan_tx, scan_rx) = tokio::sync::mpsc::unbounded_channel();
        let preview = Preview::new(ws, executor);
        Self {
            git_root,
            all_paths: Vec::new(),
            walk_rx,
            _walk_task: walk_task,
            picklist: PickList::default(),
            last_filter_text: String::new(),
            filter_valid: false,
            scan_rx,
            scan_cancel: Arc::new(AtomicBool::new(false)),
            scan_tx,
            scan_generation: 0,
            scan_pending: false,
            _scan_task: None,
            synced_paths: None,
            last_base: None,
            walk_display: None,
            on_walk_base: false,
            preview,
        }
    }

    pub(crate) fn selected_path(&self) -> Option<&Path> {
        self.picklist.selected_path()
    }

    pub fn move_selection(&mut self, delta: i32) {
        self.picklist.move_selection(delta);
    }

    pub fn page(&mut self, dir: i32) {
        self.picklist.page(dir);
    }

    /// Whether the list holds no match for the current query, with no path
    /// left to arrive.
    ///
    /// True only when the rows answer the current query, the walk has
    /// delivered every path, and no row matched. A caller-fed picker counts as
    /// delivered, and so does a walk cut short by [`Self::stop_walk`]. While a
    /// scan is out or a walk still streams, the answer is false, because the
    /// rows do not yet answer for every path.
    pub fn lists_nothing(&self) -> bool {
        self.rows_empty() && !self.scan_pending
    }

    /// Whether the walk still streams paths in.
    ///
    /// False for a caller-fed picker and for a walk cut short by
    /// [`Self::stop_walk`].
    pub fn walking(&self) -> bool {
        self.walk_rx.is_some()
    }

    /// Whether the list shows no row, with every path delivered and the
    /// current query accounted for.
    ///
    /// [`Self::lists_nothing`] without the wait for a scan still out. While a
    /// scan runs, the rows on display still answer the query before it. So
    /// this answers whether the list shows a row, not whether the query
    /// matches one.
    pub(crate) fn rows_empty(&self) -> bool {
        self.walk_rx.is_none() && self.filter_valid && self.picklist.filtered.is_empty()
    }

    /// Drop the results and the query they answer, and retire a scan still out.
    ///
    /// The paths, the base the pick list holds, and its display rows stay, so
    /// the next scan derives nothing for a path already seen. That is the
    /// difference from [`Self::invalidate`], which drops the base and makes the
    /// next sync copy and derive every path again. A picker with nothing to
    /// forget stays as it is.
    pub(crate) fn forget_results(&mut self) {
        if self.last_filter_text.is_empty() && !self.filter_valid && !self.scan_pending {
            return;
        }

        self.retire_scan();
        self.last_filter_text.clear();
        self.filter_valid = false;
        self.picklist.clear_results();
    }

    /// Drain every walk batch since the last call into [`Self::all_paths`],
    /// invalidating the filter cache when any arrived. Returns whether a batch
    /// was consumed. No-op for a caller-fed source.
    pub fn pump_walk(&mut self) -> bool {
        let Some(rx) = self.walk_rx.as_mut() else {
            return false;
        };
        let mut received_any = false;
        loop {
            match rx.try_recv() {
                Ok(batch) => {
                    self.all_paths.extend(batch);
                    received_any = true;
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.walk_rx = None;
                    break;
                },
            }
        }
        if received_any {
            // A batch only appends, so the pick list keeps its base, display
            // strings, and current match, and folds the new paths in on the
            // next refilter. Only the results are stale.
            self.filter_valid = false;
        }
        received_any
    }

    /// Force the next refilter to re-run the matcher, even under an unchanged
    /// query. Callers whose base set changed (a walk batch, a scope flip) call
    /// this so the stale filtered rows do not survive.
    ///
    /// A scan still out is retired too, because its rows index the base that
    /// changed.
    pub fn invalidate(&mut self) {
        self.retire_scan();
        self.last_filter_text.clear();
        self.filter_valid = false;
        self.synced_paths = None;
        self.last_base = None;
        self.picklist.clear_results();
    }

    /// Re-root the walk. Clears the collected paths, drops the old walk task
    /// (cancelling the in-flight walk), and streams from `rx`/`task` instead.
    /// The filter cache is invalidated so the next refilter re-runs. Lets one
    /// browse picker follow the typed directory without re-allocating its
    /// preview buffers per keystroke.
    pub fn reset_walk(&mut self, rx: UnboundedReceiver<Vec<PathBuf>>, task: Task<()>) {
        self.all_paths.clear();
        self.walk_rx = Some(rx);
        self._walk_task = Some(task);
        self.walk_display = None;
        self.on_walk_base = false;
        self.invalidate();
    }

    /// Stop the walk, dropping the receiver and task so the background walk
    /// breaks on its next send. Bounds an otherwise unbounded walk once enough
    /// paths are collected.
    pub fn stop_walk(&mut self) {
        self.walk_rx = None;
        self._walk_task = None;
    }

    /// Take the display rows derived for [`Self::all_paths`], for a caller
    /// that files the list away with them.
    ///
    /// `None` when nothing derived rows for the walk, or when the rows found
    /// outnumber the paths and so describe some other list. Leaves the picker
    /// with no rows for the walk, so it suits a picker about to close.
    pub fn take_walk_display(&mut self) -> Option<DisplayCache> {
        let display = match self.on_walk_base {
            true => self.picklist.take_display(),
            false => self.walk_display.take(),
        };
        display.filter(|display| display.rows.len() <= self.all_paths.len())
    }

    /// Refilter over this picker's own walk-fed [`Self::all_paths`], skipping
    /// the work when the query is unchanged and the filter is still valid.
    ///
    /// A refilter that runs retires the scan still out, because the rows it
    /// puts on display replace the ones that scan answers.
    pub fn refilter(&mut self, query: &str) {
        if query == self.last_filter_text && self.filter_valid {
            return;
        }

        self.retire_scan();
        self.sync_base();
        self.run_refilter(query);
    }

    /// Bring the pick list's base up to date with the walk.
    ///
    /// A walk only ever appends, so the pick list is handed the paths that
    /// arrived since it last looked rather than a fresh copy of all of them.
    /// Copying every path per keystroke would also discard its display strings,
    /// which is the expensive half.
    ///
    /// A base handed over whole takes back the rows [`Self::walk_display`]
    /// holds for the walk, so a return from a caller's base derives only what
    /// the walk added since.
    fn sync_base(&mut self) {
        match self.synced_paths {
            Some(synced) if synced == self.all_paths.len() => {},
            Some(synced) if synced < self.all_paths.len() => {
                self.picklist
                    .extend_base(self.all_paths[synced..].iter().cloned());
            },
            _ => self
                .picklist
                .set_base_with_display(self.all_paths.clone(), self.walk_display.take()),
        }
        self.synced_paths = Some(self.all_paths.len());
        self.on_walk_base = true;
    }

    /// Prepare the scan for `query`, for a caller that will run it elsewhere.
    ///
    /// Does everything a refilter does except the matching, and stamps what is
    /// left with a fresh generation. Hand the [`Scan`] and that generation to
    /// [`Self::scan_sink`]'s sender, and [`Self::pump_scan`] takes it from
    /// there. `None` means the query needed no scan and the list is already
    /// current, which an empty query is.
    ///
    /// The rows on display are untouched until a result lands, so a picker with
    /// a scan in flight keeps painting the query before it. A query answered
    /// inline retires the scan still out, whose rows answer an older query.
    ///
    /// A walk batch under the same query waits for that query's scan still
    /// out, and the call answers `None`. A restart per batch cancels the scan
    /// and scores its rows again, so a long walk lands few results. The base
    /// stays as the scan saw it. The first call after the scan lands starts the
    /// next scan over its matches and every batch since. So the base trails the
    /// walk by up to one scan, and so does a box height taken from the base.
    pub fn begin_scan(&mut self, query: &str) -> Option<(u64, Scan)> {
        if query == self.last_filter_text && (self.filter_valid || self.scan_pending) {
            return None;
        }
        self.sync_base();

        // Marked valid on the way out rather than on arrival. It says a scan for
        // this query is accounted for, not that its answer is in hand.
        self.last_filter_text = query.to_string();
        self.filter_valid = true;

        let Some(scan) = self.picklist.begin_refilter(query, &self.git_root) else {
            self.retire_scan();
            return None;
        };
        Some(self.supersede(scan))
    }

    /// Stamp `scan` with a fresh generation and tell the one before it to stop.
    ///
    /// The flag the running scan holds is set rather than replaced in place,
    /// because it is what that scan reads. A fresh one takes its place for the
    /// scan starting now.
    fn supersede(&mut self, mut scan: Scan) -> (u64, Scan) {
        self.scan_cancel.store(true, Ordering::Relaxed);
        self.scan_cancel = Arc::new(AtomicBool::new(false));
        scan.cancel = Some(Arc::clone(&self.scan_cancel));

        self.scan_generation = next_generation();
        self.scan_pending = true;
        (self.scan_generation, scan)
    }

    /// Retire the scan still out, so that its result never lands.
    ///
    /// An inline answer, a replaced base, and a re-root each change what the
    /// rows index with no scan of their own to supersede the one out. That scan
    /// answers a query or a base the rows have left. Its result paints the
    /// wrong rows, or indexes past the end of a smaller base.
    fn retire_scan(&mut self) {
        self.scan_cancel.store(true, Ordering::Relaxed);
        self.scan_cancel = Arc::new(AtomicBool::new(false));
        self.scan_generation = next_generation();
        self.scan_pending = false;
    }

    /// The sender a scan's runner reports back through, and the task slot that
    /// keeps it alive.
    pub fn scan_sink(&mut self) -> UnboundedSender<(u64, ScanOutcome)> {
        self.scan_tx.clone()
    }

    /// Run a scan [`Self::begin_scan`] handed back on a worker.
    ///
    /// Matching and ranking a large base is too much to do inside the update
    /// path, where input and paint would wait on it. The rows on display stay
    /// as they are until [`Self::pump_scan`] takes the result, and the wake is
    /// what makes that happen without another keystroke, since the pumps poll
    /// with a noop waker.
    pub fn spawn_scan(
        &mut self,
        executor: &Executor,
        redraw: Arc<Notify>,
        generation: u64,
        scan: Scan,
    ) {
        let sink = self.scan_sink();
        let task = executor.spawn_blocking(move || {
            // A cancelled scan reports nothing. Its rows answer a query the
            // picker has typed past, and the scan that superseded it is the one
            // whose arrival wakes the paint.
            let Some(outcome) = scan.run() else {
                return;
            };
            if sink.send((generation, outcome)).is_ok() {
                redraw.notify_one();
            }
        });
        self.hold_scan(task);
    }

    /// [`Self::begin_scan`] over a caller-owned `base` rather than the walk.
    ///
    /// This leaves out the matching for the caller to run elsewhere, standing
    /// to [`Self::refilter_with_base`] as [`Self::begin_scan`] does to a plain
    /// refilter. The identity rules are that method's, so a base whose `id` has
    /// not moved keeps the rows already derived from it.
    ///
    /// A base that grew under the same query waits for that query's scan still
    /// out, as a walk batch does in [`Self::begin_scan`]. The pick list keeps
    /// the base that the scan saw until the next scan starts.
    pub fn begin_scan_with_base(
        &mut self,
        query: &str,
        base: &[PathBuf],
        id: BaseId,
    ) -> Option<(u64, Scan)> {
        if query == self.last_filter_text && (self.filter_valid || self.scan_pending) {
            return None;
        }

        self.adopt_base(base, id);
        // The pick list now holds a caller's set rather than a prefix of the
        // walk, so the next walk-fed refilter starts over.
        self.synced_paths = None;

        self.last_filter_text = query.to_string();
        self.filter_valid = true;

        let Some(scan) = self.picklist.begin_refilter(query, &self.git_root) else {
            self.retire_scan();
            return None;
        };
        Some(self.supersede(scan))
    }

    /// Bring the rows up to date with `query` here and now.
    ///
    /// For a caller about to act on the selection rather than paint it. A scan
    /// running elsewhere answers the query that started it, and an action taken
    /// between keystrokes can already have moved past that, so acting on what is
    /// displayed would act on the wrong row.
    ///
    /// Costs one scan at the moment the user commits rather than one per
    /// keystroke, which is the whole point of the split. A result still in
    /// flight is orphaned rather than waited for.
    pub fn settle_scan(&mut self, query: &str) {
        self.pump_scan();
        if !self.scan_pending && query == self.last_filter_text && self.filter_valid {
            return;
        }

        self.sync_base();
        self.picklist.refilter(query, &self.git_root);
        self.last_filter_text = query.to_string();
        self.filter_valid = true;
        self.scan_pending = false;
        self.scan_generation = next_generation();
    }

    /// [`Self::settle_scan`] over a caller-owned `base` rather than the walk.
    ///
    /// A base-fed picker has to catch up against the set it was filtering, not
    /// the walk, which holds different paths and would answer a different
    /// question.
    pub fn settle_scan_with_base(&mut self, query: &str, base: &[PathBuf], id: BaseId) {
        self.pump_scan();
        if !self.scan_pending && query == self.last_filter_text && self.filter_valid {
            return;
        }

        self.adopt_base(base, id);
        self.synced_paths = None;
        self.run_refilter(query);
        self.scan_pending = false;
        self.scan_generation = next_generation();
    }

    /// Hold the task awaiting a scan, so dropping the picker drops the wake.
    ///
    /// Dropping the task does not stop the scan. [`Executor::spawn_blocking`]
    /// has already handed the closure to the pool, and only
    /// [`Self::scan_cancel`] reaches it there.
    pub(crate) fn hold_scan(&mut self, task: Task<()>) {
        self._scan_task = Some(task);
    }

    /// Take the newest arrived scan result, if it still answers the current
    /// query, and report whether the displayed rows moved.
    ///
    /// Results for superseded generations are drained and dropped. A burst of
    /// keystrokes therefore paints once, for the last of them, rather than
    /// flickering through the ones it outran.
    pub fn pump_scan(&mut self) -> bool {
        let mut current = None;
        loop {
            match self.scan_rx.try_recv() {
                Ok((generation, outcome)) if generation == self.scan_generation => {
                    current = Some(outcome);
                },
                Ok(_) => {},
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }

        match current {
            Some(outcome) => {
                self.picklist.apply_scan(outcome);
                self.scan_pending = false;
                true
            },
            None => false,
        }
    }

    /// Refilter over a caller-owned `base` set, which `id` names.
    ///
    /// A call carrying the identity the last one did is over the same set, so
    /// the pick list keeps the display strings it derived and the rows its
    /// previous query matched, and narrows those rather than rescoring the base.
    /// An `id` whose length grew adopts the tail alone.
    ///
    /// The query cache still applies, so a caller that changes `base` under a
    /// stable query must [`Self::invalidate`] first (the finder does this on a
    /// scope flip).
    ///
    /// A refilter that runs retires the scan still out, as
    /// [`Self::refilter`] does.
    pub fn refilter_with_base(&mut self, query: &str, base: &[PathBuf], id: BaseId) {
        if query == self.last_filter_text && self.filter_valid {
            return;
        }

        self.retire_scan();
        self.adopt_base(base, id);
        // The pick list now holds a caller's set rather than a prefix of the
        // walk, so the next walk-fed refilter starts over.
        self.synced_paths = None;

        self.run_refilter(query);
    }

    /// Point the pick list at `base`, keeping whatever of it still applies.
    ///
    /// Replacing the base is what costs. The display strings are re-derived and
    /// re-sorted per row, and the rows the previous query matched are forgotten,
    /// so the next one rescores the whole set. An identity that has not moved
    /// says none of that is needed.
    ///
    /// Replacing the walk's base keeps its rows in [`Self::walk_display`] for
    /// the return to the walk.
    fn adopt_base(&mut self, base: &[PathBuf], id: BaseId) {
        let appended = self
            .last_base
            .is_some_and(|last| last.identity == id.identity && last.len <= id.len);

        match appended {
            true => {
                let held = self.last_base.expect("appended implies one").len;
                if held < id.len {
                    self.picklist.extend_base(base[held..].iter().cloned());
                }
            },
            false => {
                if mem::take(&mut self.on_walk_base) {
                    self.walk_display = self.picklist.take_display();
                }
                self.picklist.set_base(base.to_vec());
            },
        }

        self.last_base = Some(id);
    }

    /// Run the matcher over whatever base the pick list now holds, and mark the
    /// filter valid so an unchanged-query re-render short-circuits until the
    /// next [`Self::invalidate`].
    fn run_refilter(&mut self, query: &str) {
        self.picklist.refilter(query, &self.git_root);
        self.last_filter_text = query.to_string();
        self.filter_valid = true;
    }

    /// Sync the preview pane to the current selection per `policy`, clearing it
    /// when nothing is selected.
    pub fn sync_preview(
        &mut self,
        ws: &mut Workspace,
        fs_host: &dyn FsHost,
        language_registry: &LanguageRegistry,
        policy: PreviewPolicy,
    ) {
        let Some(path) = self.selected_path().map(|p| p.to_path_buf()) else {
            self.preview.clear(ws);
            return;
        };
        let source = match policy {
            PreviewPolicy::File => Some(PreviewSource::File(path)),
            PreviewPolicy::LiveBufferThenFile => Some(match ws.buffers.id_for_path(&path) {
                Some(id) => PreviewSource::Buffer(id),
                None => PreviewSource::File(path),
            }),
            PreviewPolicy::Directory => Some(PreviewSource::Directory(path)),
            PreviewPolicy::NoPreview => None,
        };
        match source {
            Some(source) => self.preview.sync(ws, fs_host, language_registry, source),
            None => self.preview.clear(ws),
        }
    }

    /// Tear down the preview's owned editor slot. Callers dispose their own
    /// input widget separately.
    pub fn dispose(&self, ws: &mut Workspace) {
        self.preview.dispose(ws);
    }
}

/// Where a [`Preview`] pulls its content from.
///
/// `File` reads the path from disk. `Buffer` reads a live, possibly modified
/// in-memory buffer, so the preview reflects unsaved edits rather than the
/// backing file.
#[derive(Clone, Debug, PartialEq)]
pub enum PreviewSource {
    File(PathBuf),
    /// The directory's immediate children, listed. A directory has no content
    /// to read, and what a reader wants to know about one is what is in it.
    Directory(PathBuf),
    /// Live in-memory buffer, so the preview reflects unsaved edits rather than
    /// the backing file. Used by the finder's Buffers scope and the palette's
    /// buffer argument picker.
    Buffer(BufferId),
    /// A terminal session's screen text as of the sync, with no language. The
    /// pane does not follow the child's later output.
    Terminal(TermId),
    /// Text a picker composes itself, such as a tour's description, painted
    /// with the markdown grammar. No file backs it, so nothing is read.
    Markdown(Arc<str>),
    /// Plain text a picker composes itself, with no language. Nothing is read.
    Text(Arc<str>),
}

/// Paths [`PreviewTextCache`] holds before the oldest goes.
///
/// At [`PREVIEW_BYTE_LIMIT`] that is 2 MiB, which is what a reader arrowing
/// through a list is worth: a walk down and back up re-reads nothing, and a
/// deliberate scroll past this many files re-reads the ones it left behind.
///
/// A text read for a line far down its file holds up to
/// [`OPEN_SYNC_MAX_BYTES`], so a session holds 16 MiB at most.
pub const PREVIEW_TEXT_CACHE_CAP: usize = 16;

/// A file's text as a preview read it.
#[derive(Clone)]
struct FileText {
    text: Arc<str>,
    /// The most bytes that the read could take.
    limit: usize,
    /// How many rows start in the text when `limit` cut it, or `None` when a
    /// longer read adds nothing to it.
    cut_rows: Option<u32>,
}

impl FileText {
    /// Whether `limit` cut the text above 0-based `row`.
    fn misses(&self, row: u32) -> bool {
        self.cut_rows.is_some_and(|rows| rows <= row)
    }
}

/// One finder session's previewed file texts, least recently used first.
///
/// A selection change re-renders the pane, and without this a walk down a list
/// and back up opens and reads every file it passes, on the run loop. The cache
/// goes with the preview, so a file edited between two finder sessions is read
/// afresh in the second.
#[derive(Default)]
struct PreviewTextCache {
    texts: HashMap<PathBuf, FileText>,
    /// Cached paths, least recently used first, so eviction takes the front.
    recent: VecDeque<PathBuf>,
}

impl PreviewTextCache {
    /// `path`'s cached text, read up to [`PREVIEW_BYTE_LIMIT`] when the cache
    /// holds none.
    fn get_or_read(&mut self, fs_host: &dyn FsHost, path: &Path) -> FileText {
        match self.get(path) {
            Some(file) => file,
            None => self.read(fs_host, path, PREVIEW_BYTE_LIMIT),
        }
    }

    /// Read `path` up to `limit` bytes, and cache that in place of the text held
    /// for it.
    fn read(&mut self, fs_host: &dyn FsHost, path: &Path, limit: usize) -> FileText {
        let file = read_preview(fs_host, path, limit);
        self.insert(path.to_path_buf(), file.clone());
        file
    }

    /// `path`'s cached text, marking it most recently used when it is held.
    ///
    /// This is the call a sync makes to decide whether to read, so asking and
    /// recording the use are the same act.
    fn get(&mut self, path: &Path) -> Option<FileText> {
        let text = self.texts.get(path)?.clone();
        if let Some(at) = self.recent.iter().position(|held| held == path) {
            self.recent.remove(at);
        }
        self.recent.push_back(path.to_path_buf());
        Some(text)
    }

    /// Cache `text` for `path` as the most recently used, dropping the least
    /// recently used when that puts the cache over the cap.
    fn insert(&mut self, path: PathBuf, text: FileText) {
        if let Some(at) = self.recent.iter().position(|held| *held == path) {
            self.recent.remove(at);
        }
        self.recent.push_back(path.clone());
        self.texts.insert(path, text);

        while self.recent.len() > PREVIEW_TEXT_CACHE_CAP {
            if let Some(oldest) = self.recent.pop_front() {
                self.texts.remove(&oldest);
            }
        }
    }
}

/// Read-only preview pane backed by a reusable scratch buffer.
///
/// A picker drives this by calling [`Preview::sync`] with the selected source.
/// The scratch buffer's rope is replaced with that source's content and the
/// source's language is assigned so the parse pipeline highlights it.
pub struct Preview {
    pub editor: EditorId,
    pub buffer: BufferId,
    /// Source currently rendered into the scratch buffer, or `None` when empty.
    /// Lets [`Preview::sync`] skip a redundant reload when the selection is
    /// unchanged.
    rendered_for: Option<PreviewSource>,
    /// Texts read this session, so a walk back up the list reads nothing.
    texts: PreviewTextCache,
    /// The cells a render at Preview Scale paints the editor into.
    ///
    /// Nothing reads them. The paint lays the editor out at the scaled grid,
    /// which sets its viewport rows, its scroll clamp, and its number column.
    /// The preview's pool pages the editor itself.
    pub scratch: Buffer,
    /// Where the last render laid the editor out at Preview Scale, or `None`
    /// when it drew at the grid size.
    ///
    /// The pool that draws the preview and the keys that page it read this.
    /// The area is less than the preview's rect when a doc pane above the
    /// source takes the rect's top rows.
    pub scaled: Option<ScaledPreview>,
    /// The 0-based line the picker's selection lands on, which the pane
    /// marks, or `None` for a source the selection names as a whole.
    ///
    /// [`Preview::sync_at_line`] sets it. [`Preview::sync`] and
    /// [`Preview::clear`] drop it, so a pane never marks a line that the
    /// selection after it does not name.
    pub target_line: Option<u32>,
    /// The logical px that a page of the preview leaves free inside its rect
    /// at the left, the top, the right, and the bottom.
    ///
    /// The first two ride the `inset` of the preview's pool region, so the
    /// page starts between two cell edges. The paint, the pool, and the keys
    /// that page the preview all size the page from it, so they agree on its
    /// rows.
    pub pad: [u8; 4],
}

/// Where a preview lays its editor out at Preview Scale.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScaledPreview {
    /// The grid cells the preview covers.
    pub area: Rect,
    /// The scaled grid the editor is laid out in over [`Self::area`].
    pub rows: u16,
    pub cols: u16,
}

impl Preview {
    /// Allocate the scratch preview buffer and its editor.
    pub fn new(ws: &mut Workspace, executor: Executor) -> Self {
        let (buffer, shared_buffer) = ws.buffers.new_transient_preview();
        let editor_state =
            EditorState::new(buffer, shared_buffer, executor, ws.redraw_notify.clone());
        let editor = ws.editors.insert(editor_state);
        Self {
            editor,
            buffer,
            rendered_for: None,
            texts: PreviewTextCache::default(),
            scratch: Buffer::empty(Rect::ZERO),
            scaled: None,
            target_line: None,
            pad: [0; 4],
        }
    }

    /// Load `source` into the scratch buffer, unless it is already shown.
    ///
    /// `File` reads disk through `fs_host` and resolves the language via
    /// `language_registry`. `Buffer` reads the live in-memory text and copies
    /// the source buffer's own language, ignoring both arguments. Stale syntax
    /// state is reset on every swap so an in-flight parse of the previous
    /// source does not paint onto the new one. A source with no language leaves
    /// the pane with none, so its text never paints as code of the previous
    /// source. Read errors render a placeholder so the pane always shows
    /// something.
    pub fn sync(
        &mut self,
        ws: &mut Workspace,
        fs_host: &dyn FsHost,
        language_registry: &LanguageRegistry,
        source: PreviewSource,
    ) {
        self.target_line = None;
        if self.rendered_for.as_ref() == Some(&source) {
            return;
        }
        // Each arm loads the pane itself, rather than handing one type of text
        // back to a shared call: the cache holds an `Arc<str>` and the others
        // build a `String`, and unifying those would copy a live buffer's whole
        // rope a second time.
        let language = match &source {
            PreviewSource::File(path) => {
                let file = self.texts.get_or_read(fs_host, path);
                replace_preview_text(ws, self.editor, self.buffer, &file.text);
                language_registry.for_path(path)
            },
            // No language: a listing is names, not source, and highlighting it
            // as code would read meaning into them that is not there.
            PreviewSource::Directory(path) => {
                let listing = list_preview(fs_host, path);
                replace_preview_text(ws, self.editor, self.buffer, &listing);
                None
            },
            PreviewSource::Buffer(id) => {
                let content = ws
                    .buffers
                    .get(*id)
                    .map(|b| {
                        b.read()
                            .expect("preview source buffer poisoned")
                            .rope()
                            .to_string()
                    })
                    .unwrap_or_default();
                replace_preview_text(ws, self.editor, self.buffer, &content);
                ws.buffers.language_for(*id)
            },
            PreviewSource::Terminal(id) => {
                let text = ws
                    .terms
                    .get(*id)
                    .map(|session| session.term.text())
                    .unwrap_or_default();
                let text = sanitize::sanitize_preview_text(&text);
                replace_preview_text(ws, self.editor, self.buffer, &text);
                None
            },
            PreviewSource::Markdown(text) => {
                replace_preview_text(ws, self.editor, self.buffer, text);
                language_registry.for_path(Path::new("preview.md"))
            },
            PreviewSource::Text(text) => {
                let text = sanitize::sanitize_preview_text(text);
                replace_preview_text(ws, self.editor, self.buffer, &text);
                None
            },
        };
        ws.reset_preview_syntax(self.buffer);
        match language {
            Some(language) => ws.buffers.set_language(self.buffer, language),
            None => ws.buffers.clear_language(self.buffer),
        }
        self.rendered_for = Some(source);
    }

    /// The source the pane shows, or `None` while it is blank.
    pub fn source(&self) -> Option<&PreviewSource> {
        self.rendered_for.as_ref()
    }

    /// Whether the pane numbers its lines, which it does for a file's or a
    /// buffer's text.
    ///
    /// A directory listing, a terminal screen, and the text a picker composes
    /// have no lines a reader goes to by number.
    pub fn numbers_lines(&self) -> bool {
        matches!(
            self.rendered_for,
            Some(PreviewSource::File(_) | PreviewSource::Buffer(_))
        )
    }

    /// Blank the preview when nothing is selected. No-op when already empty.
    pub fn clear(&mut self, ws: &mut Workspace) {
        self.target_line = None;
        if self.rendered_for.is_some() {
            replace_preview_text(ws, self.editor, self.buffer, "");
            ws.reset_preview_syntax(self.buffer);
            self.rendered_for = None;
        }
    }

    /// Rows to assume for a preview pane the render has not laid out yet.
    ///
    /// A sync runs before the first frame stamps a real height, and a scroll
    /// computed from zero rows puts the line flush against the top. The next
    /// frame re-syncs against the measured pane.
    pub const ROWS_FALLBACK: usize = 24;

    /// Load `source` and scroll it so 0-based `line` sits a third of the way
    /// down a pane `rows` tall, and record `line` as the pane's
    /// [`Preview::target_line`].
    ///
    /// For a picker whose selection names a line rather than a whole file. The
    /// third leaves the lines above the match in view as context while keeping
    /// most of the pane for what follows it. The share holds at any pane
    /// height, where a fixed offset drifts with it.
    ///
    /// A file is read once more, up to [`OPEN_SYNC_MAX_BYTES`], when the pane
    /// shows rows that [`PREVIEW_BYTE_LIMIT`] leaves out. A line past that shows
    /// a placeholder that says so.
    ///
    /// The scroll stops at the text's last row, so a pane whose line is not in
    /// the text shows its end, or the placeholder that stands in for it.
    pub fn sync_at_line(
        &mut self,
        ws: &mut Workspace,
        fs_host: &dyn FsHost,
        language_registry: &LanguageRegistry,
        source: PreviewSource,
        line: u32,
        rows: usize,
    ) {
        let top_row = line.saturating_sub((rows / 3) as u32);
        let source = match source {
            PreviewSource::File(path) => {
                self.file_at_line(fs_host, path, line, top_row.saturating_add(rows as u32))
            },
            source => source,
        };

        self.sync(ws, fs_host, language_registry, source);
        self.target_line = Some(line);
        if let Some(editor) = ws.editors.get_mut(self.editor) {
            let last_row = editor.display_map.buffer_snapshot().line_count() - 1;
            let scroll_row = top_row.min(last_row);
            editor.scroll_row = scroll_row;
            editor.scroll_frac = 0.0;
            editor.scroll_offset = scroll_row as f32;
            editor.scroll_glide = ScrollGlide::None;
            editor_view::hold_line(editor, line.min(last_row), (rows / 3) as u32);
        }
    }

    /// What shows 0-based `line` of the file at `path` in a pane whose last row
    /// is the one above `end_row`.
    fn file_at_line(
        &mut self,
        fs_host: &dyn FsHost,
        path: PathBuf,
        line: u32,
        end_row: u32,
    ) -> PreviewSource {
        let mut file = self.texts.get_or_read(fs_host, &path);
        if file.limit < PREVIEW_LINE_BYTE_LIMIT && file.misses(end_row) {
            file = self.texts.read(fs_host, &path, PREVIEW_LINE_BYTE_LIMIT);
            // The pane can show this file's shorter text, which `sync` would keep.
            self.rendered_for = None;
        }

        match file.misses(line) {
            true => {
                let limit = PREVIEW_LINE_BYTE_LIMIT >> 20;
                PreviewSource::Text(format!("<past the first {limit} MiB>").into())
            },
            false => PreviewSource::File(path),
        }
    }

    /// Remove the owned editor and scratch buffer from the workspace.
    ///
    /// The preview's parses ran on the pool, so the next run-loop turn returns
    /// the pages their trees held to the kernel.
    pub fn dispose(&self, ws: &mut Workspace) {
        ws.editors.remove(self.editor);
        ws.buffers.remove(self.buffer);
        alloc_trim::request();
    }

    /// A preview holding no real workspace slots, for unit tests that construct
    /// a picker but never render or sync the pane.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_dummy() -> Self {
        Self {
            editor: EditorId::default(),
            buffer: BufferId::new(0),
            rendered_for: None,
            texts: PreviewTextCache::default(),
            scratch: Buffer::empty(Rect::ZERO),
            scaled: None,
            target_line: None,
            pad: [0; 4],
        }
    }
}

/// Read `path` through `fs_host`, truncating at `limit` bytes on a UTF-8 char
/// boundary. Returns a placeholder for read errors or non-UTF-8 content so the
/// preview pane always renders. Output is run through
/// [`sanitize::sanitize_preview_text`] so unsanitized bytes never reach the
/// rope.
///
/// A gzip stream, told by its leading bytes, decompresses to at most the same
/// limit, and a stream that the prefix cut short shows the text before the cut.
fn read_preview(fs_host: &dyn FsHost, path: &Path, limit: usize) -> FileText {
    let unreadable = || FileText {
        text: "<unreadable>".into(),
        limit,
        cut_rows: None,
    };

    let mut buf = Vec::new();
    if fs_host.read_prefix(path, limit, &mut buf).is_err() {
        return unreadable();
    }
    let mut cut = buf.len() == limit;
    if buf.starts_with(GZIP_MAGIC) {
        let mut out = Vec::new();
        let decoded = flate2::read::MultiGzDecoder::new(&buf[..])
            .take(limit as u64)
            .read_to_end(&mut out);
        // A prefix ends the stream early, so the decoder's trailing error is
        // the expected shape of one. Only a stream that yields nothing is
        // corrupt.
        if decoded.is_err() && out.is_empty() {
            return unreadable();
        }
        cut |= out.len() == limit;
        buf = out;
    }

    let valid = match std::str::from_utf8(&buf) {
        Ok(text) => text.len(),
        Err(err) => {
            // Only a character that the end of the bytes splits has no error
            // length. Any other invalid byte ends the text of a longer read too.
            cut &= err.error_len().is_none();
            err.valid_up_to()
        },
    };
    let text = sanitize::sanitize_preview_text(&String::from_utf8_lossy(&buf[..valid]));
    let cut_rows = cut.then(|| text.lines().count() as u32);
    FileText {
        text: text.into(),
        limit,
        cut_rows,
    }
}

/// Entries a directory listing shows before it stops counting.
///
/// A directory this wide is being scanned rather than read, and a reader
/// looking for one name in five hundred reaches for the picker's own filter
/// instead. The tail line says how much was left out so the listing never
/// silently lies about its length.
pub const PREVIEW_DIR_LIMIT: usize = 500;

/// The directory at `path` as a listing: its immediate children, directories
/// first and each marked with a trailing slash, then the rest by name.
///
/// Directories lead because they are where a reader goes next, and the slash is
/// what tells a name with no extension from one with a directory behind it.
fn list_preview(fs_host: &dyn FsHost, path: &Path) -> String {
    let Ok(mut entries) = fs_host.list_dir(path) else {
        return "<unreadable>".to_string();
    };
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));

    let shown = entries.len().min(PREVIEW_DIR_LIMIT);
    let mut out = String::new();
    for entry in &entries[..shown] {
        out.push_str(&entry.name);
        if entry.is_dir {
            out.push('/');
        }
        out.push('\n');
    }
    if let Some(hidden) = entries.len().checked_sub(shown).filter(|n| *n > 0) {
        out.push_str(&format!("... and {hidden} more\n"));
    }
    sanitize::sanitize_preview_text(&out)
}

/// Overwrite the preview scratch buffer with `text` and reset the editor's
/// viewport to the top.
fn replace_preview_text(ws: &mut Workspace, editor_id: EditorId, buffer_id: BufferId, text: &str) {
    let Some(buffer) = ws.buffers.get(buffer_id) else {
        return;
    };
    {
        // Reset rather than edited. An edit over the whole range files the
        // replaced file in the deleted rope and its own text in the op log, so
        // the pane would carry every file it ever showed.
        let mut guard = buffer.write().expect("preview buffer poisoned");
        guard.reset(text);
    }
    if let Some(editor) = ws.editors.get_mut(editor_id) {
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let anchor = buf_snap.anchor_at(0, Bias::Left);
        editor.selections.transform(buf_snap, |s| {
            let mut new = s.clone();
            new.collapse_to(anchor, SelectionGoal::None);
            new
        });
        editor.scroll_row = 0;
        editor.scroll_offset = 0.0;
        editor.scroll_glide = ScrollGlide::None;
        editor.fit_hold = None;
    }
}

/// A filterable, previewing list of jump targets.
///
/// The target lists differ only in what an entry holds and what text a query
/// matches against. Everything around that — the prompt, the ranking, the
/// selection cursor, the preview pane — is the same work, and writing it per
/// picker is what let their behavior drift apart.
///
/// `E` is the entry type. The caller supplies one haystack string per entry at
/// construction, since haystacks derive from entries that are written once.
pub struct TargetPicker<E> {
    pub input: InputView,
    entries: Vec<E>,
    /// What a query matches against, one per entry and parallel to them.
    ///
    /// Shared so a rank on the pool reads the strings without a copy of them.
    haystacks: Arc<[String]>,
    /// Indices into `entries` in display order after filtering. An empty query
    /// lists every entry in its original order.
    filtered: Vec<usize>,
    /// Matched character offsets per filtered row, parallel to
    /// [`Self::filtered`], driving the row highlights.
    match_indices: Vec<Vec<u32>>,
    /// The parse behind the current ranking, so a painted row past the indexed
    /// block derives its offsets rather than going unhighlighted.
    last_pattern: Option<fuzzy::Pattern>,
    /// Cursor into [`Self::filtered`].
    selected: usize,
    /// Query the current ranking came from, so a repeat call re-ranks nothing.
    last_filter_query: Option<String>,
    /// Rows the last render painted, read by [`Self::page`]. `None` until the
    /// first frame lays the list out.
    pub viewport_rows: Option<usize>,
    /// The shared preview pane showing the selected entry's source.
    pub preview: Preview,
    /// Rows the preview pane rendered last, placing the target line within it.
    pub preview_rows: Option<usize>,
    /// The entry the preview currently shows, so an unchanged selection costs
    /// no reload.
    previewed: Option<usize>,
    /// Runs the rank of a list longer than [`INLINE_RANK_MAX`].
    executor: Executor,
    /// Woken when a rank on the pool lands, since the pumps poll with a noop
    /// waker and nothing else repaints an idle prompt.
    redraw: Arc<Notify>,
    /// Ranks from the pool, each tagged with the generation it started at.
    rank_rx: UnboundedReceiver<(u64, RankOutcome)>,
    rank_tx: UnboundedSender<(u64, RankOutcome)>,
    /// The generation of the newest rank, inline or on the pool.
    ///
    /// A result under any other generation answers a query the prompt has
    /// moved past, so [`Self::pump_rank`] drops it rather than painting it.
    rank_generation: u64,
    /// Whether a rank is out on the pool and has not landed yet.
    rank_pending: bool,
    /// The flag the rank at [`Self::rank_generation`] reads.
    ///
    /// A later query sets it, so a burst of keystrokes stops scoring the
    /// queries nobody waits on.
    rank_cancel: Arc<AtomicBool>,
    /// Held so dropping the picker drops the wake of a rank still out.
    _rank_task: Option<Task<()>>,
}

impl<E> TargetPicker<E> {
    /// Build a picker over `entries`, matching queries against `haystack`.
    ///
    /// Panics when the two differ in length, since a haystack is meaningless
    /// without the entry it describes.
    pub fn new(
        entries: Vec<E>,
        haystacks: Vec<String>,
        input: InputView,
        preview: Preview,
        executor: Executor,
        redraw: Arc<Notify>,
    ) -> Self {
        assert_eq!(
            entries.len(),
            haystacks.len(),
            "every entry needs one haystack"
        );
        let (rank_tx, rank_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut picker = Self {
            input,
            entries,
            haystacks: haystacks.into(),
            filtered: Vec::new(),
            match_indices: Vec::new(),
            last_pattern: None,
            selected: 0,
            last_filter_query: None,
            viewport_rows: None,
            preview,
            preview_rows: None,
            previewed: None,
            executor,
            redraw,
            rank_rx,
            rank_tx,
            rank_generation: 0,
            rank_pending: false,
            rank_cancel: Arc::new(AtomicBool::new(false)),
            _rank_task: None,
        };
        picker.refilter("");
        picker
    }

    pub fn entries(&self) -> &[E] {
        &self.entries
    }

    pub fn filtered(&self) -> &[usize] {
        &self.filtered
    }

    /// Cursor into [`Self::filtered`], not into the entries.
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// The entry under the selection, or [`None`] when the filter matched
    /// nothing.
    pub fn selected_entry(&self) -> Option<&E> {
        self.entries.get(*self.filtered.get(self.selected)?)
    }

    /// Rank the rows for `query`, keeping the selection inside the result.
    ///
    /// A new query puts the selection on the top row, which is its best match.
    /// A repeat of the query the current ranking came from returns without
    /// work, so a per-frame drive costs nothing while the prompt sits still,
    /// and a selection the reader moved stays where it is.
    ///
    /// A list longer than [`INLINE_RANK_MAX`] ranks a query on the pool. The
    /// rows on display stay as they are until [`Self::pump_rank`] takes the
    /// result. A query with nothing to match lists every entry in order, which
    /// scores nothing, so it ranks inline at any length.
    pub fn refilter(&mut self, query: &str) {
        if self.last_filter_query.as_deref() == Some(query) {
            return;
        }
        self.last_filter_query = Some(query.to_owned());
        self.selected = 0;

        if self.haystacks.len() > INLINE_RANK_MAX
            && let Some(pattern) = fuzzy::parse_query(query)
        {
            self.spawn_rank(pattern);
            return;
        }
        self.rank_inline(query);
    }

    /// Take the newest rank from the pool that answers the current query, and
    /// report whether the rows moved.
    ///
    /// Ranks for superseded generations drain and drop, so a burst of
    /// keystrokes paints once, for the last of them.
    pub fn pump_rank(&mut self) -> bool {
        let mut current = None;
        while let Ok((generation, outcome)) = self.rank_rx.try_recv() {
            if generation == self.rank_generation {
                current = Some(outcome);
            }
        }
        let Some(outcome) = current else {
            return false;
        };

        self.filtered = outcome.filtered;
        self.match_indices = outcome.match_indices;
        self.last_pattern = Some(outcome.pattern);
        self.rank_pending = false;
        self.rows_moved();
        true
    }

    /// Bring the rows up to date with `query` here and now.
    ///
    /// This is for a caller about to act on the selection rather than paint
    /// it. A rank on the pool answers the query that started it. A select
    /// sometimes arrives before the rank lands, or before a frame refilters a
    /// query typed in the same burst. The rows then name a different entry.
    ///
    /// A long list pays one inline rank at the select rather than one per
    /// keystroke.
    ///
    /// A query other than the last one ranked puts the selection on the top
    /// row, as [`Self::refilter`] does.
    pub fn settle_rank(&mut self, query: &str) {
        self.pump_rank();
        if !self.rank_pending && self.last_filter_query.as_deref() == Some(query) {
            return;
        }
        if self.last_filter_query.as_deref() != Some(query) {
            self.selected = 0;
        }
        self.last_filter_query = Some(query.to_owned());
        self.rank_inline(query);
    }

    /// Rank `query` on this thread, superseding any rank still on the pool.
    fn rank_inline(&mut self, query: &str) {
        self.supersede_rank();

        let items = self
            .haystacks
            .iter()
            .enumerate()
            .map(|(idx, haystack)| (idx, haystack.as_str()));

        self.last_pattern = rank_into(
            query,
            items,
            self.entries.len(),
            &mut self.filtered,
            &mut self.match_indices,
        );
        self.rows_moved();
    }

    /// Score and rank `pattern` on the pool, reporting through
    /// [`Self::rank_tx`] under a fresh generation.
    fn spawn_rank(&mut self, pattern: fuzzy::Pattern) {
        let generation = self.supersede_rank();
        self.rank_pending = true;

        let haystacks = Arc::clone(&self.haystacks);
        let cancel = Arc::clone(&self.rank_cancel);
        let sink = self.rank_tx.clone();
        let redraw = Arc::clone(&self.redraw);
        let task = self.executor.spawn_blocking(move || {
            let items = haystacks
                .iter()
                .enumerate()
                .map(|(idx, haystack)| (idx, haystack.as_str()));
            // A cancelled rank reports nothing. Its rows answer a query the
            // prompt has moved past, and the rank that superseded it is the one
            // whose arrival wakes the paint.
            let Some(scored) = fuzzy::score_candidates(&pattern, items, Some(&cancel)) else {
                return;
            };

            let mut filtered = Vec::new();
            let mut match_indices = Vec::new();
            fill_ranked(
                fuzzy::rank_scored(&pattern, scored, INDEXED_ROWS),
                &mut filtered,
                &mut match_indices,
            );
            let outcome = RankOutcome {
                filtered,
                match_indices,
                pattern,
            };
            if sink.send((generation, outcome)).is_ok() {
                redraw.notify_one();
            }
        });
        self._rank_task = Some(task);
    }

    /// Stop the rank on the pool, if one is out, and stamp a fresh generation.
    ///
    /// The flag the running rank holds is set rather than replaced in place,
    /// because it is what that rank reads. A fresh one takes its place for the
    /// rank starting now.
    fn supersede_rank(&mut self) -> u64 {
        self.rank_cancel.store(true, Ordering::Relaxed);
        self.rank_cancel = Arc::new(AtomicBool::new(false));
        self.rank_generation = next_generation();
        self.rank_pending = false;
        self.rank_generation
    }

    /// Pull the cursor back inside rows that just changed.
    fn rows_moved(&mut self) {
        nav_clamp(self.filtered.len(), &mut self.selected);
        // The rows moved under the cursor, so whatever the preview shows is
        // no longer what the selection names.
        self.previewed = None;
    }

    /// Matched character offsets for display `row`, for the highlight pass.
    ///
    /// Rows past the eagerly indexed block derive their offsets here, one row
    /// at a time into scratch the whole window shares, so a long list pays for
    /// indices only on the rows it shows.
    pub fn row_indices<'a>(
        &'a self,
        row: usize,
        scratch: &'a mut Vec<u32>,
        matching: &mut fuzzy::Scratch,
    ) -> &'a [u32] {
        let haystack = self
            .filtered
            .get(row)
            .and_then(|&idx| self.haystacks.get(idx))
            .map(String::as_str)
            .unwrap_or_default();
        row_indices(
            &self.match_indices,
            self.last_pattern.as_ref(),
            row,
            haystack,
            scratch,
            matching,
        )
    }

    pub fn move_selection(&mut self, delta: i32) {
        nav_move(self.filtered.len(), &mut self.selected, delta);
    }

    /// Page the selection by half the rendered list height in `dir`.
    pub fn page(&mut self, dir: i32) {
        self.move_selection(dir * nav_page_step(self.viewport_rows));
    }

    /// Whether the preview already shows what the selection names.
    ///
    /// A caller checks this before resolving a target, since resolving reads
    /// the workspace and an unchanged selection needs no reload.
    pub fn preview_current(&self) -> bool {
        self.previewed == self.filtered.get(self.selected).copied()
    }

    /// Show `target` in the preview as the selection's source, scrolled so its
    /// 0-based line sits a third of the way down the pane.
    ///
    /// A [`None`] target blanks the pane, which is what a selection with
    /// nothing to show means. The caller resolves the target, because that
    /// reads the workspace while this writes it.
    pub fn sync_preview(
        &mut self,
        ws: &mut Workspace,
        fs_host: &dyn FsHost,
        language_registry: &LanguageRegistry,
        target: Option<(PreviewSource, u32)>,
    ) {
        self.previewed = self.filtered.get(self.selected).copied();

        let Some((source, line)) = target else {
            self.preview.clear(ws);
            return;
        };
        let rows = self.preview_rows.unwrap_or(Preview::ROWS_FALLBACK);
        self.preview
            .sync_at_line(ws, fs_host, language_registry, source, line, rows);
    }

    /// Release the input and preview editors this picker owns.
    pub fn dispose(self, ws: &mut Workspace) {
        self.input.dispose(ws);
        self.preview.dispose(ws);
    }
}

/// What a rank on the pool produced, in the shape [`TargetPicker`] keeps it.
///
/// Only a query with something to match goes to the pool, so the parse is
/// always there.
struct RankOutcome {
    filtered: Vec<usize>,
    match_indices: Vec<Vec<u32>>,
    pattern: fuzzy::Pattern,
}

/// The grid columns a fitted preview of `text` columns of text takes.
///
/// `scaled` is the pixel width of a Preview Scale cell and of a grid cell where
/// the preview draws at Preview Scale, or `None` where it draws at the grid
/// size. A grid preview takes `text` columns. A scaled preview takes `text`
/// scaled cells of text and the scaled cells of its ruled number column, and
/// fits them into grid columns.
pub fn preview_columns(text: u16, scaled: Option<(u16, u16)>) -> u16 {
    let Some((scaled_width, grid_width)) = scaled else {
        return text;
    };
    let cells = u32::from(text) + u32::from(PREVIEW_NUMBER_DIGITS + PREVIEW_RULE_CELLS);
    let pixels = cells * u32::from(scaled_width);
    u16::try_from(pixels.div_ceil(u32::from(grid_width.max(1)))).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::picker::{narrowing_base, p};

    const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };
    const M2: RowMetrics = RowMetrics {
        cell: [18, 36],
        scale: 2.0,
    };

    /// Walk a cursor through a sequence of deltas, collecting where each one
    /// leaves it, so a whole traversal is one assertion.
    fn walk(len: usize, from: usize, deltas: &[i32]) -> Vec<usize> {
        let mut selected = from;
        deltas
            .iter()
            .map(|&delta| {
                nav_move(len, &mut selected, delta);
                selected
            })
            .collect()
    }

    #[test]
    fn the_cursor_stops_at_both_ends_rather_than_wrapping() {
        assert_eq!(
            walk(4, 0, &[1, 1, 1, 1, 1]),
            [1, 2, 3, 3, 3],
            "walking off the bottom parks on the last row"
        );
        assert_eq!(
            walk(4, 3, &[-1, -1, -1, -1, -1]),
            [2, 1, 0, 0, 0],
            "and off the top parks on the first"
        );
        assert_eq!(
            walk(4, 1, &[99, -99]),
            [3, 0],
            "a page-sized jump lands on the end it overshot"
        );
        assert_eq!(
            walk(4, 1, &[i32::MAX, i32::MIN]),
            [3, 0],
            "a count at the limit of the step's range lands on the end too"
        );
    }

    #[test]
    fn an_empty_list_holds_the_cursor_at_zero() {
        assert_eq!(walk(0, 7, &[1, -1, 50]), [0, 0, 0], "every move yields 0");

        let mut selected = 7;
        nav_clamp(0, &mut selected);
        assert_eq!(selected, 0, "and a clamp against no rows yields 0");
    }

    #[test]
    fn the_clamp_only_pulls_a_cursor_that_fell_outside() {
        let mut selected = 2;
        nav_clamp(4, &mut selected);
        assert_eq!(selected, 2, "a cursor inside the list stays put");

        let mut selected = 9;
        nav_clamp(4, &mut selected);
        assert_eq!(selected, 3, "one past the end lands on the last row");
    }

    #[test]
    fn a_page_covers_half_the_viewport_and_never_stalls() {
        assert_eq!(nav_page_step(Some(20)), 10, "an even viewport halves");
        assert_eq!(
            nav_page_step(Some(7)),
            4,
            "an odd one rounds up, so two pages clear the screen"
        );
        assert_eq!(
            nav_page_step(Some(1)),
            1,
            "a one-row viewport still moves a row"
        );
        assert_eq!(
            nav_page_step(Some(0)),
            1,
            "and so does a zero-row one, rather than paging nowhere"
        );
        assert_eq!(
            nav_page_step(None),
            1,
            "paging before the first render moves a single row"
        );
    }

    /// Display strings of the filtered rows after running `query` over `base`.
    fn names(query: &str, base: Vec<PathBuf>, git_root: &Path) -> Vec<String> {
        let mut list = PickList {
            base,
            ..PickList::default()
        };
        list.refilter(query, git_root);
        list.filtered
            .iter()
            .map(|i| paths::display_relative(&list.base[*i], git_root))
            .collect()
    }

    /// The generation of the cache backing `list`, or `None` before one is
    /// built.
    fn display_generation(list: &PickList) -> Option<u64> {
        list.display.as_ref().map(|cache| cache.generation)
    }

    /// Deriving a display string relativizes a path and allocates, and the
    /// filter needs every one of them per keystroke, so typing must reuse them.
    #[test]
    fn refiltering_an_unchanged_base_reuses_the_display_strings() {
        let git_root = p("/r");
        let mut list = PickList {
            base: vec![p("/r/b.rs"), p("/r/a.rs"), p("/r/sub/c.rs")],
            ..PickList::default()
        };

        list.refilter("", &git_root);
        let built = display_generation(&list).expect("the first refilter builds a cache");

        for query in ["a", "a.", "a.r", "a.rs", ""] {
            list.refilter(query, &git_root);
            assert_eq!(
                display_generation(&list),
                Some(built),
                "typing {query:?} over the same base must not rebuild the strings",
            );
        }
    }

    /// The cross-workspace scope re-roots how a path renders without touching
    /// the path list, so the cache cannot key on the base alone.
    #[test]
    fn flipping_display_roots_rebuilds_the_display_strings() {
        let git_root = p("/r");
        let mut list = PickList {
            base: vec![p("/r/a.rs")],
            ..PickList::default()
        };

        list.refilter("", &git_root);
        let built = display_generation(&list).expect("the first refilter builds a cache");
        assert_eq!(
            names_of(&list),
            vec!["a.rs"],
            "rendered against the git root"
        );

        list.display_roots = Some(vec![p("/r")]);
        list.refilter("", &git_root);

        assert_ne!(
            display_generation(&list),
            Some(built),
            "a re-rooted list renders differently and must be rebuilt",
        );
        assert_eq!(
            names_of(&list),
            vec!["r/a.rs"],
            "rows now carry their owning root's basename",
        );
    }

    /// The display strings the filtered rows would paint, in filtered order.
    fn names_of(list: &PickList) -> Vec<String> {
        let cache = list.display.as_ref().expect("a cache is built");
        list.filtered
            .iter()
            .map(|&idx| cache.rows[idx].to_string())
            .collect()
    }

    #[test]
    fn empty_input_lists_all_base_paths_sorted() {
        let git_root = p("/r");
        let base = vec![p("/r/b.rs"), p("/r/a.rs"), p("/r/sub/c.rs")];
        assert_eq!(names("", base, &git_root), vec!["a.rs", "b.rs", "sub/c.rs"]);
    }

    #[test]
    fn refilter_and_construction_bump_the_filter_generation() {
        let git_root = p("/r");
        let mut list = PickList {
            base: vec![p("/r/a.rs"), p("/r/b.rs")],
            ..PickList::default()
        };
        let before = list.filter_generation;
        list.refilter("a", &git_root);
        assert_ne!(
            list.filter_generation, before,
            "a refilter stamps a fresh generation",
        );
        assert_ne!(
            PickList::default().filter_generation,
            list.filter_generation,
            "a freshly constructed list gets a distinct generation",
        );
    }

    #[test]
    fn returning_to_the_empty_query_stamps_a_fresh_generation() {
        let git_root = p("/r");
        let mut list = PickList {
            base: vec![p("/r/a.rs"), p("/r/b.rs")],
            ..PickList::default()
        };
        list.refilter("a", &git_root);
        let filtered = list.filter_generation;

        list.refilter("", &git_root);
        assert_ne!(
            list.filter_generation, filtered,
            "the listing stamps a generation of its own",
        );
    }

    #[test]
    fn prefix_ranks_before_substring_before_fuzzy() {
        let git_root = p("/r");
        let base = vec![
            p("/r/file.rs"),      // prefix
            p("/r/sub/file.rs"),  // substring
            p("/r/fee/nile.rs"),  // fuzzy (f..i..l..e)
            p("/r/unrelated.rs"), // filtered out
        ];
        assert_eq!(
            names("file", base, &git_root),
            vec!["file.rs", "sub/file.rs", "fee/nile.rs"]
        );
    }

    #[test]
    fn case_insensitive_filter() {
        let git_root = p("/r");
        let base = vec![p("/r/Foo.rs"), p("/r/bar.rs")];
        assert_eq!(names("foo", base, &git_root), vec!["Foo.rs"]);
    }

    #[test]
    fn root_anchor_lists_only_prefixed_paths() {
        let git_root = p("/r");
        let base = vec![p("/r/docs/a.md"), p("/r/src/b.rs")];
        assert_eq!(names("./docs", base, &git_root), vec!["docs/a.md"]);
    }

    #[test]
    fn root_anchor_matches_a_partial_prefix() {
        let git_root = p("/r");
        let base = vec![p("/r/docs/a.md"), p("/r/docs/b.md"), p("/r/src/c.rs")];
        assert_eq!(
            names("./do", base, &git_root),
            vec!["docs/a.md", "docs/b.md"]
        );
    }

    #[test]
    fn an_anchor_lists_the_rows_a_prefix_filter_keeps() {
        let base = narrowing_base();
        let order = from_scratch(&base, "").0;

        for anchor in ["s", "src", "S", "docs/deep", "zz", ""] {
            let mut list = list_over(&base);
            list.refilter(&format!("./{anchor}"), &p("/repo"));

            let rows = &list.display.as_ref().expect("a cache").rows;
            let kept: Vec<usize> = order
                .iter()
                .copied()
                .filter(|&idx| rows[idx].starts_with(anchor))
                .collect();
            assert_eq!(list.filtered, kept, "the rows of ./{anchor}");
        }
    }

    #[test]
    fn root_anchor_narrows_with_a_trailing_pattern() {
        let git_root = p("/r");
        let base = vec![
            p("/r/docs/readme.md"),
            p("/r/docs/other.md"),
            p("/r/src/x.rs"),
        ];
        assert_eq!(names("./docs rea", base, &git_root), vec!["docs/readme.md"]);
    }

    #[test]
    fn bare_root_anchor_lists_all_sorted() {
        let git_root = p("/r");
        let base = vec![p("/r/b.rs"), p("/r/a.rs")];
        assert_eq!(names("./", base, &git_root), vec!["a.rs", "b.rs"]);
    }

    #[test]
    fn root_anchor_highlights_the_prefix() {
        let git_root = p("/r");
        let mut list = PickList {
            base: vec![p("/r/docs/readme.md")],
            ..PickList::default()
        };
        list.refilter("./docs", &git_root);
        assert_eq!(list.match_indices, vec![vec![0, 1, 2, 3]]);
    }

    #[test]
    fn split_root_anchor_only_anchors_the_first_token() {
        assert_eq!(split_root_anchor("./docs"), (Some("docs"), ""));
        assert_eq!(split_root_anchor("./docs rea"), (Some("docs"), "rea"));
        assert_eq!(split_root_anchor("./"), (Some(""), ""));
        assert_eq!(split_root_anchor("foo ./docs"), (None, "foo ./docs"));
        assert_eq!(split_root_anchor("foo"), (None, "foo"));
    }

    #[test]
    fn trailing_space_does_not_eliminate_matches() {
        let git_root = p("/r");
        let base = vec![p("/r/foo.rs"), p("/r/bar.rs")];
        assert_eq!(names(".rs ", base, &git_root), vec!["bar.rs", "foo.rs"]);
    }

    #[test]
    fn multi_token_query_matches_in_either_order() {
        let git_root = p("/r");
        let base = vec![p("/r/src/foo.rs"), p("/r/src/bar.rs")];
        let forward = names(".rs foo", base.clone(), &git_root);
        let reverse = names("foo .rs", base, &git_root);
        assert_eq!(forward, vec!["src/foo.rs"]);
        assert_eq!(forward, reverse);
    }

    #[test]
    fn whitespace_only_query_lists_all_paths() {
        let git_root = p("/r");
        let base = vec![p("/r/b.rs"), p("/r/a.rs")];
        assert_eq!(names("   ", base, &git_root), vec!["a.rs", "b.rs"]);
    }

    /// A list that keeps its base order lists a query with no pattern in that
    /// order, anchored or not, and still ranks a pattern by score.
    #[test]
    fn a_kept_base_order_lists_unsorted_and_ranks_a_pattern() {
        let listed = |query: &str| {
            let mut list = PickList {
                base: vec![p("zeta"), p("alpha"), p("zed")],
                keeps_base_order: true,
                ..PickList::default()
            };
            list.refilter(query, &p("/r"));
            list.filtered
                .iter()
                .map(|i| list.base[*i].display().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            [listed(""), listed("./z"), listed("a")],
            [
                vec!["zeta", "alpha", "zed"],
                vec!["zeta", "zed"],
                vec!["alpha", "zeta"],
            ],
        );
    }

    #[test]
    fn exact_basename_match_outranks_longer_prefix_match() {
        let git_root = p("/r");
        let base = vec![p("/r/food_handler.rs"), p("/r/foo.rs")];
        assert_eq!(
            names("foo", base, &git_root),
            vec!["foo.rs", "food_handler.rs"]
        );
    }

    #[test]
    fn filters_against_a_subset_base() {
        let git_root = p("/r");
        let base = vec![p("/r/b.rs")];
        assert_eq!(names("", base, &git_root), vec!["b.rs"]);
    }

    #[test]
    fn empty_base_lists_nothing() {
        let git_root = p("/r");
        assert!(names("", vec![], &git_root).is_empty());
    }

    #[test]
    fn lists_every_base_path_on_empty_query() {
        let git_root = p("/r");
        let base = vec![p("/r/a.rs"), p("/r/c.rs")];
        assert_eq!(names("", base, &git_root), vec!["a.rs", "c.rs"]);
    }

    #[test]
    fn refilter_clamps_selected_when_results_shrink() {
        let git_root = p("/r");
        let mut list = PickList {
            base: vec![p("/r/a.rs"), p("/r/b.rs"), p("/r/c.rs")],
            selected: 2,
            ..PickList::default()
        };
        list.refilter("b", &git_root);
        assert_eq!(list.filtered.len(), 1);
        assert_eq!(list.selected, 0);
    }

    #[test]
    fn row_display_defaults_to_git_relative() {
        assert_eq!(
            row_display(&p("/r/src/main.rs"), &p("/r"), None, None),
            "src/main.rs"
        );
    }

    #[test]
    fn workspace_rooted_display_prefixes_the_owning_root_basename() {
        let roots = vec![p("/a/proj"), p("/b/other")];
        let ignored = p("/ignored");
        assert_eq!(
            row_display(&p("/a/proj/src/main.rs"), &ignored, Some(&roots), None),
            "proj/src/main.rs"
        );
        assert_eq!(
            row_display(&p("/b/other/lib.rs"), &ignored, Some(&roots), None),
            "other/lib.rs"
        );
    }

    #[test]
    fn workspace_rooted_display_picks_the_longest_prefix_root() {
        let roots = vec![p("/a"), p("/a/nested")];
        assert_eq!(
            row_display(&p("/a/nested/file.rs"), &p("/ignored"), Some(&roots), None),
            "nested/file.rs",
            "a nested workspace root wins over its ancestor",
        );
    }

    #[test]
    fn workspace_rooted_display_falls_back_when_no_root_contains_the_path() {
        let roots = vec![p("/a/proj")];
        assert_eq!(
            row_display(&p("/elsewhere/x.rs"), &p("/ignored"), Some(&roots), None),
            "/elsewhere/x.rs"
        );
    }

    fn list_over(base: &[PathBuf]) -> PickList {
        PickList {
            base: base.to_vec(),
            ..PickList::default()
        }
    }

    /// The rows and highlight offsets a query produces with no history behind
    /// it, which is what narrowing has to reproduce exactly.
    fn from_scratch(base: &[PathBuf], query: &str) -> (Vec<usize>, Vec<Vec<u32>>) {
        let mut list = list_over(base);
        list.refilter(query, &p("/repo"));
        (list.filtered.clone(), list.match_indices.clone())
    }

    #[test]
    fn typing_a_query_out_matches_filtering_it_from_scratch() {
        // Covers the anchor, negation, escape, start and end characters alongside
        // ordinary text, so the queries that must refuse to narrow are exercised
        // too.
        const ALPHABET: [char; 16] = [
            'm', 'a', 'i', 'n', 'r', 's', 'd', 'M', '.', '/', ' ', '!', '\\', '\'', '^', '$',
        ];

        let mut base = narrowing_base();
        base.push(p("/repo/src/main.$id.rs"));
        let mut seed = 0x243F_6A88_85A3_08D3u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };

        for _ in 0..200 {
            let mut list = list_over(&base);
            let mut query = String::new();

            for _ in 0..6 {
                query.push(ALPHABET[next() % ALPHABET.len()]);
                list.refilter(&query, &p("/repo"));

                let (rows, indices) = from_scratch(&base, &query);
                assert_eq!(list.filtered, rows, "rows differ for query {query:?}");
                assert_eq!(
                    list.match_indices, indices,
                    "highlights differ for query {query:?}"
                );
            }
        }
    }

    #[test]
    fn deleting_from_a_query_refilters_the_whole_base() {
        let base = narrowing_base();
        let mut list = list_over(&base);

        list.refilter("mainrs", &p("/repo"));
        list.refilter("main", &p("/repo"));

        assert_eq!(
            list.scored,
            base.len(),
            "a shrunk query can match rows the longer one dropped, so it rescans"
        );
        assert_eq!(
            list.filtered,
            from_scratch(&base, "main").0,
            "and lands on the same rows as a fresh filter"
        );
    }

    #[test]
    fn extending_a_query_scores_only_the_rows_that_matched() {
        let base = narrowing_base();
        let mut list = list_over(&base);

        list.refilter("m", &p("/repo"));
        let after_first = list.filtered.len();
        assert_eq!(list.scored, base.len(), "the first query has no history");

        list.refilter("ma", &p("/repo"));
        assert_eq!(
            list.scored, after_first,
            "the second scores what the first matched, not the base"
        );
        assert!(
            after_first < base.len(),
            "the fixture has to drop rows for that to mean anything"
        );
    }

    #[test]
    fn extending_a_negated_query_rescans_the_base() {
        let base = narrowing_base();
        let mut list = list_over(&base);

        list.refilter("!ma", &p("/repo"));
        list.refilter("!mai", &p("/repo"));

        assert_eq!(
            list.scored,
            base.len(),
            "a negation matches more rows as it grows, so its rows cannot seed it"
        );
        assert_eq!(
            list.filtered,
            from_scratch(&base, "!mai").0,
            "and the result is the full-scan one"
        );
    }

    #[test]
    fn extending_a_query_past_an_end_mark_rescans_the_base() {
        let mut base = narrowing_base();
        base.push(p("/repo/app/routes/users.$userId.tsx"));
        let mut list = list_over(&base);

        let found = ["users.", "users.$", "users.$u"].map(|query| {
            list.refilter(query, &p("/repo"));
            list.filtered.clone()
        });

        let route = vec![base.len() - 1];
        assert_eq!(
            found,
            [route.clone(), Vec::new(), route],
            "a character behind the `$` should find the names that hold both"
        );
    }

    #[test]
    fn a_mark_that_makes_another_letter_rescans_the_base() {
        let mut base = narrowing_base();
        base.push(p("/repo/docs/\u{439}.md"));
        let mut list = list_over(&base);

        let found = ["\u{438}", "\u{438}\u{306}"].map(|query| {
            list.refilter(query, &p("/repo"));
            list.filtered.clone()
        });

        assert_eq!(
            found,
            [vec![], vec![base.len() - 1]],
            "the letter with its mark should find the name that holds it"
        );
    }

    #[test]
    fn a_word_behind_an_end_mark_scores_only_the_rows_that_matched() {
        let mut list = list_over(&narrowing_base());
        list.refilter("rs$", &p("/repo"));
        list.extend_base([p("/repo/src/late.rs")]);

        let scored = ["rs$", "rs$ ", "rs$ m"].map(|query| {
            list.refilter(query, &p("/repo"));
            (list.scored, list.filtered.len())
        });
        assert_eq!(
            scored,
            [(31, 31), (31, 31), (31, 20)],
            "the rows of a `$` that still ends its word should seed the query"
        );
    }

    /// The same paths handed over at once, and streamed in `chunks` batches
    /// with a refilter after each, which is what a walk does.
    fn one_shot_and_streamed(base: &[PathBuf], chunks: usize, query: &str) -> (PickList, PickList) {
        let root = p("/repo");

        let mut one_shot = PickList::default();
        one_shot.set_base(base.to_vec());
        one_shot.refilter(query, &root);

        let mut streamed = PickList::default();
        for batch in base.chunks(base.len().div_ceil(chunks)) {
            streamed.extend_base(batch.iter().cloned());
            streamed.refilter(query, &root);
        }

        (one_shot, streamed)
    }

    fn assert_indistinguishable(one_shot: &mut PickList, streamed: &mut PickList, what: &str) {
        one_shot.order_display();
        streamed.order_display();

        let whole = one_shot.display.as_ref().expect("a cache");
        let grown = streamed.display.as_ref().expect("a cache");

        assert_eq!(grown.rows, whole.rows, "rows differ {what}");
        assert_eq!(
            grown.sorted, whole.sorted,
            "unfiltered order differs {what}"
        );
        assert_eq!(
            streamed.filtered, one_shot.filtered,
            "matches differ {what}"
        );
        assert_eq!(
            streamed.match_indices, one_shot.match_indices,
            "highlights differ {what}"
        );
    }

    #[test]
    fn a_streamed_walk_lands_where_the_whole_set_would_have() {
        let base = narrowing_base();

        for query in ["", "main", "ma rs", "./src", "./src ma", "!main"] {
            for chunks in [2, 3, 7] {
                let (mut one_shot, mut streamed) = one_shot_and_streamed(&base, chunks, query);
                assert_indistinguishable(
                    &mut one_shot,
                    &mut streamed,
                    &format!("for {query:?} across {chunks} batches"),
                );
            }
        }
    }

    #[test]
    fn the_merged_order_breaks_ties_where_a_full_sort_would() {
        // Duplicated paths give every display string a twin, so the merge has to
        // choose a side on every comparison rather than never meeting a tie.
        let mut base = narrowing_base();
        base.extend(base.clone());

        let (mut one_shot, mut streamed) = one_shot_and_streamed(&base, 4, "");
        assert_indistinguishable(&mut one_shot, &mut streamed, "across rows that tie");
    }

    #[test]
    fn appending_while_the_rows_are_shared_copies_no_strings() {
        let base = narrowing_base();
        let head = base.len() / 2;

        let mut list = list_over(&base[..head]);
        list.refilter("ma", &p("/repo"));

        // What a background scan holds for the length of its run.
        let held = list.display.as_ref().expect("a cache").rows.clone();

        list.extend_base(base[head..].iter().cloned());
        list.refilter("ma", &p("/repo"));

        assert_eq!(
            held.len(),
            head,
            "the scan's view keeps the rows it started with"
        );

        let grown = list.display.as_ref().expect("a cache");
        assert_eq!(grown.rows.len(), base.len(), "and the list gains the rest");
        assert!(
            held.iter()
                .zip(grown.rows.iter())
                .all(|(before, after)| Arc::ptr_eq(before, after)),
            "the shared prefix is the same strings rather than copies of them"
        );
    }

    #[test]
    fn a_display_roots_flip_rebuilds_every_row() {
        let mut list = PickList::default();
        list.set_base(vec![p("/a/x/one.rs"), p("/b/y/two.rs")]);
        list.refilter("", &p("/a"));

        let (built, rows) = {
            let cache = list.display.as_ref().expect("a cache");
            (cache.generation, cache.rows.clone())
        };

        list.display_roots = Some(vec![p("/a/x"), p("/b/y")]);
        list.refilter("", &p("/a"));

        let cache = list.display.as_ref().expect("a cache");
        assert_ne!(
            cache.generation, built,
            "the flip rewrites every row, so extending would keep stale ones"
        );
        assert_ne!(cache.rows, rows, "and the rows do change");
    }

    #[test]
    fn a_walk_batch_scores_only_the_paths_it_brought() {
        let base = narrowing_base();
        let walked = base.len() / 2;

        let mut list = PickList::default();
        list.set_base(base[..walked].to_vec());
        list.refilter("ma", &p("/repo"));
        let matched = list.filtered.len();

        list.extend_base(base[walked..].iter().cloned());
        list.refilter("ma", &p("/repo"));

        assert_eq!(
            list.scored,
            matched + (base.len() - walked),
            "the arriving batch plus what already matched, not the whole base"
        );
        assert!(
            matched < walked,
            "the fixture has to drop rows for that to mean anything"
        );
    }

    #[test]
    fn a_walk_batch_orders_nothing_until_a_listing_reads_it() {
        let base = narrowing_base();
        let walked = base.len() / 2;

        let mut list = list_over(&base[..walked]);
        list.refilter("ma", &p("/repo"));
        list.extend_base(base[walked..].iter().cloned());
        list.refilter("ma", &p("/repo"));

        assert_eq!(
            list.display.as_ref().expect("a cache").sorted.len(),
            walked,
            "a pattern query leaves the batch out of the order",
        );

        list.refilter("", &p("/repo"));
        assert_eq!(
            list.filtered,
            from_scratch(&base, "").0,
            "a listing orders every row",
        );
    }

    #[test]
    fn a_derived_display_matches_the_rebuild() {
        let base = narrowing_base();
        let mut list = list_over(&base);
        list.refilter("", &p("/repo"));
        let rebuilt = list.display.as_ref().expect("a cache");

        let derived = DisplayCache::derive(&base, &p("/repo"), None, rebuilt.home.clone());
        assert_eq!(
            (&derived.rows, &derived.sorted),
            (&rebuilt.rows, &rebuilt.sorted),
            "deriving on its own lands the rows and order a list rebuilds"
        );
    }

    /// A candidate set deeper than the eagerly indexed block, every row of which
    /// matches, so rows genuinely fall past it.
    fn deeper_than_the_block() -> Vec<PathBuf> {
        (0..INDEXED_ROWS + 64)
            .map(|i| p(&format!("/repo/src/module_{i:04}_main.rs")))
            .collect()
    }

    #[test]
    fn rows_past_the_indexed_block_derive_their_offsets_on_demand() {
        let base = deeper_than_the_block();
        let mut list = list_over(&base);
        list.refilter("main", &p("/repo"));

        assert_eq!(
            list.filtered.len(),
            base.len(),
            "every row of the fixture matches"
        );
        assert_eq!(
            list.indexed, INDEXED_ROWS,
            "only the block is indexed up front"
        );
        assert_eq!(
            list.match_indices.len(),
            INDEXED_ROWS,
            "and only the block stores offsets"
        );

        let deep = INDEXED_ROWS + 10;
        let row = {
            let cache = list.display.as_ref().expect("a cache");
            cache.rows[list.filtered[deep]].clone()
        };

        let stored = {
            let mut unbounded = fuzzy::match_and_rank("main", std::iter::once((0usize, &*row)))
                .expect("the query has atoms");
            unbounded.pop().expect("the row matches").matched_indices
        };

        let mut derived = Vec::new();
        let mut matching = fuzzy::Scratch::default();
        assert_eq!(
            list.row_indices(deep, &mut derived, &mut matching),
            stored.as_slice(),
            "deriving late gives what indexing early would have stored"
        );
    }

    /// The parse a deep row derives against is held across a painted window, so
    /// it has to be replaced when the query behind it is. A stale one would
    /// highlight the query before last on every row below the block, and the
    /// rows above it would disagree.
    #[test]
    fn a_deep_row_derives_against_the_current_query_not_the_one_before() {
        let base = deeper_than_the_block();
        let mut list = list_over(&base);
        let deep = INDEXED_ROWS + 10;

        list.refilter("main", &p("/repo"));
        let mut derived = Vec::new();
        let mut matching = fuzzy::Scratch::default();
        let before = list.row_indices(deep, &mut derived, &mut matching).to_vec();

        list.refilter("module", &p("/repo"));
        let after = list.row_indices(deep, &mut derived, &mut matching).to_vec();

        let row = {
            let cache = list.display.as_ref().expect("a cache");
            cache.rows[list.filtered[deep]].clone()
        };
        let stored = {
            let mut unbounded = fuzzy::match_and_rank("module", std::iter::once((0usize, &*row)))
                .expect("the query has atoms");
            unbounded.pop().expect("the row matches").matched_indices
        };

        assert_ne!(before, after, "the two queries match different characters");
        assert_eq!(after, stored, "the second query is what the row derives on");
    }

    #[test]
    fn a_recomputed_row_keeps_its_anchor_highlight() {
        let base = deeper_than_the_block();
        let mut list = list_over(&base);
        list.refilter("./src main", &p("/repo"));

        let deep = INDEXED_ROWS + 10;
        let mut derived = Vec::new();
        let mut matching = fuzzy::Scratch::default();
        let indices = list.row_indices(deep, &mut derived, &mut matching).to_vec();

        assert_eq!(
            &indices[..3],
            &[0, 1, 2],
            "the anchor's own characters stay highlighted on a recomputed row"
        );
        assert!(
            indices.len() > 3,
            "and the pattern's own matches follow them"
        );
    }

    #[test]
    fn a_query_that_gains_a_root_anchor_does_not_narrow() {
        let base = narrowing_base();
        let mut list = list_over(&base);
        list.refilter(".", &p("/repo"));

        let (anchor, pattern) = split_root_anchor("./s .");
        assert!(
            !list.narrows_previous("./s .", anchor, pattern),
            "an anchor appearing restricts rows by a rule the previous query never applied"
        );
    }

    #[test]
    fn a_walked_in_base_rescans_rather_than_narrowing_stale_rows() {
        let base = narrowing_base();
        let mut list = list_over(&base);
        list.refilter("m", &p("/repo"));

        list.set_base(base[..base.len() / 2].to_vec());
        list.refilter("ma", &p("/repo"));

        assert_eq!(
            list.scored,
            base.len() / 2,
            "the rows named different paths under the old base, so they are dropped"
        );
        assert_eq!(list.filtered, from_scratch(&base[..base.len() / 2], "ma").0);
    }

    /// Every target list shares one selection cursor, so the bounds it holds
    /// are worth pinning once here rather than per picker.
    mod target_picker {
        use super::super::{INLINE_RANK_MAX, Preview, TargetPicker, rank_into};
        use crate::input_view::InputView;
        use std::sync::Arc;
        use stoat_scheduler::{Executor, TestScheduler};

        fn picker(rows: &[&str]) -> TargetPicker<String> {
            let rows = rows.iter().map(|s| s.to_string()).collect();
            picker_on(rows, &Arc::new(TestScheduler::new()))
        }

        /// A picker whose pool is `scheduler`, which runs each job inline and
        /// counts it.
        fn picker_on(rows: Vec<String>, scheduler: &Arc<TestScheduler>) -> TargetPicker<String> {
            TargetPicker::new(
                rows.clone(),
                rows,
                InputView::test_dummy(),
                Preview::test_dummy(),
                Executor::new(scheduler.clone()),
                crate::test_notify(),
            )
        }

        /// One row more than a picker ranks inline.
        fn long_rows() -> Vec<String> {
            (0..=INLINE_RANK_MAX)
                .map(|i| format!("crate{}/src/module_{i}.rs:{i} fn item_{i}()", i % 37))
                .collect()
        }

        /// The rows and highlights an inline rank of `rows` gives for `query`.
        fn ranked_inline(rows: &[String], query: &str) -> (Vec<usize>, Vec<Vec<u32>>) {
            let (mut filtered, mut match_indices) = (Vec::new(), Vec::new());
            rank_into(
                query,
                rows.iter()
                    .enumerate()
                    .map(|(idx, row)| (idx, row.as_str())),
                rows.len(),
                &mut filtered,
                &mut match_indices,
            );
            (filtered, match_indices)
        }

        /// A rank that a later query superseded arrives after that query's
        /// rows, so only its generation keeps it off the screen.
        #[test]
        fn a_long_list_paints_the_pool_rank_of_the_current_query_only() {
            let scheduler = Arc::new(TestScheduler::new());
            let rows = long_rows();
            let mut picker = picker_on(rows.clone(), &scheduler);
            let every_row: Vec<usize> = (0..rows.len()).collect();

            picker.refilter("mod");
            picker.refilter("");
            assert_eq!(
                (picker.pump_rank(), picker.filtered()),
                (false, &every_row[..]),
                "clearing the prompt drops the rank of the text it cleared"
            );

            let hops = scheduler.blocking_calls();
            picker.refilter("mod_12");
            assert_eq!(
                (scheduler.blocking_calls() - hops, picker.filtered()),
                (1, &every_row[..]),
                "the rank goes to the pool, and the rows wait for it"
            );
            assert!(picker.pump_rank(), "the rank of the prompt lands");
            assert_eq!(
                (picker.filtered().to_vec(), picker.match_indices.clone()),
                ranked_inline(&rows, "mod_12"),
                "with the rows and highlights an inline rank gives"
            );
        }

        /// A select reads the rows at once, before the rank of the prompt
        /// lands or before any frame refilters text typed in the same burst.
        #[test]
        fn a_settle_ranks_the_prompt_before_a_select_reads_the_rows() {
            let rows = long_rows();
            let mut picker = picker_on(rows.clone(), &Arc::new(TestScheduler::new()));

            picker.refilter("mod_1");
            picker.settle_rank("mod_12");
            assert_eq!(
                (picker.filtered().to_vec(), picker.match_indices.clone()),
                ranked_inline(&rows, "mod_12"),
                "the settle ranks the text no refilter saw"
            );
        }

        #[test]
        fn an_empty_query_lists_every_row_in_order() {
            let picker = picker(&["alpha", "beta", "gamma"]);
            assert_eq!(
                (
                    picker.filtered(),
                    picker.selected_entry().map(String::as_str)
                ),
                (&[0, 1, 2][..], Some("alpha")),
                "nothing typed leaves the rows as given, on the first"
            );
        }

        #[test]
        fn a_query_narrows_the_rows_and_pulls_the_cursor_back_in() {
            let mut picker = picker(&["alpha", "beta", "gamma"]);
            picker.move_selection(2);
            assert_eq!(picker.selected(), 2, "the cursor sits on the last row");

            picker.refilter("beta");

            assert_eq!(
                (
                    picker.filtered().len(),
                    picker.selected_entry().map(String::as_str)
                ),
                (1, Some("beta")),
                "a narrowed list drags the cursor onto a row that still exists"
            );
        }

        /// A new query puts the cursor on its best match, whether a frame
        /// refilters it or a select settles it first. The same query again
        /// keeps a cursor the reader moved.
        #[test]
        fn a_new_query_puts_the_cursor_on_the_top_row() {
            for rank in [TargetPicker::refilter, TargetPicker::settle_rank] {
                let mut picker = picker(&["alpha", "alpine", "alps"]);
                picker.move_selection(2);
                rank(&mut picker, "alp");
                let after_new = picker.selected();

                picker.move_selection(1);
                rank(&mut picker, "alp");

                assert_eq!((after_new, picker.selected()), (0, 1));
            }
        }

        #[test]
        fn the_cursor_stops_at_both_ends() {
            let mut picker = picker(&["alpha", "beta", "gamma"]);
            picker.move_selection(-5);
            let at_top = picker.selected();
            picker.move_selection(99);

            assert_eq!(
                (at_top, picker.selected()),
                (0, 2),
                "stepping past either end lands on it rather than wrapping"
            );
        }

        #[test]
        fn a_page_moves_half_the_rendered_rows_and_stops_at_the_ends() {
            let rows: Vec<String> = (0..40).map(|i| format!("row-{i}")).collect();
            let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
            let mut picker = picker(&refs);
            picker.viewport_rows = Some(10);

            picker.page(1);
            let one_page = picker.selected();
            picker.page(-9);
            let at_top = picker.selected();
            picker.page(99);

            assert_eq!(
                (one_page, at_top, picker.selected()),
                (5, 0, 39),
                "a page is half the rendered rows, and paging past an end lands on it"
            );
        }

        #[test]
        fn a_query_matching_nothing_leaves_no_selection() {
            let mut picker = picker(&["alpha", "beta"]);
            picker.refilter("zzz");

            assert_eq!(
                (picker.filtered().len(), picker.selected_entry()),
                (0, None),
                "an empty result has no entry under the cursor to act on"
            );
        }
    }

    /// A scan large enough to split ranks exactly as one thread ranks it.
    ///
    /// The shares are contiguous and rejoin in the order they were cut, so a
    /// share that loses a candidate, repeats one, or maps one to the wrong row
    /// shows up here as a ranking the serial pass does not produce.
    ///
    /// The join order itself is below this test. `sort_ranked` orders on score
    /// and then on the row's text, and two rows of a picker never carry the
    /// same text, so the order it settles on is total.
    #[test]
    fn a_split_scan_ranks_as_one_thread_does() {
        let base: Vec<PathBuf> = (0..12_000)
            .map(|i| p(&format!("/repo/crate{}/src/module_{i}.rs", i % 37)))
            .collect();
        assert!(
            base.len() > PARALLEL_SCAN_MIN,
            "the fixture must be large enough to split",
        );

        let mut list = list_over(&base);
        let scan = list
            .begin_refilter("mod", &p("/repo"))
            .expect("the query has atoms");
        let outcome = scan.run().expect("nothing supersedes it");

        let rows = &list.display.as_ref().expect("the scan built one").rows;
        let serial = fuzzy::rank_indexing_best(
            "mod",
            rows.iter().enumerate().map(|(idx, row)| (idx, &**row)),
            INDEXED_ROWS,
        )
        .expect("the query has atoms");

        assert_eq!(
            outcome.filtered,
            serial.matches.iter().map(|m| m.item).collect::<Vec<_>>(),
            "the split ranks the rows in the serial order",
        );
        assert_eq!(
            outcome.match_indices,
            serial.matches[..serial.indexed]
                .iter()
                .map(|m| m.matched_indices.clone())
                .collect::<Vec<_>>(),
            "and highlights the same offsets on them",
        );
    }

    #[test]
    fn a_row_is_two_pixels_higher_than_its_lines_and_one_pixel_from_the_next() {
        let sizes = |m: RowMetrics| [m.box_height(1), m.pitch(1), m.pitch(2), m.extent(27)];

        assert_eq!(
            [sizes(M1), sizes(M2)],
            [[20, 21, 39, 487], [40, 42, 78, 974]]
        );
    }

    #[test]
    fn a_pixel_offset_splits_into_a_cell_row_and_a_nudge() {
        assert_eq!(
            [M1.place(0), M1.place(22), M1.place(275), M2.place(42)],
            [(0, 0), (1, 4), (15, 5), (1, 3)]
        );
    }

    #[test]
    fn tops_in_pixels_add_a_pad_and_a_gap_for_each_result() {
        let tops = [0, 1, 3, 4];
        let start = |result, skip| Some(RowStart { result, skip });

        assert_eq!(
            (
                [0, 1, 2, 3].map(|result| M1.top(&tops, result)),
                [30, 80, 81].map(|at| M1.start(&tops, at)),
            ),
            ([0, 21, 60, 81], [start(1, 9), start(2, 20), None])
        );
    }

    #[test]
    fn a_pixel_size_rounds_to_sixteenths_of_the_cell() {
        assert_eq!(
            (
                [1, 3, 8, 11].map(|px| M1.cols(px)),
                [2, 6, 15, 16, 20].map(|px| M1.rows16(px)),
            ),
            ([2, 5, 14, 20], [2, 5, 13, 14, 18])
        );
    }
}
