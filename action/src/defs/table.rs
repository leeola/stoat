use crate::{
    Action, ActionDef, ActionKind, ActionPriority, ParamDef, ParamKind, ValueSource,
    action::{define_action, define_action_def},
};
use std::any::Any;

define_action!(
    TableViewDef,
    TableView,
    "TableView",
    ActionKind::TableView,
    "show the file as a table",
    "On a CSV or TSV file, switch between its table and its text in every \
     pane that shows the file, the table keeping its query for its return. On \
     a JSON, NDJSON, RON, or YAML file, open a table of its records in its \
     pane, or close a focused one back to the text, with its cursor and undo \
     history as they were.",
    ActionPriority::Common,
    command_name = "table"
);

define_action!(
    TableDownDef,
    TableDown,
    "TableDown",
    ActionKind::TableDown,
    "move the table cursor down a row",
    "Move the focused table view's cursor down a row, or as many rows as a \
     count typed before the key. It stops on the last row, and the grid \
     scrolls to keep it in view.",
    ActionPriority::Rare
);

define_action!(
    TableUpDef,
    TableUp,
    "TableUp",
    ActionKind::TableUp,
    "move the table cursor up a row",
    "Move the focused table view's cursor up a row, or as many rows as a \
     count typed before the key. It stops on the first row, and the grid \
     scrolls to keep it in view.",
    ActionPriority::Rare
);

define_action!(
    TableLeftDef,
    TableLeft,
    "TableLeft",
    ActionKind::TableLeft,
    "move the table cursor left a column",
    "Move the focused table view's cursor left a column, or as many columns \
     as a count typed before the key. It stops on the first column, and the \
     grid scrolls to keep it in view.",
    ActionPriority::Rare
);

define_action!(
    TableRightDef,
    TableRight,
    "TableRight",
    ActionKind::TableRight,
    "move the table cursor right a column",
    "Move the focused table view's cursor right a column, or as many columns \
     as a count typed before the key. It stops on the last column, and the \
     grid scrolls to keep it in view.",
    ActionPriority::Rare
);

define_action!(
    TableFirstRowDef,
    TableFirstRow,
    "TableFirstRow",
    ActionKind::TableFirstRow,
    "move the table cursor to the first row",
    "Move the focused table view's cursor to the first row of its column, \
     and scroll the grid to its top.",
    ActionPriority::Rare
);

define_action!(
    TableLastRowDef,
    TableLastRow,
    "TableLastRow",
    ActionKind::TableLastRow,
    "move the table cursor to the last row",
    "Move the focused table view's cursor to the last row of its column, \
     and scroll the grid to keep it in view.",
    ActionPriority::Rare
);

define_action!(
    TablePageDownDef,
    TablePageDown,
    "TablePageDown",
    ActionKind::TablePageDown,
    "move the table cursor down a page",
    "Move the focused table view's cursor down as many rows as its grid \
     shows, stopping on the last row.",
    ActionPriority::Rare
);

define_action!(
    TablePageUpDef,
    TablePageUp,
    "TablePageUp",
    ActionKind::TablePageUp,
    "move the table cursor up a page",
    "Move the focused table view's cursor up as many rows as its grid \
     shows, stopping on the first row.",
    ActionPriority::Rare
);

define_action!(
    TableFirstColumnDef,
    TableFirstColumn,
    "TableFirstColumn",
    ActionKind::TableFirstColumn,
    "move the table cursor to the first column",
    "Move the focused table view's cursor to the first column of its row, \
     and scroll the grid to its left edge.",
    ActionPriority::Rare
);

define_action!(
    TableLastColumnDef,
    TableLastColumn,
    "TableLastColumn",
    ActionKind::TableLastColumn,
    "move the table cursor to the last column",
    "Move the focused table view's cursor to the last column of its row, \
     and scroll the grid to keep it in view.",
    ActionPriority::Rare
);

define_action!(
    TableEditQueryDef,
    TableEditQuery,
    "TableEditQuery",
    ActionKind::TableEditQuery,
    "edit the table's query",
    "Give the focused table view's Query Editor the keys in insert mode, with \
     its cursor at the end of the query's text.",
    ActionPriority::Rare
);

define_action!(
    TableFocusQueryDef,
    TableFocusQuery,
    "TableFocusQuery",
    ActionKind::TableFocusQuery,
    "focus the table's query",
    "Give the focused table view's Query Editor the keys in normal mode, where \
     the editor's motions and edits act on the query. Over a JSON, NDJSON, \
     RON, or YAML file's text in Data View, the query of the table parked \
     behind the text takes the keys, and the text keeps its own cursor.",
    ActionPriority::Rare
);

define_action!(
    TableFocusGridDef,
    TableFocusGrid,
    "TableFocusGrid",
    ActionKind::TableFocusGrid,
    "focus the table's grid",
    "Give the focused table view's grid the keys, leaving its Query Editor in \
     normal mode.",
    ActionPriority::Rare
);

define_action!(
    TableRunDef,
    TableRun,
    "TableRun",
    ActionKind::TableRun,
    "run the table's query again",
    "Run the focused table view's query again at once, reading again the \
     other files and buffers its sources read. A run starts on its own only \
     when the table's own file or its query changes.",
    ActionPriority::Rare
);

define_action!(
    TableToggleLayoutDef,
    TableToggleLayout,
    "TableToggleLayout",
    ActionKind::TableToggleLayout,
    "flip the table between tree and table",
    "Flip the focused table view of a JSON, NDJSON, RON, or YAML file between \
     its tree, each record and the values inside it as rows of a path, a \
     type, and a value, and its table of path columns. A CSV or TSV file has \
     only its table.",
    ActionPriority::Rare
);

define_action!(
    TableExpandDef,
    TableExpand,
    "TableExpand",
    ActionKind::TableExpand,
    "open the table tree's row",
    "Open the record or list under the cursor of the focused table view's \
     tree, or move to its first child when it is open already.",
    ActionPriority::Rare
);

define_action!(
    TableCollapseDef,
    TableCollapse,
    "TableCollapse",
    ActionKind::TableCollapse,
    "close the table tree's row",
    "Close the record or list under the cursor of the focused table view's \
     tree, or move to its parent when it is closed already.",
    ActionPriority::Rare
);

define_action!(
    TableRowOpenDef,
    TableRowOpen,
    "TableRowOpen",
    ActionKind::TableRowOpen,
    "open the table row's details",
    "On the row numbers of the focused table view, open the cursor row's \
     nested values as rows under it, or move to the first column when the row \
     is open already or holds no nested value.",
    ActionPriority::Rare
);

define_action!(
    TableRowCloseDef,
    TableRowClose,
    "TableRowClose",
    ActionKind::TableRowClose,
    "close the table row's details",
    "On the row numbers or on a detail row of the focused table view, close \
     the open row's detail rows and keep the cursor on that row's number.",
    ActionPriority::Rare
);

define_action!(
    TableAddColumnDef,
    TableAddColumn,
    "TableAddColumn",
    ActionKind::TableAddColumn,
    "add the detail row's value as a column",
    "Write a derive step into the focused table view's query that adds the \
     value of the detail row under the cursor as a column, named by its \
     field. The step is one undo step of the query.",
    ActionPriority::Rare
);

define_action!(
    TableSortDef,
    TableSort,
    "TableSort",
    ActionKind::TableSort,
    "sort the table by the cursor column",
    "Turn the sort on the focused table view's cursor column one step, from \
     unsorted to ascending, to descending, and back to unsorted, by writing \
     the key into the table's query. Each press is one undo step of the \
     query.",
    ActionPriority::Rare
);

define_action!(
    TableFilterValueDef,
    TableFilterValue,
    "TableFilterValue",
    ActionKind::TableFilterValue,
    "keep the rows that hold the cursor cell's value",
    "Add a filter step to the focused table view's query that keeps the rows \
     whose cursor column holds the value under the cursor. On a cell the \
     record lacks, it keeps the rows that lack the column too.",
    ActionPriority::Rare
);

define_action!(
    TableFilterOutDef,
    TableFilterOut,
    "TableFilterOut",
    ActionKind::TableFilterOut,
    "drop the rows that hold the cursor cell's value",
    "Add a filter step to the focused table view's query that drops the rows \
     whose cursor column holds the value under the cursor. On a cell the \
     record lacks, it keeps the rows that have the column.",
    ActionPriority::Rare
);

define_action!(
    TableRemoveChipDef,
    TableRemoveChip,
    "TableRemoveChip",
    ActionKind::TableRemoveChip,
    "remove the cursor column's last chip",
    "Remove from the focused table view's query the clause of the last chip \
     on the cursor column, a filter condition that tests the column or a \
     sort key that orders by it.",
    ActionPriority::Rare
);

define_action!(
    TableUndoQueryDef,
    TableUndoQuery,
    "TableUndoQuery",
    ActionKind::TableUndoQuery,
    "undo the table query's last edit",
    "Undo the last edit of the focused table view's query, typed or written \
     by a grid key, and run the query again.",
    ActionPriority::Rare
);

define_action!(
    TableRedoQueryDef,
    TableRedoQuery,
    "TableRedoQuery",
    ActionKind::TableRedoQuery,
    "redo the table query's undone edit",
    "Redo the edit of the focused table view's query that the last undo took \
     back, and run the query again.",
    ActionPriority::Rare
);

define_action!(
    TableColumnMenuDef,
    TableColumnMenu,
    "TableColumnMenu",
    ActionKind::TableColumnMenu,
    "open the cursor column's menu",
    "Open the Column Menu under the focused table view's cursor column. It \
     lists the clauses it can write into the query for the column, a filter \
     on the value under the cursor, a sort, and a group, beside hiding the \
     column, and shows the Kit each one adds.",
    ActionPriority::Rare
);

define_action!(
    TableMenuNextDef,
    TableMenuNext,
    "TableMenuNext",
    ActionKind::TableMenuNext,
    "select the column menu's next entry",
    "Select the next entry of the focused table view's Column Menu, from the \
     last back to the first.",
    ActionPriority::Rare
);

define_action!(
    TableMenuPrevDef,
    TableMenuPrev,
    "TableMenuPrev",
    ActionKind::TableMenuPrev,
    "select the column menu's previous entry",
    "Select the previous entry of the focused table view's Column Menu, from \
     the first back to the last.",
    ActionPriority::Rare
);

define_action!(
    TableMenuCloseDef,
    TableMenuClose,
    "TableMenuClose",
    ActionKind::TableMenuClose,
    "close the column menu",
    "Close the focused table view's Column Menu without changing the query \
     and give the grid the keys.",
    ActionPriority::Rare
);

define_action!(
    TableMenuAcceptDef,
    TableMenuAccept,
    "TableMenuAccept",
    ActionKind::TableMenuAccept,
    "apply the column menu's entry",
    "Carry out the selected entry of the focused table view's Column Menu \
     and close it. A clause entry writes its step into the query, and a \
     contains or an in entry then leaves the query to type its text or its \
     values into.",
    ActionPriority::Rare
);

define_action!(
    TableCellEditDef,
    TableCellEdit,
    "TableCellEdit",
    ActionKind::TableCellEdit,
    "edit the cell",
    "Open a one-line editor in insert mode over the cell under the focused \
     table's cursor, holding the cell's value. The rows that a flatten shows \
     in place of a JSON, NDJSON, RON, or YAML file's text take an edit, and a \
     table view of such a file takes none. Neither does a cell of a query \
     result, of a compressed or read-only file, or of rows read before the \
     file's last change, and the status line says why.",
    ActionPriority::Rare
);

define_action!(
    TableCellCancelDef,
    TableCellCancel,
    "TableCellCancel",
    ActionKind::TableCellCancel,
    "cancel the cell edit",
    "Close the focused table's cell editor without writing its value, and \
     give the grid the keys.",
    ActionPriority::Rare
);

define_action!(
    TableCellCommitDef,
    TableCellCommit,
    "TableCellCommit",
    ActionKind::TableCellCommit,
    "write the cell",
    "Write the value of the focused table's cell editor over the cell's bytes \
     of the file as one undo step, and give the grid the keys. A CSV or TSV \
     field takes quotes only when it needs them. In the other formats a string \
     stays a string, and any other cell takes a value as the file spells one. \
     A file that changed since the editor opened takes no write, and the \
     status line says so.",
    ActionPriority::Rare
);

define_action!(
    TableFormatQueryDef,
    TableFormatQuery,
    "TableFormatQuery",
    ActionKind::TableFormatQuery,
    "format the table's query",
    "Rewrite the focused table view's query in Kit's layout, each step on a \
     line of its own with its strings in double quotes, keeping its comments \
     and the line breaks inside its brackets. A query that does not parse \
     stays as it is.",
    ActionPriority::Normal,
    command_name = "format-query"
);

const QUERY_SAVE_PARAMS: &[ParamDef] = &[ParamDef {
    name: "name",
    kind: ParamKind::String,
    value_source: ValueSource::None,
    required: true,
    description: "Name of the saved query, in lowercase letters, digits, and dashes.",
}];

define_action_def!(
    QuerySaveDef,
    "QuerySave",
    ActionKind::QuerySave,
    "save the query by name",
    "Write the focused pane's query to .stoat/queries/<name>.kit under the \
     workspace root, with a from line for its file when it has none. A name \
     saved before is written over. :query-open finds it again.",
    ActionPriority::Normal,
    command_name = "query-save",
    params = QUERY_SAVE_PARAMS
);

#[derive(Debug)]
pub struct QuerySave {
    pub name: String,
}

impl QuerySave {
    pub const DEF: &QuerySaveDef = &QuerySaveDef;
}

impl Action for QuerySave {
    fn def(&self) -> &'static dyn ActionDef {
        Self::DEF
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

define_action!(
    OpenQueryFinderDef,
    OpenQueryFinder,
    "OpenQueryFinder",
    ActionKind::OpenQueryFinder,
    "open the query finder",
    "Open a list of the queries saved in .stoat/queries by name, source file \
     and steps. Typing narrows it. Enter writes the selected query into the \
     Query Editor over its source file, opening the file first, and Esc \
     closes the list.",
    ActionPriority::Normal,
    command_name = "query-open"
);

define_action!(
    TableFocusCatalogDef,
    TableFocusCatalog,
    "TableFocusCatalog",
    ActionKind::TableFocusCatalog,
    "focus the table's catalog",
    "Give the focused table view's catalog panel the keys, leaving its Query \
     Editor in normal mode. A view whose pane draws no catalog panel keeps \
     its keys where they are.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableCatalogNextDef,
    TableCatalogNext,
    "TableCatalogNext",
    ActionKind::TableCatalogNext,
    "select the next catalog row",
    "Select the row under the selected one in the focused table view's \
     catalog panel, stopping on the last row.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableCatalogPrevDef,
    TableCatalogPrev,
    "TableCatalogPrev",
    ActionKind::TableCatalogPrev,
    "select the previous catalog row",
    "Select the row over the selected one in the focused table view's \
     catalog panel, stopping on the first row.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableCatalogOpenDef,
    TableCatalogOpen,
    "TableCatalogOpen",
    ActionKind::TableCatalogOpen,
    "show the selected relation",
    "Show the table or view of the focused table view's selected catalog row \
     in its pane with an empty query, keeping the catalog panel and its keys. \
     The row of a database or a schema shows nothing.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableCatalogImportDef,
    TableCatalogImport,
    "TableCatalogImport",
    ActionKind::TableCatalogImport,
    "import the selected file",
    "Write every record of the data file of the focused table view's \
     selected catalog row into a new table of the catalog's database named \
     for the file, off the run loop. The pane then shows the table, marked \
     new in the catalog, whose comment says which file it came from. A row \
     of no file imports nothing.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableCatalogNewDef,
    TableCatalogNew,
    "TableCatalogNew",
    ActionKind::TableCatalogNew,
    "name a table for the query's rows",
    "Open a one-line prompt for the name of a new table, and on Enter add a \
     step writing the focused table view's rows into a table of that name \
     to the end of its query, as one undo step. The grid then takes the \
     keys, where Enter applies the write. A blank name adds nothing, and a \
     name the query checker refuses keeps the prompt and says why.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableCatalogDropDef,
    TableCatalogDrop,
    "TableCatalogDrop",
    ActionKind::TableCatalogDrop,
    "drop the selected table or view",
    "Open a confirm that shows the name of the table or view of the focused \
     table view's selected catalog row, its count of rows, and its database, \
     before the relation drops. Any other row opens nothing and says why.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableDropAcceptDef,
    TableDropAccept,
    "TableDropAccept",
    ActionKind::TableDropAccept,
    "drop the relation",
    "Drop the drop confirm's table or view from its database. The \
     catalogs over the database list it no more, and every table view that \
     reads the database runs again. A view that showed the dropped relation \
     shows the database's first remaining one. A drop the database refuses \
     changes nothing and says why.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableDropCancelDef,
    TableDropCancel,
    "TableDropCancel",
    ActionKind::TableDropCancel,
    "cancel the drop",
    "Close the drop confirm with nothing dropped.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableJoinPickDef,
    TableJoinPick,
    "TableJoinPick",
    ActionKind::TableJoinPick,
    "pick the cursor's column as a join side",
    "In the grid of a table view that holds a database's catalog, hold the \
     cursor's column of the view's relation as a side of a join, which a box \
     under the grid shows. A pick on another relation writes the join of the \
     two into the query as one undo step. A pick on the held side's relation \
     takes its place.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableJoinDropDef,
    TableJoinDrop,
    "TableJoinDrop",
    ActionKind::TableJoinDrop,
    "drop the held join side",
    "Drop the join sides that the focused table view's catalog holds, and the \
     box under the grid that shows them. A join already written stays in the \
     query.",
    ActionPriority::Rare,
    palette_visible = false
);

define_action!(
    TableApplyDef,
    TableApply,
    "TableApply",
    ActionKind::TableApply,
    "apply the query's write",
    "Write the rows the focused table view's query previews into the target of \
     its `into`: a table, in the view's own database or else the workspace's, \
     or a file, in the format its extension gives. The write runs off the run \
     loop, and a written table then takes the pane. A write the target refuses \
     marks the `into` step and stays pending, so a later apply tries again. \
     The query over the text of a JSON, NDJSON, RON, or YAML file writes into \
     a file alone.",
    ActionPriority::Normal,
    command_name = "apply"
);

define_action!(
    ApplyQueryWritesDef,
    ApplyQueryWrites,
    "ApplyQueryWrites",
    ActionKind::ApplyQueryWrites,
    "write the query's previewed edits into the file",
    "Write the edits that the `set` ending the focused query previews in its \
     file's text into the file as one undo step, take the `set` out of the \
     query, and give the keys back to the text. Over the preview of an `into` \
     a file, write that file and take the `into` out of the query. A query \
     whose last run previews no edits, an `into` that needs a mode for a file \
     that exists, a read-only file, and a file whose selected records changed \
     since the preview take no write.",
    ActionPriority::Rare
);

define_action!(
    DrillIntoRecordsDef,
    DrillIntoRecords,
    "DrillIntoRecords",
    ActionKind::DrillIntoRecords,
    "open the source records behind a result record",
    "Open the file beside the focused pane's query result, under a query that \
     keeps the source records behind the record at the cursor. That query \
     holds the steps before the one that regrouped the records, with a filter \
     for each key of the record. The next record opened from the same result \
     takes the same pane.",
    ActionPriority::Rare
);

define_action!(
    DrillBackDef,
    DrillBack,
    "DrillBack",
    ActionKind::DrillBack,
    "close the drilled pane and return to the result",
    "Close the focused pane of source records that a drill opened, and give \
     the focus back to the query result it came from. The edits made in the \
     pane stay in the file's buffer. The last pane of a layout stays open, \
     and the status row says when no pane shows the result.",
    ActionPriority::Rare
);

define_action!(
    DiscardQueryWritesDef,
    DiscardQueryWrites,
    "DiscardQueryWrites",
    ActionKind::DiscardQueryWrites,
    "discard the query's previewed edits",
    "Take the `set` out of the focused query while its head shows the set's \
     preview, keeping the keys in the query. Over the preview of an `into`, \
     take the `into` out. Without a preview, give the keys back to the text, \
     or to a table view's grid.",
    ActionPriority::Rare
);

define_action!(
    CancelQueryRunDef,
    CancelQueryRun,
    "CancelQueryRun",
    ActionKind::CancelQueryRun,
    "stop the query's scan",
    "Stop the run of the query over the focused file's text while its scan bar \
     shows. The matches found so far stay on screen. The next edit of the query \
     runs it again.",
    ActionPriority::Rare
);

define_action!(
    RunQueryAgainDef,
    RunQueryAgain,
    "RunQueryAgain",
    ActionKind::RunQueryAgain,
    "run the focused query again",
    "Run the query over the focused file's text, or the focused table view's \
     query, again at once. The run reads again the other files and buffers its \
     sources read, and its preview replaces one the file has outrun.",
    ActionPriority::Rare
);

define_action!(
    ToggleSkippedRecordsDef,
    ToggleSkippedRecords,
    "ToggleSkippedRecords",
    ActionKind::ToggleSkippedRecords,
    "show or hide the skipped records",
    "Show the records that a filter of the query over the focused file's text \
     could not judge among the matches, each with the reason after its line, or \
     hide them again. The query's text stays as it is.",
    ActionPriority::Rare
);

define_action!(
    QueryHistoryPrevDef,
    QueryHistoryPrev,
    "QueryHistoryPrev",
    ActionKind::QueryHistoryPrev,
    "recall an older query",
    "Write the next older query of the file's history over the hosted query, \
     while the query is empty or still reads a recalled one.",
    ActionPriority::Rare
);

define_action!(
    QueryHistoryNextDef,
    QueryHistoryNext,
    "QueryHistoryNext",
    ActionKind::QueryHistoryNext,
    "recall a newer query",
    "Write the next newer query of the file's history over the hosted query, \
     and past the newest the text the recall began from.",
    ActionPriority::Rare
);

define_action!(
    ValueMenuOpenDef,
    ValueMenuOpen,
    "ValueMenuOpen",
    ActionKind::ValueMenuOpen,
    "open the value menu",
    "Open the Value Menu on the value under the cursor of the focused \
     Structured Text in Data View. Its rows write a filter, a sort, or a \
     select by the value's path from its record into the query hosted behind \
     the text, or copy the path. A value no record holds, and a file whose \
     last edit is still parsing, open no menu.",
    ActionPriority::Rare
);

define_action!(
    ValueMenuFilterDef,
    ValueMenuFilter,
    "ValueMenuFilter",
    ActionKind::ValueMenuFilter,
    "filter on the value menu's value",
    "Add to the hosted query, as one undo step, a filter that keeps the \
     records whose path holds the Value Menu's value, and close the menu.",
    ActionPriority::Rare
);

define_action!(
    ValueMenuFilterNotDef,
    ValueMenuFilterNot,
    "ValueMenuFilterNot",
    ActionKind::ValueMenuFilterNot,
    "filter out the value menu's value",
    "Add to the hosted query, as one undo step, a filter that drops the \
     records whose path holds the Value Menu's value, and close the menu.",
    ActionPriority::Rare
);

define_action!(
    ValueMenuSortDef,
    ValueMenuSort,
    "ValueMenuSort",
    ActionKind::ValueMenuSort,
    "sort by the value menu's path",
    "Sort the hosted query's records by the Value Menu's path, least first, \
     as one undo step, and close the menu.",
    ActionPriority::Rare
);

define_action!(
    ValueMenuSelectDef,
    ValueMenuSelect,
    "ValueMenuSelect",
    ActionKind::ValueMenuSelect,
    "select the value menu's path",
    "Add to the hosted query, as one undo step, a select that keeps each \
     record's value at the Value Menu's path, and close the menu.",
    ActionPriority::Rare
);

define_action!(
    ValueMenuCopyPathDef,
    ValueMenuCopyPath,
    "ValueMenuCopyPath",
    ActionKind::ValueMenuCopyPath,
    "copy the value menu's path",
    "Copy the path of the Value Menu's value from the document's root to the \
     system clipboard, and close the menu.",
    ActionPriority::Rare
);

define_action!(
    TableImportDef,
    TableImport,
    "TableImport",
    ActionKind::TableImport,
    "import the file to DuckDB",
    "Write every record of the focused table view's data file, unsaved edits \
     too, into a new table of the workspace's DuckDB database named for the \
     file, off the run loop, whatever the view's query keeps. The pane then \
     shows the table, whose comment says which file it came from. A name the \
     database already holds refuses the import.",
    ActionPriority::Normal,
    command_name = "import"
);

define_action!(
    TableNoticeCloseDef,
    TableNoticeClose,
    "TableNoticeClose",
    ActionKind::TableNoticeClose,
    "dismiss the import notice",
    "Take the focused table view's Import Notice down and leave its file raw. \
     The workspace keeps the file among those it has offered, so the notice \
     does not come back for it.",
    ActionPriority::Rare
);

define_action!(
    DataDiffOpenDef,
    DataDiffOpen,
    "DataDiffOpen",
    ActionKind::DataDiffOpen,
    "open the file at the diff cursor",
    "Close the focused Table Diff and show the working file's grid, its cursor \
     on the cell under the diff's cursor. A row the working text drops lands \
     on the nearest row below it that the text keeps, else on the last row. A \
     row or a column the grid's query leaves out keeps the grid's cursor where \
     it was. A Structured Diff closes onto the working file's editor, its \
     cursor on the start of the value under the diff's cursor. An entry the \
     working text drops lands on the start of the working line below it. On a \
     folded run of unchanged rows the run opens and the diff stays.",
    ActionPriority::Rare
);
