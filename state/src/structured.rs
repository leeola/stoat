//! The parsed document of each structured data file a workspace's views read.
//!
//! A JSON, NDJSON, JSONC, JSON5, RON, or YAML file can show in several views at
//! once, as its editor in Data View, a table or a tree over it, and the marks
//! those views draw. A view that parsed the text on its own would parse the
//! file once per view and again after every edit. The store parses each such
//! buffer once per version, and every view takes that one document.
//!
//! A parse runs on a blocking thread, so a file of any size parses without
//! holding up a frame. While a parse is out, the last document stays in use.

use crate::{
    app::Stoat,
    buffer::{BufferId, SharedBuffer},
    data_view::{self, Presentation},
    data_yaml,
    lsp::pending::Pending,
    table::{self, SourceFormat, TABLE_RUN_DEBOUNCE},
    workspace::Workspace,
};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::Arc,
};
use stoat_config::DataOpen;
use stoat_kit::doc::{Doc, DocError};
use stoat_language::LanguageRegistry;
use stoat_scheduler::Executor;
use tokio::sync::Notify;

/// The last document of each structured buffer that a view of the workspace
/// reads.
///
/// See also:
/// - [`pump`], which starts each parse and takes in each one that lands.
#[derive(Default)]
pub struct StructuredDocs {
    entries: HashMap<BufferId, Entry>,
}

/// What the store holds of a buffer for a reader of one version of its text.
pub(crate) enum SharedDoc {
    /// The document parsed from that version.
    Parsed(Arc<Doc>),
    /// No document of that version yet, while a parse of the buffer is out
    /// or waits for its text to hold still.
    Parsing,
    /// No document of that version and no parse to wait for, as for a buffer
    /// no view reads or a version whose parse failed.
    Absent,
}

/// The store's part of one buffer.
#[derive(Default)]
struct Entry {
    /// The last document parsed, with the buffer version it was parsed from.
    ///
    /// A parse that fails leaves the document in place.
    doc: Option<(u64, Arc<Doc>)>,
    /// The parse that is out, which answers with the version it parsed.
    job: Pending<(u64, Result<Arc<Doc>, DocError>)>,
    /// The wait for the text to hold still before the next parse starts.
    debounce: Pending<()>,
    /// The version the last parse started from or the debounce waits for,
    /// `None` until the first parse starts.
    wanted: Option<u64>,
}

/// How a buffer's text parses into a document.
struct Reader<'a> {
    path: &'a Path,
    format: SourceFormat,
    /// The editor's languages, whose YAML grammar a YAML text parses with.
    languages: &'a LanguageRegistry,
}

impl StructuredDocs {
    /// The last document parsed from `buffer`, with the buffer version it was
    /// parsed from, or `None` for a buffer with no document.
    ///
    /// A parse of a later version leaves the document in place until it lands.
    pub fn latest(&self, buffer: BufferId) -> Option<&(u64, Arc<Doc>)> {
        self.entries.get(&buffer)?.doc.as_ref()
    }

    /// What the store holds of `buffer` for a reader of its text at `version`.
    pub(crate) fn shared(&self, buffer: BufferId, version: u64) -> SharedDoc {
        let Some(entry) = self.entries.get(&buffer) else {
            return SharedDoc::Absent;
        };
        match &entry.doc {
            Some((parsed, doc)) if *parsed == version => SharedDoc::Parsed(Arc::clone(doc)),
            _ if entry.job.is_pending() || entry.debounce.is_pending() => SharedDoc::Parsing,
            _ => SharedDoc::Absent,
        }
    }
}

impl Entry {
    /// Takes in a parse that landed and starts the next one the text of
    /// `source` wants, answering whether either happened.
    ///
    /// The first parse starts at once. A later one waits for the text to hold
    /// still for [`TABLE_RUN_DEBOUNCE`], and only one parse is out at a time.
    fn pump(
        &mut self,
        source: &SharedBuffer,
        reader: &Reader<'_>,
        executor: &Executor,
        redraw: &Arc<Notify>,
    ) -> bool {
        let mut moved = false;
        if let Some((version, parsed)) = self.job.poll(redraw) {
            moved = true;
            if let Ok(doc) = parsed {
                self.doc = Some((version, doc));
            }
        }
        if self.job.is_pending() {
            return moved;
        }

        let version = source.read().expect("buffer poisoned").version();
        if self.wanted != Some(version) {
            let first = self.wanted.is_none();
            self.wanted = Some(version);
            if !first {
                let timer = executor.timer(TABLE_RUN_DEBOUNCE);
                self.debounce
                    .arm(executor.spawn_with_redraw(Arc::clone(redraw), timer));
                return moved;
            }
        } else if self.debounce.poll(redraw).is_none() {
            return moved;
        }

        self.start(source, reader, executor, redraw);
        true
    }

    /// Starts a parse of `source`'s text on a blocking thread, which wakes
    /// `redraw` when it lands.
    ///
    /// The document comes back marked with the version it was parsed from, so
    /// a write computed over it records the text it read.
    fn start(
        &mut self,
        source: &SharedBuffer,
        reader: &Reader<'_>,
        executor: &Executor,
        redraw: &Arc<Notify>,
    ) {
        let (version, rope) = {
            let buffer = source.read().expect("buffer poisoned");
            (buffer.version(), buffer.rope().clone())
        };
        let name = reader
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let format = reader.format;
        let yaml = data_yaml::grammar(reader.languages);

        let parse = executor.spawn_blocking(move || {
            let text = Arc::from(rope.to_string());
            let parsed = table::read_doc(&name, text, format, yaml.as_deref())
                .map(|doc| doc.at_revision(version));
            (version, parsed)
        });
        // The slot's own waker comes with its next poll, and the run loop makes
        // no pass for a pump's answer, so the landing wakes the loop itself.
        self.job
            .arm(executor.spawn_with_redraw(Arc::clone(redraw), parse));
    }
}

/// Takes in each parse that landed and starts each one a buffer's text wants,
/// over the structured buffers that the active workspace's views read.
///
/// A buffer no view reads leaves the store with its document. The first parse
/// of a buffer starts at once. A later one waits until the text holds still
/// for [`TABLE_RUN_DEBOUNCE`], as a table's run does, and starts once no parse
/// of the buffer is out.
///
/// Answers whether a parse started or landed, so a caller that drives the
/// pumps to rest runs a started parse to its landing.
pub fn pump(stoat: &mut Stoat) -> bool {
    let Stoat {
        workspaces,
        active_workspace,
        executor,
        redraw_notify,
        settings,
        language_registry,
        ..
    } = stoat;
    let ws = &mut workspaces[*active_workspace];
    let read = read_buffers(ws, &settings.data_view_open);
    ws.structured
        .entries
        .retain(|buffer, _| read.contains_key(buffer));

    let mut moved = false;
    for (buffer, format) in read {
        let (Some(source), Some(path)) = (ws.buffers.get(buffer), ws.buffers.path_for(buffer))
        else {
            continue;
        };
        let reader = Reader {
            path,
            format,
            languages: language_registry,
        };
        let entry = ws.structured.entries.entry(buffer).or_default();
        moved |= entry.pump(&source, &reader, executor, redraw_notify);
    }
    moved
}

/// The structured buffers of `ws` that a view reads, each with its format.
///
/// An editor reads its buffer while the buffer presents in Data View, by the
/// reader's choice or else by `open`. A table reads its file however the
/// buffer presents.
fn read_buffers(
    ws: &Workspace,
    open: &BTreeMap<String, DataOpen>,
) -> HashMap<BufferId, SourceFormat> {
    let shown = ws
        .editors
        .values()
        .map(|editor| editor.buffer_id)
        .filter(|&buffer| {
            matches!(
                data_view::presented(&ws.buffers, open, buffer),
                Some((_, Presentation::DataView))
            )
        });
    let tabled = ws.tables.values().filter_map(|table| table.source.buffer());

    shown
        .chain(tabled)
        .filter_map(|buffer| {
            let format = table::source_format(ws.buffers.path_for(buffer)?)?;
            format.structured().then_some((buffer, format))
        })
        .collect()
}
