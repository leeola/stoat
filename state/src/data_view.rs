//! Which files hold data, and how a data file's buffer shows.
//!
//! A data file holds records rather than prose. A csv or tsv file is a table,
//! and a json, ron, or yaml file holds nested values. Such a file opens in Data
//! View, and the reader can flip its buffer to plain Text and back. This module
//! tells a data file from any other by its extension, and holds the two
//! presentations a reader chooses between.

use crate::{buffer::BufferId, buffer_registry::BufferRegistry};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};
use stoat_config::DataOpen;

/// The format of a data file, by its extension.
///
/// Two extensions read as one format where they spell the same grammar, so
/// jsonl is [`DataFormat::Ndjson`] and yml is [`DataFormat::Yaml`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Serialize, Deserialize)]
pub enum DataFormat {
    Csv,
    Tsv,
    Json,
    Jsonc,
    Json5,
    Ndjson,
    Ron,
    Yaml,
}

/// The form Data View gives a data file.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum DataKind {
    /// Rows of delimited fields, read as a table grid.
    Table,
    /// Nested values, read as structured text.
    StructuredText,
}

/// How a data file's buffer shows, in Data View or as plain Text.
///
/// A reader's choice for a buffer outlives the pane it was made in, so a saved
/// session restores it with the buffer.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Serialize, Deserialize)]
pub enum Presentation {
    DataView,
    Text,
}

impl DataFormat {
    /// The data format of the file at `path`, or `None` for a file that is not
    /// data.
    ///
    /// The extension compares without case, after one `.gz` is stripped, so
    /// `sales.csv.gz` reads as CSV.
    pub fn of(path: &Path) -> Option<Self> {
        Self::of_extension(&extension(path)?)
    }

    /// The form Data View gives a file of this format.
    pub fn kind(self) -> DataKind {
        match self {
            Self::Csv | Self::Tsv => DataKind::Table,
            Self::Json | Self::Jsonc | Self::Json5 | Self::Ndjson | Self::Ron | Self::Yaml => {
                DataKind::StructuredText
            },
        }
    }

    /// The format's lowercase name.
    ///
    /// A format with two extensions reads as its canonical one, so a jsonl
    /// file's format is `ndjson` and a yml file's is `yaml`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Json => "json",
            Self::Jsonc => "jsonc",
            Self::Json5 => "json5",
            Self::Ndjson => "ndjson",
            Self::Ron => "ron",
            Self::Yaml => "yaml",
        }
    }

    /// The form a list row says a file of this format opens in.
    ///
    /// A csv or tsv file opens as a `table`, and the json family as `json`,
    /// since a row shows the presentation, not the dialect.
    pub fn opens_as(self) -> &'static str {
        match self {
            Self::Csv | Self::Tsv => "table",
            Self::Json | Self::Jsonc | Self::Json5 | Self::Ndjson => "json",
            Self::Ron => "ron",
            Self::Yaml => "yaml",
        }
    }

    /// The data format a lowercase extension reads as.
    pub(crate) fn of_extension(ext: &str) -> Option<Self> {
        match ext {
            "csv" => Some(Self::Csv),
            "tsv" => Some(Self::Tsv),
            "json" => Some(Self::Json),
            "jsonc" => Some(Self::Jsonc),
            "json5" => Some(Self::Json5),
            "ndjson" | "jsonl" => Some(Self::Ndjson),
            "ron" => Some(Self::Ron),
            "yaml" | "yml" => Some(Self::Yaml),
            _ => None,
        }
    }
}

/// The data format of buffer `id` and how it shows, or `None` for a buffer
/// with no [`BufferRegistry::data_name`] and for a file that is not data.
///
/// The result of a query has such a name but no file, so it presents as a JSON
/// file does. So does the JSON or NDJSON text that a query's `into` would write.
///
/// A choice the reader made for the buffer wins. Without one, `open`, the
/// `data_view.open.<ext>` setting, decides by the file's extension, and an
/// extension it leaves out shows in Data View.
pub fn presented(
    buffers: &BufferRegistry,
    open: &BTreeMap<String, DataOpen>,
    id: BufferId,
) -> Option<(DataFormat, Presentation)> {
    let ext = extension(buffers.data_name(id)?)?;
    let format = DataFormat::of_extension(&ext)?;
    let shown = match (buffers.presentation(id), open.get(&ext)) {
        (Some(chosen), _) => chosen,
        (None, Some(DataOpen::Text)) => Presentation::Text,
        (None, Some(DataOpen::Data) | None) => Presentation::DataView,
    };
    Some((format, shown))
}

/// The lowercased extension of the file at `path`, looking through one `.gz`
/// suffix.
///
/// A `.gz` suffix marks a compression rather than a format, so `Sales.CSV.gz`
/// has the extension `csv`. Only one layer is looked through, so `a.csv.gz.gz`
/// has the extension `gz`.
pub fn extension(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let unzipped = Path::new(name.strip_suffix(".gz").unwrap_or(&name));
    unzipped.extension()?.to_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::{DataFormat, DataKind, Presentation, presented};
    use crate::buffer_registry::BufferRegistry;
    use std::{collections::BTreeMap, path::Path};
    use stoat_config::DataOpen;

    #[test]
    fn a_data_extension_reads_through_one_gzip_suffix() {
        let table = [
            ("a.csv", Some(DataFormat::Csv)),
            ("a.tsv", Some(DataFormat::Tsv)),
            ("a.json", Some(DataFormat::Json)),
            ("a.jsonc", Some(DataFormat::Jsonc)),
            ("a.json5", Some(DataFormat::Json5)),
            ("a.ndjson", Some(DataFormat::Ndjson)),
            ("a.jsonl", Some(DataFormat::Ndjson)),
            ("a.ron", Some(DataFormat::Ron)),
            ("a.yaml", Some(DataFormat::Yaml)),
            ("a.yml", Some(DataFormat::Yaml)),
            ("A.CSV.GZ", Some(DataFormat::Csv)),
            ("a.csv.gz.gz", None),
            ("a.rs", None),
        ];

        assert_eq!(
            table.map(|(name, _)| (name, DataFormat::of(Path::new(name)))),
            table
        );
    }

    #[test]
    fn csv_and_tsv_are_tables_and_the_rest_structured_text() {
        let tables = [DataFormat::Csv, DataFormat::Tsv];
        let structured = [
            DataFormat::Json,
            DataFormat::Jsonc,
            DataFormat::Json5,
            DataFormat::Ndjson,
            DataFormat::Ron,
            DataFormat::Yaml,
        ];

        assert_eq!(
            (
                tables.map(DataFormat::kind),
                structured.map(DataFormat::kind)
            ),
            ([DataKind::Table; 2], [DataKind::StructuredText; 6]),
        );
    }

    #[test]
    fn a_row_says_a_table_or_the_format_family_it_opens_as() {
        let formats = [
            DataFormat::Csv,
            DataFormat::Tsv,
            DataFormat::Json,
            DataFormat::Jsonc,
            DataFormat::Json5,
            DataFormat::Ndjson,
            DataFormat::Ron,
            DataFormat::Yaml,
        ];

        assert_eq!(
            formats.map(DataFormat::opens_as),
            [
                "table", "table", "json", "json", "json", "json", "ron", "yaml"
            ],
        );
    }

    #[test]
    fn the_override_beats_the_setting_and_the_setting_beats_the_default() {
        let mut buffers = BufferRegistry::new();
        let (csv, _) = buffers.open(Path::new("/a.csv"), "a,b\n");
        let (notes, _) = buffers.open(Path::new("/notes.txt"), "plain\n");
        let csv_as_text = BTreeMap::from([("csv".to_string(), DataOpen::Text)]);

        let by_default = presented(&buffers, &BTreeMap::new(), csv);
        let by_setting = presented(&buffers, &csv_as_text, csv);
        buffers.set_presentation(csv, Some(Presentation::DataView));
        let by_choice = presented(&buffers, &csv_as_text, csv);

        assert_eq!(
            [
                by_default,
                by_setting,
                by_choice,
                presented(&buffers, &csv_as_text, notes),
            ],
            [
                Some((DataFormat::Csv, Presentation::DataView)),
                Some((DataFormat::Csv, Presentation::Text)),
                Some((DataFormat::Csv, Presentation::DataView)),
                None,
            ],
        );
    }
}
