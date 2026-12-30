//! Stoatty's APC sub-protocol: the `Gstoatty` frame grammar and the
//! typed command surface emitting programs link against to drive
//! renderer features.
//!
//! Kept dependency-light -- no GPU, windowing, or terminal-state deps --
//! so a program needs only this crate to emit stoatty bytes.
//!
//! `docs/stoatty-protocol.md` in the repository is the prose reference. It
//! covers the frame grammar, the command table with its
//! persistent-versus-decoration lanes, and the detection recipes, written for a
//! reader coming from outside this codebase.
//!
//! # What degrades, and what does not
//!
//! A frame degrades to an ignorable escape sequence in any other terminal,
//! since an APC string is consumed and never drawn. That covers every
//! command in [`command`].
//!
//! Streamed content does not degrade. A popover's text, a text run's
//! characters, and a page fill's cells travel outside the frame wrapper as
//! ordinary bytes, so a terminal that never opened the capture prints them
//! over whatever is on screen. Settle which terminal answers with
//! [`detect`] before you emit any of it.
//!
//! # Evolving a command
//!
//! A command grows only by appending. A new field goes at the end of its
//! fixed head, or arrives as an argument after the ones already defined.
//! Never reorder, resize, or repurpose what is already there.
//!
//! The rule exists because the two sides of a session are versioned
//! separately. A program may be newer than the terminal it is talking to,
//! over ssh or simply because one of them was updated first. Every decoder
//! reads the prefix it knows and ignores what follows, so a frame carrying
//! a field an older terminal has never heard of still delivers everything
//! that terminal does understand. An unknown enum code degrades to a member
//! it knows rather than dropping the command around it.
//!
//! Anything a decoder cannot express as an append needs a new sub-command
//! instead, which an older terminal ignores whole rather than misreading.

/// The revision of this protocol each side announces in the handshake.
///
/// A peer reports what it can render, so an emitter can hold back a command the
/// other end predates rather than sending bytes it will print raw. Bumped
/// whenever a command is added, an existing one grows a field, or the terminal
/// answers something it did not answer before.
///
/// Version 2 draws Kitty graphics images. That is a capability rather than a
/// command of this protocol, but an emitter still has to know: a client that
/// streams an image to a terminal that will not draw it has sent a great many
/// bytes for nothing.
///
/// Version 3 strokes the `sketch_ellipse`, `sketch_rect`, and `sketch_line`
/// marks, and reads the `follow` and anchor fields a text run appends. An
/// emitter talking to an older terminal falls back to whatever presentation it
/// had before the marks existed, since a terminal that predates them ignores
/// those frames whole.
///
/// Version 4 reads `minimap_runs`, whose runs carry the glyph weight under them
/// beside the palette class. An emitter talking to an older terminal sends
/// `minimap_lines` instead, whose runs are the flat blocks that terminal draws.
///
/// Version 5 reads `fill_decorations`, which replaces a buffered page's text
/// runs, bars, and polylines while its cells stay. An emitter talking to an
/// older terminal sends a whole `fill` instead. That terminal ignores a
/// `fill_decorations` marker and applies the runs after it to the live grid.
///
/// Version 6 strokes `sketch_path`, a hand-drawn curve through a list of
/// points. A terminal that predates it ignores those frames whole.
///
/// Version 7 strokes `sketch_elbow`, a hand-drawn polyline whose corners round.
/// A terminal that predates it ignores those frames whole.
///
/// Version 8 reads `pool_cursor_release`, which takes the cursor anchor off a
/// pool. A terminal that predates it ignores those frames whole, and keeps the
/// anchor until the pool is dropped.
///
/// Version 9 reads the kind byte a `pool_region` appends for a terminal pool,
/// and answers such a pool with a `pool_sized` line on the window socket. A
/// terminal that predates it reads the region's head alone, so an emitter
/// declares terminal pools only to a terminal at version 9 or later.
///
/// Version 10 paints `fill_rows`, which repaints some rows of a buffered page
/// and keeps the rest, and keeps a terminal pool's pages across a viewport
/// resize, so a patch lands on the page the program last filled. A terminal
/// that predates it paints no patch, and one that does not read the frame at
/// all lays the patch's rows on its live grid. An emitter therefore sends a
/// patch only to a terminal at version 10 or later.
///
/// Version 11 reads the dim byte a terminal pool's `pool_region` appends, and
/// fades the pool's composite toward the clear color by it. A re-declare that
/// changes only the dim keeps the pool's pages. A terminal that predates it
/// ignores the byte, so an emitter bakes the fade into the pages it sends to a
/// terminal before version 11.
///
/// Version 12 reads `lane_begin` and `lane_end`, which split the decorations
/// into numbered lanes. A re-declared lane replaces only its own decorations,
/// so an emitter re-sends the lane that changed rather than a reset and the
/// whole scene. A terminal that predates it ignores both markers, so an
/// emitter opens lanes only for a terminal at version 12 or later.
///
/// Version 13 reads a `minimap` palette of up to 256 entries, one per class a
/// run's `u8` names. A terminal that predates it drops a declaration past 64
/// entries whole, so an emitter declares at most 64 entries to it and names no
/// class past them.
///
/// Version 14 reads a fixed 19-byte `pool_region` head for every kind, which
/// ends in the kind byte, the dim, and a resident byte. A resident pool's pages
/// are the region's content at rest, so the terminal keeps the pool's
/// composite when a glide settles. A terminal that predates it reads the kind
/// and the dim it knows and ignores the resident byte. This version drops a
/// shorter head.
///
/// Version 15 reads border style code 4, which draws no line, in a `border` and
/// in a `panel`. A panel in it with no fill and no shadow draws nothing and
/// still covers its rect, so pane pool composites and the chrome declared before
/// it leave the rect to the live grid. A terminal that predates it reads the
/// code as a light line.
///
/// Version 16 reports a gesture pressed in a terminal pool as a `pool_mouse`
/// line on the window socket, which names the pool's own cell under the
/// pointer, and writes no SGR report for it. A terminal that predates it
/// reports the gesture in the grid's cells alone.
///
/// Version 17 reads `minimap_len`, which sizes a minimap content store with
/// blank lines before any of them arrive, so a splice far into the file lands
/// at its true index. A terminal that predates it ignores those frames whole
/// and clamps such a splice to the end of its store, so an emitter sends only
/// the lines near the view to a terminal at version 17 or later.
///
/// Version 18 reads `text_runs` and `bars`, which carry a batch of text runs or
/// bars that share one style in one frame. A terminal that predates it ignores
/// those frames whole, so an emitter sends the batches only to a terminal at
/// [`BATCHED_DECORATIONS_PROTOCOL`] or later.
///
/// Version 19 stores an `icon` declared inside a `fill` on that page, beside the
/// page's bars, and draws it with the page when the pool composites. A
/// terminal that predates it drops such an icon, so an emitter sends page icons
/// only to a terminal at [`PAGE_ICONS_PROTOCOL`] or later.
///
/// Version 20 reads bit 1 of a `panel`'s flags byte as a backdrop, a panel that
/// no pool composite and no decoration takes as an occluder. A terminal that
/// predates it reads the bit as above pools, so an emitter sends a backdrop
/// only to a terminal at [`BACKDROP_PANEL_PROTOCOL`] or later.
///
/// Version 21 reads a fixed 30-byte `minimap` head, which ends in a presence
/// byte and the rgb of the thumb outline. A zero presence byte declares a thumb
/// with no outline. A terminal that predates it reads the presence byte as the
/// outline's red and strokes every thumb. This version drops a shorter head.
///
/// Version 22 reads shadow code 4 in a `panel` as a halo clipped at the panel's
/// bottom edge, and draws code 2 (tucked) as a band inside the panel along that
/// edge. A terminal that predates it reads code 4 as a drop shadow and draws
/// code 2 as the halo.
///
/// Version 23 reads a fixed 27-byte `panel` head, which ends in a vertical
/// inset, a corner mask, a fillet mask, and a hatch as a presence byte and rgb,
/// with the anchor after it. A terminal that predates it ignores those bytes on
/// a screen-fixed panel and reads an anchored panel's anchor from them. This
/// version drops a shorter head.
///
/// Version 24 reads a fixed 12-byte `bar` argument, which ends in a flags byte.
/// Bit 0 makes the bar occlude as a panel's body does: the components declared
/// before it draw nothing in its rect, and no pane pool composites over it. A
/// terminal that predates it ignores the byte and draws a plain bar. This
/// version drops a shorter argument.
///
/// Version 25 reads a fixed 15-byte `bar` argument, which ends in a hatch
/// color after the flags byte. Bit 1 of the flags stripes the bar with that
/// color as a panel's hatch stripes a fill, and a hatched bar draws before
/// every plain bar. A terminal that predates it ignores the color and draws the
/// bar solid. This version drops a shorter argument.
///
/// Version 26 reads a fixed 27-byte `text_run` head, which ends in a flags
/// byte, and a fixed 25-byte `text_runs` head, which holds a flags byte before
/// the run count. Bit 0 of the flags draws the glyphs in the bold face. A
/// terminal that predates it draws every run at regular weight, and it drops a
/// batch, whose count it reads one byte early. This version drops a shorter
/// head.
///
/// Version 27 reads a fixed 31-byte `panel` head. A mode byte and four pixel
/// bytes state each edge of the box as an inset, a margin, or a gap, in place
/// of the two inset bytes, and a fillet radius byte follows the fillet mask. A
/// backdrop panel paints its fill only outside its own cells. A terminal that
/// predates it reads the edge bytes as insets and masks at its own head's
/// offsets, so it misplaces every panel. This version drops a shorter head.
///
/// Version 28 reads shadow code 5 in a `panel` as a cast shadow, which falls a
/// short way under the panel's bottom edge and only between its sides. A
/// terminal that predates it reads the code as a drop shadow, which only draws
/// larger.
///
/// Version 29 reads a fixed 12-byte `minimap_view` argument, whose viewport
/// height is in 1/256ths of a line, and a fixed 31-byte `minimap` head, which
/// ends in a rule class. A run in that class draws as a hairline in the gap
/// above its row, and the thumb floors at one strip row. A terminal that
/// predates it reads the height from the wrong bytes and draws a rule run as
/// a block. This version drops a shorter argument and head.
///
/// Version 30 reads a fixed 32-byte `minimap` head, which ends in the thumb's
/// corner radius in logical px. A terminal that predates it reads the first 31
/// bytes and draws the thumb square. This version drops a shorter head.
///
/// Version 31 reads a fixed 30-byte `popover` head, which ends in the box's
/// chrome and a centering flag. The chrome is a corner radius, a border width,
/// a shadow offset, a shadow margin, and a shadow peak alpha. A terminal that
/// predates it reads the chrome bytes as a span count and draws stray spans.
/// This version drops a shorter head.
///
/// Version 32 reads a fixed 17-byte `bar` argument, which ends in the bar's
/// corner radius in logical px and its corner mask. A terminal that predates
/// it reads the first 15 bytes and draws every bar square. This version drops
/// a shorter argument.
///
/// Version 33 reads a fixed 33-byte `minimap` head, whose thumb outline is
/// rgba. The terminal draws the outline as a ring at the thumb's corner
/// radius. A terminal that predates it reads the outline's alpha as the rule
/// class. This version drops a shorter head.
///
/// Version 34 reads edge mode 3 in a `panel` as an outset, which stands the
/// box edge its px outside the cell edge at any cell size. A terminal that
/// predates it reads the edge as an inset of the same px.
///
/// Version 35 reads `nudge`, which offsets the text runs, bars, and panels
/// after it by logical px until the next nudge, lane marker, or reset. A
/// terminal that predates it ignores the frame and draws each component at its
/// declared place.
///
/// Version 36 reads bit 1 of a text run's flags byte, and of a `text_runs`
/// batch's, as the italic face. A terminal that predates it reads the bold bit
/// alone and draws the run upright.
///
/// Version 37 reads a fixed 34-byte `minimap` head, which ends in the mark
/// class. A run in that class or a later one draws as a Change Mark. A
/// terminal that predates it reads the first 33 bytes and draws such a run as a
/// block. This version drops a shorter head.
///
/// Version 38 reads a fixed 25-byte `pool_region` head, which ends in a scale
/// and a page grid. Kind 2 declares a scaled pool, whose pages hold that grid
/// of cells at that scale of the grid cell. A terminal that predates it reads
/// the first 19 bytes and takes the kind as a grid pool, so an emitter declares
/// a scaled pool only to a terminal at [`POOL_SCALE_PROTOCOL`] or later. This
/// version drops a shorter head.
///
/// Version 39 offsets the text runs and the bars of a page by a `nudge` inside
/// its `fill` or `fill_decorations` scope, and the nudge ends with the scope. A
/// terminal that predates it applies such a nudge to the open lane, so an
/// emitter sends one inside a fill only to a terminal at
/// [`PAGE_NUDGE_PROTOCOL`] or later.
///
/// Version 40 ends the `ident` reply in the terminal's display scale in
/// thousandths, a sixth argument. A terminal that predates it sends five
/// arguments, which read as scale zero, so a program gates a layout by pixels
/// on [`DISPLAY_SCALE_PROTOCOL`].
///
/// Version 41 reads `pool_pointer`, which makes the terminal report a gesture
/// pressed in that pool as a `pool_mouse` line whose pool cell is the
/// pointer's offset from the region's top-left in physical px. A terminal that
/// predates it ignores the frame and reports the grid cell, so a program that
/// asks reads the pixel only from a terminal at [`POOL_POINTER_PROTOCOL`] or
/// later.
///
/// Version 42 reads a fixed 27-byte `pool_region` head, which ends in the
/// pool's pixel inset, a left and a top byte in logical px. The terminal
/// starts a page's first cell and the composite's scissor that far into the
/// region. A terminal that predates it reads the first 25 bytes and draws no
/// inset, so an emitter states one only to a terminal at
/// [`POOL_INSET_PROTOCOL`] or later. This version drops a shorter head.
///
/// Version 43 reads `scrim`, which lays a translucent color over the surface
/// from a row down and leaves the box of each floating panel clear. A
/// floating panel's exterior shadow then falls on the scrim. A terminal that
/// predates it ignores the frame and draws the window undimmed, so a program
/// sends a scrim only to a terminal at [`SCRIM_PROTOCOL`] or later.
///
/// Version 44 reads `ink`, which draws the text runs and the bars after it in
/// the color of an entry of the terminal's palette, in place of the RGB they
/// state. The terminal resolves the entry as it resolves the indexed color of a
/// cell, through the program's OSC 4 override first. A terminal that predates
/// it ignores the frame and draws each run and bar in its own RGB, so a program
/// sends an ink only to a terminal at [`INK_PROTOCOL`] or later.
///
/// Version 45 reads `grid_inset`, which draws the rows of a rect after its
/// first row a pixel inset under that row, so a pane's text stands directly
/// under a head that ends between two cell edges. A terminal that predates it
/// ignores the frame and draws every row on its cell, so a program sends a grid
/// inset only to a terminal at [`GRID_INSET_PROTOCOL`] or later.
///
/// Version 46 moves a `sketch` by the `nudge` in force at its declaration, as
/// it moves a text run, a bar, and a panel, so a mark can stand on rows that a
/// grid inset draws off their cells. A connector that ends at a component meets
/// the component where the component's own nudge draws it. A terminal that
/// predates it draws every sketch at its declared place under any nudge, so a
/// program sends a sketch under a nudge only to a terminal at
/// [`SKETCH_NUDGE_PROTOCOL`] or later.
///
/// Version 47 adds `window_stream`, whose argument is a window id and a byte
/// count. The bytes that follow the frame, that many of them, are the output of
/// that window's own screen, and the terminal draws each opened window from its
/// own screen once a span has reached it. The window socket lines `resized`,
/// `pool_sized` and `pool_mouse` change layout at the same version. A terminal
/// that predates it ignores the frame and would print the span on the primary
/// screen, so a program sends a span only to a terminal at
/// [`WINDOW_STREAM_PROTOCOL`] or later.
///
/// Version 48 reads a drop shadow that a `panel` states itself, as shadow code 6
/// and the argument's last four bytes. A terminal that predates it reads the
/// code as its own drop shadow, still finds the anchor, and ignores those bytes,
/// so a program states a shadow to any terminal.
///
/// Version 49 steps a text run by the cells of each char, as the text grid
/// does. A wide char takes two scaled cells, and a combining mark none, since it
/// draws over the char before it. A terminal that predates it steps one scaled
/// cell per char, so a wide glyph covers the char behind it and a mark leaves a
/// hole. The frame is the same, so a program sends a run to any terminal and
/// measures it with [`command::text_run::run_cells`].
///
/// Version 50 steps the content of a `popover` by the cells of each char, as
/// version 49 steps a run. A span still counts chars. A terminal that predates
/// it steps one scaled cell per char, so a wide glyph covers the char behind it.
/// The frame is the same, so a program sends a popover to any terminal and sizes
/// its box by [`command::text_run::run_cells`] of its longest line.
///
/// Zero is reserved for a peer whose handshake carries no version at all, which
/// is every build from before the field existed.
pub const PROTOCOL_VERSION: u32 = 50;

/// The first [`PROTOCOL_VERSION`] whose terminal reads the `text_runs` and
/// `bars` batches.
///
/// An emitter facing an earlier terminal sends one `text_run` or `bar` frame
/// per decoration instead.
pub const BATCHED_DECORATIONS_PROTOCOL: u32 = 18;

/// The first [`PROTOCOL_VERSION`] whose terminal stores an `icon` that a pool
/// page declares.
///
/// An emitter facing an earlier terminal marks a page's diagnostics with
/// something other than an icon, since that terminal drops the icon.
pub const PAGE_ICONS_PROTOCOL: u32 = 19;

/// The first [`PROTOCOL_VERSION`] whose terminal reads a backdrop `panel`.
///
/// An emitter facing an earlier terminal sends no backdrop, since that terminal
/// takes the panel as one above every pool, and a pane's halo then hides the
/// pane's own glide.
pub const BACKDROP_PANEL_PROTOCOL: u32 = 20;

/// The first [`PROTOCOL_VERSION`] whose terminal reads a `panel`'s four edges
/// and its fillet radius.
///
/// An earlier terminal reads a `panel` head at its own byte offsets, so it
/// misplaces every panel an emitter at this version sends it.
pub const PANEL_EDGES_PROTOCOL: u32 = 27;

/// The first [`PROTOCOL_VERSION`] whose terminal rounds a `minimap` thumb's
/// corners at the radius its head declares.
///
/// An earlier terminal draws every thumb square, and a terminal at this
/// version drops a `minimap` head that holds no radius.
pub const MINIMAP_THUMB_RADIUS_PROTOCOL: u32 = 30;

/// The first [`PROTOCOL_VERSION`] whose terminal draws a `popover` in the
/// chrome its head declares and centres its content on request.
///
/// An earlier terminal reads the chrome bytes as spans, and a terminal at this
/// version drops a `popover` head that holds no chrome.
pub const POPOVER_CHROME_PROTOCOL: u32 = 31;

/// The first [`PROTOCOL_VERSION`] whose terminal rounds a `bar`'s corners at
/// the radius and mask its argument declares.
///
/// An earlier terminal draws every bar square, and a terminal at this version
/// drops a `bar` argument that holds no radius.
pub const BAR_CORNERS_PROTOCOL: u32 = 32;

/// The first [`PROTOCOL_VERSION`] whose terminal draws a `minimap` thumb's
/// rgba outline as a ring at the thumb's corner radius.
///
/// An earlier terminal reads the outline's alpha as the rule class, and a
/// terminal at this version drops a `minimap` head that holds no alpha.
pub const MINIMAP_THUMB_OUTLINE_PROTOCOL: u32 = 33;

/// The first [`PROTOCOL_VERSION`] whose terminal draws the text runs, bars,
/// and panels after a `nudge` at its offset.
///
/// An earlier terminal ignores the nudge and draws each component at its
/// declared place, so an emitter that moves chrome off the cell grid sends the
/// nudge only to a terminal at this version or later.
pub const NUDGE_PROTOCOL: u32 = 35;

/// The first [`PROTOCOL_VERSION`] whose terminal draws a text run in the
/// italic face when the run asks for it.
///
/// An earlier terminal reads the bold bit alone and draws the run upright, so
/// an emitter sends the italic bit to any terminal.
pub const ITALIC_RUN_PROTOCOL: u32 = 36;

/// The first [`PROTOCOL_VERSION`] whose terminal draws a `minimap` run in the
/// strip's mark class, or a later class, as a Change Mark.
///
/// An earlier terminal reads the head's first 33 bytes and draws such a run as
/// a block, so an emitter sends the mark class to any terminal.
pub const MINIMAP_MARK_PROTOCOL: u32 = 37;

/// The first [`PROTOCOL_VERSION`] whose terminal builds a scaled pool's pages
/// at the grid its `pool_region` head declares.
///
/// An earlier terminal takes a scaled pool as a grid pool and pages it by its
/// region, so an emitter declares a scaled pool only to a terminal at this
/// version or later.
pub const POOL_SCALE_PROTOCOL: u32 = 38;

/// The first [`PROTOCOL_VERSION`] whose terminal offsets the text runs and the
/// bars of a page by a `nudge` inside its fill.
///
/// An earlier terminal applies such a nudge to the open lane, where it moves
/// the live decorations after it, so an emitter sends a nudge inside a fill only
/// to a terminal at this version or later.
pub const PAGE_NUDGE_PROTOCOL: u32 = 39;

/// The first [`PROTOCOL_VERSION`] whose terminal states its display scale in
/// the `ident` reply.
///
/// An earlier terminal states none, and its reply reads as scale zero, so a
/// program that lays rows out by pixels keeps the scale it has from such a
/// terminal.
pub const DISPLAY_SCALE_PROTOCOL: u32 = 40;

/// The first [`PROTOCOL_VERSION`] whose terminal reports a gesture in a pool
/// with the pointer's pixel offset when a `pool_pointer` frame asks.
///
/// An earlier terminal ignores the frame and reports the grid cell under the
/// pointer, so a program sends the frame only to a terminal at this version or
/// later and reads a press in the grid cell otherwise.
pub const POOL_POINTER_PROTOCOL: u32 = 41;

/// The first [`PROTOCOL_VERSION`] whose terminal places a pool's pages at the
/// pixel inset that its `pool_region` states.
///
/// An earlier terminal reads the head it knows and places the pages on the
/// region's first cell, so a program states an inset only to a terminal at
/// this version or later.
pub const POOL_INSET_PROTOCOL: u32 = 42;

/// The first [`PROTOCOL_VERSION`] whose terminal dims the window behind the
/// floating boxes by a `scrim`.
///
/// An earlier terminal ignores the frame, so a program that dims the window
/// for a modal on such a terminal shows the window undimmed.
pub const SCRIM_PROTOCOL: u32 = 43;

/// The first [`PROTOCOL_VERSION`] whose terminal draws the text runs and the
/// bars after an `ink` in a color of its palette.
///
/// An earlier terminal ignores the frame and draws each run and bar in the RGB
/// it states, so a program sends an ink only to a terminal at this version or
/// later.
pub const INK_PROTOCOL: u32 = 44;

/// The first [`PROTOCOL_VERSION`] whose terminal draws the rows of a
/// `grid_inset` rect a pixel inset under the rect's first row.
///
/// An earlier terminal ignores the frame and draws every row on its cell, so a
/// program sends the frame only to a terminal at this version or later.
pub const GRID_INSET_PROTOCOL: u32 = 45;

/// The first [`PROTOCOL_VERSION`] whose terminal draws a sketch after a `nudge`
/// at its offset.
///
/// An earlier terminal draws each sketch at its declared place under any
/// nudge, so a program that moves a mark off the cell grid sends it under a
/// nudge only to a terminal at this version or later.
pub const SKETCH_NUDGE_PROTOCOL: u32 = 46;

/// The first [`PROTOCOL_VERSION`] whose terminal draws a `window_stream` span
/// on its window's own screen.
///
/// An earlier terminal ignores the frame and prints the span on the primary
/// screen, so a program sends a span only to a terminal at this version or
/// later.
pub const WINDOW_STREAM_PROTOCOL: u32 = 47;

pub mod command;
pub mod detect;
pub mod frame;
pub mod iterm;
pub mod kitty;
pub mod plain;
pub mod stream;
pub mod window_ipc;
