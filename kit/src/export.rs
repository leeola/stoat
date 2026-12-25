//! Writes the rows a query's `into` sends to a file, as the text of the file's
//! format, which the caller previews and then writes through its host.

/// The format of a file an `into` writes, which the file's extension gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileFormat {
    Json,
    Ndjson,
    Csv,
}

impl FileFormat {
    /// The format that the extension of `path` gives in either letter case, or
    /// `None` for any other path.
    pub fn of(path: &str) -> Option<FileFormat> {
        let (_, extension) = path.rsplit_once('.')?;
        [
            ("json", FileFormat::Json),
            ("ndjson", FileFormat::Ndjson),
            ("csv", FileFormat::Csv),
        ]
        .into_iter()
        .find_map(|(name, format)| extension.eq_ignore_ascii_case(name).then_some(format))
    }
}

#[cfg(test)]
mod tests {
    use super::FileFormat;

    /// A name that only spells a format has no extension, and a folder's
    /// extension is not its file's.
    #[test]
    fn a_format_comes_from_the_extension() {
        assert_eq!(
            [
                "a.json",
                "logs/b.NDJSON",
                "c.csv",
                "2026.10.json",
                "d.tsv",
                "csv",
                "dir.csv/f",
            ]
            .map(FileFormat::of),
            [
                Some(FileFormat::Json),
                Some(FileFormat::Ndjson),
                Some(FileFormat::Csv),
                Some(FileFormat::Json),
                None,
                None,
                None,
            ],
        );
    }
}
