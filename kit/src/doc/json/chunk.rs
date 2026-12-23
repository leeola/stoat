//! Reads a JSON text a chunk of records at a time.
//!
//! The tree of a whole file takes many times the memory of its text. A query reads the
//! records of a file one after another, so it can read a large file as a sequence of
//! small documents and drop each one before the next.
//!
//! A node of a chunk answers where it stands in the whole file. A caller that reads the
//! file whole later finds there, by its id, each node that it kept from a chunk.

use crate::doc::{
    ChunkStart, Doc, DocBuilder, after_bom, check_size,
    json::{self, Dialect, Reader},
    line_starts, offset,
};
use std::{mem, sync::Arc};

/// The most records in each chunk of a text that splits.
pub const CHUNK_RECORDS: usize = 128;

/// The documents that [`chunks`] reads from a text.
pub struct Chunks {
    name: Arc<str>,
    text: Arc<str>,
    dialect: Dialect,
    lines: Arc<[u32]>,
    /// The offset of the `[` of a root array, once the first chunk has read past it.
    open: Option<usize>,
    /// The offset the next chunk reads from.
    at: usize,
    /// Where the next chunk starts in the whole document.
    start: ChunkStart,
    /// Whether the next chunk is the text's first.
    first: bool,
    /// Whether the text is read to its end.
    done: bool,
}

/// Reads `text`, the file `name`, a chunk of its records at a time, in text order.
///
/// A caller that drops each chunk before the next never holds the tree of a large file
/// whole. An NDJSON text splits by its lines and a root array by its elements, up to
/// [`CHUNK_RECORDS`] records to a chunk. A text with any other root is one chunk, the
/// document that [`json::read`] answers.
///
/// A node of a chunk answers the id, the span, the line, the position, and the path
/// that it has in the document of the whole text. A chunk of a text that splits has no
/// tokens, so its nodes find no comments and no colons.
///
/// A chunk's root holds the records of the chunk alone. The root of an array ends where
/// the next chunk starts, since the end of the array is not read yet.
///
/// Every text gives at least one chunk, even one with no record. Where no record follows
/// the last full chunk, the rest of the text gives a chunk only when it holds a problem
/// that [`Doc::guessed`] answers, so a caller that refuses a guess finds each one that
/// the whole document holds.
pub fn chunks(name: &str, text: Arc<str>, dialect: Dialect) -> Chunks {
    Chunks {
        name: Arc::from(name),
        lines: line_starts(&text),
        open: None,
        at: after_bom(&text),
        text,
        dialect,
        start: ChunkStart::default(),
        first: true,
        done: false,
    }
}

impl Iterator for Chunks {
    type Item = Arc<Doc>;

    fn next(&mut self) -> Option<Arc<Doc>> {
        if self.done {
            return None;
        }

        let doc = match self.dialect {
            _ if check_size(&self.text).is_err() => None,
            Dialect::Ndjson => Some(self.lines()),
            Dialect::Json | Dialect::Jsonc | Dialect::Json5 => self.elements(),
        };
        let Some(doc) = doc else {
            self.done = true;
            return Some(json::read(&self.name, Arc::clone(&self.text), self.dialect));
        };

        self.start.nodes += offset(doc.node_count() - 1);
        self.start.records += offset(doc.record_count());

        let first = mem::take(&mut self.first);
        (first || doc.record_count() > 0 || doc.guessed().is_some()).then_some(doc)
    }
}

impl Chunks {
    /// Reads the lines of the next chunk, and steps past them.
    fn lines(&mut self) -> Arc<Doc> {
        let mut reader = Reader::with_builder(&self.text, self.dialect, self.builder());
        reader.builder.open_list(None, 0);

        let mut records = 0;
        while records < CHUNK_RECORDS && self.at < self.text.len() {
            let (next, record) = reader.line(self.at);
            self.at = next;
            records += usize::from(record);
        }
        self.done = self.at >= self.text.len();

        reader.builder.close(self.text.len());
        reader.builder.finish()
    }

    /// Reads the elements of the next chunk of a root array, and steps past them, or
    /// answers `None` where the root is no array.
    fn elements(&mut self) -> Option<Arc<Doc>> {
        let mut reader = Reader::with_builder(&self.text, self.dialect, self.builder());
        reader.at = self.at;
        if self.open.is_none() {
            reader.blank();
            if reader.peek() != Some(b'[') {
                return None;
            }
            self.open = Some(reader.at);
            reader.at += 1;
        }

        let open = self.open?;
        let root = reader.builder.open_list(None, open);
        reader.builder.bracketed(root);
        reader.closers.push(b']');

        let mut end = None;
        while end.is_none() && reader.builder.records.len() < CHUNK_RECORDS {
            end = reader.element(1, true, open);
        }
        self.done = end.is_some();

        match end {
            Some(end) => {
                reader.closers.pop();
                reader.close(end);
                reader.rest();
            },
            None => reader.builder.close(reader.at),
        }
        self.at = reader.at;
        Some(reader.builder.finish())
    }

    /// The builder of the next chunk.
    fn builder(&self) -> DocBuilder {
        DocBuilder::chunk(
            &self.name,
            Arc::clone(&self.text),
            Arc::clone(&self.lines),
            self.start,
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::doc::{
        Doc, NodeId,
        json::{self, Dialect, chunk},
        tests::places,
    };
    use std::sync::Arc;

    fn chunked(text: &str, dialect: Dialect) -> Vec<Arc<Doc>> {
        chunk::chunks("t.json", Arc::from(text), dialect).collect()
    }

    fn whole(text: &str, dialect: Dialect) -> Arc<Doc> {
        json::read("t.json", Arc::from(text), dialect)
    }

    fn record_counts(chunks: &[Arc<Doc>]) -> Vec<usize> {
        chunks.iter().map(|chunk| chunk.record_count()).collect()
    }

    /// `count` lines of four nodes each.
    fn numbered(count: usize) -> String {
        (0..count)
            .map(|i| format!("{{\"n\": {i}, \"tags\": [{i}]}}\n"))
            .collect()
    }

    /// The lines of [`numbered`] as the elements of an array that no `]` closes.
    fn unclosed(count: usize) -> String {
        format!("[{}", numbered(count).trim_end().replace('\n', ",\n"))
    }

    /// Asserts that the chunks of `text` hold `records` each, and between them the nodes
    /// of the whole document.
    fn assert_answer_as_whole(text: &str, dialect: Dialect, records: Vec<usize>) {
        let whole = whole(text, dialect);
        let chunks = chunked(text, dialect);
        let nodes: Vec<_> = chunks.iter().flat_map(places).collect();
        let found = nodes
            .iter()
            .all(|(id, span, ..)| whole.get(*id).map(|node| node.span()).as_ref() == Some(span));

        assert_eq!(
            (record_counts(&chunks), nodes, found),
            (records, places(&whole), true),
            "chunks should answer as the whole document",
        );
    }

    /// Lines with no record after the last one give no chunk of their own, and a text
    /// of no record gives one.
    #[test]
    fn ndjson_chunks_answer_as_the_whole_document() {
        for (text, records) in [
            (numbered(300), vec![128, 128, 44]),
            (format!("\n{}\n// the end\n", numbered(128)), vec![128]),
            ("\u{feff}1\r\n\n2".to_string(), vec![2]),
            (String::new(), vec![0]),
        ] {
            assert_answer_as_whole(&text, Dialect::Ndjson, records);
        }
    }

    /// A `]` right after a full chunk gives no chunk of its own, and an empty array gives
    /// one. An element that misses its closer ends at the array's, and the depth of an
    /// element counts the array.
    #[test]
    fn array_chunks_answer_as_the_whole_document() {
        for (text, records) in [
            (unclosed(300) + "]", vec![128, 128, 44]),
            (unclosed(128) + "]\n", vec![128]),
            ("\u{feff}// mode\n[1, , {}]".to_string(), vec![2]),
            ("[{\"a\": 1]".to_string(), vec![1]),
            ("[".repeat(514) + &"]".repeat(514), vec![1]),
            ("[]".to_string(), vec![0]),
        ] {
            assert_answer_as_whole(&text, Dialect::Json, records);
        }
    }

    #[test]
    fn the_root_of_an_array_chunk_ends_with_its_records() {
        let text = format!("\n{}]", unclosed(129));
        let roots: Vec<_> = chunked(&text, Dialect::Json)
            .iter()
            .map(|chunk| chunk.root())
            .map(|root| (root.span(), root.open_bracket(), root.close_bracket()))
            .collect();

        let (next, end) = (unclosed(128).len() + "\n,\n".len(), text.len());
        assert_eq!(
            roots,
            [
                (1..next, Some(1..2), None),
                (1..end, Some(1..2), Some(end - 1..end)),
            ],
        );
    }

    #[test]
    fn a_comment_before_an_array_warns_in_the_first_chunk() {
        let text = format!("// mode\n{}]", unclosed(300));
        let problems: Vec<usize> = chunked(&text, Dialect::Json)
            .iter()
            .map(|chunk| chunk.problems().len())
            .collect();

        assert_eq!(problems, [1, 0, 0]);
    }

    /// Each chunk holds its root, four nodes a record, and no token. The id just before
    /// its first record's is that of a node of the chunk before.
    #[test]
    fn a_chunk_answers_the_ids_of_the_nodes_it_holds() {
        let text = numbered(300);
        let whole = whole(&text, Dialect::Ndjson);
        let held: Vec<(usize, bool, usize)> = chunked(&text, Dialect::Ndjson)
            .iter()
            .map(|chunk| {
                let spans: Vec<_> = (0..)
                    .map_while(|id| whole.get(NodeId(id)))
                    .filter_map(|node| Some((chunk.get(node.id())?.span(), node.span())))
                    .collect();
                let same = spans.iter().all(|(chunk, whole)| chunk == whole);
                (spans.len(), same, chunk.tokens_in(0..text.len()).len())
            })
            .collect();

        assert_eq!(held, [(513, true, 0), (513, true, 0), (177, true, 0)]);
    }

    #[test]
    fn a_root_that_is_no_array_is_one_chunk() {
        let text = r#"{"a": [1, 2]}"#;
        let chunks = chunked(text, Dialect::Json);

        assert_eq!(
            chunks.iter().map(places).collect::<Vec<_>>(),
            [places(&whole(text, Dialect::Json))],
            "chunks should answer as the whole document",
        );
    }

    #[test]
    fn a_guess_after_the_last_record_keeps_its_chunk() {
        for (text, dialect, records) in [
            (numbered(128) + "/* open", Dialect::Ndjson, vec![128, 0]),
            (unclosed(128), Dialect::Json, vec![128, 0]),
            (unclosed(128) + "] x", Dialect::Json, vec![128, 0]),
            ("[1, 2".to_string(), Dialect::Json, vec![2]),
        ] {
            let chunks = chunked(&text, dialect);
            let guess = chunks.last().and_then(|chunk| chunk.guessed());

            assert_eq!(
                (record_counts(&chunks), guess),
                (records, whole(&text, dialect).guessed()),
                "chunks should answer as the whole document",
            );
        }
    }
}
