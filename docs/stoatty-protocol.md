# The stoatty protocol

Stoatty is a terminal emulator that renders more than cells. A program running
inside it can ask for a rounded panel, a run of text at a fractional scale, a
minimap strip, or a smooth-scrolling page pool, all drawn by the GPU off the
character grid.

Those requests travel as APC escape sequences, so the same program still runs in
any other terminal. This document is what a program outside this repository
needs to speak the protocol.

The Rust crate is `stoatty_protocol` (`tty_protocol/`). It is dependency-light
on purpose: no GPU, windowing, or terminal-state crates, so linking it costs a
program almost nothing.

## The frame

Every request is one APC string:

```
ESC _ Gstoatty ; <sub-command> ; <base64-arg> ; <base64-arg> ... ESC \
```

- `ESC _` opens an Application Program Command string. Conformant terminals
  consume it and draw nothing, which is what makes the protocol safe to emit
  anywhere.
- `Gstoatty` claims the namespace. A frame with any other prefix is ignored.
- `<sub-command>` is a bare ASCII name, listed in the table below.
- Each argument is standard base64, so binary payloads survive a text stream.
  Arguments are positional and separated by `;`.
- `ESC \` (String Terminator) ends the frame. A bare `BEL` (`0x07`) is accepted
  as an alternate terminator, since intermediaries emit it.

Two limits apply, both in `frame.rs`:

| Limit | Value | Behavior past it |
|---|---|---|
| `MAX_APC_PAYLOAD` | 64 KiB | The scanner drops the frame **whole**, not truncated. |
| `MAX_FRAME_ARGS` | 8 | The frame is rejected whole rather than read as a prefix. |

The payload budget covers everything between `ESC _` and the terminator, so the
`Gstoatty;<sub>;` prefix and the base64 expansion both count against it. Base64
turns 3 bytes into 4, so the usable raw payload is roughly three quarters of the
cap. An encoder whose argument could grow past it either paginates
(`minimap_lines` does) or refuses in debug (`line_layout` and `polyline` do).

## What degrades, and what does not

**Frames degrade to nothing.** Any terminal that is not stoatty consumes the APC
string and draws nothing. Every command in the table below is safe to emit
blind.

**Streamed content does not degrade.** These commands carry their payload
*outside* the frame wrapper, as ordinary bytes between an open marker and a
close marker:

| Open | Close | Carries |
|---|---|---|
| `popover` | `popover_end` | The popover's text |
| `text_run` | `text_run_end` | The run's characters |
| `fill` | `fill_end` | A page of VT cells |
| `fill_rows` | `fill_end` | Whole rows of a buffered page |

That is what frees them from the 64 KiB cap, and it is also what makes them
dangerous: a terminal that never opened the capture prints those bytes over
whatever is on screen. **Settle which terminal answered before emitting any of
them.**

Captured text for `popover` and `text_run` must be plain text. The terminal cuts
the capture at the first `ESC`, so set colors through the head fields rather
than with escape sequences in the text. `fill` and `fill_rows` content is full
VT by design, since it paints page cells.

## Finding out which terminal answered

`stoatty_protocol::detect` gives two answers, and they are not equally good.

**`handshake(&hello, HANDSHAKE_FALLBACK)`** asks the terminal and believes the
reply. It sends a `hello` frame and a cursor-position query, then reads stdin
until one of them answers: an `ident` reply means stoatty, a cursor report means
someone else. It is definitive, and right even where the environment lies.

It costs one round trip and sole ownership of stdin while it runs, so call it
before anything else reads input. It returns the bytes that arrived while it
held stdin, so a program that reads keys replays them instead of losing what
someone typed at launch. `HANDSHAKE_FALLBACK` is two seconds, and it is a
backstop rather than a latency budget: on a real terminal one of the two replies
ends the wait, so link latency never decides the verdict.

**`env_says_stoatty()`** reads `STOATTY=1`, which stoatty sets in every process
it spawns. It is free and needs no stdin, and it is wrong the moment another
terminal runs nested inside a stoatty session, because the variable is
inherited. Treat it as a hint.

**Precedence: a handshake result always overrides the environment.** Reach for
the environment only where the handshake cannot run at all -- before stdin can
be owned, in a child process with no way to probe, or on a fast path where being
wrong only costs a plainer frame.

Stoatty also exports `TERM_PROGRAM=stoatty` and `TERM_PROGRAM_VERSION`, the
convention the wider ecosystem reads. Those name the terminal; they do not say
what it can render. Gate a feature on the protocol version in the `ident` reply.

## Lanes: what a reset clears

`reset` clears the terminal's accumulated **decorations**. Everything else
survives it. This split decides how an emitter batches its frames, and it is the
thing most likely to surprise.

A **decoration** is re-declared every frame. Dropping it from the scene is how
it leaves the screen, so an emitter re-sends the whole set behind a `reset`.

A **persistent** command updates state the terminal keeps. A `reset` in front of
it is wasteful or destructive: a re-declared `scroll_region` whose region was
just cleared restarts its eased scroll from nothing rather than gliding.

A `sketch_*` mark is a decoration and so is re-declared every frame, but its
animation is not restarted by that. The terminal latches a mark's timing at the
first sight of its `id`, and a re-declaration under the same id changes only
geometry and style. Minting a new id is what starts a new draw.

## Command table

Lane is `D` for decoration (cleared by `reset`), `P` for persistent, `C` for a
session control. "Head" is the fixed prefix of the first argument.

| Sub-command | Lane | Head | Notes |
|---|---|---|---|
| `border` | D | 12 B | Rectangle, style, color |
| `panel` | D | 31 B, +8 B with anchor, +4 B with a stated shadow | Rectangle, fill, border, radius, shadow, insets, corners, fillets, hatch |
| `scale` | D | 5 B | Draw the cell's glyph at N times cell size |
| `popover` | D | 23 B, + 1 B count and 10 B per span | + streamed content, closed by `popover_end`; a span colors and weights a run of the content |
| `popover_end` | D | -- | Commits the capture |
| `icon` | D | 9 B, 13 B with offset | Renderer-drawn status sigil |
| `text_run` | D | 12 B legacy, 13 B with bg flag, 26 B with follow and anchor | + streamed text, closed by `text_run_end` |
| `text_run_end` | D | -- | Commits the capture |
| `bar` | D | 15 B | Thin rect in sixteenths of a cell, flags byte (bit 0 occludes as a panel body, bit 1 hatches), hatch rgb |
| `polyline` | D | 5 B + 4 B per point | Max 12283 points |
| `sketch_ellipse` | D | 35 B, 43 B with anchor | Hand-drawn ellipse the terminal generates, optionally hatched |
| `sketch_rect` | D | 36 B, 44 B with anchor | Hand-drawn box, optionally filled |
| `sketch_line` | D | 37 B, 45 B with anchor | Hand-drawn connector between points or components |
| `sketch_path` | D | 22 B + 4 B per point, +8 B with anchor | Hand-drawn curve through listed points |
| `sketch_elbow` | D | 23 B + 4 B per point, +8 B with anchor | Hand-drawn polyline through listed points, corners rounded |
| `line_layout` | D | 2 B per line | Max 24567 lines, replaced whole |
| `minimap` | D | 34 B + palette arg | Strip declaration, ending in the mark class; its content store is persistent |
| `scroll_region` | D | 10 B | Eased by the change between declarations |
| `scrim` | D | 8 B | Dims the surface from a row down, leaving each floating box clear |
| `grid_inset` | D | 9 B | Draws the rows of a rect a pixel inset under the rect's first row |
| `fill` | P | 12 B | + streamed page, closed by `fill_end` |
| `fill_rows` | P | 20 B | + streamed rows, closed by `fill_end` |
| `fill_end` | P | -- | Commits the page onto its pool slot |
| `pool_region` | P | 27 B | Declares a smooth-scroll pool, ending in a scaled pool's scale and grid, then its pixel inset |
| `scroll` | P | 14 B | Pool scroll target, page plus fraction |
| `pool_cursor` | P | 14 B | Anchors the cursor to a gliding pool |
| `pool_cursor_release` | P | 4 B | Takes the cursor anchor off a pool |
| `pool_pointer` | P | 5 B | Reports a gesture in a pool with the pointer's pixel offset |
| `reposition` | P | 12 B | Re-anchors across an unbuffered gap |
| `pool_drop` | P | 4 B | Retires a pool |
| `minimap_lines` | P | 16 B header + lines | Paginates past the payload cap; runs of 3 B |
| `minimap_runs` | P | 16 B header + lines | As `minimap_lines`, runs of 4 B carrying glyph weight |
| `minimap_view` | P | 12 B | Moves the viewport thumb, its height in 1/256 lines |
| `minimap_drop` | P | 4 B | Retires a content store |
| `window_open` | P | 8 B + title | Extended Window: an OS window with a screen and a stream of its own |
| `window_close` | P | 4 B | |
| `window_focus` | P | 4 B | |
| `window_stream` | C | 8 B | Routes the next bytes to one window's own screen |
| `reset` | C | -- | Clears every decoration |
| `lane_begin` | C | 4 B | Opens a numbered lane and clears its decorations |
| `lane_end` | C | -- | Closes the open lane |
| `nudge` | C | 4 B | Offsets the text runs, bars, panels, and sketches after it by logical px, or inside a fill the runs and bars of its page |
| `ink` | C | 2 B | Draws the text runs and bars after it in a palette color, or inside a fill those of its page |
| `config_reload` | C | -- | The terminal re-reads its own config file |
| `zoom_capture` | C | 1 B | Claim or release the platform zoom combo |
| `font_step` | C | 4 B | Step the terminal's font size |
| `hello` | C | 5 args | Identifies the program; the terminal replies `ident`, which ends in its display scale |

From protocol version 9, a `pool_region` for a terminal pane appends a kind
byte of 1. The terminal composites that pool every frame at the terminal font
size and reports the cell grid it holds as a `pool_sized` line on the window
socket. From version 47 the line carries the window the pool belongs to.
Before version 14 a grid pool omits the byte, so its frame stays the 16-byte
head an older terminal reads.

From protocol version 10, a `fill_rows` scope repaints whole rows of a
buffered page and keeps its other rows. Its head names the pool, the page, the
first row, the row count, and the grid the rows were rendered at. A terminal
that holds the pool's pages at another grid drops the patch, and so does one
that does not buffer the page. A terminal below version 10 paints no patch, and
one that does not read the frame at all lays the patch's rows on its live grid,
so send such a terminal whole fills. From version 10, a viewport resize keeps
a terminal pool's pages, so a patch lands on the page the program last filled.
A sender's backlog drops a fill or a patch of a page behind a later whole fill
of that page, and drops nothing behind a patch.

From protocol version 11, a terminal pool's `pool_region` appends a dim byte
after its kind. The terminal mixes the pool's composite toward its clear color
by dim / 255, so a program fades an unfocused pane and keeps its pages as they
are. A re-declare that changes only the dim keeps the pool's pages. A terminal
below version 11 ignores the byte, so send such a terminal pages with the fade
in their cells.

From protocol version 12, `lane_begin` and `lane_end` split the decorations
into numbered lanes. Each decoration between the two markers belongs to the
lane that `lane_begin` names, and a decoration outside any lane belongs to
lane 0. A `lane_begin` clears the decorations its lane holds and leaves the
other lanes alone. An emitter thus re-declares only the lane that changed, with
no `reset` and no re-send of the whole scene. Lanes do not nest, and a `reset`
still clears every lane and closes an open one. A terminal below version 12
ignores both markers, so send lanes only to a terminal at version 12 or later.

From protocol version 14, every `pool_region` carries a fixed 19-byte head:
the 16 bytes of placement, a kind byte (0 for a grid pool, 1 for a terminal
pool), the dim, and a resident byte (0 or 1). A resident pool's pages are the
region's content at rest, so the terminal keeps the pool's composite when a
glide settles, instead of handing the region back to the live grid. A terminal
pool is resident by kind. A terminal below version 14 reads the kind and the
dim it knows and ignores the resident byte. A terminal at version 14 or later
drops a shorter head.

From protocol version 15, style code 4 in a `border` or a `panel` draws no
line. A `panel` in that style with no fill and no shadow draws nothing, yet it
covers its rect as every panel does: pane pool composites and the chrome
declared before it leave the rect to the live grid. A program that draws a
frame in the cells declares such a panel over it, so no pool paints over those
cells. A terminal below version 15 reads the code as a light line.

Style code 5 in a `border` or a `panel` draws a dashed light line. A `panel`
frame draws it 3 logical px on and 2 off, clockwise from the box's top-left
corner, and a `border` draws it as a solid light line. A terminal that does
not know the code reads it as a light line, so a program sends it to any
terminal.

From protocol version 34, edge mode 3 in a `panel` is an outset. The box edge
stands the edge's px outside the cell edge, at any cell size, as a box taller
than its row needs. A terminal below version 34 reads the mode as an inset of
the same px. Send an outset only to a terminal at version 34 or later.

From protocol version 35, a `nudge` frame carries an i16 dx and an i16 dy,
each big-endian, in logical px, positive right and down. Every `text_run`,
`text_runs` entry, `bar`, `bars` entry, and `panel` after it draws that far from
its declared place, until the next `nudge`, `lane_begin`, `lane_end`, or
`reset`. An icon takes no nudge, since it carries its own offset. A panel's
inset and outset edges move with the nudge, and its margin and gap edges keep
their place. A terminal below version 35 ignores the frame. Send a nudge only
to a terminal at version 35 or later. From version 39, a `nudge` inside a
`fill` or a `fill_decorations` scope offsets the text runs and the bars of that
page alone, and it ends with the scope, so the live lane keeps its own offset.
A terminal below version 39 applies such a nudge to the open lane, so send one
inside a fill only to a terminal at version 39 or later.

From protocol version 36, bit 1 of the flags byte that ends a `text_run` head,
and of the one in a `text_runs` batch's shared fields, draws the run in the
italic face, and bit 0 in the bold face. A terminal below version 36 reads bit
0 alone and draws the run upright, so a program sends the bit to any terminal.

From protocol version 38, every `pool_region` carries a fixed 25-byte head: the
19 bytes of version 14, then a scale, a page row count, and a page column
count, each a big-endian u16. Kind 2 declares a scaled pool, and the other
kinds send zeros there. A scaled pool's pages hold that grid of cells. Each
side of a cell is the grid cell's side times scale / 256, rounded to the
nearest whole pixel and at least one (`scaled_cell_side`). A scaled pool is
resident by kind, and a viewport resize keeps its pages. The terminal clamps
the grid and the region to twice the viewport's rows and columns. A kind 2
head with a zero scale, row count, or column count reads as a grid pool. A
terminal below version 38 reads kind 2 as a grid pool, so declare a scaled
pool only to a terminal at version 38 or later. A terminal at version 38 or
later drops a shorter head.

From protocol version 41, a `pool_pointer` frame carries a pool and a byte, 1
to report a gesture pressed in that pool with the pointer's pixel offset and 0
to return the pool to the report of its kind. Such a gesture rides the window
socket as a `pool_mouse` line in place of an SGR report, and its pool cell is
the pointer's offset from the region's top-left in physical px, held inside
the region. A drag reports only when the pointer enters another grid cell.
From version 47 the line carries the window the pool belongs to. The setting
lives on the pool, so a `pool_drop` ends it and a re-declare keeps it. A
terminal below version 41 ignores the frame and reports the grid cell.

From protocol version 42, every `pool_region` carries a fixed 27-byte head: the
25 bytes of version 38, then the pool's inset, a left and a top byte in logical
px. The terminal starts a page's first cell that far right of and down from the
region's top-left, each rounded to the nearest whole physical px at its display
scale, and starts the composite's scissor there. The region's right and bottom
edges stay on their cells, so the live grid shows in the strip at the left and
the top, and the program sizes the page to the rest. A `pool_mouse` pixel offset
still counts from the region's top-left. A terminal below version 42 reads the
first 25 bytes and places the page on the region's first cell, so state an
inset only to a terminal at version 42 or later. A terminal at version 42 or
later drops a shorter head.

Bytes 12 to 15 of the `pool_region` head are reserved. A program writes zero
there and a terminal ignores them. A pool draws on the screen whose stream
declares it, the primary's or an Extended Window's.

From protocol version 43, a `scrim` frame carries an 8-byte argument: an rgb
color, an alpha out of 255, a u16 top row, and an i16 top px, each big-endian.
The terminal lays the color at that alpha over the surface from `top_px`
logical px under the top of the row `top_row` down to the bottom. The scrim is
a decoration of its lane. A lane declared again without the frame holds none,
and where two lanes hold one, the higher lane's draws. A floating box is a
`panel` whose shadow is a drop, a halo, or a stated one. The scrim leaves the
box of each one clear, by the half pixel coverage its fill draws with, so a
dialog and what it holds stay bright. The scrim draws after the frame's cells,
decorations, images, and pane pools, and before the riding panels, the pools of
the boxes, the frame strokes, and the cursor. A stroke drawn outside the
floating boxes reads as it would under the scrim. While a scrim is set, the
exterior shadow of a floating box draws after the scrim and over the text
beneath it, as a CSS `box-shadow` lies over all that a box stands on. The
tucked, overhang, and cast shadows keep their places. A terminal below version
43 ignores the frame, so send a scrim only to a terminal at version 43 or later.

From protocol version 44, an `ink` frame carries a 2-byte argument: a 1 and a
palette index, or two zeros for no entry. Every `text_run`, `text_runs` entry,
`bar`, and `bars` entry after it draws in the color of that entry of the
terminal's palette in place of the RGB it states, until the next `ink`,
`lane_begin`, `lane_end`, or `reset`. The terminal resolves the entry as it
resolves the indexed color of a cell, through the program's OSC 4 override
first, when it stores the run or the bar, so a later change of the palette
reaches the run with its next declaration. The ink colors the glyphs of a run
and the fill of a bar, and a run keeps the `bg` it states. Inside a `fill` or
a `fill_decorations` scope, an `ink` colors the text runs and the bars of that
page alone, and it ends with the scope. A terminal below version 44 ignores
the frame and draws each run and bar in its own RGB, so send an ink only to a
terminal at version 44 or later.

From protocol version 45, a `grid_inset` frame carries a 9-byte argument: the
u16 top, left, width, and height of a rect of cells, each big-endian, then an
inset in logical px. The terminal draws each row of the rect after its first
row higher, so the second row's top stands `inset` px under the top of the
first row and each later row a whole cell under the row above it. A row rises
by a cell less the inset rounded to physical px, and by nothing when that
rounded inset is zero or a whole cell or more. A cell under a panel that is
no backdrop keeps its place. The cursor and the pointer follow the rows, so
the cursor block stands on its risen cell and a pointer over a risen cell
reports that cell. Cell borders, cell scales, sketches, and minimap strips
stay on the cell grid, and the text runs, bars, panels, and icons stay where
they are declared. The frame is a decoration of its lane. A lane declared
again without it holds none, and a `reset` clears it. A terminal draws at most
sixteen rects per frame and ignores the rest. A terminal below version 45
ignores the frame, so send a grid inset only to a terminal at version 45 or
later.

From protocol version 46, a `nudge` also moves every `sketch_*` frame after
it, as it moves a text run, a bar, and a panel, so a mark can stand on rows
that a grid inset draws off their cells. A filled box hides what it covers
where its nudge draws it. A connector that ends at a component meets the
component where the component's own nudge draws it. A sketch is a live
decoration even inside a `fill` scope, so it takes the live lane's nudge. A
terminal below version 46 draws a sketch at its declared place under any
nudge, so send a sketch under a nudge only to a terminal at version 46 or
later.

From protocol version 47, a `window_stream` frame carries an 8-byte argument:
a window id and a byte count, each a big-endian u32. The bytes that follow the
frame, that many of them, are the output of that window's own screen, and the
terminal draws each opened window from its own screen. The frame is a fixed 39
bytes: `ESC _` (2), `Gstoatty` (8), `;` (1), `window_stream` (13), `;` (1),
the twelve base64 characters of the argument (12), and `ESC \` (2), so a reader
recognizes it without scanning for a terminator. A terminal below version 47
ignores the frame and would print the span on the primary screen, so send a span
only to a terminal at version 47 or later.

The window socket lines `resized`, `pool_sized`, and `pool_mouse` change
layout at version 47, where `<w>` is the window the line describes:

- `resized <w> <cols> <rows> <cell_w> <cell_h> <scale>`
- `pool_sized <w> <pool> <cols> <rows>`
- `pool_mouse <w> <pool> <col> <row> <cell_col> <cell_row> <mods> <verb> <arg>`

The cell is in physical px and the scale in thousandths, so a program can size
a pixel surface for each window from its `resized` line. Each window numbers
its pools on its own, so a pool line means nothing without its window.

From protocol version 48, a `panel` states its own drop shadow with shadow code
6 and the last four bytes of its argument, which follow the anchor where the
panel has one. The four bytes are the shadow's x and y offset, each an i8 in
logical px, positive right and down, then its margin in logical px and its peak
alpha out of 255. The shadow draws as a drop shadow does, with these values in
place of the terminal's own. The margin is the distance the shadow fades over
past its rectangle, one and a half times the blur radius of a CSS `box-shadow`,
and a margin of zero draws no shadow. A terminal below version 48 reads the
code as a drop shadow, still finds the anchor, and ignores the last four bytes,
so a program sends the code to any terminal.

From protocol version 49, a text run steps by the cells of each char, as the
text grid does. An East Asian wide char takes two scaled cells. A combining mark
takes none and draws over the char before it. A joiner and a variation selector
take none and draw nothing. The run's background spans the same cells. Measure a
run with `run_cells`, so that what stands behind it stays clear of it. A
terminal below version 49 steps one scaled cell per char, so a wide glyph covers
the char behind it. The frames are the same, so a program sends a run to any
terminal.

From protocol version 50, a line of a `popover`'s content steps by the cells of
each char in the same way. A span still counts chars. Size the box by `run_cells`
of the longest line. A terminal below version 50 steps one scaled cell per char,
so a wide glyph covers the char behind it. The frames are the same, so a program
sends a popover to any terminal.

`ident` travels the other way, terminal to program, and arrives as input bytes
on stdin. `decode` never yields it; use `decode_ident_reply`.

**The decoders are normative for field order and offsets.** The `decode_*`
functions in `tty_protocol/src/command.rs` are what the terminal actually runs,
and each command's payload layout is documented on its type there. Read those
rather than inferring layout from the head sizes above, which are given so an
implementer can size a buffer and recognize a truncated frame.

## Reading a stream back

`command::decode` parses one frame. `command::decode_stream` walks a whole
emitted byte stream and returns the commands in order, stitching each
`popover` and `text_run`'s streamed content back onto its command. That is what
an emitter asserts its own output with, and it steps over a filled page's escape
sequences rather than mistaking them for frames.

## Foreign graphics protocols

Not everything on this APC stream is stoatty's. The Kitty graphics protocol
shares the introducer and a leading `G`, and stoatty answers it so an image
client works here without knowing what stoatty is.

The two never collide. Kitty control data is `k=v` pairs, which the stoatty
prefix is not, and a Kitty frame carries no `Gstoatty` to strip.

The subset stoatty implements:

| Key | Values honored | Note |
|---|---|---|
| `a` | `q`, `t`, `T`, `p`, `d` | Animation and compose are not implemented |
| `f` | `24`, `32`, `100` | RGB, RGBA, PNG |
| `t` | `d` | The other mediums answer `EBADF`, so a client falls back to streaming |
| `o` | `z` | zlib, inflated before decoding |
| `m` | `0`, `1` | Chunks accumulate and decode once, joined |
| `q` | `0`, `1`, `2` | 1 drops the success reply, 2 drops errors too |
| `d` | The full table minus animation frames | Case selects whether the image data goes too |
| `z` | Any | Negative draws behind the text, the rest in front |
| `c`, `r`, `x`, `y`, `w`, `h`, `X`, `Y` | Any | The cell box, the source crop, and the offset inside the first cell |

Stoatty's own chrome draws over an image whatever its z-index says. A panel or a
popover is the editor talking to the user, and a program cannot place its way in
front of that.

A frame that named neither `i` nor `I` gets no reply, since it asked for none.
One that named `I` is answered with both the number it sent and the id stoatty
assigned.


Placements are anchored to the cursor cell at the moment they are applied, and
they move with the screen's content:

| Event | What happens to placements |
|---|---|
| Output scrolls the screen | They shift with it, and go once fully past the top |
| A scroll region inside the margins | They stay put (a known wart, since no history grows) |
| The screen is erased | Unaffected as data; a scroll that erase causes moves them |
| A resize | One anchored past the new edge is dropped rather than moved |
| The alternate screen | It keeps its own; leaving it drops them, and the images stay |
| A full reset | Everything goes, images included |
| Scrolled back into history | Not redrawn |

Deliberate deviations, so a reader is not left hunting for a bug:

- The scrolled-back history view does not redraw placements. They translate with
  the live grid and are dropped once fully off-screen.
- Unicode placeholders, relative placements, and the below-background z bucket
  are out.
- Pools draw no images, since a client places against the live grid. A window
  draws the images placed in its own stream.


### iTerm2 inline images

The other protocol image clients speak, as `OSC 1337 ; File=<k=v>... : <base64>`.
Where a Kitty frame separates transmitting an image from placing it, this
carries both at once, so there is no id to name it by and no way to delete it.
An inline image lives until it scrolls off or a reset takes it.

| Key | Honored | Note |
|---|---|---|
| `name` | Yes | Decoded, and dropped rather than failing the escape if unreadable |
| `size` | Parsed | Nothing here shows download progress |
| `width`, `height` | `N`, `Npx`, `N%`, `auto` | Cells, pixels, a share of the screen, or the image's own |
| `preserveAspectRatio` | Yes | On by default. A box is fitted inside rather than filled |
| `inline` | Yes | `0` draws nothing, since there are no downloads here |
| `doNotMoveCursor` | Yes | Otherwise the cursor lands past the image |

The escape's payload is taken off the stream before the VT parser sees it. That
is not an optimization: an unrecognized OSC is buffered whole, and an image is
not the size of thing a terminal should hold twice.

The format is whatever the bytes say, since the escape names none. An animated
GIF renders its first frame. Multipart transfers are out.

## Evolving a command

A command grows only by appending, never by reordering, resizing, or
repurposing what is already there. The reason and the full rule live next to
`PROTOCOL_VERSION` in `tty_protocol/src/lib.rs` -- read it there before adding a
field, since the two sides of a session are versioned separately and an older
terminal has to keep understanding the prefix it knows.

## Where to look next

| For | Read |
|---|---|
| The frame grammar in code | `tty_protocol/src/frame.rs` |
| Every command and its payload | `tty_protocol/src/command.rs` |
| Detection | `tty_protocol/src/detect.rs` |
| Ratatui widgets that emit these frames | `widgets/` |
| Runnable examples | `cargo run --example panel`, and its siblings in `bin/stoatty/examples/` |
| Why non-cell components exist at all | `docs/stoatty-non-cell-components.md` |
| Kitty graphics frames on the wire | `tty_protocol/src/kitty.rs` |
| The iTerm2 inline-image escape | `tty_protocol/src/iterm.rs` |
| What the terminal does with them | `tty_term/src/term/images.rs` |
