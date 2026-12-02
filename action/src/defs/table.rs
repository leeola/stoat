use crate::{action::define_action, ActionKind, ActionPriority};

define_action!(
    TableViewDef,
    TableView,
    "TableView",
    ActionKind::TableView,
    "show the file as a table",
    "Open a table view of the focused CSV, TSV, JSON, or NDJSON file in its \
     pane, its records as a grid. On a focused table view, close it back to \
     the text, with its cursor and undo history as they were.",
    ActionPriority::Common,
    command_name = "table"
);
