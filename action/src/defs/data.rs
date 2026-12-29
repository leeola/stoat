use crate::{
    Action, ActionDef, ActionKind, ActionPriority, ParamDef, ParamKind, ValueSource,
    action::{define_action, define_action_def},
};
use std::any::Any;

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
     focused Table Diff gives way to the file's text diff, and the text diff \
     of a CSV or TSV file to its Table Diff. A file that is not data sets a \
     status that says so.",
    ActionPriority::Common
);

define_action!(
    ShowDataViewDef,
    ShowDataView,
    "ShowDataView",
    ActionKind::ShowDataView,
    "show the file in data view",
    "Show the focused data file in Data View in every pane that shows the \
     file, a CSV or TSV file as its table with the query it had. The text \
     diff of a CSV or TSV file gives way to its Table Diff. A file already in \
     Data View stays as it is, and a file that is not data sets a status that \
     says so.",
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
     closes. A focused Table Diff gives way to the file's text diff. A file \
     already shown as text stays as it is, and a file that is not data sets a \
     status that says so.",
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

define_action!(
    ApplyDataFixDef,
    ApplyDataFix,
    "ApplyDataFix",
    ActionKind::ApplyDataFix,
    "apply the fix on the cursor line",
    "Apply the fixes that the problems starting on the cursor's line offer, \
     in the focused JSON, NDJSON, RON, or YAML file shown in Data View, as \
     one undo step. These are the fixes the chip beside the line's note \
     shows, a guess such as where a missing closer belongs included. The \
     status then reads how many edits it made. A read-only file, a parse of \
     the latest edit still out, a line with no fix, and a focus that shows \
     no such file in Data View each set a status that says so. A query \
     hosted over the file takes the edit that its last run offers instead, \
     while the query holds the keys or when the cursor's line has no fix. A \
     refused run offers one such as many:true added to a step. One whose \
     filter skipped strings offers to compare them as numbers, and one whose \
     test for null left out records without the key offers to add those first. \
     One that reads every level of a large file offers a bound of its depth, \
     also while it is still reading.",
    ActionPriority::Common
);

define_action!(
    ApplyDataFixesDef,
    ApplyDataFixes,
    "ApplyDataFixes",
    ActionKind::ApplyDataFixes,
    "apply every safe fix",
    "Apply every safe fix of the focused JSON, NDJSON, RON, or YAML file \
     shown in Data View as one undo step. A safe fix writes what the text \
     certainly means, as the removal of a trailing comma does, and a fix \
     that guesses, such as where a missing closer belongs, waits for its \
     line's own fix key. The status then reads how many edits it made. A \
     read-only file, a parse of the latest edit still out, a file with no \
     safe fix, and a focus that shows no such file in Data View each set a \
     status that says so.",
    ActionPriority::Common
);

define_action!(
    CopyDataPathDef,
    CopyDataPath,
    "CopyDataPath",
    ActionKind::CopyDataPath,
    "copy the path of the value under the cursor",
    "Copy the path of the value under the cursor, such as $[1].status, to \
     the system clipboard, from a JSON, NDJSON, RON, or YAML file shown in \
     Data View or from the tree of its records. The status then reads the \
     path it copied. A file shown as text, a table's grid, a file that is \
     not data, and a file whose first parse is still out have no path, and \
     the status says so.",
    ActionPriority::Common
);

define_action!(
    ToggleViewFormatDef,
    ToggleViewFormat,
    "ToggleViewFormat",
    ActionKind::ToggleViewFormat,
    "show the file in the canonical layout, or as written",
    "Show the focused JSON or RON file in Data View in its canonical \
     layout, or as its text is written. The layout draws over the text and \
     never writes into it, so the file keeps every byte, and text typed into \
     the layout lands in the file at the cursor. A one-line or minified file \
     opens laid out. The choice belongs to the file's buffer, so every pane \
     that shows the file follows it, except a diff, which shows the text as \
     written. A YAML, CSV, or TSV file, a file shown as text, and a diff set \
     a status that says so, and so does a file whose layout would differ from \
     its text in more than 100,000 places, which stays as written.",
    ActionPriority::Common,
    command_name = "view-format"
);

define_action!(
    SortKeysDef,
    SortKeys,
    "SortKeys",
    ActionKind::SortKeys,
    "sort the keys of the object under the cursor",
    "Sort the keys of the innermost object around the cursor, and of the \
     objects inside it, in the focused JSON or RON file shown in Data View, \
     as one undo step. Each entry keeps its spacing, its alignment, and its \
     comments, and a comma changes only where the new order needs one. In \
     the tree or table view of the file the sort writes the object of the \
     cursor's row or cell. The status then reads the object's path and how \
     many lines the sort wrote. A read-only file, a parse of the latest edit \
     still out, a cursor in no object, an object already in order, a YAML or \
     delimited file, and a file shown as text each set a status that says \
     so.",
    ActionPriority::Common
);

const SORT_PARAMS: &[ParamDef] = &[ParamDef {
    name: "what",
    kind: ParamKind::String,
    value_source: ValueSource::Values(&["keys", "values"]),
    required: true,
    description: "keys or values",
}];

define_action_def!(
    SortDataDef,
    "SortData",
    ActionKind::SortData,
    "sort the keys of the object or the values of the array under the cursor",
    "Sort the focused JSON or RON file shown in Data View as one undo step. \
     \"keys\" sorts the keys of the innermost object around the cursor and of \
     the objects inside it, as SortKeys does. \"values\" sorts the elements \
     of the innermost array around the cursor in the order a query's sort \
     step uses, and leaves the arrays inside them as they are. Each entry \
     keeps its spacing, its alignment, and its comments, and in the tree or \
     table view of the file the sort writes the object or array of the \
     cursor's row or cell. Any other word sets a status that names the two.",
    ActionPriority::Common,
    command_name = "sort",
    params = SORT_PARAMS
);

#[derive(Debug)]
pub struct SortData {
    pub what: String,
}

impl SortData {
    pub const DEF: &SortDataDef = &SortDataDef;
}

impl Action for SortData {
    fn def(&self) -> &'static dyn ActionDef {
        Self::DEF
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
