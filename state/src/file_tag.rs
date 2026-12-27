//! The color a file's type takes in a label, and the file's name split at the
//! extension that color marks.
//!
//! A tab, a status row, a changes-view file header, and a finder row read a file
//! name this way, and the workspace's tab titles do too, so the split sits with
//! the state rather than in render's chrome.

use crate::{buffer_lifecycle, data_view::DataFormat, theme::scope};
use std::path::Path;

/// The theme scope that colors the extension of a file whose type takes a
/// color of its own.
///
/// A tab, a status row, a file header of the changes view, and a finder row
/// read such a file's extension in this scope, so the type reads the same
/// wherever the file is named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeTag {
    pub scope: &'static str,
    /// Whether the name ends in `.gz`. The scope is then the inner extension's.
    pub gzip: bool,
}

/// A file name split at the extension its [`TypeTag`] names, for a label that
/// reads the stem and then the extension in the tag's color.
pub struct TaggedName {
    pub stem: String,
    /// The rest of the name after the stem, its dots included: `.rs`, or
    /// `.md.gz` for a gzip name.
    pub suffix: String,
    pub tag: TypeTag,
}

/// The [`TypeTag`] of the file at `path`, or `None` for a file whose extension
/// takes no color of its own.
///
/// A gzip name takes the tag of the extension inside its `.gz`, and one whose
/// inner extension takes no tag answers `None`.
pub fn type_tag(path: &Path) -> Option<TypeTag> {
    let gzip = buffer_lifecycle::is_gzip_name(path);
    let named = match gzip {
        true => Path::new(path.file_stem()?),
        false => path,
    };
    let tag_scope = match named.extension()?.to_str()? {
        "rs" => scope::UI_TAG_RUST,
        "md" => scope::UI_TAG_MARKDOWN,
        "toml" | "stcfg" | "cfg" => scope::UI_TAG_CONFIG,
        "c" | "h" => scope::UI_TAG_C,
        ext => match DataFormat::of_extension(ext)? {
            DataFormat::Ndjson => scope::UI_TAG_DATA_NDJSON,
            format => data_tag(format),
        },
    };
    Some(TypeTag {
        scope: tag_scope,
        gzip,
    })
}

/// The theme scope that colors the extension of a file of data format
/// `format`, and the format's word in a status row.
///
/// An NDJSON file's extension takes [`scope::UI_TAG_DATA_NDJSON`] in its
/// place, which sets the file's name apart from a JSON file's. The word tells
/// the two apart by what it reads, so it keeps the color of the JSON family.
pub fn data_tag(format: DataFormat) -> &'static str {
    match format {
        DataFormat::Csv
        | DataFormat::Tsv
        | DataFormat::Json
        | DataFormat::Json5
        | DataFormat::Ndjson => scope::UI_TAG_DATA,
        DataFormat::Ron | DataFormat::Yaml => scope::UI_TAG_DATA_CONFIG,
        DataFormat::Jsonc => scope::UI_TAG_DATA_JSONC,
    }
}

/// The name of the file at `path` split at the extension its [`TypeTag`]
/// names, or `None` for a file whose extension takes no tag.
///
/// A gzip name splits before both of its extensions, so `CHANGELOG.md.gz`
/// splits as `CHANGELOG` and `.md.gz`.
pub fn tagged_name(path: &Path) -> Option<TaggedName> {
    let tag = type_tag(path)?;
    let name = path.file_name()?.to_str()?;
    let stem = match tag.gzip {
        true => Path::new(path.file_stem()?).file_stem()?,
        false => path.file_stem()?,
    }
    .to_str()?;
    Some(TaggedName {
        stem: stem.to_string(),
        suffix: name[stem.len()..].to_string(),
        tag,
    })
}

#[cfg(test)]
mod tests {
    use super::{TypeTag, type_tag};
    use crate::theme::scope;
    use std::path::Path;

    /// CSV, TSV, JSON, and JSON5 take the data tag, RON and YAML its config
    /// tag, and JSON with comments and NDJSON one each of their own. A gzip
    /// name takes the tag of the extension inside its `.gz`.
    #[test]
    fn data_extensions_take_the_data_tags() {
        let tag = |scope, gzip| Some(TypeTag { scope, gzip });
        let cases = [
            ("sales.csv", tag(scope::UI_TAG_DATA, false)),
            ("sales.tsv", tag(scope::UI_TAG_DATA, false)),
            ("orders.json", tag(scope::UI_TAG_DATA, false)),
            ("orders.json5", tag(scope::UI_TAG_DATA, false)),
            ("events.ndjson", tag(scope::UI_TAG_DATA_NDJSON, false)),
            ("events.jsonl", tag(scope::UI_TAG_DATA_NDJSON, false)),
            ("app.ron", tag(scope::UI_TAG_DATA_CONFIG, false)),
            ("ci.yaml", tag(scope::UI_TAG_DATA_CONFIG, false)),
            ("ci.yml", tag(scope::UI_TAG_DATA_CONFIG, false)),
            ("settings.jsonc", tag(scope::UI_TAG_DATA_JSONC, false)),
            ("sales.csv.gz", tag(scope::UI_TAG_DATA, true)),
            ("events.ndjson.gz", tag(scope::UI_TAG_DATA_NDJSON, true)),
        ];

        assert_eq!(
            cases.map(|(name, _)| (name, type_tag(Path::new(name)))),
            cases
        );
    }
}
