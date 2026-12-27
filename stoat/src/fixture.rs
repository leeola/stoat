//! Deterministic on-disk git fixtures for manual runs and integration tests.
//!
//! Exercising the real [`crate::host::LocalGit`] path (discovery, status, head
//! content, commit walks) needs an actual git repository on disk. The in-memory
//! fakes cannot stand in for libgit2. This module materializes named
//! repositories whose history is byte-for-byte reproducible. Every commit is
//! authored with a pinned signature and clock, and no gitconfig is consulted,
//! so the resulting SHAs are identical across runs and machines.
//!
//! That stability is what lets integration tests assert against concrete commit
//! shas, and lets a `--fixture <name>` run reproduce the same working-tree
//! state every time.
//!
//! Gated behind the non-default `fixture` feature so production builds carry no
//! test-scaffolding code.

use crate::{
    host::{DuckError, DuckHost, LocalDuck},
    table::scan::ScanLimits,
    walkthrough::Walkthrough,
};
use flate2::{Compression, write::GzEncoder};
use git2::{Commit, Repository, RepositoryInitOptions, Signature, Time, build::CheckoutBuilder};
use snafu::{ResultExt, Snafu};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
use stoat_state::test_fixture::table::{
    FORMATS_RON, FORMATS_YAML, SALES_HEAD, SALES_WORK, SETTINGS_HEAD, SETTINGS_WORK,
};

mod json_query_errors;
mod json_query_large;
mod walkthrough;

pub mod harness;

pub use harness::LiveHarness;

/// Unix epoch seconds for the first commit's author/committer clock. Each
/// subsequent commit advances by one second, keeping the timeline monotonic
/// while fully determined by commit order rather than wall-clock time. A
/// commit through [`FixtureRepo::commit_as`] signs at its own time instead.
const FIXTURE_EPOCH: i64 = 1_700_000_000;

const FIXTURE_AUTHOR: &str = "stoat fixture";

const FIXTURE_EMAIL: &str = "fixture@stoat.invalid";

const STAGED_HEAD: &str = "\
1 alpha
2 bravo
3 charlie
4 delta
5 echo
6 foxtrot
";

const STAGED_WORK: &str = "\
1 alpha
2 bravo
3 charlie
4 delta changed
5 echo
6 foxtrot
";

const UNSTAGED_HEAD: &str = "\
1 one
2 two
3 three
4 four
5 five
6 six
";

const UNSTAGED_WORK: &str = "\
1 one
2 two
3 three
4 four changed
5 five
6 six
";

const DIFF_MODIFIED_STAGED_HEAD: &str = "\
1 modified-staged
2 original line
3 tail
";

const DIFF_MODIFIED_STAGED_WORK: &str = "\
1 modified-staged
2 staged edit
3 tail
";

const DIFF_MODIFIED_UNSTAGED_HEAD: &str = "\
1 modified-unstaged
2 original line
3 tail
";

const DIFF_MODIFIED_UNSTAGED_WORK: &str = "\
1 modified-unstaged
2 unstaged edit
3 tail
";

const DIFF_DELETED_STAGED: &str = "staged deletion: removed from index and tree\n";

const DIFF_DELETED_UNSTAGED: &str = "unstaged deletion: removed from working tree only\n";

const DIFF_RENAMED: &str = "content carried across a staged rename\n";

const DIFF_ADDED_STAGED: &str = "freshly added and staged file\n";

const DIFF_UNTRACKED: &str = "untracked working-tree file\n";

const DIFF_HUNKS_HEAD: &str = "\
01 alpha
02 bravo
03 charlie
04 delta
05 echo
06 foxtrot
07 golf
08 hotel
09 india
10 juliet
11 kilo
12 lima
13 mike
14 november
15 oscar
16 papa
17 quebec
18 romeo
19 sierra
20 tango
";

const DIFF_HUNKS_WORK: &str = "\
01 alpha
02 bravo
03 charlie edited
04 delta
05 echo
06 foxtrot
07 golf
08 hotel
09 india
10 juliet
11 kilo
12 lima
13 mike
14 november
15 oscar
16 papa
17 quebec edited
18 romeo
19 sierra
20 tango
";

const MANY_FILES_STAGED: &[(&str, &str, &str)] = &[
    ("src/alpha.txt", "alpha original\n", "alpha staged edit\n"),
    ("src/bravo.txt", "bravo original\n", "bravo staged edit\n"),
    (
        "docs/charlie.txt",
        "charlie original\n",
        "charlie staged edit\n",
    ),
    ("docs/delta.txt", "delta original\n", "delta staged edit\n"),
    ("config/echo.txt", "echo original\n", "echo staged edit\n"),
];

const MANY_FILES_UNSTAGED: &[(&str, &str, &str)] = &[
    (
        "src/foxtrot.txt",
        "foxtrot original\n",
        "foxtrot unstaged edit\n",
    ),
    ("src/golf.txt", "golf original\n", "golf unstaged edit\n"),
    (
        "docs/hotel.txt",
        "hotel original\n",
        "hotel unstaged edit\n",
    ),
    (
        "config/india.txt",
        "india original\n",
        "india unstaged edit\n",
    ),
    (
        "config/juliet.txt",
        "juliet original\n",
        "juliet unstaged edit\n",
    ),
];

const MANY_FILES_CLEAN: &[(&str, &str)] = &[
    ("src/kilo.txt", "kilo unchanged\n"),
    ("docs/lima.txt", "lima unchanged\n"),
];

const HISTORY_API: &str = "\
GET /api/health
GET /api/version
";

const HISTORY_APP: &str = "\
name = fixture
port = 8080
";

const HISTORY_CI: &str = "\
steps:
  - build
  - test
";

const HISTORY_TESTS: &str = "\
test health
test version
";

const CONFLICT_BASE: &str = "\
1 shared header
2 middle line
3 shared footer
";

const CONFLICT_OURS: &str = "\
1 shared header
2 ours edit
3 shared footer
";

const CONFLICT_THEIRS: &str = "\
1 shared header
2 theirs edit
3 shared footer
";

const REBASE_BASE: &str = "base module\n";

const REBASE_DEPLOY: &str = "deploy pipeline\n";

const REBASE_DOCS: &str = "documentation\n";

const REBASE_PARSER: &str = "parser stage\n";

const REBASE_LEXER: &str = "lexer stage\n";

const REBASE_AST: &str = "ast nodes\n";

const RUST_LSP_CARGO: &str = r#"[package]
name = "fixture-rust-lsp"
version = "0.1.0"
edition = "2021"

[workspace]
"#;

const RUST_LSP_MAIN: &str = r#"struct Greeter {
    name: String,
}

impl Greeter {
    fn greet(&self) -> String {
        format!("hello, {}", self.name)
    }
}

fn main() {
    let unused = 1;
    let greeter = Greeter {
        name: "world".to_string(),
    };
    println!("{}", greeter.greet());
}
"#;

const RUST_DIFF_MAIN_HEAD: &str = r#"mod util;

struct Greeter {
    name: String,
}

impl Greeter {
    fn greet(&self) -> String {
        format!("hello, {}", self.name)
    }
}

fn main() {
    let greeter = Greeter {
        name: "world".to_string(),
    };
    println!("{}", util::shout(&greeter.greet()));
}
"#;

const RUST_DIFF_MAIN_WORK: &str = r#"mod util;

struct Greeter {
    name: String,
}

impl Greeter {
    fn greet(&self) -> String {
        format!("hey there, {}", self.name)
    }
}

fn main() {
    let greeter = Greeter {
        name: "world".to_string(),
    };
    println!("{}", util::shout(&greeter.greet()));
}
"#;

const RUST_DIFF_UTIL_HEAD: &str = r#"pub fn shout(text: &str) -> String {
    text.to_uppercase()
}
"#;

const RUST_DIFF_UTIL_WORK: &str = r#"pub fn shout(text: &str) -> String {
    emphasize(&text.to_uppercase())
}

fn emphasize(text: &str) -> String {
    format!("{text}!")
}
"#;

const RUST_DIFF_GITIGNORE: &str = "/target\n";

/// The five files the `deep-paths` fixture commits, one line each.
///
/// A finder row 50 cells wide gives a label 47 cells, so the first two paths
/// fit a row and the last three wrap. The 71-char and 75-char paths wrap onto
/// two rows, and the 161-char path onto six. Each query the scenes type picks
/// a known set of them. `z` matches the 161-char path alone, `v` the three
/// long paths, and `q` the `q/` path alone.
const DEEP_PATHS: &[(&str, &str)] = &[
    ("src/main.rs", "fn main() {}\n"),
    (
        "q/render/editor/minimap/emit/quick_marker.rs",
        "pub fn quick_marker() {}\n",
    ),
    (
        "docs/design/ermine/diff-views/moved-and-new-files/scene-decision-log.md",
        "# Scene decision log\n",
    ),
    (
        "stoat/src/workspace/session_persistence/migrations/v4_split_scene_layout.rs",
        "pub fn migrate() {}\n",
    ),
    (
        "vendor/github.com/tree-sitter-grammars/tree-sitter-markdown/\
         tree-sitter-markdown-inline/src/generated/scanner/\
         scene_external_scanner_state_serialization_tables.c",
        "int tables;\n",
    ),
];

/// The markdown changelog the `read-only` fixture commits gzipped, long enough
/// to fill every row of a 50-row scene.
const READ_ONLY_CHANGELOG: &str = "\
# 3.2.1 (2024-09-08)

This is a patch release that fixes a crash when an index file is cut short
mid-write. Every user of 3.2.0 gets the fix with the upgrade.

Bug fixes:

* [BUG #412](https://example.invalid/brine/issues/412):
  Fix a crash when `brine verify` reads a truncated index.
* [BUG #409](https://example.invalid/brine/issues/409):
  Keep file modes when `brine pack` copies an executable.

Miscellaneous:

* Drop the `legacy-hash` feature, which no build has used since 2.0.


# 3.2.0 (2024-06-14)

This is a minor release with new flags and a faster archive walk. The walk
skips directories that an ignore file excludes before it opens them.

Feature enhancements:

* Add `--since` to `brine log`, which filters entries by date.
* [FEATURE #377](https://example.invalid/brine/issues/377):
  Read ignore rules from `.brineignore` in every parent directory.
* [FEATURE #381](https://example.invalid/brine/pull/381):
  Print sizes with binary prefixes, such as `41 KiB`.

Bug fixes:

* [BUG #366](https://example.invalid/brine/issues/366):
  Stop `brine diff` from reading a symlink target twice.
* [BUG #371](https://example.invalid/brine/issues/371):
  Report a missing archive as an error, not as an empty one.


# 3.1.0 (2024-02-02)

This release adds compressed archives. Each entry is one gzip member, so a
reader that knows gzip but not brine reads every entry.

Feature enhancements:

* Add `--compress` to `brine pack`, with levels from 1 to 9.
* [FEATURE #340](https://example.invalid/brine/issues/340):
  Read archives that an older brine wrote without a checksum.

Bug fixes:

* [BUG #352](https://example.invalid/brine/issues/352):
  Fix the progress bar, which counted directories as files.


# 3.0.0 (2023-11-20)

This is a major release. The index format changes, and `brine migrate`
converts an index from 2.x. Read the upgrade notes before you upgrade,
because brine 2.x does not open a 3.x index.
";

/// The csv the `data-view` fixture commits plain and gzipped.
///
/// It holds the header and the ten orders the table tests read, then 49 more,
/// so its Text runs the Data View boards' 60 lines.
const DATA_VIEW_SALES_CSV: &str = "\
order_id,date,region,product,qty,revenue,rep
10241,2026-10-13,west,stoat tee,6,144.00,ada
10242,2026-10-12,west,ermine mug,9,126.00,rue
10243,2026-10-03,south,ermine mug,4,56.00,mo
10244,2026-10-03,south,stoat tee,2,48.00,ada
10245,2026-10-31,east,ermine mug,10,140.00,sol
10246,2026-10-31,west,den lamp,11,649.00,rue
10247,2026-10-02,east,whisker pen,10,62.50,ada
10248,2026-10-10,south,stoat tee,9,216.00,lin
10249,2026-10-19,north,ermine mug,9,126.00,rue
10250,2026-10-04,east,stoat tee,11,264.00,kai
10251,2026-10-12,north,ermine mug,8,112.00,kai
10252,2026-10-23,east,den lamp,3,177.00,lin
10253,2026-10-03,south,whisker pen,10,62.50,sol
10254,2026-10-14,west,ermine mug,5,70.00,mo
10255,2026-10-25,north,den lamp,12,708.00,rue
10256,2026-10-05,east,whisker pen,7,43.75,ada
10257,2026-10-16,south,stoat tee,2,48.00,kai
10258,2026-10-27,west,den lamp,9,531.00,lin
10259,2026-10-07,north,whisker pen,4,25.00,sol
10260,2026-10-18,east,stoat tee,11,264.00,mo
10261,2026-10-29,south,ermine mug,6,84.00,rue
10262,2026-10-09,west,whisker pen,1,6.25,ada
10263,2026-10-20,north,stoat tee,8,192.00,kai
10264,2026-10-31,east,ermine mug,3,42.00,lin
10265,2026-10-11,south,den lamp,10,590.00,sol
10266,2026-10-22,west,stoat tee,5,120.00,mo
10267,2026-10-02,north,ermine mug,12,168.00,rue
10268,2026-10-13,east,den lamp,7,413.00,ada
10269,2026-10-24,south,whisker pen,2,12.50,kai
10270,2026-10-04,west,ermine mug,9,126.00,lin
10271,2026-10-15,north,den lamp,4,236.00,sol
10272,2026-10-26,east,whisker pen,11,68.75,mo
10273,2026-10-06,south,stoat tee,6,144.00,rue
10274,2026-10-17,west,den lamp,1,59.00,ada
10275,2026-10-28,north,whisker pen,8,50.00,kai
10276,2026-10-08,east,stoat tee,3,72.00,lin
10277,2026-10-19,south,ermine mug,10,140.00,sol
10278,2026-10-30,west,whisker pen,5,31.25,mo
10279,2026-10-10,north,stoat tee,12,288.00,rue
10280,2026-10-21,east,ermine mug,7,98.00,ada
10281,2026-10-01,south,den lamp,2,118.00,kai
10282,2026-10-12,west,stoat tee,9,216.00,lin
10283,2026-10-23,north,ermine mug,4,56.00,sol
10284,2026-10-03,east,den lamp,11,649.00,mo
10285,2026-10-14,south,whisker pen,6,37.50,rue
10286,2026-10-25,west,ermine mug,1,14.00,ada
10287,2026-10-05,north,den lamp,8,472.00,kai
10288,2026-10-16,east,whisker pen,3,18.75,lin
10289,2026-10-27,south,stoat tee,10,240.00,sol
10290,2026-10-07,west,den lamp,5,295.00,mo
10291,2026-10-18,north,whisker pen,12,75.00,rue
10292,2026-10-29,east,stoat tee,7,168.00,ada
10293,2026-10-09,south,ermine mug,2,28.00,kai
10294,2026-10-20,west,whisker pen,9,56.25,lin
10295,2026-10-31,north,stoat tee,4,96.00,sol
10296,2026-10-11,east,ermine mug,11,154.00,mo
10297,2026-10-22,south,den lamp,6,354.00,rue
10298,2026-10-02,west,stoat tee,1,24.00,ada
10299,2026-10-13,north,ermine mug,8,112.00,kai
";

/// The JSON the `data-view` fixture commits, three orders with nested records,
/// lists, a missing key, and a null, as the StructRaw board draws them.
const DATA_VIEW_ORDERS_JSON: &str = r#"[
  {"order_id": 10241, "status": "paid", "customer": {"name": "Ada", "tier": "gold"},
   "items": [{"sku": "mug", "qty": 2}, {"sku": "tee", "qty": 1}], "coupon": "ERM10", "total": 52.00},
  {"order_id": 10242, "status": "refunded", "customer": {"name": "Lin", "tier": "silver"},
   "items": [{"sku": "lamp", "qty": 2}], "total": "59.00"},
  {"order_id": 10243, "status": "paid", "customer": {"name": "Kai", "tier": "gold"},
   "items": [{"sku": "mat", "qty": 1}, {"sku": "pen", "qty": 4}, {"sku": "mug", "qty": 1}],
   "coupon": null, "total": 77.50}
]
"#;

/// The RON the `data-view` fixture commits, the StructFormats board's
/// `theme.ron`.
///
/// The state's tests read the same text, so the fixture's tree and theirs
/// hold the board's rows.
const DATA_VIEW_THEME_RON: &str = FORMATS_RON;

/// The YAML the `data-view` fixture commits, the StructFormats board's
/// `ci.yaml`.
///
/// The state's tests read the same text, so the fixture's tree and theirs
/// hold the board's rows.
const DATA_VIEW_CI_YAML: &str = FORMATS_YAML;

/// The settings file of the StructTextErrors board, which the `data-view`
/// fixture commits. It breaks JSON nine times and holds one comment.
const DATA_VIEW_STOAT_JSON: &str = r#"{
  "name": "stoat",
  "version": "0.4.0",
  "features": ["diff", "tables", "ron",],
  "editor": {
    "tab_width": 4
    "line_numbers": "relative",
    'theme': "ermine_night",
    wrap: true,
  },
  // local overrides
  "limits": { "max_files": 2_000, "timeout": .5 },
  "motd": "welcome to
  "owner": "lee"
"#;

/// The response of the StructViewFormat board, which the `data-view` fixture
/// commits minified on one line with no line break at its end, so it opens in
/// View Format laid out over 13 rows.
const DATA_VIEW_RESPONSE_JSON: &str = r#"{"order_id":10245,"status":"pending","total":37.0,"items":[{"sku":"ERM-01","qty":2,"price":18.5},{"sku":"ERM-07","qty":1,"price":15.0}],"links":{"self":"/v1/orders/10245","pay":"/v1/orders/10245/pay"}}"#;

/// The minified line of the StructTextShapes board, which the `data-view`
/// fixture commits with no line break at its end.
const DATA_VIEW_MINIFIED_JSON: &str = r#"{"id":7,"ok":true,"data":{"rows":[1,2,3],"next":null}}"#;

/// The settings file of the StructStyleEdits board, which the `data-view`
/// fixture commits. It is JSONC, with a comment above `editor` and one after
/// the `wrap` entry on its line. The keys of `editor` stand out of order, so
/// the board's sort of `$.editor` moves all four lines and changes two commas.
const DATA_VIEW_SETTINGS_JSONC: &str = r#"{
  // editor
  "editor": {
    "wrap"        : true,   // soft wrap
    "tab_width"   : 4,
    "font_size"   : 13,
    "line_numbers": "relative"
  },

  "theme": "ermine_night"
}
"#;

/// The minified object of the StructStyleEdits board, which the `data-view`
/// fixture commits with no line break at its end. The board's Format lays it
/// out over five lines.
const DATA_VIEW_MIN_JSON: &str = r#"{"b":2,"a":1,"c":{"z":0,"y":9}}"#;

/// How many items the list that ends the `data-view` fixture's shapes file
/// holds, more than the 200 past which a list opens folded.
const DATA_VIEW_SAMPLES: u32 = 250;

/// The NDJSON the `duck-nested` fixture commits, the StructTable board's three
/// orders one to a line, in the order its `main.orders` table holds them.
const DUCK_NESTED_ORDERS_NDJSON: &str = r#"{"order_id": 10245, "customer": {"name": "Rue", "tier": "gold", "since": "2021"}, "items": [{"sku": "lamp", "qty": 2}], "tags": ["gift", "vip"], "meta": {"source": "web", "coupon": null}, "total": 118.00}
{"order_id": 10243, "customer": {"name": "Kai", "tier": "gold", "since": "2019"}, "items": [{"sku": "mat", "qty": 1}, {"sku": "pen", "qty": 4}, {"sku": "mug", "qty": 1}], "tags": ["gift"], "meta": {"source": "web", "note": "wrap it"}, "total": 77.50}
{"order_id": 10241, "customer": {"name": "Ada", "tier": "gold", "since": "2023"}, "items": [{"sku": "mug", "qty": 2}, {"sku": "tee", "qty": 1}], "tags": ["gift", "eu"], "meta": {"source": "web", "coupon": "ERM10"}, "total": 52.00}
"#;

/// The SQL that builds the `duck-nested` fixture's `main.orders` table from
/// the orders of [`DUCK_NESTED_ORDERS_NDJSON`].
///
/// The table holds a STRUCT, a list of STRUCTs, a list, and a JSON column. The
/// board shows a `since` for Kai alone, so the other two years are fixture
/// values.
const DUCK_NESTED_STATEMENTS: [&str; 3] = [
    r#"CREATE TABLE orders (order_id BIGINT,
    customer STRUCT("name" VARCHAR, tier VARCHAR, since VARCHAR),
    items STRUCT(sku VARCHAR, qty INTEGER)[], tags VARCHAR[], meta JSON,
    total DECIMAL(10,2))"#,
    r#"INSERT INTO orders VALUES
    (10245, {'name': 'Rue', 'tier': 'gold', 'since': '2021'},
     [{'sku': 'lamp', 'qty': 2}], ['gift', 'vip'],
     '{"source":"web","coupon":null}', 118.00),
    (10243, {'name': 'Kai', 'tier': 'gold', 'since': '2019'},
     [{'sku': 'mat', 'qty': 1}, {'sku': 'pen', 'qty': 4}, {'sku': 'mug', 'qty': 1}],
     ['gift'], '{"source":"web","note":"wrap it"}', 77.50),
    (10241, {'name': 'Ada', 'tier': 'gold', 'since': '2023'},
     [{'sku': 'mug', 'qty': 2}, {'sku': 'tee', 'qty': 1}], ['gift', 'eu'],
     '{"source":"web","coupon":"ERM10"}', 52.00)"#,
    "COMMENT ON TABLE orders IS 'imported from orders.ndjson'",
];

/// The csv the `duck-catalog` fixture commits beside `data/sales.csv`, two
/// returns that no table was imported from, so the database's catalog lists
/// it as a raw file.
const DUCK_CATALOG_RETURNS_CSV: &str = "\
order_id,reason
10241,size
10246,broken
";

/// The JSON the `json-query-at` fixture commits, eight orders of one to three
/// items each, with an item to a line as the JsonQueryAt board draws them.
///
/// The three lamps stand at the board's own paths, `$[0].items[1]`,
/// `$[2].items[1]`, and `$[5].items[0]`, with its tiers, quantities, and
/// prices. The other items are fixture values.
const JSON_QUERY_AT_ORDERS_JSON: &str = r#"[
  { "order_id": 10241, "customer": { "tier": "gold" },
    "items": [
      { "sku": "mug", "qty": 1, "price": 12.0 },
      { "sku": "lamp", "qty": 3, "price": 40.0 }
    ] },
  { "order_id": 10242, "customer": { "tier": "silver" },
    "items": [
      { "sku": "mat", "qty": 1, "price": 18.0 }
    ] },
  { "order_id": 10243, "customer": { "tier": "gold" },
    "items": [
      { "sku": "desk", "qty": 1, "price": 310.0 },
      { "sku": "lamp", "qty": 2, "price": 40.0 }
    ] },
  { "order_id": 10244, "customer": { "tier": "bronze" },
    "items": [
      { "sku": "pen", "qty": 4, "price": 2.5 },
      { "sku": "mug", "qty": 2, "price": 12.0 }
    ] },
  { "order_id": 10245, "customer": { "tier": "silver" },
    "items": [
      { "sku": "mug", "qty": 1, "price": 12.0 }
    ] },
  { "order_id": 10246, "customer": { "tier": "bronze" },
    "items": [
      { "sku": "lamp", "qty": 1, "price": 38.5 },
      { "sku": "mat", "qty": 2, "price": 18.0 },
      { "sku": "pen", "qty": 6, "price": 2.5 }
    ] },
  { "order_id": 10247, "customer": { "tier": "gold" },
    "items": [
      { "sku": "desk", "qty": 1, "price": 310.0 }
    ] },
  { "order_id": 10248, "customer": { "tier": "silver" },
    "items": [
      { "sku": "mat", "qty": 1, "price": 18.0 },
      { "sku": "mug", "qty": 3, "price": 12.0 }
    ] }
]
"#;

/// The event log the `json-query-into` fixture commits, which its saved query
/// `error-events` reads.
const JSON_QUERY_INTO_EVENTS_NDJSON: &str = r#"{"at": "2026-01-05T10:00:00Z", "level": "info", "message": "started"}
{"at": "2026-01-05T10:00:02Z", "level": "error", "message": "disk full"}
{"at": "2026-01-05T10:00:05Z", "level": "warn", "message": "retrying"}
"#;

/// The queries the `json-query-into` fixture saves, each the path of its file
/// and its text.
///
/// They have the names, the sources, and the steps that the JsonQueryInto board
/// lists. No order holds the `items` that `lamp-items` reads, so that one finds
/// nothing.
const JSON_QUERY_INTO_QUERIES: [(&str, &str); 4] = [
    (
        ".stoat/queries/paid-gold.kit",
        r#"from "orders.json"
filter status == "paid" && customer.tier == "gold"
select {order_id, total}
into "paid-gold.json"
"#,
    ),
    (
        ".stoat/queries/lamp-items.kit",
        r#"from "orders.json"
at items
filter sku == "lamp"
"#,
    ),
    (
        ".stoat/queries/tier-revenue.kit",
        r#"from "orders.json"
group {customer.tier} (aggregate {orders = count this, revenue = sum total})
sort {-revenue}
"#,
    ),
    (
        ".stoat/queries/error-events.kit",
        r#"from "events.ndjson"
filter level == "error"
sort {-at}
take 20
"#,
    ),
];

/// `src/chrome.rs` of the `blame` fixture at Lee's first commit.
///
/// The file holds the `modal_box` and `zoomed` functions that the BlameView
/// board draws. It carries an earlier version of each line that a later
/// commit changes, so each later commit replaces whole lines and a line diff
/// blames every line as the board does.
const BLAME_C1: &str = r#"/// Size and center a modal box over `area` for content of `content` cells,
/// returning `None` when `area` is too small to host `min`.
pub(crate) fn modal_box(
    area: layout::Rect,
    content: Size,
    recommended: Size,
    min: Size,
    zoom: Zoom,
) -> Option<layout::Rect> {
    let ceiling = (
        area.width.saturating_sub(MODAL_MARGIN_MIN),
        area.height.saturating_sub(MODAL_MARGIN_MIN),
    );

    let width = zoomed(area.width.max(min.0), content.0, recommended.0, min.0, ceiling.0, zoom);
    let height = zoomed(area.height.max(min.1),
        content.1,
        recommended.1,
        min.1,
        ceiling.1,
        zoom,
    ); // zoomed clamps to the ceiling
    // Center the box in the area.
    Some(Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    ))
};

/// Size one dimension of a [`modal_box`].
fn zoomed(area: u16, content: u16, rec: u16, min: u16, ceil: u16, zoom: i8) -> u16 {
    let step = (area / 10).max(1);
    let base = content.max(rec).max(min);
    (base as i32 + zoom as i32 * step as i32).clamp(min as i32, ceil as i32) as u16
}
"#;

/// [`BLAME_C1`] after Ana's commit, which takes the sizes as plain tuples and
/// names `Rect` without its module.
const BLAME_C2: &str = r#"/// Size and center a modal box over `area` for content of `content` cells,
/// returning `None` when `area` is too small to host `min`.
pub(crate) fn modal_box(
    area: Rect,
    content: (u16, u16),
    recommended: (u16, u16),
    min: (u16, u16),
    zoom: i8,
) -> Option<Rect> {
    let ceiling = (
        area.width.saturating_sub(MODAL_MARGIN_MIN),
        area.height.saturating_sub(MODAL_MARGIN_MIN),
    );

    let width = zoomed(area.width.max(min.0), content.0, recommended.0, min.0, ceiling.0, zoom);
    let height = zoomed(area.height.max(min.1),
        content.1,
        recommended.1,
        min.1,
        ceiling.1,
        zoom,
    ); // zoomed clamps to the ceiling
    // Center the box in the area.
    Some(Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    ))
};

/// Size one dimension of a [`modal_box`].
fn zoomed(area: u16, content: u16, rec: u16, min: u16, ceil: u16, zoom: i8) -> u16 {
    let step = (area / 10).max(1);
    let base = content.max(rec).max(min);
    (base as i32 + zoom as i32 * step as i32).clamp(min as i32, ceil as i32) as u16
}
"#;

/// [`BLAME_C2`] after Lee's commit that returns `None` when the area cannot
/// host `min`, which drops the `.max(min.N)` guards that the early return
/// makes redundant.
const BLAME_C3: &str = r#"/// Size and center a modal box over `area` for content of `content` cells,
/// returning `None` when `area` is too small to host `min`.
pub(crate) fn modal_box(
    area: Rect,
    content: (u16, u16),
    recommended: (u16, u16),
    min: (u16, u16),
    zoom: i8,
) -> Option<Rect> {
    let ceiling = (
        area.width.saturating_sub(MODAL_MARGIN_MIN),
        area.height.saturating_sub(MODAL_MARGIN_MIN),
    );
    if ceiling.0 < min.0 || ceiling.1 < min.1 {
        return None;
    }

    let width = zoomed(area.width, content.0, recommended.0, min.0, ceiling.0, zoom);
    let height = zoomed(
        area.height,
        content.1,
        recommended.1,
        min.1,
        ceiling.1,
        zoom,
    ); // zoomed clamps to the ceiling
    // Center the box in the area.
    Some(Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    ))
};

/// Size one dimension of a [`modal_box`].
fn zoomed(area: u16, content: u16, rec: u16, min: u16, ceil: u16, zoom: i8) -> u16 {
    let step = (area / 10).max(1);
    let base = content.max(rec).max(min);
    (base as i32 + zoom as i32 * step as i32).clamp(min as i32, ceil as i32) as u16
}
"#;

/// [`BLAME_C3`] after Lee's commit that drops two inline comments.
const BLAME_C4: &str = r#"/// Size and center a modal box over `area` for content of `content` cells,
/// returning `None` when `area` is too small to host `min`.
pub(crate) fn modal_box(
    area: Rect,
    content: (u16, u16),
    recommended: (u16, u16),
    min: (u16, u16),
    zoom: i8,
) -> Option<Rect> {
    let ceiling = (
        area.width.saturating_sub(MODAL_MARGIN_MIN),
        area.height.saturating_sub(MODAL_MARGIN_MIN),
    );
    if ceiling.0 < min.0 || ceiling.1 < min.1 {
        return None;
    }

    let width = zoomed(area.width, content.0, recommended.0, min.0, ceiling.0, zoom);
    let height = zoomed(
        area.height,
        content.1,
        recommended.1,
        min.1,
        ceiling.1,
        zoom,
    );

    Some(Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    ))
};

/// Size one dimension of a [`modal_box`].
fn zoomed(area: u16, content: u16, rec: u16, min: u16, ceil: u16, zoom: i8) -> u16 {
    let step = (area / 10).max(1);
    let base = content.max(rec).max(min);
    (base as i32 + zoom as i32 * step as i32).clamp(min as i32, ceil as i32) as u16
}
"#;

/// The working tree's `src/chrome.rs`, which drops the stray `;` after the
/// brace that closes `modal_box`.
///
/// The edit stays unstaged, so its line blames as uncommitted.
const BLAME_WORK: &str = r#"/// Size and center a modal box over `area` for content of `content` cells,
/// returning `None` when `area` is too small to host `min`.
pub(crate) fn modal_box(
    area: Rect,
    content: (u16, u16),
    recommended: (u16, u16),
    min: (u16, u16),
    zoom: i8,
) -> Option<Rect> {
    let ceiling = (
        area.width.saturating_sub(MODAL_MARGIN_MIN),
        area.height.saturating_sub(MODAL_MARGIN_MIN),
    );
    if ceiling.0 < min.0 || ceiling.1 < min.1 {
        return None;
    }

    let width = zoomed(area.width, content.0, recommended.0, min.0, ceiling.0, zoom);
    let height = zoomed(
        area.height,
        content.1,
        recommended.1,
        min.1,
        ceiling.1,
        zoom,
    );

    Some(Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    ))
}

/// Size one dimension of a [`modal_box`].
fn zoomed(area: u16, content: u16, rec: u16, min: u16, ceil: u16, zoom: i8) -> u16 {
    let step = (area / 10).max(1);
    let base = content.max(rec).max(min);
    (base as i32 + zoom as i32 * step as i32).clamp(min as i32, ceil as i32) as u16
}
"#;

/// Failure materializing a fixture repository.
#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum FixtureError {
    #[snafu(display("unknown fixture: {name}"))]
    UnknownFixture {
        name: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },

    #[snafu(display("git operation failed: {source}"))]
    Git {
        source: git2::Error,
        #[snafu(implicit)]
        location: snafu::Location,
    },

    #[snafu(display("filesystem operation failed for {}: {source}", path.display()))]
    Io {
        source: io::Error,
        path: PathBuf,
        #[snafu(implicit)]
        location: snafu::Location,
    },

    #[snafu(display("database build failed: {source}"))]
    Duck {
        source: DuckError,
        #[snafu(implicit)]
        location: snafu::Location,
    },
}

/// Build the named fixture as a git repository rooted at `dest`.
///
/// `dest` must be an existing, empty directory. It becomes a non-bare repo
/// whose commits reproduce byte-for-byte across runs and machines. Every commit
/// is authored with a pinned signature and clock, and no gitconfig is read.
///
/// The defined fixtures are:
/// - `basic-diff`: two files at HEAD, then one staged and one unstaged modification, so
///   [`crate::host::GitRepo::changed_files`] reports one entry of each kind.
/// - `diff-kinds`: one working tree carrying every git change kind at once -- staged and unstaged
///   modifications, a staged addition, an untracked file, staged and unstaged deletions, a staged
///   rename, and a two-hunk unstaged edit. It probes the full status surface.
///   [`crate::host::GitRepo::changed_files`] reports all of them, four staged (the addition, the
///   staged deletion, the staged modification, and the rename, which status pairs into one entry
///   naming the path it moved from) and four unstaged (the untracked file, the unstaged deletion,
///   and the two unstaged modifications).
/// - `many-files`: one HEAD commit of twelve files across `src/`, `docs/`, and `config/`, then five
///   staged and five unstaged modifications with two left clean, so
///   [`crate::host::GitRepo::changed_files`] reports ten changed files spanning nested directories
///   for file-list navigation and scale testing.
/// - `deep-paths`: one clean commit of five one-line files, three of them under paths longer than a
///   finder row, the longest 161 chars. Their labels wrap at `/` under the Wrap Mark, and the
///   queries `z`, `v`, and `q` each pick a known set of the rows.
/// - `history`: a four-commit linear chain, each commit adding a distinct file, giving
///   [`crate::host::GitRepo::log_commits`] and [`crate::host::GitRepo::commit_file_changes`] real
///   history to walk.
/// - `blame`: one Rust file, `src/chrome.rs`, committed four times by two authors days apart, then
///   edited on one line in the working tree and left unstaged. The four commit times take the four
///   age buckets of the Blame Column, and [`crate::host::GitRepo::blame`] splits the file into the
///   runs the BlameView board draws, with the edited line uncommitted.
/// - `conflict`: a base commit with two divergent children on `main` and `theirs` editing the same
///   lines, so [`crate::host::GitRepo::cherry_pick_tree`] between the tips conflicts. The repo is
///   left mid-merge of `theirs` into `main`, with `file.txt` unmerged in the index and marker soup
///   in the working tree, so `:conflict` opens the three-way view straight away.
/// - `rebase`: a base commit with `main` and `feature` diverging over disjoint files -- two commits
///   advance `main`, three advance `feature` -- so [`crate::host::GitRepo::run_rebase`] replays
///   `feature` onto `main` cleanly. The non-conflicting complement to `conflict`; HEAD is left on
///   `feature`.
/// - `rust-lsp`: a clean, minimal cargo crate at HEAD (Cargo.toml plus src/main.rs) as a target for
///   rust-analyzer.
/// - `rust-diff`: the minimal `rust-lsp` cargo crate plus a live working-tree diff -- a staged
///   change to `src/util.rs` and an unstaged change to `src/main.rs`, with every layer (HEAD,
///   index, worktree) compiling so `cargo build` stays green and rust-analyzer runs against a dirty
///   tree.
/// - `read-only`: one commit of `CHANGELOG.md.gz`, a 60-line markdown changelog compressed with
///   gzip, so the file opens read-only and its pane draws the read-only ring and label.
/// - `data-diff`: one commit of `data/sales.csv` and `config/settings.json` as the TableDiff and
///   StructDiff boards draw their HEAD sides, then each file's working side left unstaged. The csv
///   drops two orders, changes four cells of three others, and adds two, so its Table Diff pairs 22
///   rows. The json changes two values, swaps one panel for another, adds a key, and drops one.
/// - `data-view`: one commit of the Data View boards' files. `data/sales.csv` is a header and 59
///   orders, so its Text runs 60 lines, and `data/sales.csv.gz` holds the same text under gzip.
///   `orders.json`, `theme.ron`, and `ci.yaml` are Structured Text, and so are the six board files
///   beside the csv. `theme.ron` and `ci.yaml` are the StructFormats board's two files, a struct
///   whose map holds two structs and a stream of two documents. `data/stoat.json` breaks JSON nine
///   times, and `data/shapes.json` holds escapes, an integer above 2^53, a value nested five deep,
///   and a list of 250 items that opens folded. `data/response.json`, `data/minified.json`, and
///   `data/min.json` each hold one line of minified JSON, so each opens in View Format.
///   `data/settings.jsonc` holds commented settings whose keys a sort moves. The csv opens as the
///   table grid, and the chord that flips it to Text shows the header strip over its text.
/// - `data-tour`: one commit of the `data-view` fixture's `data/sales.csv` with a one-stop tour
///   under `.stoat/walkthroughs/tour.json` that rings one order and labels it. Flipped to Text, the
///   csv's rows stand under the header strip off their cells, and the tour's slide stands over
///   them. The csv opens as the table grid, where a slide draws nothing, so the fixture plays no
///   inputs of its own. A script flips the csv to Text before it opens the tour.
/// - `json-query-nested`: one commit of `orders.json`, 24 orders with a list of items each, laid
///   out as the JsonQueryNested board draws an order. The first and the third order are the board's
///   own two, on its line numbers, and each holds a lamp in a quantity of two or more. Every other
///   order is a single mug, so both queries of the board leave it out.
/// - `json-query-group`: one commit of `orders.json`, 36 orders one to a line, of customers in
///   three tiers. The 32 paid ones group by tier into the three rows of the JsonQueryGroup board,
///   and the gold group has the most orders and the largest revenue.
/// - `json-query-into`: one commit of the `orders.json` of `json-query-group`, an
///   `orders-gold.json` that holds an empty list, an `events.ndjson` of three events, and four
///   saved queries under `.stoat/queries`, by the names, sources, and steps the JsonQueryInto board
///   lists. The board's query writes the 14 paid orders of gold customers, and `orders-gold.json`
///   is the target that needs a mode.
/// - `json-query-errors`: one commit of `orders.json`, 24 orders one to a line, for the messages of
///   the JsonQueryErrors board. Three totals are strings, which a comparison with a number skips.
///   Three orders have a null `shipped_at` and three have none, which a test for null tells apart.
///   The 18 paid ones are of three tiers, so a filter that asks them for a fourth keeps none.
/// - `json-query-large`: one commit of `events.ndjson`, 4,452 events of a log one to a line, for
///   the scan that the JsonQueryLarge board draws. One of each 512 is an error, and every other
///   error is one of the `billing` service. In a session under the fixture's [`scan_limits`], each
///   run over the file stops at 46% of it and stays there, so the scan stands still.
/// - `duck-table`: one commit of the `data-view` fixture's `data/sales.csv`, then an untracked
///   `stoat.duckdb` whose `main.sales` table holds the csv's 59 orders in typed columns, with the
///   comment `imported from data/sales.csv`. The database opens as a relation's table view. SQL
///   writes it as the fixture materializes, so no binary database is checked in, and it stays out
///   of the commit, so the commit ids reproduce whatever bytes DuckDB writes.
/// - `duck-nested`: one commit of `orders.ndjson`, the StructTable board's three orders one to a
///   line, then an untracked `stoat.duckdb`, written as `duck-table` writes its own, whose
///   `main.orders` table holds those orders in a STRUCT, a list of STRUCTs, a list, and a JSON
///   column, with the comment `imported from orders.ndjson`. The table is the database's one
///   relation, so the database opens on it.
/// - `duck-catalog`: one commit of the `data-view` fixture's `data/sales.csv` and of
///   `data/returns.csv`, two returns that no table was imported from, then an untracked
///   `stoat.duckdb`, written as `duck-table` writes its own. Its schema `main` holds the `sales`
///   table of `duck-table`, a `reps` table of six reps, and the view `rev_by_rep` of each rep's
///   revenue, and its schema `staging` holds the empty table `returns_raw`. The database opens on
///   `main.reps`, the relation it lists first once read back from its file, with its catalog beside
///   it, which lists `data/returns.csv` as its one raw file.
/// - `json-query-at`: one commit of `orders.json`, eight orders of one to three items each, with an
///   item to a line as the JsonQueryAt board draws them. Three of the 14 items are the board's
///   lamps, at its own paths. An `at items` filtered to them shows each under its path and its
///   order, and a `flatten items` shows a table of 14 rows.
/// - `walkthrough`: a four-file cargo crate committed with a six-stop tour under
///   `.stoat/walkthroughs/tour.json`, so the walkthrough player opens on real code. The tour covers
///   a one-line focus, a many-line focus, a step that glides more than a screen, several
///   annotations in one file, a cross-file annotation, and an untitled stop with no narration.
/// - `walkthrough-marks`: the same shape of cargo crate over a lint-rule table split over three
///   modules, committed with an eight-stop tour that puts one label and mark placement under the
///   layout per stop and crosses a file boundary at five of its seven steps. It stages labels
///   crowded off their rows, two labels starting on one row, a seventh annotation wrapping the
///   marker color cycle, a highlight over a three-line annotation, labels with no room to land, a
///   soft-wrapped focus, and focuses at the left edge and the last line.
/// - `walkthrough-card`: a text report builder committed with an eight-stop tour that pushes the
///   narration card into every placement and content shape. It stages the card below the focus and
///   over the code when nothing else fits, the narrowest and widest cards, a card taller than the
///   frame, every markdown construct the renderer styles, three annotations that narrate for
///   themselves, and a titled stop with nothing to say.
/// - `walkthrough-drift`: the `walkthrough` crate committed with its tour, then edited underneath
///   it in the working tree. One file gains a line, one is renamed at equal length, one is cut
///   short, and one is left alone, so the player reports drift on some stops and not others and
///   `stoat walkthrough check --workspace <dir>` reports both stale and error ranges. The edits are
///   unstaged, so the diff gutter marks the change that caused each one.
/// - `walkthrough-trail`: a build pipeline of free functions across five modules, committed with a
///   nine-stop tour whose every step exercises one relation the trail is made of. It stages a
///   direct call, a two-hop call, the reverse direction, a shared caller, a shared callee, a stop
///   joined to nothing, and two stops over files the index reads no definitions out of.
/// - `walkthrough-columns`: a message table indented with tab characters whose greetings are
///   accented, CJK, and supplementary-plane text, committed with a five-stop tour. A stored column
///   is a byte, a character index is another number, and a screen cell is a third, so each stop
///   marks a span past one of them. The last stop labels three spans in a script whose glyphs take
///   two cells, which the char-counted label and card boxes are sized for as though they took one.
/// - `walkthrough-catalog`: the `walkthrough` crate committed with four tours over it rather than
///   one, so the `:walkthrough` picker (which lists them through `store::list` at
///   [`crate::action_handlers::palette`]) and the badge naming the slug in play have a workspace to
///   read. Beside the six-stop baseline it stores a one-stop tour, a three-stop tour with no
///   annotations, and a tour with no stops, which loads and lists but never becomes a run.
/// - `walkthrough-commits`: the `walkthrough` crate grown over three commits, the config and a
///   `main` that only loads it first, then the server, then the handler and the full `main`, with a
///   six-stop tour committed on top whose stops name those commits two by two. Playing it checks a
///   commit out between stops, stays on one commit between the stops that share it, shows a file
///   the second commit modified, and follows a cross-file annotation at the third.
/// - `walkthrough-changes`: the `walkthrough` crate committed, then edited in the working tree,
///   with a three-stop tour over the edits. Two diff stops land on the doubled worker pool and the
///   renamed handler arm in the diff view, and a plain stop lands on a file the edits leave alone,
///   which shows plain.
///
/// Fails with [`FixtureError::UnknownFixture`] for an unrecognized `name`,
/// [`FixtureError::Git`] / [`FixtureError::Io`] if the repository cannot be
/// written, or [`FixtureError::Duck`] if a database cannot be built.
pub fn materialize(name: &str, dest: &Path) -> Result<(), FixtureError> {
    match name {
        "basic-diff" => materialize_basic_diff(dest),
        "diff-kinds" => materialize_diff_kinds(dest),
        "many-files" => materialize_many_files(dest),
        "deep-paths" => materialize_deep_paths(dest),
        "history" => materialize_history(dest),
        "blame" => materialize_blame(dest),
        "conflict" => materialize_conflict(dest),
        "rebase" => materialize_rebase(dest),
        "rust-lsp" => materialize_rust_lsp(dest),
        "rust-diff" => materialize_rust_diff(dest),
        "read-only" => materialize_read_only(dest),
        "data-diff" => materialize_data_diff(dest),
        "data-view" => materialize_data_view(dest),
        "data-tour" => materialize_data_tour(dest),
        "json-query-nested" => materialize_json_query_nested(dest),
        "json-query-group" => materialize_json_query_group(dest),
        "json-query-into" => materialize_json_query_into(dest),
        "json-query-errors" => json_query_errors::materialize(dest),
        "json-query-large" => json_query_large::materialize(dest),
        "duck-table" => materialize_duck_table(dest),
        "duck-nested" => materialize_duck_nested(dest),
        "duck-catalog" => materialize_duck_catalog(dest),
        "json-query-at" => materialize_json_query_at(dest),
        "walkthrough" => walkthrough::tour::materialize(dest),
        "walkthrough-marks" => walkthrough::marks::materialize(dest),
        "walkthrough-card" => walkthrough::card::materialize(dest),
        "walkthrough-drift" => walkthrough::drift::materialize(dest),
        "walkthrough-trail" => walkthrough::trail::materialize(dest),
        "walkthrough-columns" => walkthrough::columns::materialize(dest),
        "walkthrough-catalog" => walkthrough::catalog::materialize(dest),
        "walkthrough-commits" => walkthrough::commits::materialize(dest),
        "walkthrough-changes" => walkthrough::changes::materialize(dest),
        _ => UnknownFixtureSnafu {
            name: name.to_string(),
        }
        .fail(),
    }
}

/// The input sequence a fixture opens itself with, for one whose point is a
/// screen the reader otherwise has to summon by hand.
///
/// Only the fixture knows what makes it worth looking at, so it names the
/// sequence rather than every caller repeating it. An explicit `--inputs`
/// outranks this, since the reader asked for something specific.
///
/// Every walkthrough fixture answers with a script that opens its tour and
/// then walks each stop and annotation, derived from the tour it commits.
pub fn default_inputs(name: &str) -> Option<String> {
    let tour = match name {
        "walkthrough" | "walkthrough-drift" | "walkthrough-catalog" => walkthrough::tour::build(),
        "walkthrough-marks" => walkthrough::marks::build(),
        "walkthrough-card" => walkthrough::card::build(),
        "walkthrough-trail" => walkthrough::trail::build(),
        "walkthrough-columns" => walkthrough::columns::build(),
        // The script counts stops and annotations, so the commits the tour
        // names make no difference to it.
        "walkthrough-commits" => walkthrough::commits::build(&Default::default()),
        "walkthrough-changes" => walkthrough::changes::build(),
        _ => return None,
    };

    Some(walkthrough::stepping_inputs(&tour))
}

/// The limits that a session over a fixture sets as its [`crate::Stoat::scan_limits`], for one
/// that shows a scan in the middle, or `None` for every other.
///
/// A fixture's files are small, so under the limits of the program a run ends before a reader
/// looks for its scan.
pub fn scan_limits(name: &str) -> Option<ScanLimits> {
    match name {
        "json-query-large" => Some(json_query_large::limits()),
        _ => None,
    }
}

fn materialize_basic_diff(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit(
        "initial commit",
        &[("staged.txt", STAGED_HEAD), ("unstaged.txt", UNSTAGED_HEAD)],
    )?;
    repo.staged_file("staged.txt", STAGED_WORK)?;
    repo.unstaged_file("unstaged.txt", UNSTAGED_WORK)?;
    Ok(())
}

fn materialize_data_diff(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit(
        "initial commit",
        &[
            ("data/sales.csv", SALES_HEAD),
            ("config/settings.json", SETTINGS_HEAD),
        ],
    )?;
    repo.unstaged_file("data/sales.csv", SALES_WORK)?;
    repo.unstaged_file("config/settings.json", SETTINGS_WORK)?;
    Ok(())
}

fn materialize_diff_kinds(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit(
        "initial commit",
        &[
            ("modified-staged.txt", DIFF_MODIFIED_STAGED_HEAD),
            ("modified-unstaged.txt", DIFF_MODIFIED_UNSTAGED_HEAD),
            ("deleted-staged.txt", DIFF_DELETED_STAGED),
            ("deleted-unstaged.txt", DIFF_DELETED_UNSTAGED),
            ("renamed-from.txt", DIFF_RENAMED),
            ("hunks.txt", DIFF_HUNKS_HEAD),
        ],
    )?;
    repo.staged_file("modified-staged.txt", DIFF_MODIFIED_STAGED_WORK)?;
    repo.unstaged_file("modified-unstaged.txt", DIFF_MODIFIED_UNSTAGED_WORK)?;
    repo.staged_file("added-staged.txt", DIFF_ADDED_STAGED)?;
    repo.unstaged_file("untracked.txt", DIFF_UNTRACKED)?;
    repo.staged_delete("deleted-staged.txt")?;
    repo.unstaged_delete("deleted-unstaged.txt")?;
    repo.staged_rename("renamed-from.txt", "renamed-to.txt")?;
    repo.unstaged_file("hunks.txt", DIFF_HUNKS_WORK)?;
    Ok(())
}

fn materialize_many_files(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;

    let mut head_files: Vec<(&str, &str)> = Vec::new();
    for &(path, head, _work) in MANY_FILES_STAGED.iter().chain(MANY_FILES_UNSTAGED) {
        head_files.push((path, head));
    }
    for &(path, content) in MANY_FILES_CLEAN {
        head_files.push((path, content));
    }
    repo.commit("initial commit", &head_files)?;

    for &(path, _head, work) in MANY_FILES_STAGED {
        repo.staged_file(path, work)?;
    }
    for &(path, _head, work) in MANY_FILES_UNSTAGED {
        repo.unstaged_file(path, work)?;
    }
    Ok(())
}

fn materialize_deep_paths(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit("initial commit", DEEP_PATHS)?;
    Ok(())
}

fn materialize_history(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit("add api endpoints", &[("api.txt", HISTORY_API)])?;
    repo.commit("add app config", &[("app.txt", HISTORY_APP)])?;
    repo.commit("add ci pipeline", &[("ci.txt", HISTORY_CI)])?;
    repo.commit("add tests", &[("tests.txt", HISTORY_TESTS)])?;
    Ok(())
}

fn materialize_blame(dest: &Path) -> Result<(), FixtureError> {
    let file = "src/chrome.rs";
    let day = 86_400;

    let mut repo = FixtureRepo::init(dest)?;
    repo.commit_as("add modal_box", "Lee", FIXTURE_EPOCH, &[(file, BLAME_C1)])?;
    repo.commit_as(
        "modal_box: take plain tuples",
        "Ana",
        FIXTURE_EPOCH + 15 * day,
        &[(file, BLAME_C2)],
    )?;
    repo.commit_as(
        "modal_box: return None when the area cannot host min",
        "Lee",
        FIXTURE_EPOCH + 18 * day,
        &[(file, BLAME_C3)],
    )?;
    repo.commit_as(
        "modal_box: drop the inline comments",
        "Lee",
        FIXTURE_EPOCH + 20 * day,
        &[(file, BLAME_C4)],
    )?;
    repo.unstaged_file(file, BLAME_WORK)?;
    Ok(())
}

fn materialize_conflict(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit("base", &[("file.txt", CONFLICT_BASE)])?;
    repo.branch("theirs")?;
    repo.commit("ours change", &[("file.txt", CONFLICT_OURS)])?;
    repo.checkout("theirs")?;
    repo.commit("theirs change", &[("file.txt", CONFLICT_THEIRS)])?;
    repo.checkout("main")?;
    repo.merge_branch("theirs")?;
    Ok(())
}

fn materialize_rebase(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit("base", &[("base.txt", REBASE_BASE)])?;
    repo.branch("feature")?;
    repo.commit("deploy", &[("deploy.txt", REBASE_DEPLOY)])?;
    repo.commit("docs", &[("docs.txt", REBASE_DOCS)])?;
    repo.checkout("feature")?;
    repo.commit("parser", &[("parser.txt", REBASE_PARSER)])?;
    repo.commit("lexer", &[("lexer.txt", REBASE_LEXER)])?;
    repo.commit("ast", &[("ast.txt", REBASE_AST)])?;
    Ok(())
}

fn materialize_rust_lsp(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit(
        "initial commit",
        &[
            ("Cargo.toml", RUST_LSP_CARGO),
            ("src/main.rs", RUST_LSP_MAIN),
        ],
    )?;
    Ok(())
}

fn materialize_rust_diff(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit(
        "initial commit",
        &[
            (".gitignore", RUST_DIFF_GITIGNORE),
            ("Cargo.toml", RUST_LSP_CARGO),
            ("src/main.rs", RUST_DIFF_MAIN_HEAD),
            ("src/util.rs", RUST_DIFF_UTIL_HEAD),
        ],
    )?;
    repo.staged_file("src/util.rs", RUST_DIFF_UTIL_WORK)?;
    repo.unstaged_file("src/main.rs", RUST_DIFF_MAIN_WORK)?;
    Ok(())
}

fn materialize_read_only(dest: &Path) -> Result<(), FixtureError> {
    let name = "CHANGELOG.md.gz";
    let changelog = {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(READ_ONLY_CHANGELOG.as_bytes())
            .and_then(|()| encoder.finish())
            .context(IoSnafu {
                path: dest.join(name),
            })?
    };

    let mut repo = FixtureRepo::init(dest)?;
    repo.commit_bytes("initial commit", &[(name, &changelog)])?;
    Ok(())
}

fn materialize_data_view(dest: &Path) -> Result<(), FixtureError> {
    let gzip_name = "data/sales.csv.gz";
    let sales_gzip = {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(DATA_VIEW_SALES_CSV.as_bytes())
            .and_then(|()| encoder.finish())
            .context(IoSnafu {
                path: dest.join(gzip_name),
            })?
    };

    let shapes = data_view_shapes_json();

    let mut repo = FixtureRepo::init(dest)?;
    repo.commit_bytes(
        "initial commit",
        &[
            ("data/sales.csv", DATA_VIEW_SALES_CSV.as_bytes()),
            (gzip_name, &sales_gzip),
            ("data/shapes.json", shapes.as_bytes()),
            ("data/stoat.json", DATA_VIEW_STOAT_JSON.as_bytes()),
            ("data/response.json", DATA_VIEW_RESPONSE_JSON.as_bytes()),
            ("data/minified.json", DATA_VIEW_MINIFIED_JSON.as_bytes()),
            ("data/settings.jsonc", DATA_VIEW_SETTINGS_JSONC.as_bytes()),
            ("data/min.json", DATA_VIEW_MIN_JSON.as_bytes()),
            ("orders.json", DATA_VIEW_ORDERS_JSON.as_bytes()),
            ("theme.ron", DATA_VIEW_THEME_RON.as_bytes()),
            ("ci.yaml", DATA_VIEW_CI_YAML.as_bytes()),
        ],
    )?;
    Ok(())
}

/// The odd-shaped JSON of the StructTextShapes board, which the `data-view`
/// fixture commits.
///
/// One object holds a string with the escapes `\"` and `\n`, an integer above
/// 2^53, and a value nested five deep on one line. A list of
/// [`DATA_VIEW_SAMPLES`] items, one a line, ends it. The nested value's key is
/// `a`, so the cursor on its `1` notes the board's path `$.a.b.c[0].d.e`.
fn data_view_shapes_json() -> String {
    let head = r#"{
  "motto": "say \"hi\"\nthen go",
  "big": 9007199254740993,
  "a": {"b": {"c": [{"d": {"e": 1}}]}},
  "samples": [
"#;
    let items: Vec<String> = (1..=DATA_VIEW_SAMPLES)
        .map(|item| format!("    {item}"))
        .collect();
    format!("{head}{}\n  ]\n}}\n", items.join(",\n"))
}

/// Commit the sales csv with [`data_tour`] beside it.
fn materialize_data_tour(dest: &Path) -> Result<(), FixtureError> {
    let tour = walkthrough::tour_json(&data_tour());

    let mut repo = FixtureRepo::init(dest)?;
    repo.commit(
        "initial commit",
        &[
            ("data/sales.csv", DATA_VIEW_SALES_CSV),
            (".stoat/walkthroughs/tour.json", &tour),
        ],
    )?;
    Ok(())
}

/// The one-stop tour the `data-tour` fixture commits over `data/sales.csv`.
///
/// It rings the den lamp order and labels its quantity and revenue. Shown as
/// Text, the csv's rows stand under its header strip off their cells, so the
/// slide over them shows whether it stands where its rows draw.
fn data_tour() -> Walkthrough {
    let mut tour = Walkthrough::new("tour".to_string(), "A den lamp order".to_string(), None);
    let stop = tour
        .add_stop(
            Some("Den lamps".to_string()),
            "Rue sold eleven **den lamps** at 59.00 each.".to_string(),
            walkthrough::location(
                "data/sales.csv",
                DATA_VIEW_SALES_CSV,
                walkthrough::line_of(DATA_VIEW_SALES_CSV, "10246,"),
            ),
            None,
            None,
        )
        .expect("appending a stop cannot fail")
        .id
        .clone();
    walkthrough::annotate(
        &mut tour,
        &stop,
        None,
        DATA_VIEW_SALES_CSV,
        walkthrough::span_of(DATA_VIEW_SALES_CSV, "den lamp,11,649.00"),
        "eleven lamps for 649.00",
        "",
    );
    tour
}

/// Commit the orders of [`nested_orders`].
fn materialize_json_query_nested(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit("initial commit", &[("orders.json", &nested_orders())])?;
    Ok(())
}

/// The `orders.json` of the JsonQueryNested board, which the
/// `json-query-nested` fixture commits.
///
/// It lists 24 orders from the id 10241 on, each laid out as the board draws
/// one, with an item to a line. The board shows 10241 on the lines 2 to 10 and
/// 10243 on the lines 19 to 28, so the order between them takes eight lines.
/// Every order but those two is a single mug, which neither query of the board
/// keeps.
fn nested_orders() -> String {
    let orders: Vec<String> = (10241..10265)
        .map(|id| {
            let (name, tier, items): (_, _, &[(&str, u32, f64)]) = match id {
                10241 => ("Ada", "gold", &[("mug", 1, 12.0), ("lamp", 3, 40.0)]),
                10243 => (
                    "Cy",
                    "gold",
                    &[("desk", 1, 310.0), ("lamp", 2, 40.0), ("mat", 1, 18.0)],
                ),
                _ => ("Bo", "silver", &[("mug", 1, 12.0)]),
            };
            let total: f64 = items
                .iter()
                .map(|&(_, qty, price)| f64::from(qty) * price)
                .sum();
            let items: Vec<String> = items
                .iter()
                .map(|(sku, qty, price)| {
                    format!(r#"      {{"sku": "{sku}", "qty": {qty}, "price": {price:.1}}}"#)
                })
                .collect();

            format!(
                r#"  {{
    "order_id": {id},
    "customer": {{"name": "{name}", "tier": "{tier}"}},
    "items": [
{}
    ],
    "total": {total:.1}
  }}"#,
                items.join(",\n"),
            )
        })
        .collect();
    format!("[\n{}\n]\n", orders.join(",\n"))
}

/// Commit the orders of [`json_query_group_orders`].
fn materialize_json_query_group(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit(
        "initial commit",
        &[("orders.json", &json_query_group_orders())],
    )?;
    Ok(())
}

/// The `orders.json` of the JsonQueryGroup board, which the `json-query-group`
/// and `json-query-into` fixtures commit.
///
/// It lists 36 orders from the id 10241 on, each on a line of its own. Every
/// ninth order is refunded and the others are paid. The paid ones are 14 gold
/// orders with a total of 506, 12 silver orders with 450, and 6 bronze orders
/// with 228, so a sort of the tiers by their revenue keeps the board's order.
///
/// No line passes 112 characters, so none wraps in a pane of the full width,
/// and the ground right of the records stays bare.
fn json_query_group_orders() -> String {
    const CUSTOMERS: [(&str, &str); 6] = [
        ("Ada Okafor", "gold"),
        ("Bo Lindqvist", "silver"),
        ("Chen Wei", "gold"),
        ("Dara Singh", "bronze"),
        ("Eli Navarro", "silver"),
        ("Fay Tanaka", "gold"),
    ];

    let orders: Vec<String> = (0..36)
        .map(|index| {
            let (name, tier) = CUSTOMERS[index % CUSTOMERS.len()];
            let status = match index % 9 {
                8 => "refunded",
                _ => "paid",
            };
            let customer = format!(r#"{{"name": "{name}", "tier": "{tier}"}}"#);
            let (id, total) = (10241 + index, 20 + index);

            format!(
                r#"  {{"order_id": {id}, "status": "{status}", "customer": {customer}, "total": {total}.00}}"#
            )
        })
        .collect();
    format!("[\n{}\n]\n", orders.join(",\n"))
}

/// Commit the orders of [`json_query_group_orders`] with a gold file, an event log,
/// and the [`JSON_QUERY_INTO_QUERIES`] beside them.
fn materialize_json_query_into(dest: &Path) -> Result<(), FixtureError> {
    let orders = json_query_group_orders();
    let mut files = vec![
        ("orders.json", orders.as_str()),
        ("orders-gold.json", "[]\n"),
        ("events.ndjson", JSON_QUERY_INTO_EVENTS_NDJSON),
    ];
    files.extend(JSON_QUERY_INTO_QUERIES);

    let mut repo = FixtureRepo::init(dest)?;
    repo.commit("initial commit", &files)?;
    Ok(())
}

/// Commit the sales csv, then build `stoat.duckdb` beside it from
/// [`sales_statements`], untracked.
///
/// The database file is closed by the time this returns, so a later open of it
/// starts a DuckDB instance of its own.
fn materialize_duck_table(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit_bytes(
        "initial commit",
        &[("data/sales.csv", DATA_VIEW_SALES_CSV.as_bytes())],
    )?;

    let database = LocalDuck::new()
        .open(&dest.join("stoat.duckdb"), true)
        .context(DuckSnafu)?;
    let statements = sales_statements();
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    database.execute(&statements).context(DuckSnafu)
}

/// The SQL that builds the `duck-table` fixture's `main.sales` table from
/// [`DATA_VIEW_SALES_CSV`].
///
/// The statements make the table with the csv's seven columns and their types,
/// insert each order in file order, and set the comment
/// `imported from data/sales.csv`. An insert writes `order_id`, `qty`, and
/// `revenue` bare and quotes the other fields, which the csv never quotes
/// itself.
fn sales_statements() -> Vec<String> {
    let inserts = DATA_VIEW_SALES_CSV.lines().skip(1).map(|line| {
        let values: Vec<String> = line
            .split(',')
            .enumerate()
            .map(|(index, field)| match index {
                0 | 4 | 5 => field.to_string(),
                _ => format!("'{}'", field.replace('\'', "''")),
            })
            .collect();
        format!("INSERT INTO sales VALUES ({})", values.join(", "))
    });

    let mut statements = vec![
        "CREATE TABLE sales (order_id BIGINT, date DATE, region VARCHAR, product VARCHAR, \
         qty INTEGER, revenue DECIMAL(10,2), rep VARCHAR)"
            .to_string(),
    ];
    statements.extend(inserts);
    statements.push("COMMENT ON TABLE sales IS 'imported from data/sales.csv'".to_string());
    statements
}

/// Commit the orders NDJSON, then build `stoat.duckdb` beside it from
/// [`DUCK_NESTED_STATEMENTS`], untracked.
///
/// The database file is closed by the time this returns, so a later open of it
/// starts a DuckDB instance of its own.
fn materialize_duck_nested(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit_bytes(
        "initial commit",
        &[("orders.ndjson", DUCK_NESTED_ORDERS_NDJSON.as_bytes())],
    )?;

    let database = LocalDuck::new()
        .open(&dest.join("stoat.duckdb"), true)
        .context(DuckSnafu)?;
    database.execute(&DUCK_NESTED_STATEMENTS).context(DuckSnafu)
}

/// Commit the sales csv and the returns csv, then build `stoat.duckdb` beside
/// them from [`catalog_statements`], untracked.
///
/// The database file is closed by the time this returns, so a later open of it
/// starts a DuckDB instance of its own.
fn materialize_duck_catalog(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit_bytes(
        "initial commit",
        &[
            ("data/sales.csv", DATA_VIEW_SALES_CSV.as_bytes()),
            ("data/returns.csv", DUCK_CATALOG_RETURNS_CSV.as_bytes()),
        ],
    )?;

    let database = LocalDuck::new()
        .open(&dest.join("stoat.duckdb"), true)
        .context(DuckSnafu)?;
    let statements = catalog_statements();
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    database.execute(&statements).context(DuckSnafu)
}

/// The SQL that builds the `duck-catalog` fixture's database, whose catalog
/// lists two schemas, tables, and a view, as board TableDb draws it.
///
/// The schema `main` holds [`sales_statements`]'s `sales` table, a `reps`
/// table of six reps, and the view `rev_by_rep` of each rep's revenue. The
/// schema `staging` holds the empty table `returns_raw`.
fn catalog_statements() -> Vec<String> {
    let mut statements = sales_statements();
    statements.extend(
        [
            "CREATE TABLE reps (id VARCHAR, name VARCHAR, team VARCHAR)",
            "INSERT INTO reps VALUES ('ada', 'Ada', 'north'), ('rue', 'Rue', 'west'), \
             ('mo', 'Mo', 'south'), ('sol', 'Sol', 'west'), ('lin', 'Lin', 'north'), \
             ('kai', 'Kai', 'south')",
            "CREATE VIEW rev_by_rep AS SELECT rep, sum(revenue) AS revenue FROM sales GROUP BY rep",
            "CREATE SCHEMA staging",
            "CREATE TABLE staging.returns_raw (order_id BIGINT, reason VARCHAR)",
        ]
        .map(String::from),
    );
    statements
}

/// Commit the orders of [`JSON_QUERY_AT_ORDERS_JSON`].
fn materialize_json_query_at(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit(
        "initial commit",
        &[("orders.json", JSON_QUERY_AT_ORDERS_JSON)],
    )?;
    Ok(())
}

/// Builder over a real git2 repository, modeled on the `TestRepo` helper used
/// by the integration tests but authoring every commit with a deterministic
/// signature so SHAs reproduce. Method vocabulary mirrors the in-memory
/// `FakeRepoBuilder`: `commit` seeds history, `staged_file` / `unstaged_file`
/// leave working-tree changes against it.
pub(in crate::fixture) struct FixtureRepo {
    repo: Repository,
    commit_count: i64,
}

impl FixtureRepo {
    pub(in crate::fixture) fn init(dest: &Path) -> Result<Self, FixtureError> {
        // Pin the initial branch to `main` rather than inheriting
        // init.defaultBranch, so fixtures reference a fixed branch name and
        // stay independent of the machine's gitconfig.
        let mut opts = RepositoryInitOptions::new();
        opts.initial_head("main");
        let repo = Repository::init_opts(dest, &opts).context(GitSnafu)?;
        Ok(Self {
            repo,
            commit_count: 0,
        })
    }

    /// Write each `(name, content)` file, stage it, and commit the tree with a
    /// pinned signature. The first call produces a root commit. Later calls
    /// parent off the current HEAD.
    pub(in crate::fixture) fn commit(
        &mut self,
        message: &str,
        files: &[(&str, &str)],
    ) -> Result<&mut Self, FixtureError> {
        for (name, content) in files {
            self.write(name, content)?;
            self.stage(name)?;
        }
        self.commit_staged(message)
    }

    /// [`Self::commit`] for files whose content is bytes, such as a gzip file.
    fn commit_bytes(
        &mut self,
        message: &str,
        files: &[(&str, &[u8])],
    ) -> Result<&mut Self, FixtureError> {
        for (name, content) in files {
            self.write(name, content)?;
            self.stage(name)?;
        }
        self.commit_staged(message)
    }

    /// [`Self::commit`] signed by `author` at `time`, in unix epoch seconds, for
    /// a history that needs more than one author or commits days apart.
    fn commit_as(
        &mut self,
        message: &str,
        author: &str,
        time: i64,
        files: &[(&str, &str)],
    ) -> Result<&mut Self, FixtureError> {
        for (name, content) in files {
            self.write(name, content)?;
            self.stage(name)?;
        }
        self.commit_signed(message, author, time)
    }

    /// Commit the index's tree with a pinned signature, parented off the
    /// current HEAD when there is one.
    fn commit_staged(&mut self, message: &str) -> Result<&mut Self, FixtureError> {
        let time = FIXTURE_EPOCH + self.commit_count;
        self.commit_count += 1;
        self.commit_signed(message, FIXTURE_AUTHOR, time)
    }

    /// Commit the index's tree signed by `author` at `time`, in unix epoch
    /// seconds, parented off the current HEAD when there is one.
    fn commit_signed(
        &mut self,
        message: &str,
        author: &str,
        time: i64,
    ) -> Result<&mut Self, FixtureError> {
        let time = Time::new(time, 0);
        let sig = Signature::new(author, FIXTURE_EMAIL, &time).context(GitSnafu)?;

        // Scope the tree and parent borrows of `self.repo` so they drop before
        // the `&mut self` return. `git2::Tree` holds an immutable borrow of the
        // repo alive until it is dropped.
        {
            let tree = {
                let mut index = self.repo.index().context(GitSnafu)?;
                let tree_id = index.write_tree().context(GitSnafu)?;
                self.repo.find_tree(tree_id).context(GitSnafu)?
            };

            let parents: Vec<Commit<'_>> = self
                .repo
                .head()
                .ok()
                .and_then(|head| head.peel_to_commit().ok())
                .into_iter()
                .collect();
            let parent_refs: Vec<&Commit<'_>> = parents.iter().collect();

            self.repo
                .commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
                .context(GitSnafu)?;
        }

        Ok(self)
    }

    /// The full sha of the commit HEAD names, for a fixture that records one
    /// of its own commits, such as a tour whose stops read them.
    pub(in crate::fixture) fn head_sha(&self) -> Result<String, FixtureError> {
        let commit = self
            .repo
            .head()
            .and_then(|head| head.peel_to_commit())
            .context(GitSnafu)?;
        Ok(commit.id().to_string())
    }

    /// Write `content` to `name` and stage it, leaving a staged modification
    /// against HEAD.
    pub(in crate::fixture) fn staged_file(
        &mut self,
        name: &str,
        content: &str,
    ) -> Result<&mut Self, FixtureError> {
        self.write(name, content)?;
        self.stage(name)?;
        Ok(self)
    }

    /// Write `content` to `name` in the working tree only, leaving an unstaged
    /// modification against the index.
    pub(in crate::fixture) fn unstaged_file(
        &mut self,
        name: &str,
        content: &str,
    ) -> Result<&mut Self, FixtureError> {
        self.write(name, content)?;
        Ok(self)
    }

    /// Remove `name` from both the working tree and the index, leaving a staged
    /// deletion against HEAD.
    fn staged_delete(&mut self, name: &str) -> Result<&mut Self, FixtureError> {
        let path = self.workdir().join(name);
        std::fs::remove_file(&path).context(IoSnafu { path })?;
        let mut index = self.repo.index().context(GitSnafu)?;
        index.remove_path(Path::new(name)).context(GitSnafu)?;
        index.write().context(GitSnafu)?;
        Ok(self)
    }

    /// Remove `name` from the working tree only, leaving an unstaged deletion
    /// against the index.
    pub(in crate::fixture) fn unstaged_delete(
        &mut self,
        name: &str,
    ) -> Result<&mut Self, FixtureError> {
        let path = self.workdir().join(name);
        std::fs::remove_file(&path).context(IoSnafu { path })?;
        Ok(self)
    }

    /// Rename `old` to `new` in both the working tree and the index, leaving a
    /// staged rename against HEAD. The index records a deletion and an
    /// addition. Rename-aware status pairs them back into one entry.
    fn staged_rename(&mut self, old: &str, new: &str) -> Result<&mut Self, FixtureError> {
        let workdir = self.workdir();
        let from = workdir.join(old);
        std::fs::rename(&from, workdir.join(new)).context(IoSnafu { path: from })?;
        let mut index = self.repo.index().context(GitSnafu)?;
        index.remove_path(Path::new(old)).context(GitSnafu)?;
        index.add_path(Path::new(new)).context(GitSnafu)?;
        index.write().context(GitSnafu)?;
        Ok(self)
    }

    /// Create a branch named `name` pointing at the current HEAD commit.
    fn branch(&self, name: &str) -> Result<&Self, FixtureError> {
        let head = self
            .repo
            .head()
            .context(GitSnafu)?
            .peel_to_commit()
            .context(GitSnafu)?;
        self.repo.branch(name, &head, false).context(GitSnafu)?;
        Ok(self)
    }

    /// Point HEAD at branch `name` and reset the working tree and index to it,
    /// so a following [`Self::commit`] extends that branch.
    fn checkout(&self, name: &str) -> Result<&Self, FixtureError> {
        let refname = format!("refs/heads/{name}");
        let target = self.repo.revparse_single(&refname).context(GitSnafu)?;
        self.repo
            .checkout_tree(&target, Some(CheckoutBuilder::new().force()))
            .context(GitSnafu)?;
        self.repo.set_head(&refname).context(GitSnafu)?;
        Ok(self)
    }

    /// Merge branch `name` into HEAD and leave the merge in progress.
    ///
    /// The index is flushed to disk because that is where the conflict view
    /// reads its stages from. A merge held only in memory leaves the on-disk
    /// index clean, which is indistinguishable from no conflict at all.
    ///
    /// Creates no commit, so every sha in the fixture is unchanged and the
    /// module's reproducibility guarantee still holds.
    fn merge_branch(&self, name: &str) -> Result<&Self, FixtureError> {
        let refname = format!("refs/heads/{name}");
        let target = self.repo.revparse_single(&refname).context(GitSnafu)?;
        let annotated = self
            .repo
            .find_annotated_commit(target.id())
            .context(GitSnafu)?;
        self.repo
            .merge(&[&annotated], None, None)
            .context(GitSnafu)?;
        self.repo
            .index()
            .context(GitSnafu)?
            .write()
            .context(GitSnafu)?;
        Ok(self)
    }

    fn workdir(&self) -> PathBuf {
        self.repo
            .workdir()
            .expect("fixture repo is always non-bare")
            .to_path_buf()
    }

    fn write(&self, name: &str, content: impl AsRef<[u8]>) -> Result<(), FixtureError> {
        let path = self.workdir().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context(IoSnafu {
                path: parent.to_path_buf(),
            })?;
        }
        std::fs::write(&path, content).context(IoSnafu { path })?;
        Ok(())
    }

    fn stage(&self, name: &str) -> Result<(), FixtureError> {
        let mut index = self.repo.index().context(GitSnafu)?;
        index.add_path(Path::new(name)).context(GitSnafu)?;
        index.write().context(GitSnafu)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::{
            CherryPickOutcome, CommitFileChangeKind, GitHost, LocalFs, LocalGit, RebaseTodo,
            RebaseTodoOp, RelationInfo,
            duckdb::{ColumnInfo, RelationKind},
        },
        saved_query,
        walkthrough::{self, store},
    };
    use git2::{ObjectType, Sort, TreeWalkMode, TreeWalkResult};
    use serde_json::Value;
    use std::sync::Arc;
    use stoat_state::kit::{doc::ron, syntax::parser};

    #[test]
    fn basic_diff_reports_staged_and_unstaged_split() {
        let dir = tempfile::tempdir().unwrap();
        materialize("basic-diff", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let files = repo.changed_files();

        assert_eq!(files.len(), 2, "one staged and one unstaged entry");
        assert!(files[0].staged);
        assert!(files[0].path.ends_with("staged.txt"));
        assert!(!files[1].staged);
        assert!(files[1].path.ends_with("unstaged.txt"));
    }

    /// The commit holds the HEAD sides of the TableDiff and StructDiff boards'
    /// files and nothing else, and each file's working side stands as an
    /// unstaged change against it.
    #[test]
    fn data_diff_leaves_two_unstaged_data_files() {
        let dir = tempfile::tempdir().unwrap();
        materialize("data-diff", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let workdir = repo.workdir().unwrap();
        let mut status: Vec<(String, bool)> = repo
            .changed_files()
            .iter()
            .map(|f| {
                let path = f.path.strip_prefix(&workdir).unwrap();
                (path.to_str().unwrap().to_string(), f.staged)
            })
            .collect();
        status.sort();

        let paths = ["config/settings.json", "data/sales.csv"].map(|name| workdir.join(name));
        let head = repo.head_contents(&paths.each_ref().map(PathBuf::as_path));
        let working = paths.map(|path| std::fs::read_to_string(path).unwrap());

        assert_eq!(
            (head_files(dir.path()), status, head, working),
            (
                ["config/settings.json", "data/sales.csv"]
                    .map(String::from)
                    .to_vec(),
                [("config/settings.json", false), ("data/sales.csv", false)]
                    .map(|(path, staged)| (path.to_string(), staged))
                    .to_vec(),
                [SETTINGS_HEAD, SALES_HEAD]
                    .map(|text| Some(text.to_string()))
                    .to_vec(),
                [SETTINGS_WORK, SALES_WORK].map(String::from),
            ),
        );
    }

    #[test]
    fn diff_kinds_surfaces_supported_change_kinds() {
        let dir = tempfile::tempdir().unwrap();
        materialize("diff-kinds", dir.path()).unwrap();

        let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_string();
        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let got: Vec<(String, bool, Option<String>)> = repo
            .changed_files()
            .iter()
            .map(|f| {
                (
                    name(&f.path),
                    f.staged,
                    f.renamed_from.as_deref().map(&name),
                )
            })
            .collect();

        assert_eq!(
            got,
            vec![
                ("added-staged.txt".to_string(), true, None),
                ("deleted-staged.txt".to_string(), true, None),
                ("modified-staged.txt".to_string(), true, None),
                (
                    "renamed-to.txt".to_string(),
                    true,
                    Some("renamed-from.txt".to_string()),
                ),
                ("deleted-unstaged.txt".to_string(), false, None),
                ("hunks.txt".to_string(), false, None),
                ("modified-unstaged.txt".to_string(), false, None),
                ("untracked.txt".to_string(), false, None),
            ],
            "every change kind surfaces: the untracked file, both deletions, and the modifications and additions, with the move paired into the one entry that names where it came from",
        );
    }

    #[test]
    fn many_files_reports_ten_changed_across_directories() {
        let dir = tempfile::tempdir().unwrap();
        materialize("many-files", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let workdir = repo.workdir().unwrap();
        let got: Vec<(String, bool)> = repo
            .changed_files()
            .iter()
            .map(|f| {
                (
                    f.path
                        .strip_prefix(&workdir)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_string(),
                    f.staged,
                )
            })
            .collect();

        assert_eq!(
            got,
            vec![
                ("config/echo.txt".to_string(), true),
                ("docs/charlie.txt".to_string(), true),
                ("docs/delta.txt".to_string(), true),
                ("src/alpha.txt".to_string(), true),
                ("src/bravo.txt".to_string(), true),
                ("config/india.txt".to_string(), false),
                ("config/juliet.txt".to_string(), false),
                ("docs/hotel.txt".to_string(), false),
                ("src/foxtrot.txt".to_string(), false),
                ("src/golf.txt".to_string(), false),
            ],
            "ten changed files, staged block then unstaged block, each sorted by path; two clean files absent",
        );
    }

    #[test]
    fn unknown_fixture_name_errors() {
        let dir = tempfile::tempdir().unwrap();
        let err = materialize("does-not-exist", dir.path()).unwrap_err();
        assert!(matches!(err, FixtureError::UnknownFixture { .. }));
    }

    #[test]
    fn basic_diff_head_sha_is_deterministic() {
        let head_sha = || {
            let dir = tempfile::tempdir().unwrap();
            materialize("basic-diff", dir.path()).unwrap();
            let repo = LocalGit::new().discover(dir.path()).unwrap();
            repo.log_commits(None, 1)[0].sha.clone()
        };
        assert_eq!(
            head_sha(),
            head_sha(),
            "pinned signatures must reproduce the sha"
        );
    }

    #[test]
    fn history_has_four_commit_chain() {
        let dir = tempfile::tempdir().unwrap();
        materialize("history", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let log = repo.log_commits(None, 10);

        assert_eq!(log.len(), 4, "four-commit linear chain");
        let head_changes = repo.commit_file_changes(&log[0].sha);
        assert!(head_changes
            .iter()
            .any(|c| c.rel_path.ends_with("tests.txt") && c.kind == CommitFileChangeKind::Added));
    }

    /// The `blame` fixture blames HEAD's `src/chrome.rs` into the runs the
    /// BlameView board draws, over four commits by author and day, and leaves
    /// the file's edited line unstaged.
    #[test]
    fn blame_splits_the_file_into_the_board_s_runs() {
        let dir = tempfile::tempdir().unwrap();
        materialize("blame", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let blame = repo.blame(Path::new("src/chrome.rs"), None).unwrap();
        let commit = |index: u32| {
            let info = &blame.commits[index as usize].info;
            (
                info.author_name.as_str(),
                (info.time - FIXTURE_EPOCH) / 86_400,
            )
        };
        let commits: Vec<_> = (0..blame.commits.len() as u32).map(commit).collect();
        let runs: Vec<_> = blame
            .runs
            .iter()
            .map(|run| (run.start_line, run.lines, commit(run.commit)))
            .collect();
        let changed: Vec<_> = repo
            .changed_files()
            .into_iter()
            .map(|file| (file.path.ends_with("src/chrome.rs"), file.staged))
            .collect();

        let [first, second, third, fourth] = [("Lee", 0), ("Ana", 15), ("Lee", 18), ("Lee", 20)];
        assert_eq!(
            (commits, runs, changed),
            (
                vec![first, second, third, fourth],
                vec![
                    (0, 3, first),
                    (3, 6, second),
                    (9, 4, first),
                    (13, 3, third),
                    (16, 1, first),
                    (17, 3, third),
                    (20, 5, first),
                    (25, 2, fourth),
                    (27, 14, first),
                ],
                vec![(true, false)],
            ),
            "the commits by author and day, the runs, and the one unstaged file",
        );
    }

    #[test]
    fn conflict_cherry_pick_reports_conflict() {
        let dir = tempfile::tempdir().unwrap();
        materialize("conflict", dir.path()).unwrap();

        let git = Repository::open(dir.path()).unwrap();
        let ours = git.revparse_single("main").unwrap().id().to_string();
        let theirs = git.revparse_single("theirs").unwrap().id().to_string();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        match repo.cherry_pick_tree(&theirs, &ours).unwrap() {
            CherryPickOutcome::Conflict { files } => {
                assert!(files.iter().any(|f| f.path.ends_with("file.txt")));
            },
            other => panic!("expected conflict, got {other:?}"),
        }
    }

    /// The fixture ships mid-merge, which is what `:conflict` needs.
    ///
    /// Reading the stages off the on-disk index is the same thing the conflict
    /// view does, so a fixture that only diverged two branches would look
    /// identical to a repo with nothing to resolve.
    #[test]
    fn conflict_leaves_an_unmerged_index() {
        let dir = tempfile::tempdir().unwrap();
        materialize("conflict", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let conflicted = repo.conflicted_paths();
        assert_eq!(conflicted.len(), 1, "got {conflicted:?}");
        assert!(conflicted[0].ends_with("file.txt"), "got {conflicted:?}");
    }

    /// The paused merge writes index stages and working-tree markers but no
    /// commit, so every sha the fixture promises to reproduce is untouched.
    #[test]
    fn conflict_shas_survive_the_merge() {
        let sha = |dir: &Path| {
            let git = Repository::open(dir).unwrap();
            (
                git.revparse_single("main").unwrap().id().to_string(),
                git.revparse_single("theirs").unwrap().id().to_string(),
                git.head()
                    .unwrap()
                    .peel_to_commit()
                    .unwrap()
                    .id()
                    .to_string(),
            )
        };

        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        materialize("conflict", a.path()).unwrap();
        materialize("conflict", b.path()).unwrap();

        let (main, theirs, head) = sha(a.path());
        assert_eq!(sha(b.path()), (main.clone(), theirs, head.clone()));
        assert_eq!(
            head, main,
            "the merge is paused, so HEAD is still main's tip"
        );
    }

    #[test]
    fn deep_paths_commits_five_files_and_leaves_no_change() {
        let dir = tempfile::tempdir().unwrap();
        materialize("deep-paths", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let missing: Vec<&str> = DEEP_PATHS
            .iter()
            .map(|&(path, _)| path)
            .filter(|path| !dir.path().join(path).is_file())
            .collect();
        assert_eq!(
            (repo.changed_files().len(), missing),
            (0, Vec::<&str>::new())
        );
    }

    /// Each query that a deep-paths scene types picks a known set of the
    /// fixture's rows. `z` picks the 161-char path, `v` the three long paths,
    /// and `q` the `q/` path.
    #[test]
    fn the_deep_paths_queries_match_their_rows() {
        let root = Path::new("/deep");
        let mut list = crate::picker::PickList::default();
        list.set_base(
            DEEP_PATHS
                .iter()
                .map(|&(path, _)| root.join(path))
                .collect(),
        );
        let mut matches = |query: &str| {
            list.refilter(query, root);
            list.filtered.len()
        };

        assert_eq!([matches("z"), matches("v"), matches("q")], [1, 3, 1]);
    }

    #[test]
    fn rust_lsp_is_clean_crate() {
        let dir = tempfile::tempdir().unwrap();
        materialize("rust-lsp", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        assert!(repo.changed_files().is_empty(), "clean tree at HEAD");

        let head = repo.log_commits(None, 1)[0].sha.clone();
        let tree = repo.commit_tree(&head).unwrap();
        assert!(tree.contains_key(Path::new("Cargo.toml")));
        assert!(tree.contains_key(Path::new("src/main.rs")));
    }

    #[test]
    fn rust_diff_reports_staged_util_and_unstaged_main() {
        let dir = tempfile::tempdir().unwrap();
        materialize("rust-diff", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let workdir = repo.workdir().unwrap();
        let got: Vec<(String, bool)> = repo
            .changed_files()
            .iter()
            .map(|f| {
                (
                    f.path
                        .strip_prefix(&workdir)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_string(),
                    f.staged,
                )
            })
            .collect();

        assert_eq!(
            got,
            vec![
                ("src/util.rs".to_string(), true),
                ("src/main.rs".to_string(), false),
            ],
            "staged util.rs before unstaged main.rs",
        );
    }

    /// The committed changelog decodes to its text, and nothing else changed.
    #[test]
    fn read_only_commits_a_gzip_changelog() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        materialize("read-only", dir.path()).unwrap();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let mut text = String::new();
        flate2::read::MultiGzDecoder::new(
            std::fs::File::open(dir.path().join("CHANGELOG.md.gz")).unwrap(),
        )
        .read_to_string(&mut text)
        .unwrap();

        assert_eq!(
            (repo.changed_files().len(), text),
            (0, READ_ONLY_CHANGELOG.to_string()),
            "a clean tree whose one file holds the changelog",
        );
    }

    /// The eleven data files are the commit's whole tree, the gzip csv decodes
    /// to the plain csv, the csv runs 60 lines, and the list that ends the
    /// shapes file holds 250 items, one a line. The three minified files hold
    /// one line each, with no line break at the end.
    #[test]
    fn data_view_commits_eleven_data_files() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        materialize("data-view", dir.path()).unwrap();
        let names = head_files(dir.path());

        let csv = std::fs::read_to_string(dir.path().join("data/sales.csv")).unwrap();
        let mut gunzipped = String::new();
        flate2::read::MultiGzDecoder::new(
            std::fs::File::open(dir.path().join("data/sales.csv.gz")).unwrap(),
        )
        .read_to_string(&mut gunzipped)
        .unwrap();

        let shapes = std::fs::read_to_string(dir.path().join("data/shapes.json")).unwrap();
        let items = shapes
            .lines()
            .filter(|line| line.starts_with("    "))
            .count();
        let unbroken = ["data/response.json", "data/minified.json", "data/min.json"].map(|name| {
            let text = std::fs::read_to_string(dir.path().join(name)).unwrap();
            (text.len(), text.contains('\n'))
        });

        assert_eq!(
            (
                names,
                gunzipped == csv,
                csv.lines().count(),
                items,
                unbroken
            ),
            (
                [
                    "ci.yaml",
                    "data/min.json",
                    "data/minified.json",
                    "data/response.json",
                    "data/sales.csv",
                    "data/sales.csv.gz",
                    "data/settings.jsonc",
                    "data/shapes.json",
                    "data/stoat.json",
                    "orders.json",
                    "theme.ron",
                ]
                .map(String::from)
                .to_vec(),
                true,
                60,
                250,
                [(201, false), (54, false), (31, false)],
            ),
        );
    }

    /// The committed `theme.ron` reads as the StructFormats board's struct,
    /// with no problem, the root tag `Theme`, and five fields.
    #[test]
    fn the_data_view_ron_file_is_the_formats_board_struct() {
        let dir = tempfile::tempdir().unwrap();
        materialize("data-view", dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("theme.ron")).unwrap();
        let doc = ron::read("theme.ron", Arc::from(text));
        let root = doc.root();

        let problems: Vec<&str> = doc
            .problems()
            .iter()
            .map(|problem| problem.message.as_str())
            .collect();
        let fields: Vec<String> = root
            .entries()
            .into_iter()
            .map(|(name, _)| name.to_string())
            .collect();

        assert_eq!(
            (problems, root.tag(), fields),
            (
                Vec::<&str>::new(),
                Some("Theme"),
                ["name", "panels", "accent", "gutter", "dim"]
                    .map(String::from)
                    .to_vec(),
            ),
        );
    }

    /// The csv and the tour are the commit's whole tree, and every range in
    /// the tour still covers what it captured in the committed csv.
    #[test]
    fn data_tour_commits_the_csv_and_a_tour_over_it() {
        let dir = tempfile::tempdir().unwrap();
        materialize("data-tour", dir.path()).unwrap();
        let tour = store::load(&LocalFs, dir.path(), "tour").expect("the tour is committed");
        let drift = walkthrough::validate(&tour, &store::reader(&LocalFs, dir.path()));

        assert_eq!(
            (head_files(dir.path()), drift),
            (
                [".stoat/walkthroughs/tour.json", "data/sales.csv"]
                    .map(String::from)
                    .to_vec(),
                Vec::new(),
            ),
        );
    }

    /// The statements make the table, insert the csv's 59 orders in file
    /// order with their numbers bare, and end with the table's comment.
    #[test]
    fn sales_statements_insert_every_order_of_the_csv() {
        let statements = sales_statements();

        assert_eq!(
            (statements.len(), statements[1].as_str(), statements.last()),
            (
                61,
                "INSERT INTO sales VALUES \
                 (10241, '2026-10-13', 'west', 'stoat tee', 6, 144.00, 'ada')",
                Some(&"COMMENT ON TABLE sales IS 'imported from data/sales.csv'".to_string()),
            ),
        );
    }

    /// The database holds the csv's orders as one typed table with its comment,
    /// and the commit holds the csv alone, since the database stays untracked.
    #[test]
    fn duck_table_holds_the_sales_table() {
        let columns = column_infos(&[
            ("order_id", "BIGINT"),
            ("date", "DATE"),
            ("region", "VARCHAR"),
            ("product", "VARCHAR"),
            ("qty", "INTEGER"),
            ("revenue", "DECIMAL(10,2)"),
            ("rep", "VARCHAR"),
        ]);

        assert_eq!(
            database_fixture("duck-table"),
            (
                vec![RelationInfo {
                    schema: "main".to_string(),
                    name: "sales".to_string(),
                    kind: RelationKind::Table,
                    rows: Some(59),
                    columns,
                    comment: Some("imported from data/sales.csv".to_string()),
                }],
                vec!["data/sales.csv".to_string()],
            ),
        );
    }

    /// The database holds the three orders as one table with nested columns
    /// and its comment, and the commit holds the NDJSON alone, since the
    /// database stays untracked.
    #[test]
    fn duck_nested_holds_the_orders_table() {
        let columns = column_infos(&[
            ("order_id", "BIGINT"),
            (
                "customer",
                "STRUCT(\"name\" VARCHAR, tier VARCHAR, since VARCHAR)",
            ),
            ("items", "STRUCT(sku VARCHAR, qty INTEGER)[]"),
            ("tags", "VARCHAR[]"),
            ("meta", "JSON"),
            ("total", "DECIMAL(10,2)"),
        ]);

        assert_eq!(
            database_fixture("duck-nested"),
            (
                vec![RelationInfo {
                    schema: "main".to_string(),
                    name: "orders".to_string(),
                    kind: RelationKind::Table,
                    rows: Some(3),
                    columns,
                    comment: Some("imported from orders.ndjson".to_string()),
                }],
                vec!["orders.ndjson".to_string()],
            ),
        );
    }

    /// The commit holds the orders alone. Their lamps, which both queries of
    /// the board find, stand on the board's lines 7 and 24, its second order
    /// opens on line 19, and the last order takes no comma.
    #[test]
    fn json_query_nested_holds_the_boards_orders() {
        let dir = tempfile::tempdir().unwrap();
        materialize("json-query-nested", dir.path()).unwrap();
        let orders = std::fs::read_to_string(dir.path().join("orders.json")).unwrap();
        let lines: Vec<&str> = orders.lines().collect();

        assert_eq!(
            (
                head_files(dir.path()),
                lines.len(),
                [7, 19, 24, 196].map(|line| lines[line - 1]),
            ),
            (
                vec!["orders.json".to_string()],
                197,
                [
                    r#"      {"sku": "lamp", "qty": 3, "price": 40.0}"#,
                    "  {",
                    r#"      {"sku": "lamp", "qty": 2, "price": 40.0},"#,
                    "  }",
                ],
            ),
        );
    }

    /// The commit holds the orders alone, one to a line, and the paid ones
    /// fall into the board's three tiers. Each tier reads as its count of
    /// orders and their total.
    #[test]
    fn json_query_group_holds_paid_orders_in_three_tiers() {
        let dir = tempfile::tempdir().unwrap();
        materialize("json-query-group", dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("orders.json")).unwrap();
        let lines: Vec<&str> = text.lines().collect();

        let orders: Vec<Value> = serde_json::from_str(&text).unwrap();
        let paid = ["gold", "silver", "bronze"].map(|tier| {
            let totals: Vec<f64> = orders
                .iter()
                .filter(|order| order["status"] == "paid" && order["customer"]["tier"] == tier)
                .map(|order| order["total"].as_f64().unwrap())
                .collect();
            (totals.len(), totals.iter().sum::<f64>())
        });

        assert_eq!(
            (
                head_files(dir.path()),
                (orders.len(), lines.len()),
                lines.iter().map(|line| line.len()).max(),
                lines[1],
                paid,
            ),
            (
                vec!["orders.json".to_string()],
                (36, 38),
                Some(112),
                r#"  {"order_id": 10241, "status": "paid", "customer": {"name": "Ada Okafor", "tier": "gold"}, "total": 20.00},"#,
                [(14, 506.0), (12, 450.0), (6, 228.0)],
            ),
        );
    }

    /// The commit holds the data files and the four queries alone. Each query
    /// parses clean, and the list of them reads as the board's rows do.
    #[test]
    fn json_query_into_saves_the_boards_queries() {
        let dir = tempfile::tempdir().unwrap();
        materialize("json-query-into", dir.path()).unwrap();
        let queries = saved_query::load_all(&LocalFs, dir.path()).unwrap();
        let rows: Vec<_> = queries
            .iter()
            .map(|query| {
                let faults = parser::parse(&query.text).diagnostics;
                (
                    query.name.as_str(),
                    query.source.as_deref(),
                    query.steps.as_str(),
                    faults,
                )
            })
            .collect();

        let (orders, events) = (Some("orders.json"), Some("events.ndjson"));
        assert_eq!(
            (head_files(dir.path()), rows),
            (
                [
                    ".stoat/queries/error-events.kit",
                    ".stoat/queries/lamp-items.kit",
                    ".stoat/queries/paid-gold.kit",
                    ".stoat/queries/tier-revenue.kit",
                    "events.ndjson",
                    "orders-gold.json",
                    "orders.json",
                ]
                .map(String::from)
                .to_vec(),
                vec![
                    (
                        "error-events",
                        events,
                        "filter \u{b7} sort \u{b7} take",
                        vec![]
                    ),
                    ("lamp-items", orders, "at items \u{b7} filter", vec![]),
                    (
                        "paid-gold",
                        orders,
                        "filter \u{b7} select \u{b7} into",
                        vec![]
                    ),
                    ("tier-revenue", orders, "group \u{b7} sort", vec![]),
                ],
            ),
        );
    }

    /// The database lists two tables and a view in `main`, then the empty
    /// table of `staging`. Read back from its file, DuckDB lists a schema's
    /// tables by name and then its views, whatever order the fixture made them
    /// in, so `reps` comes before `sales`. The commit holds the two csv files
    /// alone, and only `sales` carries an import comment, so `data/returns.csv`
    /// is the catalog's one raw file.
    #[test]
    fn duck_catalog_holds_its_relations_and_one_raw_file() {
        let (relations, files) = database_fixture("duck-catalog");
        let relations: Vec<_> = relations
            .iter()
            .map(|info| {
                (
                    info.schema.as_str(),
                    info.name.as_str(),
                    info.kind,
                    info.rows,
                    info.comment.as_deref(),
                )
            })
            .collect();

        assert_eq!(
            (relations, files),
            (
                vec![
                    ("main", "reps", RelationKind::Table, Some(6), None),
                    (
                        "main",
                        "sales",
                        RelationKind::Table,
                        Some(59),
                        Some("imported from data/sales.csv"),
                    ),
                    ("main", "rev_by_rep", RelationKind::View, None, None),
                    ("staging", "returns_raw", RelationKind::Table, Some(0), None),
                ],
                ["data/returns.csv", "data/sales.csv"]
                    .map(String::from)
                    .to_vec(),
            ),
        );
    }

    /// The relations of the `stoat.duckdb` the fixture `name` writes, read
    /// through a fresh open of the file, and the files of its HEAD tree.
    fn database_fixture(name: &str) -> (Vec<RelationInfo>, Vec<String>) {
        let dir = tempfile::tempdir().expect("a temporary directory");
        materialize(name, dir.path()).expect("the fixture materializes");
        let relations = LocalDuck::new()
            .open(&dir.path().join("stoat.duckdb"), false)
            .and_then(|database| database.relations())
            .expect("the database lists its relations");

        (relations, head_files(dir.path()))
    }

    /// A [`ColumnInfo`] for each `(name, type text)` pair, in order.
    fn column_infos(pairs: &[(&str, &str)]) -> Vec<ColumnInfo> {
        pairs
            .iter()
            .map(|(name, type_text)| ColumnInfo {
                name: name.to_string(),
                type_text: type_text.to_string(),
            })
            .collect()
    }

    /// The path of each file in the tree of HEAD in the repository at `dir`,
    /// sorted.
    fn head_files(dir: &Path) -> Vec<String> {
        let git = Repository::open(dir).expect("the fixture is a repository");
        let mut names = Vec::new();
        git.head()
            .and_then(|head| head.peel_to_tree())
            .expect("HEAD has a tree")
            .walk(TreeWalkMode::PreOrder, |root, entry| {
                if entry.kind() == Some(ObjectType::Blob) {
                    names.push(format!("{root}{}", entry.name().expect("a utf-8 name")));
                }
                TreeWalkResult::Ok
            })
            .expect("the tree walks");
        names.sort();
        names
    }

    #[test]
    fn rebase_replays_feature_onto_main_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        materialize("rebase", dir.path()).unwrap();

        let git = Repository::open(dir.path()).unwrap();
        let main_tip = git.revparse_single("main").unwrap().id();
        let feature_tip = git.revparse_single("feature").unwrap().id();

        let feature_shas: Vec<String> = {
            let mut walk = git.revwalk().unwrap();
            walk.set_sorting(Sort::TOPOLOGICAL | Sort::REVERSE).unwrap();
            walk.push(feature_tip).unwrap();
            walk.hide(main_tip).unwrap();
            walk.map(|oid| oid.unwrap().to_string()).collect()
        };

        let todo: Vec<RebaseTodo> = feature_shas
            .iter()
            .map(|sha| RebaseTodo {
                op: RebaseTodoOp::Pick,
                sha: sha.clone(),
                message: String::new(),
            })
            .collect();

        let repo = LocalGit::new().discover(dir.path()).unwrap();
        let new_sha = repo
            .run_rebase(&main_tip.to_string(), &todo)
            .expect("disjoint-file feature rebases onto main without conflict");

        let tree = repo.commit_tree(&new_sha).unwrap();
        let files: Vec<&str> = tree.keys().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(
            files,
            vec![
                "ast.txt",
                "base.txt",
                "deploy.txt",
                "docs.txt",
                "lexer.txt",
                "parser.txt",
            ],
            "rebased feature tip carries all six files from both branches",
        );
    }
}
