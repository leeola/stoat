//! Reads an NDJSON text a chunk of records at a time.
//!
//! The tree of a whole file takes many times the memory of its text. A query reads the
//! records of a file one after another, so it can read a large file as a sequence of
//! small documents and drop each one before the next.
//!
//! A node of a chunk answers where it stands in the whole file. A caller that reads the
//! file whole later finds there, by its id, each node that it kept from a chunk.

use crate::doc::{
    ChunkStart, Doc, DocBuilder, check_size,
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
/// whole. An NDJSON text splits by its lines, up to [`CHUNK_RECORDS`] records to a
/// chunk. A text of another dialect is one chunk, the document that [`json::read`]
/// answers.
///
/// A node of a chunk answers the id, the span, the line, the position, and the path
/// that it has in the document of the whole text. A chunk's root holds the records of
/// the chunk alone. A chunk of NDJSON has no tokens, so its nodes find no comments and
/// no colons.
///
/// Every text gives at least one chunk, even one with no record. Where the lines after
/// the last full chunk hold no record, they give a chunk only when one of them holds a
/// problem that [`Doc::guessed`] answers, so a caller that refuses a guess finds each
/// one that the whole document holds.
pub fn chunks(name: &str, text: Arc<str>, dialect: Dialect) -> Chunks {
    Chunks {
        name: Arc::from(name),
        lines: line_starts(&text),
        at: json::after_bom(&text),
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
        if self.dialect != Dialect::Ndjson || check_size(&self.text).is_err() {
            self.done = true;
            return Some(json::read(&self.name, Arc::clone(&self.text), self.dialect));
        }

        let doc = self.lines();
        self.done = self.at >= self.text.len();
        self.start.nodes += offset(doc.node_count() - 1);
        self.start.records += offset(doc.record_count());

        let first = mem::take(&mut self.first);
        (first || doc.record_count() > 0 || doc.guessed().is_some()).then_some(doc)
    }
}

impl Chunks {
    /// Reads the lines of the next chunk, and steps past them.
    fn lines(&mut self) -> Arc<Doc> {
        let builder = DocBuilder::chunk(
            &self.name,
            Arc::clone(&self.text),
            Arc::clone(&self.lines),
            self.start,
        );
        let mut reader = Reader::with_builder(&self.text, self.dialect, builder);
        reader.builder.open_list(None, 0);

        let mut records = 0;
        while records < CHUNK_RECORDS && self.at < self.text.len() {
            let (next, record) = reader.line(self.at);
            self.at = next;
            records += usize::from(record);
        }

        reader.builder.close(self.text.len());
        reader.builder.finish()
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
            let whole = whole(&text, Dialect::Ndjson);
            let chunks = chunked(&text, Dialect::Ndjson);
            let nodes: Vec<_> = chunks.iter().flat_map(places).collect();
            let found = nodes.iter().all(|(id, span, ..)| {
                whole.get(*id).map(|node| node.span()).as_ref() == Some(span)
            });

            assert_eq!(
                (record_counts(&chunks), nodes, found),
                (records, places(&whole), true),
                "chunks should answer as the whole document",
            );
        }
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
    fn a_root_that_is_not_ndjson_is_one_chunk() {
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
        let text = numbered(128) + "/* open";
        let message = |doc: &Arc<Doc>| doc.guessed().map(|problem| problem.message.clone());
        let chunks = chunked(&text, Dialect::Ndjson);

        assert_eq!(
            (record_counts(&chunks), chunks.last().and_then(message)),
            (vec![128, 0], message(&whole(&text, Dialect::Ndjson))),
            "chunks should answer as the whole document",
        );
    }
}
