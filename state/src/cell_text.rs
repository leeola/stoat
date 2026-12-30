use ratatui::{buffer::Buffer, style::Style};
use std::ops::Range;
use stoat_kit::shape;

/// Write `ch` into the cell at `x`, `y`, a control char as its
/// [`shape::picture`], or nothing when the cell is off the buffer.
pub fn write_cell(buf: &mut Buffer, x: u16, y: u16, ch: char, style: Style) {
    if x < buf.area.x + buf.area.width && y < buf.area.y + buf.area.height {
        buf[(x, y)].set_char(shape::picture(ch)).set_style(style);
    }
}

/// Write `s` from `x` on row `y` up to the buffer's right edge, each char in
/// the cells it takes, as [`write_cells`] writes a text.
///
/// Text that goes on behind `s` starts [`text_width`] cells after `x`.
pub fn write_str(buf: &mut Buffer, x: u16, y: u16, s: &str, style: Style) {
    let end = buf.area.right();
    write_cells(s, x..end, y, style, buf);
}

/// [`write_str`] that also stops before `end_x`.
pub fn write_str_clipped(buf: &mut Buffer, x: u16, y: u16, s: &str, style: Style, end_x: u16) {
    let end = end_x.min(buf.area.right());
    write_cells(s, x..end, y, style, buf);
}

/// Write `text` into the cells `xs` of row `y` in `style`, each char in the
/// cells it takes.
///
/// A wide char's second cell holds a blank in `style`, so nothing drawn there
/// before shows beside the char. A char whose cells would cross the end of
/// `xs` ends the text. A mark takes no cell and joins the cell of the char
/// before it, so it draws nowhere when the text starts with it. A control char
/// draws as its picture in a cell of its own, as [`write_cell`] writes it.
pub fn write_cells(text: &str, xs: Range<u16>, y: u16, style: Style, buf: &mut Buffer) {
    let mut x = xs.start;
    let mut last = None;
    for ch in text.chars() {
        let width = u16::try_from(char_width(ch)).unwrap_or(u16::MAX);
        if width == 0 {
            if let Some(base) = last {
                join_mark(buf, base, y, ch);
            }
            continue;
        }

        let Some(next) = x.checked_add(width).filter(|&next| next <= xs.end) else {
            return;
        };
        write_glyph(buf, x, y, ch, width, style);
        last = Some(x);
        x = next;
    }
}

/// Write `ch` in `style` over the `width` cells it takes from `x` on.
///
/// The first cell holds the char and the rest hold a blank, so nothing drawn
/// there before shows beside a wide glyph. A cell off the buffer is left out,
/// as [`write_cell`] leaves it out.
pub fn write_glyph(buf: &mut Buffer, x: u16, y: u16, ch: char, width: u16, style: Style) {
    write_cell(buf, x, y, ch, style);
    for blank in x + 1..x + width {
        write_cell(buf, blank, y, ' ', style);
    }
}

/// Draw the zero-width `mark` on the glyph whose first cell is `base`, or
/// nowhere when that cell is off the buffer.
///
/// A cell holds a whole cluster, so the mark joins the glyph's symbol and takes
/// no cell of its own.
pub fn join_mark(buf: &mut Buffer, base: u16, y: u16, mark: char) {
    let Some(cell) = buf.cell_mut((base, y)) else {
        return;
    };
    let mut symbol = String::from(cell.symbol());
    symbol.push(mark);
    cell.set_symbol(&symbol);
}

/// Cells `text` draws in, which is not its character count in every script.
///
/// A box sized by characters is half as wide as the text it holds wherever the
/// glyphs take two cells, so the border cuts the line. Wrapping and sizing both
/// measure this way, since a box the right width still overruns where the wrap
/// filled its lines by counting.
pub fn text_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// Cells `ch` draws in, counting a zero-width glyph as none.
///
/// A control char counts the one cell of the [`shape::picture`] the writers
/// here draw it as, so a measure of the text agrees with where it lands.
pub fn char_width(ch: char) -> usize {
    unicode_width::UnicodeWidthChar::width(shape::picture(ch)).unwrap_or(0)
}

/// Wrap a line of styled spans to `width` columns, keeping each piece's style.
///
/// [`wrap_text`] cannot take this. A break has to fall between words *across*
/// span boundaries, and a word split by a span change ("`Foo`bar") is still one
/// word, so wrapping each span alone breaks in the wrong places and loses the
/// styles besides.
///
/// A single word wider than `width` is broken across lines at the width. A
/// break mid-identifier reads poorly, but the box this wraps for paints a
/// border, and the border cuts the overrun. So the alternative is not a token
/// that runs past the edge. It is one that ends there, with no mark to say the
/// rest went.
///
/// An empty input line yields one empty output line, so a blank line between
/// paragraphs survives the wrap.
pub fn wrap_styled(line: &[(String, Style)], width: usize) -> Vec<Vec<(String, Style)>> {
    if width == 0 {
        return Vec::new();
    }
    if line.iter().all(|(text, _)| text.is_empty()) {
        return vec![Vec::new()];
    }

    let mut lines = Vec::new();
    let mut current: Vec<(String, Style)> = Vec::new();
    let mut current_w = 0usize;

    for word in styled_words(line) {
        let word_w: usize = word.iter().map(|(text, _)| text_width(text)).sum();

        if word_w > width {
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            let mut pieces = split_word(word, width);
            // The tail is short of the width unless the word divided evenly, so
            // it stays open for the words after it rather than taking a line to
            // itself.
            current = pieces.pop().unwrap_or_default();
            current_w = current.iter().map(|(text, _)| text_width(text)).sum();
            lines.extend(pieces);
            continue;
        }

        let needs_space = current_w > 0;
        let add_w = word_w + usize::from(needs_space);

        if current_w > 0 && current_w + add_w > width {
            lines.push(std::mem::take(&mut current));
            current_w = 0;
        }

        if current_w > 0 {
            // The space joins the preceding piece, so a run of same-styled
            // words stays one span rather than one per word.
            if let Some((text, _)) = current.last_mut() {
                text.push(' ');
            }
            current_w += 1;
        }
        for (text, style) in word {
            match current.last_mut() {
                Some((last, last_style)) if *last_style == style => last.push_str(&text),
                _ => current.push((text, style)),
            }
        }
        current_w += word_w;
    }

    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Break one word into runs of at most `width` columns, keeping each run's
/// style.
///
/// For a word no line has room for, so the break falls at the width rather
/// than between words. Every run but the last is exactly `width` wide, which
/// is what lets the caller carry the last one on rather than closing the line
/// after it. `width` is at least one, which [`wrap_styled`] has already
/// checked.
fn split_word(word: Vec<(String, Style)>, width: usize) -> Vec<Vec<(String, Style)>> {
    let mut lines: Vec<Vec<(String, Style)>> = Vec::new();
    let mut current: Vec<(String, Style)> = Vec::new();
    let mut current_w = 0usize;

    for (text, style) in word {
        let mut rest = text.as_str();
        while !rest.is_empty() {
            // Characters until the room is filled, not a count of them, so a
            // run of two-cell glyphs stops at half as many.
            let mut taken = 0usize;
            let mut cut = rest.len();
            for (at, ch) in rest.char_indices() {
                if taken + char_width(ch) > width - current_w {
                    cut = at;
                    break;
                }
                taken += char_width(ch);
            }
            // A glyph wider than the whole line has to go somewhere, so it
            // takes a line of its own rather than stalling the walk.
            if cut == 0 {
                cut = rest.char_indices().nth(1).map_or(rest.len(), |(at, _)| at);
                taken = width - current_w;
            }
            let (head, tail) = rest.split_at(cut);

            match current.last_mut() {
                Some((last, last_style)) if *last_style == style => last.push_str(head),
                _ => current.push((head.to_owned(), style)),
            }
            current_w += taken;
            rest = tail;

            if current_w >= width {
                lines.push(std::mem::take(&mut current));
                current_w = 0;
            }
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Split styled spans into words, each word carrying the styled pieces it is
/// made of.
///
/// A word that crosses a span boundary comes back as several pieces, which is
/// what keeps "`Foo`bar" one word with its code half still styled.
fn styled_words(line: &[(String, Style)]) -> Vec<Vec<(String, Style)>> {
    let mut words: Vec<Vec<(String, Style)>> = Vec::new();
    // Whether the previous span ended mid-word, so the next span's first piece
    // joins it rather than starting a word of its own.
    let mut open = false;

    for (text, style) in line {
        let mut pieces = text.split_whitespace();
        let leading_space = text.starts_with(char::is_whitespace);

        if let Some(first) = pieces.next() {
            match (open && !leading_space, words.last_mut()) {
                (true, Some(word)) => word.push((first.to_owned(), *style)),
                _ => words.push(vec![(first.to_owned(), *style)]),
            }
        }
        for piece in pieces {
            words.push(vec![(piece.to_owned(), *style)]);
        }

        open = !text.is_empty() && !text.ends_with(char::is_whitespace);
    }

    words
}

pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let trimmed_start = text.trim_start();
    if trimmed_start.is_empty() {
        return Vec::new();
    }
    let indent_byte_len = text.len() - trimmed_start.len();
    let indent = text[..indent_byte_len].to_string();
    let indent_w = text_width(&indent);
    if indent_w >= width {
        return vec![text.to_string()];
    }

    let mut lines = Vec::new();
    let mut current = indent.clone();
    let mut current_w = indent_w;
    for word in trimmed_start.split_whitespace() {
        let needs_space = current_w > indent_w;
        let word_w = text_width(word);
        let add_w = word_w + usize::from(needs_space);
        if current_w + add_w <= width {
            if needs_space {
                current.push(' ');
            }
            current.push_str(word);
            current_w += add_w;
        } else {
            lines.push(std::mem::take(&mut current));
            current = indent.clone();
            current.push_str(word);
            current_w = indent_w + word_w;
        }
    }
    if current_w > indent_w {
        lines.push(current);
    }
    lines
}

/// The char range of each row that `chars` wraps onto in rows of `room`
/// cells, one row at least, as CSS `white-space: pre-wrap` with
/// `overflow-wrap: anywhere` wraps a line of text.
///
/// With `caret_cell`, one more cell follows the last char, the cell of a caret
/// past the text's end. A break stands after each space and before the caret
/// cell. When the chars left fit in `room`, they are the last row. Otherwise a
/// row takes the chars up to the last break that fits in `room`, or all that
/// fit when no break stands among them, and at least one. A space takes its
/// cell as any char does, and none hangs past its row. A `room` of 0 counts
/// as 1.
///
/// The ranges keep every char, its spaces among them, so a caller places each
/// char and the caret in its row, which [`wrap_text`] and [`wrap_styled`]
/// lose when they drop the spaces at a break.
pub fn pre_wrap_rows(chars: &[char], room: usize, caret_cell: bool) -> Vec<Range<usize>> {
    let room = room.max(1);
    let total = chars.len() + usize::from(caret_cell);
    let breaks_at = |end: usize| {
        (end > 0 && end <= chars.len() && chars[end - 1] == ' ')
            || (caret_cell && end == chars.len())
    };
    let first_past_room = |start: usize| {
        let mut used = 0;
        (start..total).find(|&at| {
            used += chars.get(at).map_or(1, |&ch| char_width(ch));
            used > room && at > start
        })
    };

    let mut rows = Vec::new();
    let mut start = 0;
    while let Some(full) = first_past_room(start) {
        let end = (start + 1..=full)
            .rev()
            .find(|&end| breaks_at(end))
            .unwrap_or(full);
        rows.push(start..end);
        start = end;
    }
    rows.push(start..total);
    rows
}

/// Borrow the first `chars` characters of `line`.
///
/// Counts characters, not display columns, so a wide glyph still counts once.
/// See [`clip_to_cols`] to cut a text to the room it draws in.
pub fn clip_to_chars(line: &str, chars: usize) -> &str {
    match line.char_indices().nth(chars) {
        Some((end, _)) => &line[..end],
        None => line,
    }
}

/// Borrow the start of `text` that fits in `max_cols` cells, each char taking
/// the cells [`char_width`] counts.
pub fn clip_to_cols(text: &str, max_cols: usize) -> &str {
    if max_cols == 0 {
        return "";
    }
    let mut used = 0;
    let end = text.char_indices().find_map(|(at, ch)| {
        used += char_width(ch);
        (used > max_cols).then_some(at)
    });
    &text[..end.unwrap_or(text.len())]
}

/// Borrow the end of `text` that fits in `max_cols` cells, each char taking
/// the cells [`char_width`] counts.
///
/// A mark whose char is cut goes with it, so the end never starts with a mark
/// that would join whatever stands before it.
pub fn clip_to_last_cols(text: &str, max_cols: usize) -> &str {
    let mut used = 0;
    let start = text
        .char_indices()
        .rev()
        .take_while(|&(_, ch)| {
            used += char_width(ch);
            used <= max_cols
        })
        .last()
        .map_or(text.len(), |(at, _)| at);
    text[start..].trim_start_matches(|ch| char_width(ch) == 0)
}

/// [`clip_to_cols`] as a string of its own.
pub fn truncate_to_cols(text: &str, max_cols: usize) -> String {
    clip_to_cols(text, max_cols).to_owned()
}

/// `count` with its thousands grouped by `,`, as the boards write `1,284`.
pub fn grouped(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        char_width, clip_to_chars, clip_to_cols, clip_to_last_cols, pre_wrap_rows, text_width,
        truncate_to_cols, wrap_styled, write_cell, write_cells, write_str, write_str_clipped,
    };
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::Style,
    };
    use stoatty_protocol::command::text_run;

    /// The rows that `text` wraps onto at `room`, with a caret cell past its end
    /// where `caret` holds, each as its first cell and the cell past its last.
    ///
    /// Tuples in place of ranges keep a one-row answer clear of clippy's
    /// `single_range_in_vec_init`.
    fn rows(text: &str, room: usize, caret: bool) -> Vec<(usize, usize)> {
        pre_wrap_rows(&text.chars().collect::<Vec<_>>(), room, caret)
            .into_iter()
            .map(|row| (row.start, row.end))
            .collect()
    }

    /// A row breaks after the last space that fits, and the space stays in its
    /// row.
    #[test]
    fn a_row_breaks_after_the_last_space_that_fits() {
        assert_eq!(rows("aaaa bbbb cc", 6, false), [(0, 5), (5, 10), (10, 12)]);
    }

    /// A word longer than a row breaks at the row's last cell.
    #[test]
    fn a_word_longer_than_a_row_breaks_at_the_last_cell() {
        assert_eq!(rows(&"x".repeat(10), 4, false), [(0, 4), (4, 8), (8, 10)]);
    }

    /// A wide glyph that would cross the end of a row starts the next one, and
    /// a mark stays with its char. A row takes one char at least, however wide.
    #[test]
    fn a_row_takes_the_chars_whose_cells_fit() {
        assert_eq!(
            [
                rows("\u{65e5}\u{672c}\u{8a9e}", 5, false),
                rows("\u{65e5}\u{672c} \u{8a9e}", 6, false),
                rows("abe\u{301}cd", 3, false),
                rows("\u{65e5}\u{672c}", 4, true),
                rows("\u{65e5}\u{672c}", 1, false),
            ],
            [
                vec![(0, 2), (2, 3)],
                vec![(0, 3), (3, 4)],
                vec![(0, 4), (4, 6)],
                vec![(0, 2), (2, 3)],
                vec![(0, 1), (1, 2)],
            ],
        );
    }

    /// A caret past the end is a word of its own, so a line that fills its row
    /// leaves the caret alone on the next row.
    #[test]
    fn a_caret_cell_is_a_word_of_its_own() {
        assert_eq!(
            [rows("aa bb", 5, true), rows("aaaa", 4, true)],
            [vec![(0, 5), (5, 6)], vec![(0, 4), (4, 5)]],
        );
    }

    /// An empty input takes one row, the caret cell's when it has one.
    #[test]
    fn an_empty_input_takes_one_row() {
        assert_eq!(
            [rows("", 4, false), rows("", 4, true)],
            [vec![(0, 0)], vec![(0, 1)]]
        );
    }

    /// A room of 0 counts as 1, so each cell takes a row of its own.
    #[test]
    fn a_room_of_zero_counts_as_one() {
        assert_eq!(rows("ab", 0, true), [(0, 1), (1, 2), (2, 3)]);
    }

    /// Stoatty steps a text run by the protocol's count of cells, and a caller
    /// lays the run out by the count here.
    #[test]
    fn a_char_takes_the_cells_that_a_text_run_steps_by() {
        let differs = ('\0'..=char::MAX).find(|&ch| char_width(ch) != text_run::char_cells(ch));
        assert_eq!(differs, None);
    }

    /// The clip is a byte slice of its input, so a width landing inside a
    /// multi-byte character has to cut on the character boundary rather than
    /// the byte the count arrives at. Getting that wrong panics rather than
    /// merely painting the wrong text.
    #[test]
    fn a_clip_cuts_on_a_character_boundary() {
        assert_eq!(clip_to_chars("héllo", 3), "hél", "counts characters");
        assert_eq!(clip_to_chars("héllo", 0), "", "an empty clip is empty");
        assert_eq!(clip_to_chars("hé", 9), "hé", "a short line is whole");
        assert_eq!(clip_to_chars("hé", 2), "hé", "and so is an exact fit");
    }

    /// The narration arrives as styled spans, so a break has to fall between
    /// words across a span boundary rather than inside one span at a time.
    #[test]
    fn a_wrap_breaks_between_words_across_a_span_boundary() {
        let code = Style::default().fg(ratatui::style::Color::Red);
        let line = vec![
            ("the quick ".to_owned(), Style::default()),
            ("brown".to_owned(), code),
            (" fox jumps".to_owned(), Style::default()),
        ];

        let wrapped = wrap_styled(&line, 15);
        let texts: Vec<String> = wrapped
            .iter()
            .map(|line| line.iter().map(|(text, _)| text.as_str()).collect())
            .collect();

        assert_eq!(texts, ["the quick brown", "fox jumps"]);
        assert!(
            wrapped[0]
                .iter()
                .any(|(text, style)| text == "brown" && *style == code),
            "and the code span keeps its style, got {wrapped:?}",
        );
    }

    /// A word split by a span change is still one word. Wrapping each span on
    /// its own would break it in the middle and read as two.
    #[test]
    fn a_word_crossing_a_span_boundary_stays_whole() {
        let code = Style::default().fg(ratatui::style::Color::Red);
        let line = vec![
            ("aaa ".to_owned(), Style::default()),
            ("Foo".to_owned(), code),
            ("bar baz".to_owned(), Style::default()),
        ];

        let wrapped = wrap_styled(&line, 8);
        let texts: Vec<String> = wrapped
            .iter()
            .map(|line| line.iter().map(|(text, _)| text.as_str()).collect())
            .collect();

        assert_eq!(texts, ["aaa", "Foobar", "baz"], "Foobar never split");
    }

    /// A token no line has room for is broken at the width. Left whole it runs
    /// past the border of the box it is wrapped for, and the border cuts it,
    /// so the reader loses the end with no mark to say so.
    #[test]
    fn a_word_wider_than_the_width_breaks_across_lines() {
        let line = vec![
            ("see ".to_owned(), Style::default()),
            ("a_very_long_identifier_name".to_owned(), Style::default()),
            (" here".to_owned(), Style::default()),
        ];

        let texts: Vec<String> = wrap_styled(&line, 10)
            .iter()
            .map(|line| line.iter().map(|(text, _)| text.as_str()).collect())
            .collect();

        assert_eq!(
            texts,
            ["see", "a_very_lon", "g_identifi", "er_name", "here"],
            "every character survives the break",
        );
    }

    /// The break keeps the styles the word was made of, so a code span broken
    /// across two lines is still code on both.
    #[test]
    fn a_broken_word_keeps_the_styles_it_crossed() {
        let code = Style::default().fg(ratatui::style::Color::Red);
        let line = vec![
            ("Foo".to_owned(), code),
            ("barbaz".to_owned(), Style::default()),
        ];

        let wrapped = wrap_styled(&line, 4);

        assert_eq!(
            wrapped,
            vec![
                vec![("Foo".to_owned(), code), ("b".to_owned(), Style::default()),],
                vec![("arba".to_owned(), Style::default())],
                vec![("z".to_owned(), Style::default())],
            ],
            "the break falls at the width, wherever the styles change",
        );
    }

    /// A wrap that counts characters fills a line with twice the cells it was
    /// given wherever the glyphs take two, and the border of the box it wrapped
    /// for then cuts every line in half.
    #[test]
    fn a_wrap_fills_a_line_by_cells_not_characters() {
        let plain = Style::default();
        // Six characters, twelve cells.
        let line = vec![("ある日本語の文".to_owned(), plain)];

        let texts: Vec<String> = wrap_styled(&line, 8)
            .iter()
            .map(|line| line.iter().map(|(text, _)| text.as_str()).collect())
            .collect();

        assert_eq!(
            texts,
            ["ある日本", "語の文"],
            "four two-cell glyphs fill eight columns",
        );
        assert_eq!(text_width("ある日本"), 8, "and that line draws eight wide");
    }

    /// A blank line between paragraphs is what separates them, so it survives
    /// the wrap rather than collapsing.
    #[test]
    fn a_blank_line_survives_the_wrap() {
        assert_eq!(wrap_styled(&[], 20), vec![Vec::new()]);
        assert_eq!(
            wrap_styled(&[(String::new(), Style::default())], 20),
            vec![Vec::new()],
        );
    }

    /// The symbol of each cell of a row `width` cells wide after `write`, every
    /// cell a `.` until it is written.
    fn row(width: u16, write: impl Fn(&mut Buffer)) -> Vec<String> {
        let mut buf = Buffer::filled(Rect::new(0, 0, width, 1), Cell::new("."));
        write(&mut buf);
        buf.content
            .iter()
            .map(|cell| cell.symbol().to_string())
            .collect()
    }

    /// `text` as [`write_cells`] writes it into a row `width` cells wide, open
    /// to it up to the cell `end`.
    fn written(text: &str, end: u16, width: u16) -> Vec<String> {
        row(width, |buf| {
            write_cells(text, 0..end, 0, Style::default(), buf)
        })
    }

    #[test]
    fn a_wide_char_takes_its_cell_and_blanks_the_next() {
        assert_eq!(
            written("\u{6771}\u{4eac}x", 5, 6),
            ["\u{6771}", " ", "\u{4eac}", " ", "x", "."],
        );
    }

    #[test]
    fn a_char_whose_cells_cross_the_end_ends_the_text() {
        assert_eq!(written("x\u{6771}y", 2, 3), ["x", ".", "."]);
    }

    #[test]
    fn a_mark_joins_the_cell_of_the_char_before_it() {
        assert_eq!(
            [written("e\u{301}x", 3, 3), written("\u{301}ex", 3, 3)],
            [["e\u{301}", "x", "."], ["e", "x", "."]],
        );
    }

    #[test]
    fn text_past_the_buffer_is_left_out() {
        assert_eq!(written("xye\u{301}\u{6771}", 9, 2), ["x", "y"]);
    }

    /// [`write_str`] ends at the buffer's edge, and [`write_str_clipped`] at
    /// the cell it is given or at that edge.
    #[test]
    fn a_text_ends_before_a_wide_glyph_that_crosses_its_end() {
        let text = "a\u{6771}e\u{301}\u{4eac}";
        let style = Style::default();
        let whole = |width| row(width, |buf| write_str(buf, 0, 0, text, style));
        let clipped = |end| row(5, |buf| write_str_clipped(buf, 0, 0, text, style, end));

        assert_eq!(
            [whole(6), whole(5), clipped(9), clipped(2)],
            [
                vec!["a", "\u{6771}", " ", "e\u{301}", "\u{4eac}", " "],
                vec!["a", "\u{6771}", " ", "e\u{301}", "."],
                vec!["a", "\u{6771}", " ", "e\u{301}", "."],
                vec!["a", ".", ".", ".", "."],
            ],
        );
    }

    /// A cut from either end keeps no part of a wide glyph that crosses it, and
    /// a mark stays or goes with its char.
    #[test]
    fn a_cut_by_cells_keeps_whole_glyphs() {
        let text = "a\u{6771}e\u{301}\u{4eac}";
        let cells = [0, 1, 2, 3, 4, 5, 6];
        let (head, tail) = ("a\u{6771}e\u{301}", "e\u{301}\u{4eac}");

        assert_eq!(
            cells.map(|cols| clip_to_cols(text, cols)),
            ["", "a", "a", "a\u{6771}", head, head, text]
        );
        assert_eq!(
            cells.map(|cols| clip_to_last_cols(text, cols)),
            ["", "", "\u{4eac}", tail, tail, &text[1..], text]
        );
    }

    /// Each writer draws a control char as its picture in a cell of its own,
    /// and the measures count that cell.
    #[test]
    fn a_control_char_takes_the_cell_of_its_picture() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
        write_str(&mut buf, 0, 0, "a\u{1b}", Style::default());
        write_str_clipped(&mut buf, 2, 0, "\tb", Style::default(), 6);
        write_cell(&mut buf, 4, 0, '\u{7f}', Style::default());
        let row: String = buf.content.iter().map(Cell::symbol).collect();

        assert_eq!(
            (
                row,
                text_width("a\u{1b}\u{85}"),
                truncate_to_cols("a\u{1b}bc", 2)
            ),
            (
                "a\u{241b}\u{2409}b\u{2421} ".to_string(),
                3,
                "a\u{1b}".to_string()
            ),
        );
    }
}
