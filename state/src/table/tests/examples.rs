//! The worked examples of the Kit spec, each run over the file its words are about.
//!
//! The spec numbers them R1 to R25 and M1 to M27, each a query with a few words on what it does.
//! The query is the block that the parser's corpus keeps as the spec writes it. What it gives is
//! worked out from the words and the file and never taken from a run, so a failing row is a run
//! that does not do what the spec says.

use super::{received, sources};
use crate::{
    data_yaml,
    host::{FakeFs, MemoryDuckHost},
    table::{
        Job, JobInput, Sources, TableMsg, WORKSPACE_DATABASE, relation::RelationRef,
        scan::ScanLimits, source_format,
    },
    test_fixture::table::{
        FORMATS_RON, FORMATS_YAML, ORDERS_JSON, ORDERS_SQL, SALES_CSV, SALES_SQL, catalog_sql,
    },
};
use flate2::{Compression, read::GzEncoder};
use std::{io::Read, iter, path::Path, sync::Arc};
use stoat_kit::{
    diag::{Code, Diagnostic},
    run::Event,
};
use stoat_language::LanguageRegistry;
use stoat_text::Rope;

/// The orders of [`ORDERS_JSON`], each as a row that holds the whole record reads.
const ADA: &str = "{order_id = 10241, status = paid, customer = {name = Ada, tier = gold}, \
                   items = [{sku = mug, qty = 2}, {sku = tee, qty = 1}], coupon = ERM10, \
                   total = 52.00}";
const LIN: &str = "{order_id = 10242, status = refunded, customer = {name = Lin, tier = silver}, \
                   items = [{sku = lamp, qty = 2}], total = 59.00}";
const KAI: &str = "{order_id = 10243, status = paid, customer = {name = Kai, tier = gold}, \
                   items = [{sku = mat, qty = 1}, {sku = pen, qty = 4}, {sku = mug, qty = 1}], \
                   coupon = null, total = 77.50}";

/// Two orders, with a schema that holds the customer and the shipment of each in place of the
/// adapter `crm` that the spec's words are about.
const CRM_SQL: &str = r#"
CREATE TABLE orders (order_id BIGINT, status VARCHAR, customer_id BIGINT, total DECIMAL(10,2));
INSERT INTO orders VALUES (10241, 'paid', 1, 52.00), (10242, 'refunded', 2, 59.00);
CREATE SCHEMA crm;
CREATE TABLE crm.customers (id BIGINT, email VARCHAR, region VARCHAR);
INSERT INTO crm.customers VALUES (1, 'ada@example.com', 'EU'), (2, 'lin@example.com', 'US');
CREATE TABLE crm.shipments ("order" BIGINT, state VARCHAR, shipped_at DATE);
INSERT INTO crm.shipments VALUES (10241, 'delivered', '2026-12-03'), (10242, 'lost', NULL);"#;

/// The spec's block `$name`, from the parser's corpus.
macro_rules! block {
    ($name:literal) => {
        include_str!(concat!("../../../../kit/tests/corpus/", $name, ".kit"))
    };
}

/// The example's name, its query, the workspace the query runs in, and the lines that
/// [`Workspace::run`] gives.
type Example<'a> = (&'a str, &'a str, Workspace, &'a [&'a str]);

/// What a query can read, a file or a table by its name.
#[derive(Default)]
struct Workspace {
    /// The name and the text of the file the pane shows, or `None` for a pane over the database.
    shown: Option<(&'static str, String)>,
    /// The table the pane shows, which a query with no `from` reads.
    relation: Option<&'static str>,
    /// The files no pane shows, each by its name.
    files: Vec<(&'static str, Vec<u8>)>,
    /// The statements that fill the database.
    sql: String,
}

impl Workspace {
    fn and_file(mut self, name: &'static str, bytes: impl Into<Vec<u8>>) -> Self {
        self.files.push((name, bytes.into()));
        self
    }

    /// What `query` gives in the workspace's pane, in lines, with the pane's file read as a
    /// stream where `streams` holds.
    ///
    /// A line is a row as a cell shows it, or for a `set` the text of the pane's file with the
    /// edits in it, or for an `into` a file the text of that file. After those come each note of
    /// the run with its count, the table an `into` writes, and each alias that a `set` moves. A
    /// refusal gives its code alone, or the reason where the engine does not run a step.
    fn run(&self, query: &str, streams: bool) -> Vec<String> {
        let root = Path::new("/w");
        let database = root.join(WORKSPACE_DATABASE);
        let fs = FakeFs::new();
        for (name, bytes) in &self.files {
            fs.insert_file(root.join(name), bytes);
        }
        let duck = MemoryDuckHost::new();
        if !self.sql.is_empty() {
            fs.insert_file(&database, "");
            duck.seed(&database, &self.sql).expect("the tables fill");
        }

        let shown = self
            .shown
            .as_ref()
            .map(|(name, text)| (*name, root.join(name), Rope::from(text.as_str())));
        let input = match &shown {
            Some((name, path, rope)) => JobInput::File {
                rope: rope.clone(),
                name: name.to_string(),
                format: source_format(path).expect("a data file"),
                doc: None,
                streams,
                stored: false,
            },
            None => JobInput::Database {
                path: database.clone(),
                relation: self.relation.map(|name| RelationRef {
                    schema: "main".to_string(),
                    name: name.to_string(),
                }),
            },
        };
        let messages = received(
            Job {
                input,
                query: query.to_string(),
                sources: Sources {
                    root: root.to_path_buf(),
                    own: shown.as_ref().map(|(_, path, _)| path.clone()),
                    buffers: shown
                        .into_iter()
                        .map(|(_, path, rope)| (path, rope))
                        .collect(),
                    fs: Arc::new(fs),
                    duck: Arc::new(duck),
                    databases: vec![database],
                    yaml: data_yaml::grammar(&LanguageRegistry::deferred()),
                    ..sources()
                },
                version: 0,
                matches: false,
                clock: None,
                limits: ScanLimits::default(),
            },
            false,
        );

        let mut own = None;
        let mut lines = Vec::new();
        let mut moves = Vec::new();
        for message in messages {
            match message {
                TableMsg::Loaded(doc) => own = Some(doc),
                TableMsg::Refused(diagnostics) => lines.extend(diagnostics.iter().map(refusal)),
                TableMsg::Moves(found) => moves = found,
                TableMsg::Event(Event::Error(diagnostic)) => lines.push(refusal(&diagnostic)),
                TableMsg::Event(Event::Rows(rows)) => {
                    lines.extend(rows.iter().map(|row| row.value.to_string()));
                },
                TableMsg::Event(Event::Done(summary)) => {
                    if let (Some(write), Some(doc)) = (&summary.write, &own) {
                        let mut text = doc.text().to_string();
                        for edit in write.text_edits().into_iter().rev() {
                            text.replace_range(edit.range, &edit.text);
                        }
                        lines = vec![text];
                    }
                    if let Some(output) = &summary.output {
                        lines = vec![output.text()];
                    }
                    let notes = summary.notes.iter();
                    lines.extend(notes.map(|note| format!("{} {}", note.count, note.text)));
                    lines.extend(summary.into.map(|into| format!("into {}", into.table)));
                },
                _ => {},
            }
        }
        if let Some(doc) = own {
            let moves = moves.into_iter();
            lines.extend(moves.map(|(at, note)| format!("{} {note}", doc.path_at(at))));
        }
        lines
    }
}

/// The example gives what the spec says it reads.
#[test]
fn each_reading_example_gives_what_the_spec_says() {
    let strays = format!("{SALES_CSV}10251,2026-10-23,west,den lamp,n/a,118.00,rue\n");
    let last_month = head(SALES_CSV, 9).replace("2,48.00", "1,24.00");
    let changed = format!(
        "{{s = {}, old = {}, delta = 24.00}}",
        sale(10244),
        sale(10244).replace("qty = 2, revenue = 48.00", "qty = 1, revenue = 24.00"),
    );
    let compared = || file("sales.csv", SALES_CSV).and_file("sales_last_month.csv", &*last_month);

    let gifts = adding(
        &ORDERS_JSON.replace("tee", "lamp"),
        [
            r#""tags": ["gift", "eu"]"#,
            r#""tags": ["vip"]"#,
            r#""tags": ["gift"]"#,
        ],
    );
    let [ada, lin, kai] = [
        adding(&ADA.replace("tee", "lamp"), ["tags = [gift, eu]"]),
        adding(LIN, ["", "tags = [vip]"]),
        adding(KAI, ["", "", "tags = [gift]"]),
    ];
    let ndjson = gifts.replace("\n   ", " ").replace("},\n", "}\n");
    let ndjson = ndjson.trim_matches(['[', ']', '\n']);
    let nested_sql = format!(
        "{ORDERS_SQL} \
         INSERT INTO orders SELECT * REPLACE (10250 AS order_id, ['eu'] AS tags) \
         FROM orders WHERE order_id = 10241; \
         INSERT INTO orders SELECT * REPLACE (10251 AS order_id, \
         {{'name': 'Lin', 'tier': 'silver', 'since': '2020'}} AS customer) \
         FROM orders WHERE order_id = 10243;"
    );

    let reps_sql = format!("{} DROP VIEW rev_by_rep;", catalog_sql());
    let rep_id_sql = format!(
        "{reps_sql} DELETE FROM sales WHERE order_id <> 10241; \
         ALTER TABLE sales RENAME rep TO rep_id; ALTER TABLE reps RENAME id TO rep_id;"
    );
    let coupons = ORDERS_JSON
        .replace(r#""Lin""#, r#""Lin", "code": "ERM20""#)
        .replace("pen", "ERM-pen");
    let shipped = adding(
        ORDERS_JSON,
        [
            r#""shipped_at": "2026-12-03""#,
            r#""shipped_at": "soon""#,
            r#""shipped_at": "2026-11-30""#,
        ],
    );

    check(
        "R",
        1..=25,
        &[
            (
                "R1",
                block!("r01"),
                file("sales.csv", SALES_CSV),
                &[&sale(10246), &sale(10241), &sale(10242)],
            ),
            (
                "R1",
                block!("r01"),
                Workspace {
                    relation: Some("sales"),
                    ..tables(SALES_SQL)
                },
                &[&sale(10246), &sale(10241), &sale(10242)],
            ),
            (
                "R2",
                block!("r02"),
                file("sales.csv", strays),
                &[
                    &sale(10245),
                    &sale(10246),
                    &sale(10249),
                    "1 skipped: qty is a string",
                ],
            ),
            (
                "R3",
                block!("r03"),
                tables(reps_sql),
                &[
                    "{name = Rue, team = west, revenue = 901.00, orders = 3}",
                    "{name = Kai, team = south, revenue = 264.00, orders = 1}",
                    "{name = Ada, team = north, revenue = 254.50, orders = 3}",
                    "{name = Lin, team = north, revenue = 216.00, orders = 1}",
                    "{name = Sol, team = west, revenue = 140.00, orders = 1}",
                    "{name = Mo, team = south, revenue = 56.00, orders = 1}",
                    "into main.rev_by_rep",
                ],
            ),
            ("R4", block!("r04"), orders(), &[KAI, ADA]),
            ("R5", line(block!("r05"), 0), orders(), &[ADA, KAI]),
            (
                "R5",
                line(block!("r05"), 1),
                orders(),
                &[KAI, "1 coupon is missing"],
            ),
            ("R5", line(block!("r05"), 2), orders(), &[LIN]),
            ("R6", block!("r06"), orders(), &[LIN]),
            (
                "R7",
                line(block!("r07"), 0),
                file("orders.json", &*gifts),
                &[&ada, &kai],
            ),
            (
                "R7",
                line(block!("r07"), 1),
                file("orders.json", &*gifts),
                &[&ada, &lin],
            ),
            (
                "R7",
                line(block!("r07"), 2),
                file("orders.json", &*gifts),
                &[&lin],
            ),
            (
                "R8",
                block!("r08"),
                orders(),
                &[
                    "{order_id = 10241, items = {sku = mug, qty = 2}, customer = {name = Ada}}",
                    "{order_id = 10241, items = {sku = tee, qty = 1}, customer = {name = Ada}}",
                    "{order_id = 10242, items = {sku = lamp, qty = 2}, customer = {name = Lin}}",
                    "{order_id = 10243, items = {sku = mat, qty = 1}, customer = {name = Kai}}",
                    "{order_id = 10243, items = {sku = pen, qty = 4}, customer = {name = Kai}}",
                    "{order_id = 10243, items = {sku = mug, qty = 1}, customer = {name = Kai}}",
                ],
            ),
            (
                "R9",
                block!("r09"),
                tables(nested_sql),
                &[
                    "{order_id = 10245, customer = {name = Rue, tier = gold, since = 2021}, \
                     items = [{sku = lamp, qty = 2}], tags = [gift, vip], \
                     meta = {source = web, coupon = null}, total = 118.00}",
                    "{order_id = 10243, customer = {name = Kai, tier = gold, since = 2019}, \
                     items = [{sku = mat, qty = 1}, {sku = pen, qty = 4}, {sku = mug, qty = 1}], \
                     tags = [gift], meta = {source = web, note = wrap it}, total = 77.50}",
                    "{order_id = 10241, customer = {name = Ada, tier = gold, since = 2023}, \
                     items = [{sku = mug, qty = 2}, {sku = tee, qty = 1}], tags = [gift, eu], \
                     meta = {source = web, coupon = ERM10}, total = 52.00}",
                ],
            ),
            (
                "R9",
                block!("r09"),
                file("orders.ndjson", ndjson),
                &[&kai, &ada],
            ),
            (
                "R10",
                block!("r10"),
                ci(),
                &["{@key = test, timeout = 45, runs-on = nixos}"],
            ),
            (
                "R11",
                block!("r11"),
                theme(),
                &["Panel {radius = 2, shadow = Drop(14, 32)}"],
            ),
            ("R12", block!("r12"), compared(), &[&changed]),
            (
                "R13",
                block!("r13"),
                compared(),
                &[
                    &format!("{{s = {}}}", sale(10249)),
                    &format!("{{s = {}}}", sale(10250)),
                ],
            ),
            (
                "R14",
                block!("r14"),
                ci(),
                &[
                    "{@path = $[0].defaults.timeout, this = 30}",
                    "{@path = $[0].jobs.test.timeout, this = 45}",
                    "{@path = $[0].jobs.lint.timeout, this = 30}",
                ],
            ),
            (
                "R15",
                block!("r15"),
                file("orders.json", coupons),
                &["ERM10", "ERM20"],
            ),
            ("R16", block!("r16"), orders(), &[LIN]),
            (
                "R17",
                block!("r17"),
                tables(rep_id_sql),
                &[&format!(
                    "{{sales = {}, reps = {{rep_id = ada, name = Ada, team = north}}}}",
                    sale(10241).replace("rep", "rep_id"),
                )],
            ),
            (
                "R18",
                block!("r18"),
                tables(CRM_SQL),
                &["{o = {order_id = 10241, total = 52.00}, \
                   c = {email = ada@example.com, region = EU}}"],
            ),
            ("R19", block!("r19"), tables(CRM_SQL), &["E-option"]),
            (
                "R20",
                block!("r20"),
                tables(CRM_SQL),
                &[
                    "{o = {order_id = 10241, status = paid, customer_id = 1, total = 52.00}, \
                   s = {order = 10241, shipped_at = 2026-12-03}}",
                ],
            ),
            (
                "R21",
                block!("r21"),
                file("orders.json", ORDERS_JSON.replace("52.00", "42.00")),
                &[
                    &ADA.replace("52.00", "42.00"),
                    "1 skipped: total is a string",
                ],
            ),
            (
                "R22",
                block!("r22"),
                file("orders.json", shipped),
                &[
                    &adding(ADA, ["shipped_at = 2026-12-03"]),
                    "1 skipped: shipped_at is not a date",
                ],
            ),
            (
                "R23",
                block!("r23"),
                file("orders.json", ORDERS_JSON.replace("tee", "lamp")),
                &["{sku = lamp, qty = 1}"],
            ),
            (
                "R24",
                block!("r24"),
                orders(),
                &["{tier = gold}", "{tier = silver}"],
            ),
            (
                "R25",
                block!("r25"),
                file(
                    "orders.json",
                    adding(ORDERS_JSON, [r#""meta": {"source": "web"}"#]),
                ),
                &[
                    &ADA.replace("coupon = ERM10, ", ""),
                    LIN,
                    &KAI.replace("coupon = null, ", ""),
                ],
            ),
        ],
    );
}

/// The example gives what the spec says it writes.
///
/// One with a step that the engine does not run stands by its name with the engine's reason, which
/// is a result that the spec does not give it. M15 has no query.
#[test]
fn each_mutating_example_gives_what_the_spec_says() {
    let stale = SALES_CSV
        .replace(",48.00", ",44.00")
        .replace(",264.00", ",242.00");
    let compressed = || {
        let empty_sale = "10251,2026-10-23,west,den lamp,0,0.00,rue\n";
        tables("").and_file("sales.csv.gz", gzip(&(head(SALES_CSV, 3) + empty_sale)))
    };
    let with_ids = |text: &str| {
        text.replace(r#""name": "Ada""#, r#""id": 1, "name": "Ada""#)
            .replace(r#""name": "Lin""#, r#""id": 2, "name": "Lin""#)
    };
    let tagged = |tags| adding(ORDERS_JSON, ["", "", tags]);

    check(
        "M",
        (1..=14).chain(16..=27),
        &[
            (
                "M1",
                block!("m01"),
                file("sales.csv", SALES_CSV),
                &[&SALES_CSV.replace("tee,2,48.00", "tee,4,96.00")],
            ),
            ("M2", block!("m02"), file("sales.csv", stale), &[SALES_CSV]),
            (
                "M3",
                block!("m03"),
                orders(),
                &["the engine does not run `delete` steps"],
            ),
            (
                "M4",
                block!("m04"),
                tables(SALES_SQL),
                &["the engine does not run `insert` steps"],
            ),
            (
                "M5",
                block!("m05"),
                tables(SALES_SQL).and_file("sales_fix.csv", "order_id,qty\n10241,7\n"),
                &["the engine does not run `upsert` steps"],
            ),
            (
                "M6",
                block!("m06"),
                orders(),
                &[&ORDERS_JSON.replace(r#""59.00""#, "59.00")],
            ),
            (
                "M7",
                block!("m07"),
                orders(),
                &["the engine runs `set` only as a query's last step"],
            ),
            (
                "M8",
                block!("m08"),
                orders(),
                &["the engine does not run `rename` steps"],
            ),
            (
                "M9",
                block!("m09"),
                orders(),
                &[&ORDERS_JSON.replace(r#""qty": 4"#, r#""qty": 5"#)],
            ),
            (
                "M10",
                block!("m10"),
                orders(),
                &["the engine does not run `insert` steps"],
            ),
            (
                "M11",
                block!("m11"),
                orders(),
                &["the engine does not run `delete` steps"],
            ),
            (
                "M12",
                block!("m12"),
                ci(),
                &[&ci_yaml().replace("\n---", "\n    timeout: 45\n---")],
            ),
            (
                "M13",
                block!("m13"),
                ci(),
                &[
                    &ci_yaml().replace("timeout: 30", "timeout: 40"),
                    "$[0].jobs.lint.`<<` timeout moves to 40",
                ],
            ),
            (
                "M14",
                block!("m14a"),
                theme(),
                &[&FORMATS_RON.replace("radius: 2", "radius: 4")],
            ),
            (
                "M14",
                block!("m14b"),
                theme(),
                &[&FORMATS_RON.replace("Tucked", "Drop(8, 24)")],
            ),
            (
                "M14",
                block!("m14c"),
                theme(),
                &[&FORMATS_RON.replace(
                    "Drop(14, 32))",
                    "Drop(14, 32)),\n        Toast: Panel(radius: 2, shadow: Tucked)",
                )],
            ),
            (
                "M16",
                block!("m16"),
                compressed(),
                &[&sale(10241), &sale(10242), "into main.sales"],
            ),
            (
                "M17",
                block!("m17"),
                orders(),
                &[
                    "order_id,sku,qty\n10241,mug,2\n10241,tee,1\n10242,lamp,2\n10243,mat,1\n\
                     10243,pen,4\n10243,mug,1\n",
                ],
            ),
            (
                "M18",
                block!("m18a"),
                tables(SALES_SQL),
                &["`set` writes only a record read from a file"],
            ),
            (
                "M18",
                block!("m18b"),
                tables(SALES_SQL),
                &["the engine does not run `rename` steps"],
            ),
            (
                "M18",
                block!("m18c"),
                tables(SALES_SQL),
                &["the engine does not run `unset` steps"],
            ),
            ("M19", block!("m19a"), tables(SALES_SQL), &["E-provenance"]),
            (
                "M19",
                block!("m19b"),
                tables(SALES_SQL),
                &["the engine does not run `unset` steps"],
            ),
            (
                "M19",
                block!("m19c"),
                compressed(),
                &["the engine does not run `delete` steps"],
            ),
            ("M19", block!("m19d"), tables(SALES_SQL), &["E-multi"]),
            (
                "M20",
                block!("m20"),
                ci(),
                &[&ci_yaml()
                    .replace("timeout: 30", "timeout: 45")
                    .replace("\n---", "\n    timeout: 45\n---")],
            ),
            (
                "M21",
                block!("m21"),
                orders(),
                &["the engine does not run `delete` steps"],
            ),
            (
                "M22",
                block!("m22"),
                orders().and_file("refunds.csv", "order_id\n10241\n10242\n"),
                &[&ORDERS_JSON.replacen("paid", "refunded", 1)],
            ),
            (
                "M23",
                block!("m23"),
                Workspace {
                    sql: CRM_SQL.to_string(),
                    ..file("orders.json", with_ids(ORDERS_JSON))
                },
                &[&with_ids(ORDERS_JSON).replace("52.00", r#"52.00, "tax_region": "EU""#)],
            ),
            (
                "M24",
                block!("m24"),
                file("orders.json", ORDERS_JSON.replace("77.50", "177.50")),
                &[
                    &ORDERS_JSON
                        .replace("52.00", r#"52.00, "shipping": "reduced""#)
                        .replace(r#""59.00""#, r#""59.00", "shipping": "standard""#)
                        .replace("77.50", r#"177.50, "shipping": "free""#),
                    "1 total is a string",
                ],
            ),
            ("M25", block!("m25"), orders(), &["E-expect"]),
            (
                "M26",
                block!("m26"),
                orders(),
                &["the engine does not run `insert` steps"],
            ),
            (
                "M27",
                block!("m27"),
                file("orders.json", tagged(r#""tags": ["gift", "eu"]"#)),
                &[&tagged(r#""tags": ["eu", "wrapped"]"#)],
            ),
        ],
    );
}

/// Asserts what each of `examples` gives, over its file read whole and over its file read as a
/// stream, and that their names are `letter` with each of `numbers`, so the table leaves none out
/// unsaid.
fn check(letter: &str, numbers: impl Iterator<Item = u32>, examples: &[Example<'_>]) {
    let mut names: Vec<&str> = examples.iter().map(|(name, ..)| *name).collect();
    names.dedup();
    let numbered: Vec<String> = numbers.map(|number| format!("{letter}{number}")).collect();
    assert_eq!(names, numbered);

    let differing: Vec<_> = examples
        .iter()
        .flat_map(|example| [false, true].map(|streams| (streams, example)))
        .map(|(streams, (name, query, workspace, gives))| {
            let gave = workspace.run(query, streams);
            (*name, streams, *query, gave, *gives)
        })
        .filter(|(.., gave, gives)| gave != gives)
        .collect();
    assert!(differing.is_empty(), "{differing:#?}");
}

fn refusal(diagnostic: &Diagnostic) -> String {
    match diagnostic.code {
        Code::Unsupported => diagnostic.message.clone(),
        code => code.as_str().to_string(),
    }
}

/// A pane over the file `name`, which holds `text`.
fn file(name: &'static str, text: impl Into<String>) -> Workspace {
    Workspace {
        shown: Some((name, text.into())),
        ..Workspace::default()
    }
}

/// A pane over the database that `sql` fills.
fn tables(sql: impl Into<String>) -> Workspace {
    Workspace {
        sql: sql.into(),
        ..Workspace::default()
    }
}

fn orders() -> Workspace {
    file("orders.json", ORDERS_JSON)
}

fn ci() -> Workspace {
    file("ci.yaml", ci_yaml())
}

fn theme() -> Workspace {
    file("theme.ron", FORMATS_RON)
}

/// The text of [`FORMATS_YAML`] whose job `lint` inherits its timeout, as the spec's words on it
/// say.
fn ci_yaml() -> String {
    FORMATS_YAML.replace("  lint:\n", "  lint:\n    <<: *defaults\n")
}

/// The query on the line `at` of a block that holds one on each.
fn line(block: &str, at: usize) -> &str {
    block.lines().nth(at).expect("a query on the line")
}

/// The first `count` lines of `text`.
fn head(text: &str, count: usize) -> String {
    text.split_inclusive('\n').take(count).collect()
}

/// The row of the sale `order`, with each cell as [`SALES_CSV`] spells it.
fn sale(order: u32) -> String {
    let mut lines = SALES_CSV.lines();
    let names = lines.next().expect("a header").split(',');
    let cells = lines
        .find(|line| line.starts_with(&order.to_string()))
        .expect("a sale of that order")
        .split(',');

    let fields: Vec<String> = iter::zip(names, cells)
        .map(|(name, cell)| format!("{name} = {cell}"))
        .collect();
    format!("{{{}}}", fields.join(", "))
}

/// `text` with each of `fields` in the order of its place, right after the order's id. An empty one
/// adds nothing.
fn adding<const N: usize>(text: &str, fields: [&str; N]) -> String {
    iter::zip(10241.., fields)
        .filter(|(_, field)| !field.is_empty())
        .fold(text.to_string(), |text, (id, field)| {
            text.replace(&format!("{id},"), &format!("{id}, {field},"))
        })
}

/// `text` as a `.gz` file holds it.
fn gzip(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    GzEncoder::new(text.as_bytes(), Compression::default())
        .read_to_end(&mut bytes)
        .expect("the text compresses");
    bytes
}
