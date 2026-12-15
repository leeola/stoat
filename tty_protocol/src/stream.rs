//! Cutting one PTY's output into the output of each window.
//!
//! Every window of a session draws from the one PTY its program writes to. A
//! `window_stream` frame hands the bytes after it to one window's own screen,
//! and [`StreamSplitter`] finds those frames in a stream that arrives in
//! arbitrary chunks.

use crate::command::{self, Command, WINDOW_STREAM_FRAME_LEN};

/// The 25 bytes every `window_stream` frame opens with, up to its argument.
const HEAD: &[u8] = b"\x1b_Gstoatty;window_stream;";

const ESC: u8 = 0x1b;

/// The window of every byte outside a span.
const PRIMARY: u32 = 0;

/// Cuts the output of one PTY into the output of each window.
///
/// One PTY carries the output of every window, and a `window_stream` frame says
/// the next `len` bytes belong to one window. The PTY hands its output over in
/// arbitrary chunks, so a frame or its span can straddle two reads. The
/// splitter turns the chunks into `(window, bytes)` segments, with window 0 for
/// every byte outside a span.
///
/// Only the exact 39-byte frame ending in `ESC \` opens a span. A frame ended
/// by BEL, or one longer than 39 bytes, is not a span and stays with the
/// primary, where the terminal ignores it. The fixed form is why the splitter
/// never scans for a terminator and never holds more than 38 bytes.
///
/// The bytes of a span are content, so a frame among them opens no span of its
/// own.
#[derive(Default)]
pub struct StreamSplitter {
    /// The tail of the last chunk when it is a proper prefix of a frame.
    held: Vec<u8>,
    /// The window of the open span and the bytes still owed to it.
    span: Option<(u32, u32)>,
}

impl StreamSplitter {
    /// Route the stream's next chunk to `route` as `(window, bytes)` segments.
    ///
    /// `route` sees the segments in stream order and never an empty slice. The
    /// primary bytes between two frames of one chunk reach it in one call, since
    /// an ESC that opens no frame does not cut them. A zero-length span routes
    /// nothing.
    ///
    /// A chunk that ends partway through a frame holds back at most
    /// `WINDOW_STREAM_FRAME_LEN - 1` bytes, and only while they are a proper
    /// prefix of a frame. Such a prefix is an unterminated APC, which draws
    /// nothing, so holding it back delays nothing on screen.
    pub fn split(&mut self, bytes: &[u8], route: &mut impl FnMut(u32, &[u8])) {
        let mut rest = bytes;
        loop {
            rest = self.drain_span(rest, route);
            if rest.is_empty() {
                return;
            }

            rest = if self.held.is_empty() {
                self.scan(rest, route)
            } else {
                self.extend_held(rest, route)
            };
        }
    }

    /// Route the head of `rest` that the open span is owed, and return the bytes
    /// after it.
    fn drain_span<'a>(&mut self, rest: &'a [u8], route: &mut impl FnMut(u32, &[u8])) -> &'a [u8] {
        let Some((window, left)) = self.span else {
            return rest;
        };

        let (owed, after) = rest.split_at(rest.len().min(left as usize));
        if !owed.is_empty() {
            route(window, owed);
        }
        let left = left - owed.len() as u32;
        self.span = (left > 0).then_some((window, left));
        after
    }

    /// Route the primary bytes at the head of `rest` up to its first frame, and
    /// return the bytes after that frame with its span open.
    ///
    /// A prefix of a frame that runs to the end of `rest` is held instead, which
    /// leaves nothing to return.
    fn scan<'a>(&mut self, rest: &'a [u8], route: &mut impl FnMut(u32, &[u8])) -> &'a [u8] {
        let mut from = 0;
        while let Some(found) = memchr::memchr(ESC, &rest[from..]) {
            let at = from + found;
            let candidate = &rest[at..rest.len().min(at + WINDOW_STREAM_FRAME_LEN)];

            if let Some(span) = frame_span(candidate) {
                if at > 0 {
                    route(PRIMARY, &rest[..at]);
                }
                self.span = Some(span);
                return &rest[at + WINDOW_STREAM_FRAME_LEN..];
            }
            if candidate.len() < WINDOW_STREAM_FRAME_LEN && viable(candidate) {
                if at > 0 {
                    route(PRIMARY, &rest[..at]);
                }
                self.held.extend_from_slice(candidate);
                return &[];
            }

            from = at + 1;
        }

        route(PRIMARY, rest);
        &[]
    }

    /// Feed the head of `rest` to the held prefix until it makes a whole frame
    /// or stops being a prefix of one, and return the bytes it did not take.
    ///
    /// Thirty-nine bytes in a frame's shape whose argument does not decode are a
    /// whole APC the terminal ignores, so they go to the primary.
    fn extend_held<'a>(
        &mut self,
        mut rest: &'a [u8],
        route: &mut impl FnMut(u32, &[u8]),
    ) -> &'a [u8] {
        while let Some((&byte, after)) = rest.split_first() {
            self.held.push(byte);
            rest = after;

            if !viable(&self.held) {
                self.release_held(route);
                return rest;
            }
            if self.held.len() == WINDOW_STREAM_FRAME_LEN {
                match frame_span(&self.held) {
                    Some(span) => self.span = Some(span),
                    None => route(PRIMARY, &self.held),
                }
                self.held.clear();
                return rest;
            }
        }
        rest
    }

    /// Route a held prefix that its last byte broke, up to the first ESC after
    /// its start that still opens a prefix of a frame.
    ///
    /// That ESC is the byte that broke the prefix, or the one at index 37 when
    /// `_` follows it in place of `\`. It stays held, so the frame it opens is
    /// still found.
    fn release_held(&mut self, route: &mut impl FnMut(u32, &[u8])) {
        let start = (1..self.held.len())
            .find(|&at| self.held[at] == ESC && viable(&self.held[at..]))
            .unwrap_or(self.held.len());
        route(PRIMARY, &self.held[..start]);
        self.held.drain(..start);
    }
}

/// Whether `prefix` could open a `window_stream` frame, up to the frame's whole
/// 39 bytes.
///
/// The argument is checked only for base64 characters. [`frame_span`] decodes
/// it once the frame is whole.
fn viable(prefix: &[u8]) -> bool {
    let terminator = WINDOW_STREAM_FRAME_LEN - 2;
    prefix.len() <= WINDOW_STREAM_FRAME_LEN
        && prefix.iter().enumerate().all(|(at, &byte)| {
            if at < HEAD.len() {
                byte == HEAD[at]
            } else if at < terminator {
                byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
            } else if at == terminator {
                byte == ESC
            } else {
                byte == b'\\'
            }
        })
}

/// The window and length of the span a whole `window_stream` frame opens, or
/// `None` for any other bytes.
///
/// [`command::decode`] reads the argument, so the splitter and the terminal
/// cannot disagree about what a frame says.
fn frame_span(frame: &[u8]) -> Option<(u32, u32)> {
    if frame.len() != WINDOW_STREAM_FRAME_LEN || !viable(frame) {
        return None;
    }

    match command::decode(frame)? {
        Command::WindowStream(stream) => Some((stream.window, stream.len)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::StreamSplitter;
    use crate::command::{
        WindowFocusCommand, WindowStreamCommand, encode_window_focus, encode_window_stream,
    };

    fn frame(window: u32, len: u32) -> Vec<u8> {
        encode_window_stream(&WindowStreamCommand { window, len })
    }

    fn segment(window: u32, bytes: &[u8]) -> (u32, Vec<u8>) {
        (window, bytes.to_vec())
    }

    /// Append what `splitter` routes for `chunk` to `segments`, joining a
    /// segment to the one before it when both belong to one window.
    fn feed(splitter: &mut StreamSplitter, chunk: &[u8], segments: &mut Vec<(u32, Vec<u8>)>) {
        splitter.split(chunk, &mut |window, bytes| match segments.last_mut() {
            Some((last, joined)) if *last == window => joined.extend_from_slice(bytes),
            _ => segments.push(segment(window, bytes)),
        });
    }

    /// What a fresh splitter routes for `chunks`, adjacent segments of one
    /// window joined.
    fn routed(chunks: &[&[u8]]) -> Vec<(u32, Vec<u8>)> {
        let mut splitter = StreamSplitter::default();
        let mut segments = Vec::new();
        for chunk in chunks {
            feed(&mut splitter, chunk, &mut segments);
        }
        segments
    }

    /// A stream of three frames, one of them a zero-length span, with an APC
    /// prefix inside a span, and the segments it routes.
    fn mixed_stream() -> (Vec<u8>, Vec<(u32, Vec<u8>)>) {
        let stream = [
            b"ab".as_slice(),
            &frame(3, 4),
            b"wxyz",
            b"cd",
            &frame(5, 0),
            &frame(7, 3),
            b"\x1b_x",
            b"e",
        ]
        .concat();
        let segments = vec![
            segment(0, b"ab"),
            segment(3, b"wxyz"),
            segment(0, b"cd"),
            segment(7, b"\x1b_x"),
            segment(0, b"e"),
        ];
        (stream, segments)
    }

    #[test]
    fn a_span_goes_to_its_window_and_the_rest_to_the_primary() {
        let stream = [b"ab".as_slice(), &frame(3, 4), b"wxyz", b"cd"].concat();

        assert_eq!(
            routed(&[&stream]),
            [segment(0, b"ab"), segment(3, b"wxyz"), segment(0, b"cd")],
        );
    }

    #[test]
    fn a_stream_cut_at_any_byte_routes_the_same_segments() {
        let (stream, expected) = mixed_stream();

        for at in 0..=stream.len() {
            assert_eq!(
                routed(&[&stream[..at], &stream[at..]]),
                expected,
                "cut at {at}"
            );
        }
    }

    #[test]
    fn a_stream_fed_a_byte_at_a_time_routes_the_same_segments() {
        let (stream, expected) = mixed_stream();
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();

        assert_eq!(routed(&bytes), expected);
    }

    #[test]
    fn a_span_longer_than_its_chunk_continues_in_the_next_call() {
        let first = [frame(2, 6).as_slice(), b"abc"].concat();

        assert_eq!(
            routed(&[&first, b"defg"]),
            [segment(2, b"abcdef"), segment(0, b"g")],
        );
    }

    #[test]
    fn two_spans_in_one_chunk_reach_their_own_windows() {
        let stream = [frame(1, 2).as_slice(), b"ab", &frame(2, 3), b"cde"].concat();

        assert_eq!(routed(&[&stream]), [segment(1, b"ab"), segment(2, b"cde")],);
    }

    #[test]
    fn a_zero_length_span_routes_nothing() {
        assert_eq!(routed(&[&frame(4, 0)]), Vec::new());
    }

    #[test]
    fn a_frame_inside_a_span_is_content() {
        let stream = [frame(2, 39), frame(9, 1), b"z".to_vec()].concat();

        assert_eq!(routed(&[&stream]), [(2, frame(9, 1)), segment(0, b"z")],);
    }

    /// Each near miss stays whole with the primary, however a chunk boundary
    /// cuts it.
    #[test]
    fn bytes_that_almost_spell_the_frame_stay_with_the_primary() {
        let whole = frame(3, 4);
        let with = |at: usize, byte: u8| {
            let mut bytes = whole.clone();
            bytes[at] = byte;
            bytes
        };
        let cases = [
            (
                "a misspelled sub-command",
                [b"\x1b_Gstoatty;window_strean;".as_slice(), &whole[25..]].concat(),
            ),
            ("an x after the last ESC", [&whole[..38], b"x"].concat()),
            ("a * in the argument", with(30, b'*')),
            ("a BEL terminator", [&whole[..37], b"\x07"].concat()),
            ("an ESC ] terminator", with(38, b']')),
            (
                "a window_focus frame",
                encode_window_focus(&WindowFocusCommand { window: 3 }),
            ),
            (
                "a 7-byte argument",
                b"\x1b_Gstoatty;window_stream;AAAAAAAAAA==\x1b\\".to_vec(),
            ),
            (
                "a 12-byte argument",
                b"\x1b_Gstoatty;window_stream;AAAAAAAAAAAAAAAA\x1b\\".to_vec(),
            ),
        ];

        for (case, input) in &cases {
            for at in 0..=input.len() {
                assert_eq!(
                    routed(&[&input[..at], &input[at..]]),
                    [(0, input.clone())],
                    "{case} cut at {at}",
                );
            }
        }
    }

    #[test]
    fn a_held_prefix_is_released_once_it_cannot_be_a_frame() {
        let whole = frame(1, 1);
        let mut splitter = StreamSplitter::default();
        let (mut held, mut released) = (Vec::new(), Vec::new());

        feed(&mut splitter, &whole[..38], &mut held);
        feed(&mut splitter, b"x", &mut released);

        assert_eq!(
            (held, released),
            (Vec::new(), vec![(0, [&whole[..38], b"x"].concat())]),
        );
    }

    /// The ESC that breaks a held prefix, and a held prefix's own last ESC when
    /// `_` follows it, each open the frame they start.
    #[test]
    fn an_esc_that_breaks_a_held_prefix_opens_a_frame_of_its_own() {
        let held = frame(1, 1);
        let next = [frame(2, 2).as_slice(), b"ab"].concat();

        assert_eq!(
            [
                routed(&[&held[..20], &next]),
                routed(&[&held[..38], &next[1..]]),
            ],
            [
                vec![segment(0, &held[..20]), segment(2, b"ab")],
                vec![segment(0, &held[..37]), segment(2, b"ab")],
            ],
        );
    }

    #[test]
    fn primary_bytes_between_frames_arrive_as_one_segment() {
        let stream = [b"a\x1bb\x1bc".as_slice(), &frame(3, 1), b"w"].concat();
        let mut calls = Vec::new();

        StreamSplitter::default().split(&stream, &mut |window, bytes| {
            calls.push(segment(window, bytes));
        });

        assert_eq!(calls, [segment(0, b"a\x1bb\x1bc"), segment(3, b"w")]);
    }
}
