# Theming

Stoat's colors live in two independent places, because two different programs
draw them:

- The **editor theme** styles everything the stoat editor itself renders --
  text, cursor, selection, gutter, modals, statusline, diffs, syntax
  highlighting. It is written in the `theme NAME { ... }` DSL inside the
  editor's config (`config.stcfg`).
- The **terminal palette** styles what the stoatty terminal draws around and
  underneath its child program: the window background, the 16 ANSI colors any
  program (including a shell) prints with, and the block cursor. It is a
  `[themes.NAME]` table in stoatty's own `config.toml`.

They never overlap. Recoloring the editor does nothing to a shell you run in a
stoatty split, and vice versa. This document covers the editor theme first,
then the terminal palette.

The editor's `config.stcfg` also declares commands. See
[commands.md](commands.md).

## The editor theme

### Where it lives

The built-in default theme is the
`theme ermine_night inherits default_dark { ... }` block of the embedded
`config.stcfg`. It builds on the `theme default_dark { ... }` block at the top
of that file. Your own overrides go in `~/.config/stoat/config.stcfg` (open it
with the `OpenConfig` command, which creates it from the default if it does not
exist). The active theme is chosen by the `theme` setting --
`on init { theme = ermine_night; }` -- and defaults to `ermine_night`.

You never have to copy the whole default. A `theme` block in your config layers
over the built-in one of the same name field by field, so restating a single
scope is enough (see [Layering](#layering-inheritance-and-switching)).

### Anatomy of a theme block

A theme is a named block holding two kinds of statements: palette `let`s that
name colors, and scope settings that style UI elements.

```
theme default_dark {
    let bg     = "#282c34";
    let accent = "#61afef";

    ui.background.bg = bg;
    ui.border.focused.fg = accent;
    ui.cursor = { modifiers: [reversed] };
}
```

### Palette lets

A `let name = <color>;` binds a name to a color. Later statements refer to it by
that bare name. A `let` may reference an earlier `let`, so palettes build in
layers (a base of raw hex colors, then semantic names on top).

Palette resolution runs in two phases across the whole theme: every `let` is
collected first, then every scope setting resolves against the finished palette.
So redefining a palette name -- even in a later block or a user override --
recolors *every* scope that references it, not just the ones written after the
redefinition. A `let`-to-`let` alias still binds to whatever its referent meant
at the point the alias was written.

### Scope settings

A scope setting styles one UI element, named by a dotted scope path. There are
two equivalent forms:

```
ui.text.fg = text;                                   # dotted-field form
ui.cursor  = { fg: black, bg: text, modifiers: [reversed] };   # map form
```

Use the dotted form to set one field; use the map form to set several at once.
A style scope carries up to three fields:

- `fg` -- foreground color.
- `bg` -- background color.
- `modifiers` -- an array of text attributes.

The `ui.panel.*` and `ui.type.*` scopes take other fields, which
[Panel and type metrics](#panel-and-type-metrics) describes.

### Colors

A color field or a `let` value accepts:

- **A named color**: `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`,
  `black`, `white`, `gray` (or `grey`), `dark_gray`, `light_red`,
  `light_green`, `light_yellow`, `light_blue`, `light_magenta`, `light_cyan`,
  and `reset`. Names are case-insensitive and ignore `_`/`-`, so `dark_gray`,
  `darkgray`, and `DarkGray` are the same.
- **A hex string**: `"#rrggbb"`, quoted, exactly six hex digits.
- **An indexed ANSI color**: `"ansi(N)"`, quoted, `N` from 0 to 255.
- **A palette reference**: a bare name resolves against the palette `let`s
  first, then falls back to the named colors above. An unknown name is an
  error.

### Modifiers

The `modifiers` field takes an array of text attributes: `bold`, `italic`,
`underlined` (or `underline`), `reversed` (or `reverse`), `dim`,
`strikethrough` (or `crossedout`/`crossed`), `slowblink`, `rapidblink`, and
`hidden`.

```
ui.heading = { fg: warning, modifiers: [bold] };
syntax.comment = { fg: muted, modifiers: [italic] };
```

### Panel and type metrics

Two scope groups shape the chrome instead of coloring it. A `ui.panel.<role>`
scope sets the frame of one kind of floating panel:

- `radius` -- the corner radius in logical pixels, a whole number from 0 to
  255.
- `shadow` -- the shadow, one of `none`, `drop`, `tucked`, or `overhang`.
- `inset_x` -- the logical pixels taken off each side edge, a whole number from
  0 to 255.
- `above_pools` -- `true` or `false`, whether the role's panels draw above
  every pooled surface. Each frame in stoat sets this flag itself, so the field
  changes no frame.

A `ui.type.<role>` scope sets one text size in its `scale` field, a whole number
from 1 to 65535 in 256ths of a cell, so 256 fills a cell.

A field that a theme leaves unset takes the Ermine value below, so a theme that
sets none of them draws the Ermine chrome. A value that its field does not hold,
such as `radius: 2.5` or an unknown shadow name, fails the theme load.

```
ui.panel.overlay = { radius: 4, shadow: drop };
ui.type.ui.scale = 240;
```

| Scope              | Ermine value                     |
| ------------------ | -------------------------------- |
| `ui.panel.island`  | radius 6, `none`, inset_x 0      |
| `ui.panel.popout`  | radius 4, `overhang`             |
| `ui.panel.overlay` | radius 6, `drop`, above_pools    |
| `ui.type.title`    | 320                              |
| `ui.type.body`     | 256                              |
| `ui.type.ui`       | 232                              |
| `ui.type.caption`  | 216                              |
| `ui.type.small`    | 208                              |
| `ui.type.mode`     | 208                              |

The island frame is flush with a pane's cells, at inset_x 0. Inside stoatty, a
theme that sets `ui.surface.ground` or `ui.surface.chrome` lays the panes out
one chrome column in from each side of the window. That whole-cell margin
carries the gap around a pane, and an inset hides the outer pixels of the
pane's first and last column.

The popout cards over the status bar draw in the `popout` frame. Every modal
and cursor popup, the key hints box, the docks, and the run pane draw in the
`overlay` frame. Tabs, the status bar, the popout cards, the key hints box,
hover text, and walkthrough labels draw at `ui.type.ui`, gutter numbers at
`ui.type.small`, and modal titles at `ui.type.body`. The `ui.type.caption` step
sits between `ui.type.ui` and `ui.type.small`. It is for 11 px chrome text,
such as section headers, banner rows, and small chips.

## Semantic palette groups: the primary knob

The `default_dark` theme defines a base of raw colors and then a semantic layer
on top of them, and `ermine_night` restates both. The semantic names are the
intended retheming knob -- most scopes reference these, not raw hex:

```
let accent  = cyan;      # highlights, focus, key labels
let primary = blue;      # the normal-mode identity color
let success = green;     # additions, ok states
let warning = yellow;    # attention, prompts, picker matches
let danger  = red;       # errors, deletions
let info    = cyan;      # informational accents
let special = magenta;   # distinctive one-off accents
let muted   = dark_gray; # de-emphasized chrome and borders
let subtle  = "#333842"; # faint background washes
let dim     = gray;      # secondary text
let text    = white;     # primary text
```

Because palette resolution is two-phase, overriding one semantic name in your
config recolors everything that references it. To make every accent teal without
touching a single scope line:

```
# ~/.config/stoat/config.stcfg
theme ermine_night {
    let accent = "#14b8a6";
}
```

That one `let` re-tints the focused border, key labels, active badge, and every
other `accent` scope at once.

## Scope fallback

Scope lookups broaden progressively: a request for `a.b.c` tries `a.b.c`, then
`a.b`, then `a`. This matters most for syntax highlighting, where tree-sitter
emits open-ended capture names: a theme that sets only `syntax.keyword` styles
`syntax.keyword.control` and `syntax.keyword.return` too, until it overrides one
specifically. The same rule lets a scope group share a base style and specialize
a few leaves.

## Scope catalog

The typed UI scopes, by group (syntax scopes are open-ended):

- `ui.background` -- the editor's base background, which every pane's content
  clears to.
- `ui.surface.ground` -- the window ground that every frame blanks to, which
  shows in the window margins and the gaps between panes (background). A theme
  that leaves it unset grounds the window on `ui.surface.chrome`, and a theme
  that sets neither grounds it on `ui.background`.
- `ui.surface.chrome`, `ui.surface.overlay` -- the surface tokens for the window
  chrome and for floating overlays (foreground the stroke, background the
  fill). The background of `ui.surface.chrome` inks the chips that sit on the
  ground, such as the git status chip, and seeds the tints of the badges.
- `ui.surface.raised` -- the fill of a row raised inside a floating box, such
  as the hover popup's footer of goto keys. A theme that leaves it unset
  fills the row with the box's own fill.
- `ui.popover` -- the diagnostic popover's box (background the fill,
  foreground the border). Its header names the diagnostic in the severity
  color and its severity in `ui.text.muted`, over a message in `ui.text.dim`.
  A theme that leaves the background unset fills the box a shade darker than
  the editor background, and one that leaves the foreground unset borders it
  in the severity color.
- `ui.text`, `ui.text.muted`, `ui.text.dim`, `ui.text.disabled` -- body text at
  descending emphasis.
- `ui.virtual.wrap` -- the Wrap Mark (U+21B3) that opens each continuation row
  of a soft-wrapped line, two cells before its text. A theme that gives it no
  foreground draws the mark in `ui.text.disabled`.
- `ui.cursor`, `ui.cursor.input` -- the block cursor in a buffer and in an input
  field.
- `ui.cursorline` -- the background of every row of the focused plain
  editor's cursor line, across its gutter. A selection, a search match, or an
  inlay hint on the line keeps its own background. A theme that leaves it
  unset fills no line.
- `ui.selection`, `ui.selection.editor`, `ui.selection.reversed` -- selected
  ranges. The editor lifts text under the `ui.selection.editor` wash toward
  white or black when the two are close in brightness, so selected text stays
  legible in a theme that pairs them.
- `ui.search.match` -- the characters a picker's query matched, in a theme
  that sets no `ui.list.match`.
- `ui.list.selected`, `ui.list.match` -- the selected row of every list and
  the characters its query matched. A theme that leaves `ui.list.selected`
  unset paints each list's row with `ui.selection`, or with
  `ui.selection.reversed` in the commits, rebase, and conflict views. A theme
  that leaves `ui.list.match` unset paints the matches with
  `ui.search.match`. Inside stoatty the selected row of a filter modal's list
  draws as a box with rounded corners. The selected row of every other list
  carries an accent bar at its left edge, in the `ui.border.focused` color.
- `ui.list.current` -- the row of a list that another pane shows, such as the
  file the commits view's diff preview stands on in its files table.
- `ui.list.modified` -- the `M` at the right end of a list row that names a
  file with changes in the work tree, such as a row of the File Finder. Inside
  stoatty, where a filter modal draws as a plate, the mark draws at the
  Caption size. A theme that leaves it unset paints the mark in
  `diff.modified`, which is the look of default_dark.
- `ui.list.dirty` -- the dot at the right end of a list row that names an
  open buffer with unsaved edits, such as a row of the Buffer Finder. Inside
  stoatty the dot is round. A plain terminal shows `●` in this foreground. A
  theme that leaves it unset draws no dot, which is the look of default_dark.
- `ui.chip` -- the chip at the right end of a filter modal's header row that
  names the active scope, such as the file finder's pill of the list on show.
- `ui.highlight.read`, `ui.highlight.write` -- symbol-occurrence highlights.
- `ui.border.focused`, `ui.border.inactive` -- pane and modal borders.
- `ui.run.rule`, `ui.run.prompt.rule` -- the hairlines of a Run pane inside
  stoatty. The foreground of `ui.run.rule` draws the rule under each block of
  the stack, and the foreground of `ui.run.prompt.rule` the rule over the
  prompt. A theme that leaves `ui.run.rule` unset draws no rule under a
  block, and one that leaves `ui.run.prompt.rule` unset draws the prompt's
  rule in the `ui.divider` foreground, as default_dark does.
- `ui.run.kind` -- the Kind Chip at the right of a Parsed Cmd's header in a Run
  pane, such as `cargo test`. The background fills the chip's box and the
  foreground draws its label. A theme that leaves it unset draws the label in
  the `ui.key_label` foreground with no box, as default_dark does.
- `ui.readonly.label`, `ui.readonly.frame` -- the label and the dashed ring
  a read-only editor pane draws inside stoatty. default_dark leaves both
  unset, so its read-only panes draw neither.
- `ui.ruler`, `ui.ruler.limit` -- the hairlines a commit message draws over
  its text inside stoatty, `ui.ruler` after text column 50, where a one-line
  log cuts the subject, and `ui.ruler.limit` after column 72, which no line
  should pass. A theme that leaves `ui.ruler.limit` unset draws it in
  `ui.ruler`. default_dark leaves both unset, so it draws no ruler.
- `ui.blame.column` -- the background of the Blame Column at the left of a
  blamed pane. A theme that leaves it unset fills the column with the
  `ui.surface.raised` background, and with the `ui.background` background
  when that is unset too. default_dark leaves it unset.
- `ui.blame.age.1` through `ui.blame.age.4` -- the foreground of a Blame
  Column run's bar and short sha, by the age of its commit, oldest first. The
  age is a rank among the file's commit times. A theme that leaves one unset
  draws that age in the `ui.text.muted` foreground. default_dark leaves all
  four unset.
- `ui.blame.selected`, `ui.blame.selected.date` -- the runs of the commit
  under the focused pane's cursor in the Blame Column. The foreground draws
  their bars and short shas, the background their surface, and the date
  scope's foreground their dates. Their authors take the `ui.text`
  foreground. A theme that leaves them unset selects with the `ui.text`
  foreground and the `ui.selection` background. default_dark leaves both
  unset.
- `ui.table.header`, `ui.table.header.type` -- the header row of a table
  view's grid. The header's background fills the row, and its foreground and
  modifiers draw the column names. The type scope's foreground draws the Type
  Tag after each name, the kind of value the column holds, or the column's
  DuckDB type in a result whose rows came straight from DuckDB, such as
  `DECIMAL(10,2)`. A theme that leaves the header unset draws the names in
  `ui.text`, bold, on the pane's surface, and one that leaves the type unset
  draws the tags in the header's style. Inside stoatty the header leaves a
  kind out but draws a DuckDB type 5 px after its name, at the Small size.
- `ui.table.row.number` -- the number of each row in a table view's gutter.
  A theme that leaves it unset draws the numbers in `ui.text`.
- `ui.table.row.cursor`, `ui.table.column.cursor` -- the cursor of a focused
  table view's grid. The row scope's background fills the cursor's row, and
  the column scope's background fills its column's header cell and the
  cursor's own cell. A theme that leaves one unset marks that part with no
  fill.
- `ui.table.cell.string`, `ui.table.cell.int`, `ui.table.cell.number`,
  `ui.table.cell.date`, `ui.table.cell.null`, `ui.table.cell.mixed` -- the
  foreground of a table view's cell by what it holds: text, an integer, a
  float or a decimal, a date or a time, a null or no value at all, and a value
  of another kind than most of its column's. A theme that leaves one unset
  draws those cells in `ui.text`. default_dark sets the string and null
  scopes and leaves the other four unset.
- `ui.table.cell.key` -- the foreground of a table view's cell in a key
  column, whose whole numbers never repeat among its first 200 rows, such as
  a row identifier, in a result of two or more rows. A theme that leaves it
  unset draws those cells in `ui.table.cell.int`. default_dark draws them in
  its muted role.
- `ui.table.frame.raw`, `ui.table.frame.raw.label` -- the dashed ring a raw
  table view draws inside stoatty, set in from its pane's island, and the
  Frame Label cut into its top edge, which reads the source's file name,
  `raw`, `gzip` for a compressed file, and `in memory` and `read only`. A
  theme that sets only the ring colors the label too. default_dark leaves both
  unset, so its table views draw neither.
- `ui.table.frame.query`, `ui.table.frame.query.label` -- the light ring a
  table view draws inside stoatty around rows a `distinct`, a `group`, an
  `aggregate`, or a `join` derived, and the Frame Label cut into its top edge,
  which reads `query`, the count of rows once the run ends, and `read only`.
  The status row draws the `query` kind in the label's color. A theme that sets
  only the ring colors the label too. default_dark leaves both unset, so its
  table views draw neither.
- `ui.table.frame.duck`, `ui.table.frame.duck.label` -- the light ring a
  table view draws inside stoatty around rows that each map to one row of a
  DuckDB relation, and the Frame Label cut into its top edge, which reads
  `duckdb`, the database file's name, and the relation. The status row draws
  the `duckdb` kind in the label's color. A theme that sets only the ring
  colors the label too. default_dark leaves both unset, so its table views
  draw neither.
- `ui.table.query` -- the rows of a table view's Query Editor, above its
  grid, as their background. A theme that leaves it unset leaves the query on
  the editor surface, as default_dark does.
- `ui.table.chip.filter`, `ui.table.chip.sort`, `ui.table.chip.scope`,
  `ui.table.chip.step`, `ui.table.chip.set`, `ui.table.chip.sink`,
  `ui.table.chip.close` -- the chips of a table view's chip strip, the row
  under its Query Editor: one per condition of the query's filter, one per key
  of its sort, one per `at` or `flatten`, and one per other step, the set
  scope taking a step that writes the records, such as `set` or `delete`, and
  the sink scope a query's `into`. Each kind's foreground draws its chips'
  labels and its background their boxes, and the close scope's foreground
  draws the mark that ends each chip but a Scope Chip and a Sink Chip, which
  end in none. A Query Editor line that a chip's clause takes stands on its
  kind's background, with a 2 pixel edge in its foreground inside stoatty, for
  a filter condition, a sort key, a writing step, an `into`, and any other
  step but a `take`. An `into` takes the sink scope whether or not its write
  waits. A `from`, `at`, `flatten`, or `take` line keeps the query's surface.
  The head of a query over a JSON, NDJSON, RON, or YAML file draws its chips
  in the same kind scopes, with each close mark in `ui.text.muted`. The filter
  scope's foreground also draws the note that ends the line of a value the
  query's filter found inside a list, such as `items[1] · qty 4 > 3`, with no
  box, and `ui.text.disabled` draws it where a theme leaves that foreground
  unset. The sort scope's foreground also draws the step that holds back the
  rows of a query over a large file, such as `sort holds rows`, in the box that
  says so over the text. A theme that leaves a kind unset draws its labels in
  `ui.text` with no box, and one that leaves the close unset draws the mark in
  its chip's color. default_dark draws every kind in its dim text on its subtle
  surface.
- `ui.table.scan` -- the scan bar that closes the chip row over a JSON, NDJSON,
  RON, or YAML file while the run of its query reads a large file. The
  foreground draws the part of the file that the run has read, and the
  background the whole. The words beside the bar draw in `ui.text.muted`, with
  the sizes read and to read in `ui.text` and the key in `ui.data.strip.key`. A
  theme that leaves the scope unset draws those words alone. default_dark draws
  the part read in its accent color on its subtle surface.
- `ui.table.count` -- the count of the rows a table view's last run kept, such
  as `3 of 10 rows`, near the right end of its chip strip, as its foreground.
  A theme that leaves it unset draws the count in `ui.text.muted`, and
  default_dark draws it in its muted text. A view of a DuckDB relation follows
  the count with how long its last run took, such as `· 3 ms`, in
  `ui.text.muted`.
- `ui.table.strip.rule` -- the rules that part a table view's row count from
  the rest of its chip strip, the hairline ring around each Capability Strip
  entry its source cannot do, and the hairline under its header, as their
  foreground. A theme that leaves it unset draws them in `ui.divider`, and
  default_dark draws them in its subtle color.
- `ui.table.capability.on`, `ui.table.capability.off` -- the entries of a
  table view's Capability Strip, at the right end of its chip strip. What the
  table's source can do draws as a chip in the on scope, and what it cannot
  draws in the off scope's foreground and modifiers, inside stoatty in a
  hairline ring of `ui.table.strip.rule`. Inside stoatty each entry draws as
  a small chip of its own, and an entry the source cannot do is struck
  through whatever the off scope's modifiers. default_dark draws the entries
  it can do as its chips are drawn and the others struck through in its dim
  text.
- `ui.table.tree.key`, `ui.table.tree.note` -- the foregrounds of a table
  view's tree, the keys of fields and lists' elements, and the schema notes
  that flag a key only some records hold or a value of another type than its
  key's usual one. A theme that leaves either unset draws it in `ui.text`, as
  a record's own row reads its place either way. default_dark draws keys in
  its accent and leaves the notes unset.
- `ui.table.tree.tag`, `ui.table.tree.tag.struct`, `ui.table.tree.tag.enum`,
  `ui.table.tree.tag.tuple`, `ui.table.tree.tag.alias` -- the chips after
  the key of a table view's tree row, with the foreground for the word and
  the background for its box. A RON struct reads `struct`, an enum variant
  `enum`, and a tuple `tuple`, each in its own scope. A YAML node under an
  anchor reads `&anchor` and an alias or a merge key `*alias`, both in the
  alias scope, and a document of a YAML stream reads `doc` in
  `ui.table.tree.tag`, which the four narrower scopes fall back to. A theme
  that leaves them unset draws the word in `ui.text` with no box.
  default_dark sets only `ui.table.tree.tag`, its dim text on its subtle
  surface.
- `ui.table.tree.variant` -- the foreground of a variant's name, such as
  `Drop` or `Some`, and of the word `None` inside the value of a table
  view's tree row. A RON variant's or tuple's value draws each other part
  in the color of its kind, a number in `ui.table.cell.int` and a string in
  `syntax.string`. Its brackets and commas draw in `ui.table.cell.null`, as
  does the alias a YAML merge key reads. A theme that leaves it unset draws
  names in `ui.text`. default_dark draws them in its warning yellow.
- `ui.table.detail` -- the block under an open row of a table view's grid,
  which lists the fields, elements, and keys of the row's nested values. Its
  background fills the block and its foreground draws the accent along the
  block's left and the `+ column` the cursor's detail row offers. A theme that
  leaves it unset draws the block on the pane's surface with no accent and
  `+ column` in the text color. default_dark lays the block on its subtle
  surface with its accent.
- `ui.table.view.on`, `ui.table.view.off` -- the `tree` and `table` chips
  after the word `view` in the chip strip of a JSON, NDJSON, RON, or YAML
  file's table view, the shown layout's in the on scope and the other's in
  the off scope, each with the foreground for its name and the background for
  its box.
  Inside stoatty the two boxes join into one with rounded outer corners.
  default_dark lays both on its subtle surface, the shown one in its text
  color and the other in its dim text.
- `ui.table.flatten.rule`, `ui.table.flatten.parent`, `ui.table.flatten.item`,
  `ui.table.flatten.string` -- the foregrounds of the table that shows in place
  of a JSON, NDJSON, RON, or YAML file's text while the query over it ends in a
  `flatten` with no `set`. The rule is the line under its header, which only
  stoatty draws, and an unset one draws nothing. The item scope colors the
  header of a column whose values stand inside a list of the record, and the
  parent scope every other header, such as that of a field of the record that
  each of its rows repeats. A string shows in its quotes in the string scope, a
  number of any kind in `ui.table.cell.int`, a null in `ui.table.cell.null`, and
  a date in `ui.table.cell.date`. The line under the rows reads in
  `ui.text.muted`. The cursor fills its row in the background of
  `ui.table.row.cursor` and its cell in that of `ui.table.column.cursor`, and
  leaves the header as it is. The editor over a cell fills the cell in the
  background of `ui.table.query` and draws what is typed in `ui.text`. A theme
  that leaves the parent, the item, or the string scope unset draws that text in
  `ui.text`. default_dark draws the four in its subtle, muted, accent, and
  success colors.
- `ui.table.catalog.database`, `ui.table.catalog.view` -- the foregrounds of
  the database's name and of each view's name in the catalog panel a table
  view of a `.duckdb` file shows at its left. A theme that leaves either unset
  draws it in `ui.text`, as a table's name reads. Schemas read in
  `ui.text.muted`, each row's label in `ui.text.disabled`, or in
  `ui.text.muted` when that is unset, and the selected row fills with the
  `ui.selection` background. default_dark draws the database in its accent
  and views in its special color.
- `ui.table.catalog.created` -- the foreground of the name of each table in a
  catalog panel that a write from the panel's view made, whose label ends in
  `new`. A theme that leaves it unset draws the name in `ui.text`.
  default_dark draws it in its success color.
- `ui.table.catalog.files` -- the foreground of the `files` heading over the
  workspace's raw data files that the catalog panel lists under the
  database's relations. A theme that leaves it unset draws the heading in
  `ui.text`. Each file's path draws in `ui.text.dim`. default_dark draws the
  heading in its warning color.
- `ui.table.catalog.key` -- the foreground of each key the foot of the
  catalog panel lists under its rows. A theme that leaves it unset draws the
  keys in `ui.text`. The words after each key read in `ui.text.muted`, and the
  rule over the foot in `ui.divider`, or in `ui.border.inactive` when that is
  unset. default_dark draws the keys in its accent.
- `ui.pane_picker.badge` -- the digit badge the Pane Picker draws on each
  pane it reaches: the background is the fill, and the foreground is the
  digit and the border. A theme that leaves it unset fills the badge with the
  `ui.statusbar.focused` background and inks it with the `ui.background`
  background.
- `ui.divider` -- the faint track a meter fills over, such as the stat bar of
  a file row in the commits view.
- `ui.hidden_run`, `ui.hidden_run.label`, `ui.hidden_run.path`,
  `ui.hidden_run.live` -- the row that stands for a run of lines an editor
  leaves out, such as the records a query drops. `ui.hidden_run`'s background
  fills it across the pane, and a foreground hatches it as `diff.fold`'s does.
  `ui.hidden_run.label`'s foreground is the row's text. `ui.hidden_run.path`'s
  foreground is the lead of that text, the path of the value under the row.
  `ui.hidden_run.live`'s foreground is the lead of a row above the matches of a
  query that still finds records. A theme that leaves either unset draws that
  lead in the color of the text after it. default_dark leaves
  `ui.hidden_run.path` unset and draws the live lead in its success color.
- `ui.commit_tray`, `ui.commit_tray.branch`, `ui.commit_tray.thumb` -- the
  Commit Context tray at the foot of a commit message, `ui.commit_tray`'s
  background its surface, `ui.commit_tray.branch`'s foreground the branch
  name on its branch row, and `ui.commit_tray.thumb`'s foreground the thumb
  of a commit list longer than its window. A theme that leaves
  `ui.commit_tray` unset draws the tray on the editor surface, one that
  leaves `ui.commit_tray.branch` unset draws the name in `ui.text`, and one
  that leaves `ui.commit_tray.thumb` unset draws the thumb in
  `ui.text.muted`. default_dark leaves all three unset.
- `ui.modal.help`, `ui.modal.hints`, `ui.modal.palette`, `ui.modal.picker`
  -- per floating modal, the border hue (foreground) and the box surface
  (background). A modal style with no background keeps the window ground. The
  cursor popups and the small pickers share `ui.modal.hints`.
- `ui.modal.hints.card` -- the which-key hints box. Under stoatty it draws as
  a borderless card docked on the status bar, so only its background shows,
  as the card's fill. In cells its foreground is the border hue. A theme that
  leaves it unset gives the box `ui.modal.hints`.
- `ui.modal.footer` -- the key line a modal ends in, with its key hints.
  Inside stoatty a filter modal draws as a plate on the window ground, and its
  key line draws on that ground with no fill.
- `ui.modal.label` -- the name a filter modal's header row starts with, such
  as `Files`. A theme that leaves it unset draws the name in the bold
  `ui.text.dim`. default_dark leaves it unset.
- `ui.modal.scrim` -- the overlay a boxed modal lays over the window behind
  it, as its background. A stoatty that draws a scrim lays it from the bottom
  of the tab bar down at the `ui.modal_scrim` alpha, and the modal's box stays
  clear. A theme that leaves it unset, a terminal that draws no scrim, and a
  `ui.modal_scrim` of 0 fade each pane toward `ui.background` by
  `ui.modal_dim` instead. default_dark leaves it unset.
- `ui.completion.kind.function`, `ui.completion.kind.constant`,
  `ui.completion.kind.module`, `ui.completion.kind.variable`,
  `ui.completion.kind.keyword` -- the badge that leads a completion row, a
  glyph (foreground) on a tinted cell (background). Methods take the function
  badge, enums, classes, and structs take the constant badge, and fields take
  the variable badge. An item of any other kind leaves the cell blank.
- `ui.prompt`, `ui.key_label`, `ui.heading`, `ui.error`, `ui.message.error`,
  `ui.message.info`, `ui.message.success` -- chrome accents.
  `ui.message.error` colors a status message, and `ui.message.info` colors a
  plain one, such as the text of a `Notify` step. `ui.message.success` colors
  the report of a command run that worked. A theme that leaves
  `ui.message.info` or `ui.message.success` unset draws that kind as
  `ui.message.error`.
- `ui.cmd.cwd`, `ui.cmd.prompt` -- the directory that leads a Cmd Line, such
  as the command palette's header row, and the U+276F prompt glyph after it.
  Unset, the directory takes `ui.key_label` and the glyph takes
  `ui.text.dim`.
- `ui.cmd.command`, `ui.cmd.ghost` -- a command token that a Cmd Line's input
  names, such as the `o` of `o src`, and the ghost after it, the rest of the
  command's name that the user did not type. The ghost is display only: the
  input, Tab, and Enter never see it. Unset, the token takes `ui.text`, and
  no ghost draws.
- `ui.cmd.action` -- the name of an internal action, one with no alias and
  no command name of its own. The scope also styles the typed `action` token
  that opens their list in the command palette. Unset, both draw as a
  command's name and token do.
- `ui.cmd.source.builtin`, `ui.cmd.source.config`, `ui.cmd.source.cli`,
  `ui.cmd.source.script`, `ui.cmd.source.internal` -- the Source Tag that ends
  a command palette row and names where its command comes from, its label
  (foreground) on its box (background). Unset, the row draws no tag.
- `ui.cmd.flag.value` -- the value name of a flag row, such as `<GLOB>`, in
  the argument entry of a command that wraps a tool. Unset, the name takes
  `ui.text.muted`.
- `ui.toggle.active`, `ui.toggle.inactive` -- the on and off marks beside a
  toggle's key in the key hints box.
- `ui.hints.submenu` -- the label of a key hints row whose keys open a
  submenu, the row that reads `+name`. Unset, the label takes
  `ui.key_label`.
- `ui.badge.active`, `ui.badge.complete`, `ui.badge.error` -- transient status
  badges.
- `ui.job.running`, `ui.job.ok`, `ui.job.failed`, `ui.job.stopped` -- the
  state of a Job, a Cmd moved to the Job Tray: the mark and the status of its
  Stub in the Run pane, the bar beside the Stub's rows, and the mark of its
  Tray Chip in the tab bar. Unset, the four take `ui.statusline.run`,
  `ui.badge.complete`, `ui.badge.error`, and `ui.text.muted`.
- `ui.job.chip` -- the box of a Tray Chip, which marks a Job at the right end
  of the tab bar, in its background. Unset, the box takes the background of
  `ui.surface.raised`, and then of `ui.chip`.
- `ui.tag.rust`, `ui.tag.markdown`, `ui.tag.config`, `ui.tag.c` -- the color
  of the extension of a Rust, Markdown, config, or C file in a tab, a status
  row, a file header of the changes view, and a finder row. A theme that leaves
  `ui.tag.c` unset keeps a C file's extension in the style of its name, which
  is the look of default_dark.
- `ui.tag.data`, `ui.tag.data.config`, `ui.tag.data.jsonc`,
  `ui.tag.data.ndjson` -- the color of the extension of a data file in the same
  places, whether the file shows in Data View or as text. `ui.tag.data` colors
  CSV, TSV, JSON, and JSON5, `ui.tag.data.config` colors RON and YAML,
  `ui.tag.data.jsonc` colors JSON with comments, and `ui.tag.data.ndjson`
  colors NDJSON and JSON Lines. Unset, the last three take `ui.tag.data`.
- `ui.panel.*`, `ui.type.*` -- panel frames and text sizes, set by the fields in
  [Panel and type metrics](#panel-and-type-metrics).
- `ui.walkthrough.focus`, `ui.walkthrough.card`, `ui.walkthrough.marker1`
  through `marker6` -- a walkthrough stop's hand-drawn marks: the focus mark and its
  connector, the narration card and label boxes (foreground the stroke,
  background the fill), and the annotation colors, which cycle through the six
  and color each annotation's label box, its connector, and its code while the
  reader is on it.
- `ui.statusbar.focused`, `ui.statusbar.unfocused`, `ui.mode_label` -- the
  docked status bar and its mode chip.
- `ui.statusbar.separator` -- the hairline along the top of the status bar
  and the tab bar. A theme that leaves it unset draws `ui.border.inactive`.
- `ui.statusbar.unstaged`, `ui.statusbar.staged` -- the status bar's counts of
  the focused file's unstaged and staged hunks.
- `ui.statusbar.clean` -- the status bar's clean mark, which its repo segment
  shows when the repository holds no staged, unstaged, or untracked change.
- `ui.statusbar.held` -- the label a status row gives a buffer that a command
  waits on, such as `for git commit`. A theme that leaves it unset draws the
  label in `ui.message.info`, and with that unset too in the row's own color.
  default_dark leaves both unset.
- `ui.statusbar.global` -- the `global` tag that starts a Global Pane's
  status row, its text in the foreground on a chip in the background. A
  focused Global Pane's row keeps the mode chip first and the tag after it.
  A theme that sets the key with no background draws the tag as text with no
  chip.
- `ui.pane.global.border` -- the ring around a Global Pane, in its
  foreground. Without islands, the rule left of a window's global column
  takes it. A theme that leaves it unset draws no ring, and the rule in
  `ui.border.inactive`.
- `diff.staged`, `diff.unstaged`, `diff.untracked` -- the gutter's Status Lane,
  the bar beside each changed row that says whether the index holds the change
  or git tracks the file at all. A theme that leaves `diff.untracked` unset
  paints an untracked file's rows in `diff.unstaged`.
- `ui.tabbar.toggle.active`, `ui.tabbar.toggle.inactive` -- the `files` and
  `changes` chips at the right of the tab bar while a diff view or a changes
  view has the focus, the chip of the focused view's layout active. A chip
  takes the tab bar's colors where its scope leaves them unset. A chip's
  background fills its box where it differs from the tab bar's.
- `ui.tabbar.name` -- the workspace name that leads the tab bar, in its
  foreground. A theme that leaves it unset draws the name in the text color
  of `ui.tabbar.inactive`.
- `ui.tabbar.window.focused`, `ui.tabbar.window.unfocused` -- the Window Chip
  that follows the workspace name while more than one window is open, reading
  `W<order> <name>`. The window that holds the focus takes the first, every
  other window the second. Unset, they draw as `ui.tabbar.active` and
  `ui.tabbar.inactive`.
- `ui.tabbar.rule` -- the rule before the tabs, in its foreground. Unset, it
  draws in `ui.border.inactive`.
- `ui.statusline.<mode>` -- the mode chip color per editor mode (`normal`,
  `insert`, `select`, `prompt`, `run`, `commits`, `rebase`, `reword`,
  `conflict`, `review`, `submode`, `default`).
- `diff.added`, `diff.deleted`, `diff.modified`, `diff.moved`, `diff.context`,
  `diff.current_hunk` -- the diff and review views.
- `diff.kind.modified`, `diff.kind.moved`, `diff.kind.untracked`,
  `diff.kind.new`, `diff.kind.deleted` -- the File Kind Tag that names a
  changed file's kind in a changes view's File Header: the tag's text
  (foreground) on its rounded box (background). An unset scope draws the text
  alone, in the foreground of `diff.modified`, `diff.moved`, `diff.added`, or
  `diff.deleted`.
- `diff.kind.merged` -- the tag that replaces the File Kind Tag of a modified
  file that a merge in progress changed clean, as the kind scopes draw a tag.
  An unset scope draws the text alone, in the foreground of
  `vcs.conflict.theirs`.
- `diff.fold` -- the fill (background) of a changes view's fold row, the row
  that names how many unchanged lines a fold hides. The row's text takes
  `ui.text.muted`. A foreground stripes the fill with a 135 degree hatch in
  that color under stoatty, and fills the cells solid in a plain terminal.
- `diff.fold.button` -- a fold row's Fold Buttons at the row's left: the arrow
  glyph (foreground) on its square box (background). An unset scope takes
  `diff.fold`'s colors.
- `diff.fold.range` -- the foreground of a fold row's line range after its
  count, the first and the last line the fold hides. A split diff ends the
  count and the range against the divide.
- `diff.scope.keyword`, `diff.scope.name`, `diff.scope.separator` -- the
  foregrounds of the Scope a changes view's fold row names past the divide,
  the chain of items that hold the hunk below the fold, such as `impl Panel`
  then `fn modal_frame`. Each item's keyword and name take the first two. The
  `U+203A` mark between items takes the third, as do the `end of file` and
  `content unchanged` labels. The Scope takes no box of its own.
- `diff.reveal` -- the mark on the rows an expand just opened in the changes
  view: a lane at each side's left edge (foreground) over a tint across the
  row (background). The mark holds for 0.6 s and then fades out over 0.4 s.
- `diff.absent` -- the fill (background) of a split diff row's empty half,
  where the row holds a line on the other side alone: a removed line's live
  half, or an added line's base half. A foreground hatches it as
  `diff.fold`'s does.
- `ui.minimap.shape`, `ui.minimap.shape.comment` -- the grey (foreground) of
  a minimap row that draws the outline of its band of code, for a file whose
  strip rows each stand for many lines, and of a band that is mostly
  comments.
- `ui.minimap.rule` -- the hairline (foreground) a minimap draws above the row
  where a top-level item starts.
- `ui.minimap.diff.text` -- the gray (foreground) of every text run on a diff
  view's strip. The changed parts of its rows take Change Marks in
  `diff.added`, `diff.deleted`, and `vcs.conflict.mark`.
- `ui.minimap.rail` -- the rail beside a minimap strip whose file does not fit
  it: the part of the file the strip covers (foreground) on the rail's ground
  (background).
- `ui.diagnostic.error`, `ui.diagnostic.warning`, `ui.diagnostic.info`,
  `ui.diagnostic.hint` -- LSP diagnostic severities.
- `vcs.conflict.*`, `vcs.commit.*`, `vcs.rebase.*` -- merge conflicts, the
  commit log, and the interactive-rebase todo.
- `vcs.lane.1` to `vcs.lane.6` -- the colors the commit graph's lanes cycle
  through. A lane the theme leaves unset takes a built-in color.
- `vcs.commit.parent`, `vcs.commit.parent.merged` -- the chips that name a
  commit's parents in the commits view's detail header: the first parent,
  then the branches a merge brings in.
- `vcs.commit.row.added`, `vcs.commit.row.removed` -- the backgrounds of the
  lines a commit added and removed, in the commits view's preview. A theme
  that leaves them unset tints no row.
- `vcs.commit.prefix` -- the conventional prefix of a commit subject, such as
  `feat(stoat_kit):`, on the Commit Context tray's recent commits. A theme
  that leaves it unset draws the prefix in `vcs.commit.summary`.
- `vcs.ref.head`, `vcs.ref.remote`, `vcs.ref.tag` -- the badges beside a
  commits list row: HEAD and its branch, a remote-tracking branch, and a tag.
  A local branch's badge takes its lane's color instead. Inside stoatty a
  remote or tag badge also carries a hairline frame, in its color mixed
  toward `ui.background`.
- `vcs.conflict.band`, `vcs.conflict.chip`, `vcs.conflict.ghost`,
  `vcs.conflict.head`, `vcs.conflict.mark` -- the three-way merge view: an
  unresolved chunk's merged rows (background) and their bar (foreground), the
  chip on a chunk's first merged row, the ancestor's text in the merged column,
  the merged column's header cell, and the mark on a conflicted file's tab.
  The `vcs.conflict.ours` and `vcs.conflict.theirs` backgrounds tint the two
  side columns. `vcs.conflict.chip.ours` and `vcs.conflict.chip.theirs` color
  the chip of a run the merge takes from that side, or of a chunk resolved to
  it, and fall back to the side's own scope. A press on an open chunk's chip
  offers three pick buttons in those two scopes and `vcs.conflict.chip.both`,
  which falls back to `diff.fold.button`. `vcs.conflict.tag` colors the
  File Header's tag while the shown file holds an open conflict, and
  `vcs.conflict.tag.resolved` once it holds none. They fall back to
  `vcs.conflict.chip` and `vcs.conflict.chip.ours`. During a merge a changes
  view's File Header tags each conflicted file in `vcs.conflict.tag` too, and
  there an unset scope draws the text alone, in the foreground of
  `vcs.conflict.header`. The ermine_night theme sets these, and default_dark
  leaves them unset.
- `vcs.merge.banner`, `vcs.rebase.banner` -- the banner row of a merge in
  progress and of a rebase paused on a conflict.
- `vcs.checkout.banner` -- the banner row under the tab bar that names a blame
  checkout until its return. A theme that leaves it unset draws the banner in
  the `ui.badge.active` foreground on the window ground.
- `vcs.status.conflicted` -- the conflicted section of the git status panel,
  its head and its rows' bars. `vcs.status.staged` colors the commit key of
  the panel's banner and the note of a resolved row. The staged, unstaged, and
  untracked sections read `diff.staged`, `diff.unstaged`, and
  `diff.untracked`, and a theme that leaves `diff.untracked` unset paints the
  untracked section in `diff.unstaged`. `vcs.status.band.conflicted`,
  `.staged`, `.unstaged`, and `.untracked` tint the band behind each section's
  head by their background, and a theme that leaves one unset draws that head
  with no band. `vcs.status.chip.conflicted`, `.staged`, `.unstaged`, and
  `.untracked` color the chip of a file's section in its File Header in the
  git status stack, and a theme that leaves one unset draws the chip's
  text alone in the section's color. Each row's File Kind Tag reads the `diff.kind.*` scope of its
  kind, as the commit tray's tags do, and an unmerged row's tag reads
  `vcs.conflict.chip`.
- `chat.*` -- the agent chat panel.
- `syntax.*` -- tree-sitter highlight captures (open-ended, with the fallback
  above).

## Layering, inheritance, and switching

**Layering.** The embedded `config.stcfg` is always the base. A `theme` block in
your user config with the same name overlays it field by field, so you restate
only what you change. A theme whose name exists only in your config resolves too
-- there is no need to redeclare the built-in.

**Inheritance.** A theme may extend another with `inherits`:

```
theme midnight inherits default_dark {
    let accent = "#c678dd";
    ui.background.bg = "#1b1d23";
}
```

The parent's blocks resolve first and the child's `let`s and scopes override
them, propagating through the two-phase palette. Chains resolve to any depth; a
missing parent or an inheritance cycle is a load error, and the theme falls back
to empty.

**Switching at runtime.** The `:SetTheme <name>` command re-resolves and applies
a theme without restarting. Typing `:SetTheme ` and a space opens a completion
list of the loaded theme names. An unknown name keeps the current theme and
reports a message.

## The stoatty terminal palette

stoatty -- the terminal that hosts the editor -- has its own, separate color
config: `stoatty.toml` in the repo root as the built-in default, overlaid by
`~/.config/stoatty/config.toml`. As with the editor config, a user file
overrides only the fields it sets; everything else keeps the default.

The palette is a named `[themes.NAME]` table, selected by the top-level `theme`
setting. The default is `ermine_night`, the name of the editor's default theme
too, which stoatty also exports as `STOAT_THEME` so a child editor follows the
terminal:

```toml
# ~/.config/stoatty/config.toml
theme = "zed"

[themes.zed]
background = "#282c34"
foreground = "#abb2bf"
cursor     = "#74ade8"
black = "#282c34"
red   = "#e06c75"
green = "#98c379"
# ... the rest of the 16 ANSI colors, plus bright_* variants
```

Every value is a `#rrggbb` hex string, and an omitted slot keeps the built-in
default. This palette governs the terminal surface: the window background and
foreground, the block cursor, and the 16 ANSI colors that any child program --
a shell, a pager, or the editor's own ANSI output -- prints with. It has no
effect on the editor theme's semantic scopes, which resolve entirely from
`config.stcfg`.
