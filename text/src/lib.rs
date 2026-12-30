mod anchor;
pub mod auto_pairs;
mod buffer_id;
mod comment;
mod date_time;
mod fragment;
mod indent;
mod line_ending;
mod locator;
mod movement;
mod offset_utf16;
pub mod patch;
mod point;
mod rope;
mod selection;
mod sum_tree;
pub mod tree_map;
mod undo_map;

pub use anchor::{Anchor, AnchorRangeExt};
pub use buffer_id::BufferId;
pub use comment::{is_block_commented, toggle_block_comment, trimmed_range};
pub use date_time::date_time_increment;
pub use fragment::{
    Fragment, FragmentSummary, FragmentTextSummary, InsertionFragment, InsertionFragmentKey,
};
pub use indent::{IndentStyle, detect_indent_style};
pub use line_ending::LineEnding;
pub use locator::Locator;
pub use movement::{
    CharCategory, categorize_char, char_is_mark, char_is_word, integer_increment,
    next_long_word_end_range, next_long_word_start_range, next_word_end, next_word_end_range,
    next_word_start_range, prev_long_word_end_range, prev_long_word_start_range,
    prev_word_end_range, prev_word_start, prev_word_start_range,
};
pub use offset_utf16::OffsetUtf16;
pub use point::{Point, PointUtf16};
pub use rope::{
    BytesInRange, CharsAt, ChunksInLine, ChunksInRange, Cursor as RopeCursor, FindIter, Lines,
    MeasuredChunk, MeasuredChunksInRange, ReversedCharsAt, Rope, TextSummary, display_width,
};
pub use selection::{
    Selection, SelectionGoal, cursor_offset, cursor_offsets, map_offset_through_inserts,
    next_char_boundaries_batch, next_char_boundary, prev_char_boundary,
};
pub use sum_tree::{
    Bias, ContextLessSummary, Cursor, Dimension, Dimensions, Edit, FilterCursor, Item, Iter,
    KeyedItem, NoSummary, SeekTarget, SumTree, Summary,
};
pub use tree_map::{MapEntry, MapKey, MapKeyRef, MapSeekTarget, TreeMap, TreeSet};
pub use undo_map::{UndoMap, UndoOperation};
