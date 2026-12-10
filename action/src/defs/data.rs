use crate::{ActionKind, ActionPriority, action::define_action};

define_action!(
    ToggleDataViewDef,
    ToggleDataView,
    "ToggleDataView",
    ActionKind::ToggleDataView,
    "switch between data view and text",
    "Show the focused data file as plain text when it shows in Data View, and \
     in Data View when it shows as text. The choice belongs to the file's \
     buffer, so every pane that shows the file follows it. A CSV or TSV file \
     swaps between its table and its text, the table keeping its query for \
     its return. Any other data file, such as JSON or YAML, records the \
     choice, and turning one to text closes a focused table view of it. A \
     file that is not data sets a status that says so.",
    ActionPriority::Common
);

define_action!(
    ShowDataViewDef,
    ShowDataView,
    "ShowDataView",
    ActionKind::ShowDataView,
    "show the file in data view",
    "Show the focused data file in Data View in every pane that shows the \
     file, a CSV or TSV file as its table with the query it had. A file \
     already in Data View stays as it is, and a file that is not data sets a \
     status that says so.",
    ActionPriority::Common,
    command_name = "data"
);

define_action!(
    ShowTextDef,
    ShowText,
    "ShowText",
    ActionKind::ShowText,
    "show the file as text",
    "Show the focused data file as plain text in every pane that shows the \
     file. A CSV or TSV table gives way to its text and keeps its query for \
     its return, and a focused table view of a JSON, NDJSON, RON, or YAML file \
     closes. A file already shown as text stays as it is, and a file that is \
     not data sets a status that says so.",
    ActionPriority::Common,
    command_name = "text"
);

define_action!(
    CycleDataViewDef,
    CycleDataView,
    "CycleDataView",
    ActionKind::CycleDataView,
    "cycle the data view: text, tree, table",
    "Step the focused JSON, NDJSON, RON, or YAML file's Data View one view \
     on, from its text to the tree of its records, from the tree to their \
     table, and from the table back to the text with the undo history it \
     had. The value under the cursor comes along, and a value the table's \
     query left out leaves the next view's cursor where it was. On a CSV or \
     TSV file or a database's table, which have one view, and on a file \
     shown as plain text or that is not data, it sets a status that says so.",
    ActionPriority::Common
);
