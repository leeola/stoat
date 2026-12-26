//! The Query Finder, which finds a query saved in the workspace by its name.

use crate::{
    input_view::InputView,
    picker::{Preview, RowMetrics, TargetPicker},
    saved_query::SavedQuery,
    workspace::Workspace,
};
use std::sync::Arc;
use stoat_scheduler::Executor;
use tokio::sync::Notify;

/// Modal that lists the workspace's saved queries over the focused pane, so the reader
/// puts one in the Query Editor of the file it reads.
///
/// The finder owns its rows, so a frame never touches the file system. A query saved
/// while it is open shows the next time it opens.
pub struct QueryFinder {
    /// The filter and the selection that every target list shares.
    ///
    /// The preview stays empty, since a row shows the query's steps itself.
    pub picker: TargetPicker<SavedQuery>,
    /// Where the last paint set the rows at the board's pixels, or `None` where it drew
    /// them in cells or drew no finder.
    ///
    /// A press reads the row under the pointer's pixel by it.
    pub row_layout: Option<QueryRows>,
}

/// Where the rows of the Query Finder stand at the board's pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueryRows {
    pub metrics: RowMetrics,
    /// The physical px from the top of the list's first cell row to the first row.
    ///
    /// The rows stand off the cell grid, so the header can end partway down that cell row.
    pub top: u32,
}

impl QueryFinder {
    /// List `queries` under the prompt `input`, which matches a query's name and its
    /// source.
    pub fn new(
        queries: Vec<SavedQuery>,
        input: InputView,
        preview: Preview,
        executor: Executor,
        redraw: Arc<Notify>,
    ) -> Self {
        let haystacks = queries
            .iter()
            .map(|query| match &query.source {
                Some(source) => format!("{} {source}", query.name),
                None => query.name.clone(),
            })
            .collect();
        Self {
            picker: TargetPicker::new(queries, haystacks, input, preview, executor, redraw),
            row_layout: None,
        }
    }

    pub fn dispose(self, ws: &mut Workspace) {
        self.picker.dispose(ws);
    }
}
