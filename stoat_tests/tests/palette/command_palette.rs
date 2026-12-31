use crossterm::event::{Event, KeyCode};
use ratatui::{
    buffer::Buffer,
    style::{Color, Modifier},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    EventLoop,
    app::UpdateEffect,
    badge::BadgeSource,
    buffer_registry::AutoReloadMode,
    cli_spec::{CARGO_HELP, RG_HELP},
    command_palette::{
        ACTION_TOKEN, ArgPicker, Availability, CommandPalette, Namespace, PaletteCommand,
        PaletteOutcome, PaletteScope, PickLoad, PickState, history_head, split_head,
    },
    file_finder::FinderScope,
    host::{FakeFsOp, ShellOutput},
    input_history::InputHistory,
    picker::{PREVIEW_BYTE_LIMIT, PREVIEW_DIR_LIMIT, PreviewSource, ScanTarget},
    test_fixture::command_palette::{GREET, entry_of, names_for},
    test_harness::{TestHarness, editor},
    user_command::{CommandSet, run::CliSpecState},
};
use stoat_action::{Action, ParamValue, ValueSource, registry};

/// Seed `files` into the harness' fake fs under a fixed virtual root and
/// point the active workspace at it, so the palette's inline file picker
/// walks a deterministic, cwd-independent file set. Returns the root.
fn seed_palette_workspace(h: &mut TestHarness, files: &[(&str, &str)]) -> PathBuf {
    let root = PathBuf::from("/stoat-palette-test");
    h.fake_fs().insert_files(
        files
            .iter()
            .map(|(rel, content)| (root.join(rel), content.as_bytes())),
    );
    h.stoat.active_workspace_mut().git_root = root.clone();
    root
}

/// A harness rooted in an empty fake repository at `/repo`, so the
/// palette's Active scope offers the git commands.
fn repo_harness() -> TestHarness {
    let mut h = TestHarness::default();
    h.fake_git().add_repo("/repo");
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h
}

/// A harness rooted in `/repo`, with HEAD on `main` at the second of two
/// commits and `feature` at the first.
fn branch_harness() -> TestHarness {
    let mut h = TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "b2c3d4e5")
        .branch("feature", "a1b2c3d4")
        .set_head_branch("main");
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h
}

/// The arg picker's filtered rows as the text they display, sorted so an
/// assertion pins the row set without pinning the fuzzy ranker's order.
fn arg_rows(h: &TestHarness) -> Vec<String> {
    let mut rows = listed_arg_rows(h);
    rows.sort();
    rows
}

/// The arg picker's filtered rows as the text they display, in the order
/// they display.
fn listed_arg_rows(h: &TestHarness) -> Vec<String> {
    let picklist = &arg_picker(h).active_core_ref().picklist;
    picklist
        .filtered
        .iter()
        .map(|i| picklist.base[*i].display().to_string())
        .collect()
}

fn arg_picker(h: &TestHarness) -> &ArgPicker {
    h.stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .arg_picker
        .as_ref()
        .expect("arg picker active")
}

/// A harness over `a.rs` and `b.rs` in a fake repository in which `b.rs`
/// is modified.
fn modified_harness() -> TestHarness {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("a.rs", "v1\n"), ("b.rs", "v1\n")]);
    h.fake_git()
        .add_repo(&root)
        .with_fs(h.fake_fs())
        .head_file("a.rs", "v1\n")
        .modified("b.rs", "v1\n", "v2\n");
    h
}

/// The file scope of the argument list, and the files it lists, relative
/// to the workspace root and sorted.
fn file_scope(h: &TestHarness) -> (FinderScope, Vec<String>) {
    let picker = arg_picker(h);
    let scope = picker.scopes.as_ref().expect("a file scope").scope.clone();
    let list = &picker.active_core_ref().picklist;
    let mut files: Vec<String> = list
        .filtered
        .iter()
        .map(|&i| {
            let path = &list.base[i];
            let relative = path.strip_prefix(&picker.core.git_root).unwrap_or(path);
            relative.display().to_string()
        })
        .collect();
    files.sort();
    (scope, files)
}

/// The Cmd Line row of the argument list as the frame paints it, with its
/// trailing blanks cut.
fn arg_header(h: &mut TestHarness) -> String {
    let _ = h.snapshot();
    let inner = stoat::test_fixture::palette_arg_layout(h).inner;
    let buf = h.rendered_buffer();
    let row: String = (inner.x..inner.right())
        .map(|x| buf[(x, inner.y)].symbol())
        .collect();
    row.trim_end().to_owned()
}

/// The palette's header is the Cmd Line. It reads the workspace root,
/// abbreviated against the home, and the prompt glyph. At its right end it
/// counts the commands on show and the actions behind the `action` row. No
/// row names the palette.
#[test]
fn the_palette_header_reads_the_cwd_the_prompt_glyph_and_the_count() {
    let mut h = TestHarness::default();
    h.stoat.home = Some(PathBuf::from("/home/u"));
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/home/u/code/stoat");
    h.type_text(":");
    let _ = h.snapshot();

    let text = h.rendered_text();
    let palette = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette is open");
    let (shown, more) = (palette.filtered.len() - 1, palette.action_offering);
    let cmd_line = text
        .lines()
        .find(|line| line.contains('\u{276f}'))
        .unwrap_or_default();
    let count = format!("{shown} commands \u{b7} action for {more} more\u{2502}");
    assert_eq!(
        (
            cmd_line.contains("\u{2502}~/c/stoat \u{276f}"),
            cmd_line.contains(&count),
            text.contains("Palette"),
        ),
        (true, true, false),
        "the header reads {cmd_line:?}",
    );
}

/// Enter on the `action` row writes its token and a space, which opens the
/// list of the internal actions.
#[test]
fn enter_on_the_action_row_opens_the_action_list() {
    let mut h = TestHarness::default();
    h.type_text(":action");
    h.type_keys("enter");

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (palette_text(&h), palette.namespace),
        ("action ".to_owned(), Namespace::Actions),
    );
}

/// Tab under the `action` token completes an internal action with the
/// token kept. For an action that takes an argument, Tab also adds the
/// space that opens it.
#[test]
fn tab_completes_an_internal_action_under_the_action_token() {
    let completed = |text: &str| {
        let mut h = TestHarness::default();
        h.type_text(text);
        let _ = h.snapshot();
        h.type_keys("tab");
        palette_text(&h)
    };
    assert_eq!(
        [completed(":action rename-w"), completed(":action focus-l")],
        ["action rename-workspace ", "action focus-left"].map(String::from),
    );
}

/// History records a command by its alias or its command name, so the
/// recalled line runs again at the root.
#[test]
fn a_command_records_its_alias_or_its_command_name() {
    let mut h = TestHarness::default();
    h.type_text(":pwd");
    h.type_keys("enter");

    let head = |name| {
        history_head(&PaletteCommand::Action(
            registry::lookup(name).expect("a registered action"),
        ))
    };
    assert_eq!(
        (
            h.stoat.active_workspace().palette_history.entries(),
            ["SetCwd", "ShowCwd", "FocusLeft"].map(head),
        ),
        (
            &["pwd".to_owned()][..],
            ["cd", "pwd", "action focus-left"].map(String::from),
        ),
    );
}

/// Enter on the bare name of a user command that takes an argument opens
/// the entry of that argument.
#[test]
fn a_typed_user_command_name_enters_argument_entry() {
    let mut h = TestHarness::default();
    h.stoat.reload_user_config(GREET);
    h.type_text(":greet");
    h.type_keys("enter");

    let ws = h.stoat.active_workspace();
    let input = h
        .stoat
        .command_palette
        .as_ref()
        .map(|palette| palette.input.text(ws));
    assert_eq!(input.as_deref(), Some("greet "));
}

/// The body of a user command names its usage and the argument that the
/// typed text fills. The last argument takes the rest of the words.
#[test]
fn a_user_command_shows_its_usage_and_the_argument_in_entry() {
    let mut h = TestHarness::with_size(120, 30);
    h.stoat.reload_user_config(
        r#"command pair { arg first = text; arg rest = text; run = shell("echo {first} {rest}"); output = notify; }"#,
    );
    let entry = |h: &mut TestHarness| {
        let _ = h.snapshot();
        let text = h.rendered_text();
        let lines: Vec<&str> = text.lines().collect();
        let usage = lines
            .iter()
            .position(|line| line.contains("pair <first> <rest>"));
        let arg = usage
            .and_then(|usage| lines.get(usage + 1))
            .map(|line| line.trim_matches(|c: char| !c.is_alphanumeric()).to_owned());
        (arg, text)
    };

    h.type_text(":pair ");
    let (first, _) = entry(&mut h);
    h.type_text("a b c");
    let (rest, text) = entry(&mut h);
    assert_eq!(
        (first, rest),
        (Some("first".to_owned()), Some("rest".to_owned())),
        "{text}",
    );
}

/// The user commands `greet`, on line 1 with the argument `who` and the
/// doc `say hello`, and `ping`, on line 2 with no argument.
const GREET_AND_PING: &str = concat!(
    "command greet { doc = \"say hello\"; arg who = text; ",
    "run = shell(\"echo hello {who}\"); output = notify; }\n",
    "command ping { run = Notify(\"pong\"); }",
);

/// A `width` by `height` harness with [`GREET_AND_PING`] loaded and the
/// palette open.
fn user_palette(width: u16, height: u16) -> TestHarness {
    let mut h = TestHarness::with_size(width, height);
    h.stoat.reload_user_config(GREET_AND_PING);
    h.type_text(":");
    h
}

/// The names of the rows that the open palette lists.
fn row_names(h: &TestHarness) -> Vec<String> {
    h.stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .filtered
        .iter()
        .map(|command| command.name().to_owned())
        .collect()
}

/// Select the row of the open palette named `name`.
fn select_row(h: &mut TestHarness, name: &str) {
    let palette = h.stoat.command_palette.as_mut().expect("palette open");
    palette.selected = palette
        .filtered
        .iter()
        .position(|command| command.name() == name)
        .expect("the row is listed");
}

#[test]
fn the_root_list_holds_user_commands_before_the_action_row() {
    let names = row_names(&user_palette(80, 24));
    assert_eq!(names[names.len() - 3..], ["greet", "ping", "action"]);
}

/// A user command ranks as a Normal action does. Each name below matches
/// `di` at its start, so the priority orders them, and then the name does.
#[test]
fn a_query_ranks_a_user_command_with_the_built_in_commands() {
    let mut h = TestHarness::with_size(80, 24);
    h.stoat
        .reload_user_config("command dia { run = Notify(\"x\"); }");
    h.type_text(":di");
    assert_eq!(
        row_names(&h)[..5],
        [
            "diagnostics",
            "diff-changes",
            "diff-files",
            "dia",
            "diff-against-head"
        ]
    );
}

/// The exact name of a user command pins its row first, and the list
/// holds the row once. The `terminal` command matches `ter` as well and
/// takes the tie on its Common priority.
#[test]
fn an_exact_user_command_name_pins_its_row_first() {
    let mut h = TestHarness::with_size(80, 24);
    h.stoat
        .reload_user_config("command ter { run = Notify(\"x\"); }");
    h.type_text(":ter");
    let names = row_names(&h);
    let rows = names.iter().filter(|name| *name == "ter").count();
    assert_eq!(
        (names[0].as_str(), names[1].as_str(), rows),
        ("ter", "terminal", 1)
    );
}

/// Two `S-Tab` presses reach the Config scope, which lists the user
/// commands alone and counts them in the header. A third returns to the
/// applicable scope.
#[test]
fn the_config_scope_joins_the_cycle_and_lists_the_user_commands_alone() {
    let mut h = user_palette(120, 30);
    h.type_keys("backtab");
    h.type_keys("backtab");
    let scope = |h: &TestHarness| {
        h.stoat
            .command_palette
            .as_ref()
            .expect("palette open")
            .scope
    };
    let config = (scope(&h), row_names(&h));
    let _ = h.snapshot();
    let header = h
        .rendered_text()
        .lines()
        .find(|line| line.contains('\u{276f}'))
        .unwrap_or_default()
        .to_owned();
    h.type_keys("backtab");

    assert_eq!(
        (config, header.contains("2 commands\u{2502}"), scope(&h)),
        (
            (
                PaletteScope::Config,
                vec!["greet".to_owned(), "ping".to_owned()]
            ),
            true,
            PaletteScope::Active,
        ),
        "the header reads {header:?}",
    );
}

/// The list under the Config scope sizes to the user commands alone, with
/// no row for an `action` row that the scope does not list.
#[test]
fn the_config_scope_sizes_its_list_to_the_user_commands() {
    let source: String = (0..12)
        .map(|at| format!("command c{at} {{ run = Notify(\"x\"); }}\n"))
        .collect();
    let mut h = TestHarness::with_size(120, 60);
    h.stoat.reload_user_config(&source);
    h.type_text(":");
    h.type_keys("backtab");
    h.type_keys("backtab");
    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (
            palette.scope,
            palette.filtered.len(),
            palette.list_rows_hint()
        ),
        (PaletteScope::Config, 12, 12),
    );
}

/// The scope hint names the Config scope while the set holds a user
/// command, and names the All scope alone while it holds none.
#[test]
fn the_scope_hint_names_config_while_the_set_holds_a_command() {
    let hint = |source: &str| {
        let mut h = TestHarness::with_size(160, 50);
        h.stoat.reload_user_config(source);
        h.type_text(":");
        let _ = h.snapshot();
        let (text, _) = key_line(&h);
        ["S-Tab all / config", "S-Tab all"].map(|hint| text.contains(hint))
    };
    assert_eq!(
        [hint(GREET_AND_PING), hint("")],
        [[true, true], [false, true]],
    );
}

/// Enter in History runs a recalled bare `cli` name with an empty tail,
/// where a typed bare name opens the entry of its tail.
#[test]
fn enter_in_history_runs_a_recalled_bare_wrap_command() {
    let mut h = TestHarness::default();
    h.stoat
        .reload_user_config(r#"command st = cli("git status");"#);
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["st".to_owned()]);
    h.type_text(":");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PaletteUp);

    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let run = match palette.handle_submit(h.stoat.active_workspace_mut()) {
        PaletteOutcome::Run(command, values, line) => Some((command.name.clone(), values, line)),
        _ => None,
    };
    assert_eq!(run, Some(("st".to_owned(), Vec::new(), "st".to_owned())));
}

/// The user command `rg`, which wraps ripgrep.
const RG: &str = r#"command rg = cli("rg");"#;

/// The root list loads no help. Argument entry loads it, and a later
/// palette loads it no more.
#[test]
fn the_spec_loads_when_argument_entry_opens_and_once() {
    let mut h = TestHarness::default();
    h.stoat.reload_user_config(RG);
    type_settled(&mut h, ":");
    let at_root = shell_lines(&h);
    type_settled(&mut h, "rg ");
    let in_entry = shell_lines(&h);
    h.type_keys("escape");
    type_settled(&mut h, ":rg ");

    let loads = vec!["rg --help".to_owned(), "rg --version".to_owned()];
    assert_eq!(
        (at_root, in_entry, shell_lines(&h)),
        (Vec::new(), loads.clone(), loads),
    );
}

#[test]
fn a_config_reload_drops_the_loaded_specs() {
    let mut h = TestHarness::default();
    h.stoat.reload_user_config(RG);
    type_settled(&mut h, ":rg ");
    let loaded = matches!(h.stoat.cli_specs.get("rg"), Some(CliSpecState::Ready(_)));
    h.stoat.reload_user_config(RG);
    assert_eq!((loaded, h.stoat.cli_specs.len()), (true, 0));
}

/// The note after the Source Tag of a tool that the shell does not find
/// reads `<tool>: not found`, and the command still runs its line as
/// typed.
#[test]
fn a_missing_tool_reads_not_found_and_still_runs() {
    let mut h = TestHarness::with_size(120, 30);
    h.stoat
        .reload_user_config(r#"command nope = cli("nope", output: notify);"#);
    h.fake_shell.set_response(
        "nope --help",
        ShellOutput {
            stdout: Vec::new(),
            stderr: b"sh: nope: not found\n".to_vec(),
            exit_code: 127,
        },
    );
    type_settled(&mut h, ":nope ");
    h.type_keys("backspace");
    let _ = h.snapshot();
    let doc = h.rendered_text();
    type_settled(&mut h, " x");
    enter_settled(&mut h);

    assert_eq!(
        (doc.contains("nope: not found"), shell_lines(&h)),
        (true, vec!["nope --help".to_owned(), "nope x".to_owned()]),
        "the palette reads {doc}",
    );
}

/// A harness 160 by 50 with the `cli` command that `source` declares, whose
/// help run `help_line` prints `help`.
fn cli_harness(source: &str, help_line: &str, help: &str) -> TestHarness {
    let mut h = TestHarness::with_size(160, 50);
    h.fake_shell.set_response(
        help_line,
        ShellOutput {
            stdout: help.as_bytes().to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.stoat.reload_user_config(source);
    h
}

/// The `cli` command `rg` over ripgrep's help.
fn rg_harness() -> TestHarness {
    cli_harness(
        r#"command rg = cli("rg", output: notify);"#,
        "rg --help",
        RG_HELP,
    )
}

/// The `cli` command `cargo` over cargo's help.
fn cargo_harness() -> TestHarness {
    cli_harness(
        r#"command cargo = cli("cargo");"#,
        "cargo --help",
        CARGO_HELP,
    )
}

/// The labels of the rows that the open palette's `cli` list shows, in
/// order, none while no such list shows.
fn cli_rows(h: &TestHarness) -> Vec<String> {
    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    palette
        .cli_list
        .as_ref()
        .map(|(_, _, list)| {
            list.filtered
                .iter()
                .map(|&index| list.rows[index].label.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// The word `-` lists every flag, and the status counts the help's flags.
/// More of the word narrows the list by the flags' labels.
#[test]
fn a_dash_word_lists_the_flags() {
    let mut h = rg_harness();
    type_settled(&mut h, ":rg -t rust -");
    let listed = cli_rows(&h).len();
    let header = header_line(&h);
    type_settled(&mut h, "-ig");

    assert_eq!(
        (
            listed,
            header.contains("flags \u{b7} 5 from --help\u{2502}"),
            cli_rows(&h),
        ),
        (5, true, vec!["-i, --ignore-case".to_owned()]),
        "the header reads {header:?}",
    );
}

#[test]
fn the_first_word_lists_the_subcommands() {
    let mut h = cargo_harness();
    type_settled(&mut h, ":cargo t");
    let header = header_line(&h);
    assert_eq!(
        (
            cli_rows(&h),
            header.contains("cli subcommands \u{b7} 5 from --help\u{2502}"),
        ),
        (vec!["t".to_owned(), "test".to_owned()], true),
        "the header reads {header:?}",
    );
}

/// Tab writes a flag's long form, the short form of a flag with no long
/// form, or a subcommand's name, and a space, in place of the word.
#[test]
fn tab_writes_the_long_form_and_a_space() {
    let completed = |mut h: TestHarness, typed: &str| {
        type_settled(&mut h, typed);
        h.type_keys("tab");
        palette_text(&h)
    };
    assert_eq!(
        [
            completed(rg_harness(), ":rg -i"),
            completed(cargo_harness(), ":cargo -C"),
            completed(cargo_harness(), ":cargo te"),
        ],
        ["rg --ignore-case ", "cargo -C ", "cargo test "],
    );
}

#[test]
fn enter_runs_the_line_as_typed_whatever_row_is_selected() {
    let mut h = rg_harness();
    type_settled(&mut h, ":rg -");
    h.type_keys("down");
    let selected = h
        .stoat
        .command_palette
        .as_ref()
        .and_then(|palette| palette.cli_list.as_ref())
        .map(|(_, _, list)| list.selected);
    enter_settled(&mut h);
    assert_eq!(
        (selected, shell_lines(&h)),
        (
            Some(1),
            vec![
                "rg --help".to_owned(),
                "rg --version".to_owned(),
                "rg -".to_owned()
            ],
        ),
    );
}

#[test]
fn the_wrap_key_line_names_run_complete_flag_and_history() {
    let mut h = rg_harness();
    type_settled(&mut h, ":rg -");
    let (text, _) = key_line(&h);
    let line = text.trim_end();
    assert_eq!(
        (
            line.contains("Enter run  Tab complete flag  \u{2191} history"),
            line.ends_with("cli command \u{b7} auto-wrapped"),
        ),
        (true, true),
        "the key line reads {text:?}",
    );
}

/// A `cli` command under the default `block` output names `C-Enter` after
/// its `Enter` pair, because its run starts a Cmd.
#[test]
fn a_block_cli_key_line_names_run_as_job() {
    let mut h = cargo_harness();
    type_settled(&mut h, ":cargo ");
    let (text, _) = key_line(&h);
    assert!(
        text.contains("Enter run  C-Enter run as Job  Tab complete  \u{2191} history"),
        "the key line reads {text:?}"
    );
}

/// Tab on a user row writes its name and a space, because the command
/// takes an argument.
#[test]
fn tab_on_a_user_row_completes_its_name() {
    let mut h = user_palette(80, 24);
    select_row(&mut h, "greet");
    h.type_keys("tab");
    assert_eq!(palette_text(&h), "greet ");
}

/// The run also records the command's name in the palette history.
#[test]
fn enter_on_a_user_row_with_no_argument_runs_it() {
    let mut h = user_palette(80, 24);
    select_row(&mut h, "ping");
    h.type_keys("enter");
    h.settle();
    assert_eq!(
        (
            h.stoat.command_palette.is_none(),
            h.stoat.pending_message.as_deref(),
            h.stoat.active_workspace().palette_history.entries(),
        ),
        (true, Some("pong"), &["ping".to_owned()][..]),
    );
}

/// The root list with its selection on the user rows.
#[test]
fn snapshot_command_palette_user_commands() {
    let mut h = user_palette(80, 24);
    select_row(&mut h, "ping");
    h.assert_snapshot("command_palette_user_commands");
}

/// The user command `show`, which passes a file to `cat`.
const SHOW: &str =
    r#"command show { arg path = file; run = shell("cat {path}"); output = notify; }"#;

/// A harness over `src/main.rs` and `README.md` in the palette workspace,
/// with the user config `source` loaded.
fn file_harness(source: &str) -> TestHarness {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("src/main.rs", ""), ("README.md", "")]);
    h.stoat.reload_user_config(source);
    h
}

/// Type `text` and let the argument list settle on it.
fn type_settled(h: &mut TestHarness, text: &str) {
    h.type_text(text);
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
}

/// Press Enter and let the run settle.
fn enter_settled(h: &mut TestHarness) {
    h.type_keys("enter");
    h.settle();
}

/// The lines that the fake shell ran, in order.
fn shell_lines(h: &TestHarness) -> Vec<String> {
    h.fake_shell
        .invocations()
        .into_iter()
        .map(|run| run.cmd)
        .collect()
}

#[test]
fn a_file_argument_lists_the_workspace_files() {
    let mut h = file_harness(SHOW);
    type_settled(&mut h, ":show ma");
    assert_eq!(arg_rows(&h), ["/stoat-palette-test/src/main.rs"]);
}

/// The history line holds the picked path, so a recalled line runs on the
/// same file.
#[test]
fn enter_passes_the_selected_file_relative_to_the_root() {
    let mut h = file_harness(SHOW);
    type_settled(&mut h, ":show ma");
    enter_settled(&mut h);
    assert_eq!(
        (
            shell_lines(&h),
            h.stoat.active_workspace().palette_history.entries(),
        ),
        (
            vec!["cat src/main.rs".to_owned()],
            &["show src/main.rs".to_owned()][..],
        ),
    );
}

/// A typed path that starts with `/` passes as typed, although the row
/// `src/main.rs` matches `/main.rs` too. A text that no row matches passes
/// as typed as well.
#[test]
fn a_typed_path_outside_the_list_passes_as_typed() {
    let mut h = file_harness(SHOW);
    type_settled(&mut h, ":show /main.rs");
    let matched = arg_rows(&h);
    enter_settled(&mut h);
    type_settled(&mut h, ":show zzz");
    enter_settled(&mut h);
    assert_eq!(
        (matched, shell_lines(&h)),
        (
            vec!["/stoat-palette-test/src/main.rs".to_owned()],
            vec!["cat /main.rs".to_owned(), "cat zzz".to_owned()],
        ),
    );
}

/// Enter in History runs a recalled user command line as typed. Up
/// dispatches with no frame after it, so the argument list is still
/// installed, and its selected row stands in for no argument.
#[test]
fn enter_in_history_runs_a_recalled_user_command_as_typed() {
    let mut h = file_harness(SHOW);
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["show ma".to_string()]);
    type_settled(&mut h, ":show ma");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PaletteUp);

    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let installed = palette.arg_picker.is_some();
    let run = match palette.handle_submit(h.stoat.active_workspace_mut()) {
        PaletteOutcome::Run(command, values, _) => Some((command.name.clone(), values)),
        _ => None,
    };
    assert_eq!(
        (installed, run),
        (true, Some(("show".to_owned(), vec!["ma".to_owned()]))),
    );
}

/// A `dir` argument lists the workspace directories. A typed `/` path
/// browses that directory, and Enter passes the selected child whole,
/// because it lies outside the workspace root.
#[test]
fn a_dir_argument_lists_directories_and_browses_a_typed_path() {
    let mut h = file_harness(
        r#"command lsd { arg where = dir; run = shell("ls {where}"); output = notify; }"#,
    );
    h.fake_fs().insert_dir("/elsewhere/a");
    h.fake_fs().insert_dir("/elsewhere/b");
    type_settled(&mut h, ":lsd ");
    let listed = arg_rows(&h);
    type_settled(&mut h, "/elsewhere/");
    let browsed = browse_dir_rows(&h);
    enter_settled(&mut h);
    assert_eq!(
        (listed, browsed, shell_lines(&h)),
        (
            vec!["/stoat-palette-test/src".to_owned()],
            vec!["a".to_owned(), "b".to_owned()],
            vec!["ls /elsewhere/a".to_owned()],
        ),
    );
}

/// The user command `note`, whose second argument is a file.
const NOTE: &str = r#"command note { arg tag = text; arg path = file; run = shell("note {tag} {path}"); output = notify; }"#;

/// Tab completes the selected file into the second argument of a command
/// and keeps the first argument as typed.
#[test]
fn tab_completes_the_selected_file_into_the_argument() {
    let mut h = file_harness(NOTE);
    type_settled(&mut h, ":note urgent ma");
    h.type_keys("tab");
    assert_eq!(palette_text(&h), "note urgent src/main.rs");
}

/// The selected row gives the value of a second argument that has no
/// text yet, after the argument typed before it.
#[test]
fn enter_on_an_empty_file_argument_takes_the_selected_row() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("src/main.rs", "")]);
    h.stoat.reload_user_config(NOTE);
    type_settled(&mut h, ":note urgent ");
    enter_settled(&mut h);
    assert_eq!(shell_lines(&h), ["note urgent src/main.rs"]);
}

/// The palette's argument ghost after a frame, `None` for no ghost.
fn arg_ghost(h: &mut TestHarness) -> Option<String> {
    let _ = h.snapshot();
    h.stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .arg_ghost
        .clone()
}

/// The ghost shows the default of an empty argument and resolves it once.
/// A typed char hides the ghost, and an argument emptied again shows it
/// from the palette's cache.
#[test]
fn the_ghost_text_shows_the_default_of_an_empty_argument() {
    let mut h = TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[("a1b2c3d4", "fix the parser", &[("a.rs", "1\n")])],
    );
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.stoat.reload_user_config(
        r#"command title { arg message = text(default: git.last_subject); run = shell("echo {message}"); }"#,
    );
    h.type_text(":title ");
    let shown = arg_ghost(&mut h);
    h.type_text("x");
    let typed = arg_ghost(&mut h);
    h.type_keys("backspace");
    let again = arg_ghost(&mut h);
    let cmd_line = h
        .rendered_text()
        .lines()
        .find(|line| line.contains('\u{276f}'))
        .unwrap_or_default()
        .to_owned();

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (
            shown,
            typed,
            again,
            palette.resolved_defaults.clone(),
            cmd_line.contains("\u{276f} title fix the parser"),
        ),
        (
            Some("fix the parser".to_owned()),
            None,
            Some("fix the parser".to_owned()),
            vec![("title".to_owned(), 0, "fix the parser".to_owned())],
            true,
        ),
        "the Cmd Line reads {cmd_line:?}",
    );
}

/// A `file` default reads the buffer of the pane under the palette, and
/// not the palette's own input, which takes the keys.
#[test]
fn a_file_ghost_reads_the_pane_under_the_palette() {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_fs().insert_file("/repo/src/a.rs", "one\n");
    h.open_file(Path::new("/repo/src/a.rs"));
    h.stoat.reload_user_config(
        r#"command where { arg f = text(default: file); run = shell("echo {f}"); }"#,
    );
    h.type_text(":where ");
    assert_eq!(arg_ghost(&mut h).as_deref(), Some("src/a.rs"));
}

/// The user command `pr`, whose argument picks a pull request from the
/// rows of `gh pr list`, with no preview, so the fake shell runs only the
/// list command and the checkout.
const PR: &str = concat!(
    "command pr { arg pr = pick(\"gh pr list --json number,title,headRefName,state\", ",
    "show: \"#{number} {title}\", value: \"{number}\"); ",
    "run = shell(\"gh pr checkout {pr}\"); output = notify; }",
);

/// [`PR`] as the board declares it, with the preview of each row.
const PR_PREVIEW: &str = concat!(
    "command pr { arg pr = pick(\"gh pr list --json number,title,headRefName,state\", ",
    "show: \"#{number} {title}\", value: \"{number}\", preview: \"gh pr view {number}\"); ",
    "run = shell(\"gh pr checkout {pr}\"); output = notify; }",
);

/// The list command of [`PR`].
const PR_LIST: &str = "gh pr list --json number,title,headRefName,state";

/// A harness with [`PR`] loaded, whose fake shell answers the list command
/// with `output`.
fn pr_harness(output: ShellOutput) -> TestHarness {
    pick_harness(PR, output)
}

/// A harness with the user config `source` loaded, whose fake shell
/// answers the list command of [`PR`] with `output`.
fn pick_harness(source: &str, output: ShellOutput) -> TestHarness {
    let mut h = TestHarness::with_size(120, 30);
    h.stoat.reload_user_config(source);
    h.fake_shell.set_response(PR_LIST, output);
    h
}

/// A list command's answer of three pull requests as a JSON array.
fn three_prs() -> ShellOutput {
    let rows = concat!(
        r#"[{"number":412,"title":"Ermine: diff status row and minimap islands","headRefName":"ermine","state":"OPEN"},"#,
        r#"{"number":409,"title":"Fix the parser","headRefName":"parser","state":"OPEN"},"#,
        r#"{"number":401,"title":"Docs for commands","headRefName":"docs","state":"OPEN"}]"#,
    );
    ShellOutput {
        stdout: rows.as_bytes().to_vec(),
        stderr: Vec::new(),
        exit_code: 0,
    }
}

/// The palette's pick list.
fn pick(h: &TestHarness) -> &PickState {
    h.stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .pick
        .as_ref()
        .expect("a pick list")
}

/// The labels of the pick rows that match, in their order.
fn pick_labels(h: &TestHarness) -> Vec<String> {
    let list = &pick(h).list;
    list.filtered
        .iter()
        .map(|&index| list.rows[index].label.clone())
        .collect()
}

/// The Cmd Line's row of the last frame.
fn header_line(h: &TestHarness) -> String {
    h.rendered_text()
        .lines()
        .find(|line| line.contains('\u{276f}'))
        .unwrap_or_default()
        .to_owned()
}

/// The list command runs when the argument's entry starts. Its rows fill
/// the list, the box sizes to them, and the Cmd Line counts them and names
/// the command.
#[test]
fn a_pick_argument_runs_its_list_command_when_entry_starts() {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr ");
    let header = header_line(&h);
    assert_eq!(
        (
            shell_lines(&h),
            pick_labels(&h).first().cloned(),
            h.stoat
                .command_palette
                .as_ref()
                .map(CommandPalette::list_rows_hint),
            header.contains("3 prs \u{b7} from gh pr list\u{2502}"),
        ),
        (
            vec![PR_LIST.to_owned()],
            Some("#412 Ermine: diff status row and minimap islands".to_owned()),
            Some(3),
            true,
        ),
        "the header reads {header:?}",
    );
}

/// Text typed past the argument's start drops the list, and the command
/// list shows again.
#[test]
fn leaving_the_argument_drops_the_pick_list() {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr ");
    h.type_keys("backspace");
    type_settled(&mut h, "");
    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (palette.pick.is_none(), palette_text(&h)),
        (true, "pr".to_owned())
    );
}

#[test]
fn the_list_command_runs_once_while_the_argument_stays_in_entry() {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr ");
    type_settled(&mut h, "4");
    type_settled(&mut h, "1");
    h.type_keys("backspace");
    type_settled(&mut h, "");
    assert_eq!(shell_lines(&h), [PR_LIST]);
}

/// Typed text narrows the rows and puts the selection back on the first
/// row, which Enter then runs. The Cmd Line counts the one row.
#[test]
fn typed_text_narrows_the_pick_rows() {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr ");
    h.type_keys("down down");
    type_settled(&mut h, "parser");
    let narrowed = (pick_labels(&h), pick(&h).list.selected);
    let header = header_line(&h);
    enter_settled(&mut h);
    assert_eq!(
        (
            narrowed,
            header.contains("1 pr \u{b7} from gh pr list\u{2502}"),
            shell_lines(&h),
        ),
        (
            (vec!["#409 Fix the parser".to_owned()], 0),
            true,
            vec![PR_LIST.to_owned(), "gh pr checkout 409".to_owned()],
        ),
        "the header reads {header:?}",
    );
}

#[test]
fn enter_runs_with_the_selected_row_s_value() {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr ");
    enter_settled(&mut h);
    assert_eq!(shell_lines(&h), [PR_LIST, "gh pr checkout 412"]);
}

#[test]
fn enter_with_no_matching_row_passes_the_typed_text() {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr 777");
    enter_settled(&mut h);
    assert_eq!(shell_lines(&h), [PR_LIST, "gh pr checkout 777"]);
}

#[test]
fn tab_writes_the_selected_value_into_the_argument() {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr ");
    h.type_keys("tab");
    assert_eq!(palette_text(&h), "pr 412");
}

/// A harness over the `pr` pick list, with the input changed to `pr docs`
/// and no frame since.
fn unseen_docs() -> TestHarness {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr ");
    let active = h.stoat.active_workspace;
    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    palette
        .input
        .replace_text(&mut h.stoat.workspaces[active], "pr docs");
    h
}

/// Enter and Tab rank the rows against text that no frame has seen yet,
/// as a burst of keys or a macro gives it. So each takes the row that the
/// text names.
#[test]
fn enter_and_tab_rank_text_that_no_frame_has_seen() {
    let mut tab = unseen_docs();
    stoat::action_handlers::dispatch(&mut tab.stoat, &stoat_action::PickerComplete);
    let tabbed = palette_text(&tab);

    let mut enter = unseen_docs();
    let mut palette = enter.stoat.command_palette.take().expect("palette open");
    let ws = enter.stoat.active_workspace_mut();
    palette.refilter_from_input(ws);
    let values = match palette.handle_submit(ws) {
        PaletteOutcome::Run(_, values, _) => Some(values),
        _ => None,
    };
    assert_eq!(
        (tabbed, values),
        ("pr 401".to_owned(), Some(vec!["401".to_owned()]))
    );
}

/// PageDown, Up, and Down step the selection of a pick list, and Enter
/// runs the row that the selection stands on. A page steps by half the
/// rows on show, so it reaches the last of the three rows.
#[test]
fn the_keys_step_the_pick_selection() {
    let mut h = pr_harness(three_prs());
    type_settled(&mut h, ":pr ");
    let steps = ["pagedown", "up", "down"].map(|key| {
        h.type_keys(key);
        pick(&h).list.selected
    });
    enter_settled(&mut h);
    assert_eq!(
        (steps, shell_lines(&h)),
        (
            [2, 1, 2],
            vec![PR_LIST.to_owned(), "gh pr checkout 401".to_owned()]
        ),
    );
}

#[test]
fn a_failed_list_command_shows_its_stderr_in_the_list_s_place() {
    let mut h = pr_harness(ShellOutput {
        stdout: Vec::new(),
        stderr: b"\ngh: not logged in\nmore\n".to_vec(),
        exit_code: 1,
    });
    type_settled(&mut h, ":pr ");
    let header = header_line(&h);
    assert_eq!(
        (
            pick(&h).load.clone(),
            header.contains("failed \u{b7} from gh pr list\u{2502}"),
            h.rendered_text().contains("gh: not logged in"),
        ),
        (PickLoad::Failed("gh: not logged in".to_owned()), true, true),
        "the header reads {header:?}",
    );
}

/// The rows fill the whole body down to the key line, the doc rows among
/// them, as History's rows do. So the last of twenty rows shows in a box
/// whose list region holds fourteen.
#[test]
fn the_pick_rows_fill_the_body_down_to_the_key_line() {
    let rows: String = (1..=20).map(|at| format!("row {at:02}\n")).collect();
    let mut h = TestHarness::with_size(160, 50);
    h.stoat
        .reload_user_config(r#"command peek { arg f = pick("ls"); run = shell("cat {f}"); }"#);
    h.fake_shell.set_response(
        "ls",
        ShellOutput {
            stdout: rows.into_bytes(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    type_settled(&mut h, ":peek ");
    let text = h.rendered_text();
    assert_eq!(
        (text.contains("row 01"), text.contains("row 20")),
        (true, true)
    );
}

/// A pixel pick list pages by the rows whose boxes fit whole in its list,
/// which are fewer than its cell rows.
#[test]
fn a_pixel_pick_list_pages_by_the_rows_that_fit() {
    let rows: String = (1..=40).map(|at| format!("row {at:02}\n")).collect();
    let mut h = TestHarness::with_size(120, 30);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h.stoat
        .reload_user_config(r#"command peek { arg f = pick("ls"); run = shell("cat {f}"); }"#);
    h.fake_shell.set_response("ls", stdout(&rows));
    type_settled(&mut h, ":peek ");

    let list = stoat::render::modal_surfaces::boxed_modal_surfaces(&h.stoat)
        .expect("the palette is open")
        .list;
    let metrics = h
        .stoat
        .command_palette
        .as_ref()
        .and_then(|palette| palette.row_metrics)
        .expect("the list lays its rows out by pixels");
    let fit = metrics.fit(list.height);
    assert_eq!(
        (pick(&h).list.viewport_rows, fit < usize::from(list.height)),
        (Some(fit), true),
    );
}

/// A fake shell answer of `stdout`, exit 0.
fn stdout(text: &str) -> ShellOutput {
    ShellOutput {
        stdout: text.as_bytes().to_vec(),
        stderr: Vec::new(),
        exit_code: 0,
    }
}

/// A harness over the board's `pr` command with its preview, whose fake
/// shell answers the previews of the first two pull requests.
fn preview_harness() -> TestHarness {
    let h = pick_harness(PR_PREVIEW, three_prs());
    h.fake_shell
        .set_response("gh pr view 412", stdout("the status row\n"));
    h.fake_shell
        .set_response("gh pr view 409", stdout("the parser fix\n"));
    h
}

/// Whether the pick list's preview pane shows `text`.
fn previews(h: &TestHarness, text: &str) -> bool {
    pick(h).preview.source() == Some(&PreviewSource::Text(Arc::from(text)))
}

/// The selected row's preview runs once, and its stdout shows in the pane.
/// A step down runs the second row's preview, and a step back up runs
/// nothing and shows the first text again.
///
/// Each text shows once the pumps settle, with no frame after its land, as
/// the binary shows it with no key to start a frame.
#[test]
fn the_selected_row_s_preview_runs_once_and_shows_its_stdout() {
    let mut h = preview_harness();
    h.type_text(":pr ");
    h.settle();
    let first = previews(&h, "the status row\n");
    h.type_keys("down");
    let second = previews(&h, "the parser fix\n");
    h.type_keys("up");
    assert_eq!(
        (
            first,
            second,
            previews(&h, "the status row\n"),
            shell_lines(&h)
        ),
        (
            true,
            true,
            true,
            vec![
                PR_LIST.to_owned(),
                "gh pr view 412".to_owned(),
                "gh pr view 409".to_owned()
            ]
        ),
    );
}

#[test]
fn a_failed_preview_shows_its_stderr_line() {
    let mut h = pick_harness(PR_PREVIEW, three_prs());
    h.fake_shell.set_response(
        "gh pr view 412",
        ShellOutput {
            stdout: Vec::new(),
            stderr: b"\nno pull request\n".to_vec(),
            exit_code: 1,
        },
    );
    h.type_text(":pr ");
    h.settle();
    assert_eq!(
        pick(&h).preview.source(),
        Some(&PreviewSource::Text(Arc::from("no pull request")))
    );
}

/// A refresh whose list command fails blanks the preview, so no row's text
/// stands beside the failure.
#[test]
fn a_failed_refresh_blanks_the_preview() {
    let mut h = preview_harness();
    h.type_text(":pr ");
    h.settle();
    let shown = previews(&h, "the status row\n");
    h.fake_shell.set_response(
        PR_LIST,
        ShellOutput {
            stdout: Vec::new(),
            stderr: b"gh: offline\n".to_vec(),
            exit_code: 1,
        },
    );
    h.type_keys("ctrl-r");
    h.settle();
    assert_eq!(
        (shown, pick(&h).load.clone(), pick(&h).preview.source()),
        (true, PickLoad::Failed("gh: offline".to_owned()), None),
    );
}

/// A pick list with no preview template keeps the whole body for its rows,
/// so a long label shows whole. A list with a preview clips the label at
/// its edge, left of the preview.
#[test]
fn a_pick_with_no_preview_keeps_the_full_width_list() {
    let shows_whole = |source| {
        let mut h = pick_harness(source, three_prs());
        type_settled(&mut h, ":pr ");
        h.rendered_text()
            .contains("#412 Ermine: diff status row and minimap islands")
    };
    assert_eq!([shows_whole(PR), shows_whole(PR_PREVIEW)], [true, false]);
}

/// `Ctrl-r` runs the list command again, and the list reads `loading`
/// until the rows land. The preview blanks meanwhile and runs no line. The
/// preview texts clear, so the selected row's preview runs again.
///
/// The first refresh comes while the first preview runs. That text belongs
/// to the list before the refresh, so it lands nowhere, and the preview
/// runs again.
///
/// The second refresh dispatches, and one frame follows with no scheduler
/// run. The harness's keys land the fake shell's rows before the load is
/// read. The key then runs the refresh a third time.
#[test]
fn ctrl_r_runs_the_list_command_again_and_clears_the_previews() {
    let mut h = preview_harness();
    h.type_text(":pr ");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PaletteRefresh);
    h.settle();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PaletteRefresh);
    h.stoat.drive_background();
    let loading = (
        pick(&h).load.clone(),
        pick(&h).previews.is_empty(),
        pick(&h).preview.source().is_none(),
    );
    h.settle();
    h.type_keys("ctrl-r");
    h.settle();
    let run = [PR_LIST.to_owned(), "gh pr view 412".to_owned()];
    assert_eq!(
        (loading, shell_lines(&h), previews(&h, "the status row\n")),
        ((PickLoad::Loading, true, true), vec![run; 4].concat(), true),
    );
}

/// With no pick list on show, the refresh changes nothing and asks for no
/// frame.
#[test]
fn the_refresh_without_a_pick_list_does_nothing() {
    let mut h = pick_harness(PR, three_prs());
    type_settled(&mut h, ":pr");
    let effect = stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PaletteRefresh);
    type_settled(&mut h, "");
    assert_eq!(
        (effect, shell_lines(&h)),
        (UpdateEffect::None, Vec::<String>::new())
    );
}

/// The key line names the shell line that Enter runs and the refresh key.
/// Its note names the config line that declares the command, with
/// `config` in the foreground of `ui.cmd.source.config`.
#[test]
fn the_key_line_names_the_line_enter_runs() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.reload_user_config(PR);
    h.fake_shell.set_response(PR_LIST, three_prs());
    type_settled(&mut h, ":pr ");
    let (text, colors) = key_line(&h);
    let line = text.trim_end();
    let note = "config command \u{b7} config.stcfg:1";
    let at = line.chars().count() - note.chars().count();
    let config = h
        .stoat
        .theme
        .get(stoat::theme::scope::UI_CMD_SOURCE_CONFIG)
        .fg;
    assert_eq!(
        (
            line.contains("Enter gh pr checkout 412  C-r refresh list"),
            line.ends_with(note),
            colors[at..at + "config".len()]
                .iter()
                .map(|&color| Some(color))
                .collect::<Vec<_>>(),
        ),
        (true, true, vec![config; 6]),
        "the key line reads {text:?}",
    );
}

/// A script, a block command whose `run` lists its steps, lists under the
/// Config scope. Its row ends in the `script` Source Tag, and its doc
/// names it a script command.
#[test]
fn a_script_reads_the_script_tag_and_lists_under_the_config_scope() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.reload_user_config(
        r#"command ship { doc = "test and push"; run = [shell("cargo test"), shell("git push")]; }"#,
    );
    h.type_text(":");
    h.type_keys("backtab");
    h.type_keys("backtab");
    let _ = h.snapshot();
    let text = h.rendered_text();
    let (rows, zoom, header_rows, doc_rows) = stoat::test_fixture::palette_sizing(&h);
    let list = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal")
    .list;
    let row: String = text
        .lines()
        .nth(usize::from(list.y))
        .unwrap_or_default()
        .chars()
        .skip(usize::from(list.x))
        .take(usize::from(list.width))
        .collect();
    assert_eq!(
        (
            h.stoat
                .command_palette
                .as_ref()
                .map(|palette| palette.scope),
            row_names(&h),
            row.contains("script"),
            text.contains("script command \u{b7} config.stcfg:1"),
        ),
        (
            Some(PaletteScope::Config),
            vec!["ship".to_owned()],
            true,
            true
        ),
        "the palette reads {text:?}",
    );
}

/// The key line of a script's pick list names the first shell line that
/// Enter runs, and `C-Enter` after it. Its note names the config line, with
/// `script` in the foreground of `ui.cmd.source.script`.
#[test]
fn the_key_line_of_a_script_names_its_first_shell_line_and_its_tag() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.reload_user_config(concat!(
        "command prgo { arg pr = pick(\"gh pr list --json number,title,headRefName,state\", ",
        "show: \"#{number} {title}\", value: \"{number}\"); ",
        "run = [shell(\"gh pr checkout {pr}\"), Notify(\"checked out\")]; }",
    ));
    h.fake_shell.set_response(PR_LIST, three_prs());
    type_settled(&mut h, ":prgo ");
    let (text, colors) = key_line(&h);
    let line = text.trim_end();
    let note = "script command \u{b7} config.stcfg:1";
    let at = line.chars().count() - note.chars().count();
    let script = h
        .stoat
        .theme
        .get(stoat::theme::scope::UI_CMD_SOURCE_SCRIPT)
        .fg;
    assert_eq!(
        (
            line.contains("Enter gh pr checkout 412  C-Enter run as Job  C-r refresh list"),
            line.ends_with(note),
            colors[at..at + "script".len()]
                .iter()
                .map(|&color| Some(color))
                .collect::<Vec<_>>(),
        ),
        (true, true, vec![script; 6]),
        "the key line reads {text:?}",
    );
}

/// The pick list's preview pane goes with its list. That holds when the
/// argument leaves entry, when another pick list takes its place, and when
/// the palette closes over the list.
#[test]
fn a_pick_preview_buffer_goes_with_its_list() {
    let source =
        format!("{PR}\ncommand peek {{ arg f = pick(\"ls\"); run = shell(\"cat {{f}}\"); }}");
    let mut h = pick_harness(&source, three_prs());
    type_settled(&mut h, ":pr ");
    let left = pick(&h).preview.buffer;
    h.type_keys("backspace");
    let _ = h.snapshot();
    type_settled(&mut h, " ");
    let replaced = pick(&h).preview.buffer;
    let active = h.stoat.active_workspace;
    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    palette
        .input
        .replace_text(&mut h.stoat.workspaces[active], "peek ");
    let _ = h.snapshot();
    let closed = pick(&h).preview.buffer;
    h.type_keys("escape");
    let buffers = &h.stoat.active_workspace().buffers;
    assert_eq!(
        [left, replaced, closed].map(|id| buffers.get(id).is_none()),
        [true; 3],
    );
}

/// `C-d` scrolls the pick list's preview by half its rows, as it scrolls
/// every modal preview.
#[test]
fn ctrl_d_scrolls_the_pick_preview_by_half_its_rows() {
    let mut h = pick_harness(PR_PREVIEW, three_prs());
    let long: String = (0..80).map(|i| format!("line {i}\n")).collect();
    h.fake_shell.set_response("gh pr view 412", stdout(&long));
    h.type_text(":pr ");
    h.settle();
    let rows =
        stoat::render::modal_surfaces::modal_preview_rows(&h.stoat).expect("the pick preview pane");
    h.type_keys("ctrl-d");
    let editors = &h.stoat.active_workspace().editors;
    let scrolled = editors.get(pick(&h).preview.editor).map(|e| e.scroll_row);
    assert_eq!(scrolled, Some((rows / 2).max(1) as u32));
}

/// A preview shows its stdout cut at the byte limit of every preview.
#[test]
fn a_long_preview_is_cut_at_the_byte_limit() {
    let mut h = pick_harness(PR_PREVIEW, three_prs());
    let long = "x".repeat(PREVIEW_BYTE_LIMIT + 1);
    h.fake_shell.set_response("gh pr view 412", stdout(&long));
    h.type_text(":pr ");
    h.settle();
    let shown = match pick(&h).preview.source() {
        Some(PreviewSource::Text(text)) => Some(text.len()),
        _ => None,
    };
    assert_eq!(shown, Some(PREVIEW_BYTE_LIMIT));
}

/// The preview paints the selected row's text in its rect, past a
/// separator column at the list's right edge.
#[test]
fn the_pick_preview_paints_past_a_separator() {
    let mut h = preview_harness();
    h.type_text(":pr ");
    h.settle();
    let _ = h.snapshot();
    let (rows, zoom, header_rows, doc_rows) = stoat::test_fixture::palette_sizing(&h);
    let layout = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal");
    let (list, preview) = stoat::render::command_palette::pick_body(&layout, true);
    let preview = preview.expect("the body holds a preview");

    let buf = h.rendered_buffer();
    let separator: String = (list.y..list.bottom())
        .map(|y| buf[(list.right(), y)].symbol())
        .collect();
    let first_row: String = (preview.x..preview.right())
        .map(|x| buf[(x, preview.y)].symbol())
        .collect();
    assert_eq!(
        (separator, first_row.trim_end()),
        (
            "\u{2502}".repeat(usize::from(list.height)),
            "the status row"
        ),
    );
}

/// A pick list whose command runs an action names `run` for Enter,
/// because an action has no shell line to show. The `block` output names
/// `C-Enter` after it, because the key line reads the output alone.
#[test]
fn the_key_line_names_run_for_an_action_step() {
    let source = concat!(
        "command pr { arg pr = pick(\"gh pr list --json number,title,headRefName,state\"); ",
        "run = Notify(\"{pr}\"); }",
    );
    let mut h = pick_harness(source, three_prs());
    type_settled(&mut h, ":pr ");
    let (text, _) = key_line(&h);
    assert!(
        text.contains("Enter run  C-Enter run as Job  C-r refresh list"),
        "the key line reads {text:?}"
    );
}

/// A submitted line records the time that the executor's clock reads, so
/// the palette's History names the line's age.
#[test]
fn a_submitted_line_records_the_clock() {
    let mut h = TestHarness::default();
    h.type_text(":pwd");
    h.type_keys("enter");

    let now = stoat::commit_picker::now_epoch(&h.stoat.executor);
    assert_eq!(
        h.stoat.active_workspace().palette_history.times(),
        [Some(now)]
    );
}

/// At the root the header counts the commands on show and the internal
/// actions behind the `action` row. Under the token it counts the actions
/// on show out of those the scope offers.
#[test]
fn the_header_counts_the_commands_and_the_actions() {
    let mut h = TestHarness::default();
    let mut header = |text: &str| {
        h.type_text(text);
        let _ = h.snapshot();
        let palette = h.stoat.command_palette.as_ref().expect("palette open");
        let counts = (palette.filtered.len(), palette.action_offering);
        let text = h.rendered_text();
        let line = text
            .lines()
            .find(|line| line.contains('\u{276f}'))
            .unwrap_or_default()
            .trim_end_matches('\u{2502}')
            .to_owned();
        (counts, line)
    };
    let ((listed, more), root) = header(":");
    let ((_, actions), namespace) = header("action ");

    assert_eq!(
        (
            root.ends_with(&format!(
                "{} commands \u{b7} action for {more} more",
                listed - 1
            )),
            namespace.ends_with(&format!("{actions} of {actions} actions")),
        ),
        (true, true),
        "the header reads {root:?} and then {namespace:?}",
    );
}

/// A line wider than the Cmd Line's row breaks after its last space that
/// fits, and its second row starts at the input's column. The rule and the
/// argument's usage line follow under the second row, and the palette keeps
/// the count of the rows for the layouts of the body.
#[test]
fn a_long_palette_line_wraps_the_header() {
    let mut h = TestHarness::default();
    h.type_text(&format!(":run {} {}", "x".repeat(30), "y".repeat(50)));
    let _ = h.snapshot();

    let buf = h.rendered_buffer();
    let cells = |x: u16, y: u16, len: u16| -> String {
        (x..x + len).map(|x| buf[(x, y)].symbol()).collect()
    };
    let palette = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette is open");
    assert_eq!(
        (
            palette.header_rows,
            [
                cells(5, 3, 35),
                cells(5, 4, 50),
                cells(3, 5, 74),
                cells(4, 6, 13)
            ],
        ),
        (
            2,
            [
                format!("run {} ", "x".repeat(30)),
                "y".repeat(50),
                "\u{2500}".repeat(74),
                "run <command>".to_owned(),
            ],
        ),
        "the header and the body read {:?}",
        h.rendered_text()
            .lines()
            .skip(3)
            .take(4)
            .collect::<Vec<_>>(),
    );
}

/// Paste `text` into the open palette, and answer the palette's header rows
/// with the frame that first draws the paste and the frame after it.
fn pasted_frames(h: &mut TestHarness, text: &str) -> (u16, Buffer, Buffer) {
    h.stoat.update(Event::Paste(text.to_owned()));
    let first = h.stoat.render();
    let next = h.stoat.render();
    let palette = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette is open");
    (palette.header_rows, first, next)
}

/// A paste that wraps the Cmd Line over the argument list lowers the list
/// in the frame that first draws the wrap, so that frame paints as the
/// next one does.
#[test]
fn a_pasted_argument_lays_its_list_under_the_wrap_at_once() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("a.rs", "x\n"), ("ab.rs", "x\n")]);
    h.type_text(":o a");
    h.settle();

    let (rows, first, next) = pasted_frames(&mut h, &" ".repeat(80));
    assert_eq!((rows, first), (2, next));
}

/// A paste that wraps the Cmd Line over the command list lowers the list
/// in the frame that first draws the wrap, so that frame paints as the
/// next one does.
#[test]
fn a_pasted_query_lays_its_list_under_the_wrap_at_once() {
    let mut h = TestHarness::default();
    h.type_text(":");
    h.settle();

    let (rows, first, next) = pasted_frames(&mut h, &format!("{}q", " ".repeat(50)));
    assert_eq!((rows, first), (2, next));
}

/// A typed alias draws bold in the command color with the rest of the
/// command's name as a ghost after it, and the input holds only what the
/// user typed.
#[test]
fn an_alias_draws_bold_with_its_ghost_and_leaves_the_buffer_alone() {
    let mut h = TestHarness::default();
    h.type_text(":o");
    let _ = h.snapshot();

    let buf = h.rendered_buffer();
    let (glyph, y) = (0..buf.area.height)
        .find_map(|y| {
            (0..buf.area.width)
                .find(|&x| buf[(x, y)].symbol() == "\u{276f}")
                .map(|x| (x, y))
        })
        .expect("the Cmd Line draws its glyph");
    let header: String = (glyph..glyph + 6).map(|x| buf[(x, y)].symbol()).collect();
    let (token, ghost) = (&buf[(glyph + 2, y)], &buf[(glyph + 4, y)]);
    assert_eq!(
        (
            header,
            (token.fg, token.modifier.contains(Modifier::BOLD)),
            ghost.fg,
            palette_text(&h),
        ),
        (
            "\u{276f} open".to_owned(),
            (Color::Rgb(197, 154, 240), true),
            Color::Rgb(105, 84, 129),
            "o".to_owned(),
        ),
    );
}

/// Tab completes the selected command past the ghost, which the input never
/// held.
#[test]
fn tab_completes_the_command_past_its_ghost() {
    let mut h = TestHarness::default();
    h.type_text(":o");
    let _ = h.snapshot();
    h.type_keys("tab");

    assert_eq!(palette_text(&h), "open ");
}

/// Every row of the root list ends in the `built-in` Source Tag, because
/// every command in the registry ships with stoat.
#[test]
fn the_root_list_tags_each_command_built_in() {
    let mut h = TestHarness::default();
    h.type_text(":");
    let _ = h.snapshot();

    let (rows, zoom, header_rows, doc_rows) = stoat::test_fixture::palette_sizing(&h);
    let list = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal")
    .list;
    let tagged: Vec<bool> = h
        .rendered_text()
        .lines()
        .skip(usize::from(list.y))
        .take(usize::from(list.height))
        .map(|line| line.contains("built-in"))
        .collect();
    assert_eq!(tagged, vec![true; usize::from(list.height)]);
}

/// A group shows in the Cmd Line's input after the prompt glyph and lists
/// each command by its subcommand token alone. Narrowed to `l`, the row
/// paints the `l` of `log` as a match and the `o` beside it as plain text.
#[test]
fn a_group_shows_in_the_cmd_line_and_drops_its_token_from_each_row() {
    let mut h = repo_harness();
    // A description starts past the name, alias, and signature columns,
    // so the test finds each row by a description the window shows whole.
    h.resize(160, 40);
    h.type_text(":git ");
    let _ = h.snapshot();
    let text = h.rendered_text();
    let short = registry::lookup_alias("git log")
        .expect("git log is a command")
        .def
        .short_desc();
    // The top row always shows, and a lower row moves down as the group
    // grows, so the test reads the top row.
    let top = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .filtered
        .first()
        .map(entry_of)
        .expect("the group lists a command");
    let row = text
        .lines()
        .find(|line| line.contains(top.def.short_desc()))
        .unwrap_or_default();
    let in_cmd_line = text.lines().any(|line| line.contains("\u{276f} git"));
    let subcommand = &top.command_name["git ".len()..];
    // The name starts one cell in from the box's left border.
    let shown = (
        row.contains(&format!("\u{2502} {subcommand} ")),
        row.contains(top.command_name.as_str()),
    );

    h.type_text("l");
    let _ = h.snapshot();
    let narrowed = h.rendered_text();
    let (y, line) = narrowed
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(short))
        .expect("the git log row");
    let x = line[..line.find(" log ").expect("the log token") + 1]
        .chars()
        .count();
    let buf = h.rendered_buffer();
    let style = |x: usize| buf[(x as u16, y as u16)].style();
    assert_eq!(
        (in_cmd_line, shown, style(x) == style(x + 1)),
        (true, (true, false), false),
    );
}

/// `:git ` lists the group inside a repository and no command outside one,
/// where the group has no repository to act on. The rebase continue and
/// abort commands wait for a rebase, so a repository with none leaves them
/// out, and the merge abort and continue commands wait for a merge the
/// tally reads.
#[test]
fn the_git_group_lists_its_commands_only_inside_a_repository() {
    let listed = |mut h: TestHarness| {
        h.type_text(":git ");
        let palette = h.stoat.command_palette.as_ref().expect("palette open");
        palette
            .filtered
            .iter()
            .map(|command| entry_of(command).command_name.as_str())
            .collect::<Vec<_>>()
    };
    let without = |left_out: &[&str]| -> Vec<&str> {
        names_for("git ")
            .into_iter()
            .filter(|name| !left_out.contains(name))
            .collect()
    };
    let rebase_pair = ["git rebase continue", "git rebase abort"];
    let merge_pair = ["git merge abort", "git merge continue"];
    let mut merging = repo_harness();
    merging.fake_git().add_repo("/repo").merge_in_progress(
        "f00dfeed",
        Some("feature"),
        "Merge branch 'feature'",
    );
    merging.stoat.set_diff_warm_auto(true);
    merging.settle_diff_jobs();

    assert_eq!(
        [
            listed(TestHarness::default()),
            listed(repo_harness()),
            listed(merging)
        ],
        [
            Vec::new(),
            without(&[rebase_pair, merge_pair].concat()),
            without(&rebase_pair),
        ],
    );
}

#[test]
fn palette_refilter_skips_when_key_unchanged() {
    let mut h = TestHarness::default();
    h.type_text(":quit");
    h.snapshot();

    // Clear the derived list, then re-sync with identical input. A skipped
    // refilter leaves it cleared. A re-run would repopulate it.
    let generation = {
        let palette = h.stoat.command_palette.as_mut().expect("palette open");
        assert!(!palette.filtered.is_empty(), "query should match entries");
        palette.filtered.clear();
        palette.generation
    };

    h.snapshot();

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert!(
        palette.filtered.is_empty(),
        "unchanged input must skip the refilter and leave filtered untouched"
    );
    assert_eq!(
        palette.generation, generation,
        "unchanged input must not bump the generation"
    );
}

#[test]
fn a_focused_changes_view_reads_as_open() {
    let mut h = TestHarness::default();
    let before = Availability::from_stoat(&h.stoat).diff_changes_open;
    h.cover_with_diff_changes(false);
    assert_eq!(
        (before, Availability::from_stoat(&h.stoat).diff_changes_open),
        (false, true)
    );
}

#[test]
fn command_palette_opens_file_end_to_end() {
    let mut h = TestHarness::default();
    let path = h.write_file("palette_target.txt", "loaded via palette");
    let path_str = path.to_str().expect("utf8 path");

    h.type_text(&format!(":o {path_str}"));
    h.type_keys("enter");
    let frame = h.snapshot();
    assert_eq!(frame.pane_count, 1);
    assert!(
        frame.content.contains("loaded via palette"),
        "buffer not visible in frame:\n{}",
        frame.content
    );
}

#[test]
fn palette_generation_gates_on_filter_change() {
    let mut h = TestHarness::default();
    h.type_text(":");
    h.snapshot();
    let g1 = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .generation;
    h.snapshot();
    let g2 = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .generation;
    assert_eq!(
        g1, g2,
        "an identical re-sync leaves the generation unchanged"
    );

    h.type_text("quit");
    h.snapshot();
    let g3 = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .generation;
    assert_ne!(g2, g3, "a changed query bumps the generation");
}

#[test]
fn command_palette_escape_cancels() {
    let mut h = TestHarness::default();
    h.type_text(":Open");
    h.type_keys("escape");
    let frame = h.snapshot();
    assert_eq!(frame.mode, "normal");
}

#[test]
fn command_palette_filter_narrows_on_typing() {
    let mut h = TestHarness::default();
    h.type_text(":quit");
    h.type_keys("enter");
    let frame = h.snapshot();
    assert_eq!(frame.mode, "normal");
}

#[test]
fn command_palette_ctrl_n_then_enter_dispatches_selection() {
    let mut h = TestHarness::default();
    h.type_text(":action focus");
    h.type_keys("ctrl-n enter");
    assert!(h.stoat.command_palette.is_none());
}

#[test]
fn palette_ctrl_up_recalls_and_reexecutes_a_recorded_command() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/hist");
    let sub = root.join("sub");
    h.fake_fs().insert_dir(&sub);
    h.stoat.active_workspace_mut().git_root = root.clone();

    h.type_text(&format!(":cd {}", sub.display()));
    h.type_keys("enter");
    assert_eq!(h.stoat.active_workspace().git_root, sub);

    h.stoat.active_workspace_mut().git_root = root;
    h.type_text(":");
    h.type_keys("ctrl-up enter");
    assert_eq!(
        h.stoat.active_workspace().git_root,
        sub,
        "Ctrl-Up recalls the recorded cd line and Enter re-runs it"
    );
}

#[test]
fn palette_needle_recalls_the_matching_history_entry() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/hist");
    let sub = root.join("sub");
    h.fake_fs().insert_dir(&sub);
    h.stoat.active_workspace_mut().git_root = root;
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec![format!("cd {}", sub.display()), "w".to_string()]);

    h.type_text(":sub");
    h.type_keys("ctrl-up enter");
    assert_eq!(
        h.stoat.active_workspace().git_root,
        sub,
        "the needle skips w and recalls the cd line"
    );
}

#[test]
fn typing_after_a_recall_recaptures_the_needle() {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["cd /alpha".to_string(), "cd /beta".to_string()]);

    h.type_text(":");
    h.type_keys("ctrl-up");
    assert_eq!(
        palette_text(&h),
        "cd /beta",
        "an empty needle recalls the newest"
    );

    h.type_text("x");
    h.stoat.drive_background();
    h.type_keys("ctrl-up");
    assert_eq!(
        palette_text(&h),
        "cd /betax",
        "the edit ends the walk, so Ctrl-Up captures the new needle (which matches nothing)"
    );
}

#[test]
fn palette_ctrl_keys_move_the_list_not_history() {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["w".to_string()]);

    h.type_text(":");
    h.type_keys("ctrl-n");
    assert_eq!(
        h.stoat.command_palette.as_ref().expect("open").selected,
        1,
        "Ctrl-N moves the list selection down"
    );
    h.type_keys("ctrl-p");
    assert_eq!(
        h.stoat.command_palette.as_ref().expect("open").selected,
        0,
        "Ctrl-P moves the list selection up"
    );
    assert_eq!(palette_text(&h), "", "the Ctrl keys never recall history");
    h.type_keys("ctrl-p");
    assert_eq!(
        palette_place(&h),
        (0, String::new()),
        "Ctrl-P on the first row recalls no history"
    );
}

#[test]
fn palette_arrows_move_the_list_and_up_on_the_first_row_recalls_history() {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["w".to_string()]);

    h.type_text(":");
    h.type_keys("down");
    assert_eq!(
        palette_place(&h),
        (1, String::new()),
        "Down moves the list selection down and recalls no history"
    );
    h.type_keys("up");
    assert_eq!(
        palette_place(&h),
        (0, String::new()),
        "Up moves the list selection up and recalls no history"
    );
    h.type_keys("up");
    assert_eq!(
        palette_place(&h),
        (0, "w".to_string()),
        "Up on the first row recalls the history"
    );
}

#[test]
fn palette_ctrl_arrows_recall_history_not_the_list() {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["w".to_string()]);

    h.type_text(":");
    h.type_keys("ctrl-up");
    assert_eq!(
        palette_place(&h),
        (0, "w".to_string()),
        "Ctrl-Up recalls the history and leaves the list selection"
    );
    h.type_keys("ctrl-down");
    assert_eq!(
        palette_place(&h),
        (0, String::new()),
        "Ctrl-Down past the newest restores the typed text and leaves the list selection"
    );
}

#[test]
fn a_fuzzy_list_submit_records_the_entry_head() {
    let mut h = TestHarness::default();
    h.type_text(":action focus");
    h.type_keys("ctrl-n enter");

    let history = h
        .stoat
        .active_workspace()
        .palette_history
        .entries()
        .to_vec();
    assert_eq!(history.len(), 1, "the submitted entry is recorded");
    assert!(
        history[0].starts_with("action focus-")
            && split_head(
                &history[0],
                &Availability::default(),
                &CommandSet::default()
            )
            .is_some(),
        "the recorded head names the action under its token and re-resolves, got {:?}",
        history[0]
    );
}

#[test]
fn palette_cd_sets_git_root() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/cd-test");
    let sub = root.join("sub");
    h.fake_fs().insert_dir(&sub);
    h.stoat.active_workspace_mut().git_root = root;

    h.type_text(&format!(":cd {}", sub.display()));
    h.type_keys("enter");

    assert_eq!(h.stoat.active_workspace().git_root, sub);
    assert_eq!(
        h.stoat.pending_message,
        Some(format!(
            "Current working directory is now {}",
            sub.display()
        )),
    );
    assert!(
        h.stoat.command_palette.is_none(),
        "palette closes on submit"
    );
}

#[test]
fn palette_cd_nonexistent_leaves_root() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/cd-test");
    h.fake_fs().insert_dir(&root);
    h.stoat.active_workspace_mut().git_root = root.clone();

    h.type_text(":cd /cd-test/nope");
    h.type_keys("enter");

    assert_eq!(
        h.stoat.active_workspace().git_root,
        root,
        "an unresolvable path leaves the root untouched"
    );
    assert!(
        h.stoat
            .pending_message
            .as_deref()
            .is_some_and(|m| m.starts_with("cd: cannot resolve")),
        "the failure surfaces as a status message"
    );
}

/// The folder list has a row for `~/proj`, and Enter takes the row. The other
/// two run as typed.
#[test]
fn palette_cd_expands_tilde() {
    let roots = ["~", "~/proj", "~/proj/"].map(|typed| {
        let mut h = TestHarness::default();
        h.fake_env().set("HOME", "/home/tester");
        h.fake_fs().insert_dir("/home/tester/proj");
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/elsewhere");

        h.type_text(&format!(":cd {typed}"));
        h.type_keys("enter");
        h.stoat.active_workspace().git_root.clone()
    });

    assert_eq!(
        roots,
        ["/home/tester", "/home/tester/proj", "/home/tester/proj"].map(PathBuf::from),
    );
}

#[test]
fn palette_open_and_buffer_expand_tilde() {
    let opened = [":open ~/notes.md", ":buffer ~/notes.md"].map(|line| {
        let mut h = TestHarness::default();
        h.fake_env().set("HOME", "/home/tester");
        h.fake_fs()
            .insert_file("/home/tester/notes.md", b"at home\n");

        h.type_text(line);
        h.type_keys("enter");
        h.stoat.active_workspace().buffers.open_paths()
    });

    let notes = vec![PathBuf::from("/home/tester/notes.md")];
    assert_eq!(opened, [notes.clone(), notes]);
}

/// Sorted directory names listed by the arg picker's active browse walk.
fn browse_dir_rows(h: &TestHarness) -> Vec<String> {
    let picker = arg_picker(h);
    let browse = picker.browse.as_ref().expect("browse active");
    let mut rows: Vec<String> = browse
        .picker
        .picklist
        .filtered
        .iter()
        .filter_map(|&i| {
            browse.picker.picklist.base[i]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn dir_arg_browses_home() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    let home = PathBuf::from("/fake-home");
    h.fake_fs().insert_files([
        (home.join("alpha/nested/f.rs"), "a".as_bytes()),
        (home.join("beta/f.rs"), "b".as_bytes()),
    ]);
    h.fake_fs().insert_dir(home.join("gamma"));
    h.fake_env().set("HOME", home.to_str().unwrap());

    h.type_text(":cd ~/");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    assert!(
        arg_picker(&h).browse.is_some(),
        "a ~/ tail enters browse mode"
    );
    // Only home's immediate child dirs: the `nested` dir under alpha never
    // appears (no recursive walk), and the empty `gamma` does.
    assert_eq!(browse_dir_rows(&h), ["alpha", "beta", "gamma"]);
}

#[test]
fn dir_arg_relative_slash_browses_workspace_child() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(
        &mut h,
        &[("wsdir/sub/f.rs", ""), ("wsdir/deep/nested/f.rs", "")],
    );

    h.type_text(":cd wsdir/");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    assert!(
        arg_picker(&h).browse.is_some(),
        "a relative dir/ tail enters browse mode"
    );
    assert_eq!(
        arg_picker(&h).browse.as_ref().map(|b| b.root.clone()),
        Some(root.join("wsdir")),
        "the browse roots at git_root/wsdir",
    );
    // Only wsdir's immediate child dirs. `nested` under deep never appears.
    assert_eq!(browse_dir_rows(&h), ["deep", "sub"]);
}

#[test]
fn dir_arg_relative_backspace_to_bare_tail_leaves_browse() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/sub/f.rs", "")]);

    h.type_text(":cd wsdir/");
    let _ = h.snapshot();
    assert!(arg_picker(&h).browse.is_some(), "wsdir/ enters browse mode");

    h.type_keys("backspace");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert!(
        arg_picker(&h).browse.is_none(),
        "backspacing to a bare tail with no slash leaves browse mode"
    );
    let picker = arg_picker(&h);
    let idx = picker.core.picklist.filtered[0];
    assert!(
        picker.core.picklist.base[idx].ends_with("wsdir"),
        "the recursive workspace directory list is restored"
    );
}

#[test]
fn dir_arg_relative_enter_sets_git_root_to_child() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("wsdir/sub/f.rs", "")]);

    h.type_text(":cd wsdir/sub");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert!(
        arg_picker(&h)
            .selected_path()
            .is_some_and(|p| p.ends_with("sub")),
        "the browse surfaces wsdir/sub",
    );

    h.type_keys("enter");
    assert_eq!(h.stoat.active_workspace().git_root, root.join("wsdir/sub"));
}

#[test]
fn dir_arg_relative_nonexistent_shows_empty_and_enter_leaves_root() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);

    h.type_text(":cd zz/");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert!(
        arg_picker(&h).browse.is_some(),
        "a nonexistent relative dir/ still enters browse mode"
    );
    assert_eq!(
        browse_dir_rows(&h),
        Vec::<String>::new(),
        "a nonexistent directory lists nothing"
    );

    h.type_keys("enter");
    assert_eq!(
        h.stoat.active_workspace().git_root,
        root,
        "Enter on an unresolvable relative path leaves the root untouched"
    );
}

/// The palette argument tail, or `None` when not in argument mode.
fn palette_arg_tail(h: &TestHarness) -> Option<String> {
    h.stoat
        .command_palette
        .as_ref()
        .and_then(|p| p.arg_tail(h.stoat.active_workspace()))
}

/// The full palette input text.
fn palette_text(h: &TestHarness) -> String {
    h.stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .input
        .text(h.stoat.active_workspace())
}

/// The palette's list selection and input text.
///
/// One assertion on the pair shows if a key moved the list or recalled history.
fn palette_place(h: &TestHarness) -> (usize, String) {
    (
        h.stoat
            .command_palette
            .as_ref()
            .expect("palette open")
            .selected,
        palette_text(h),
    )
}

#[test]
fn tab_completes_browse_path() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    let home = PathBuf::from("/fake-home");
    h.fake_fs()
        .insert_files([(home.join("proj/sub/f.rs"), "x".as_bytes())]);
    h.fake_env().set("HOME", home.to_str().unwrap());

    h.type_text(":cd ~/pr");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert!(
        arg_picker(&h)
            .selected_path()
            .is_some_and(|p| p.ends_with("proj")),
        "the browse surfaces ~/proj",
    );

    h.type_keys("tab");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    assert_eq!(
        palette_arg_tail(&h).as_deref(),
        Some("~/proj"),
        "Tab completes the highlighted directory with no trailing slash"
    );
    assert_eq!(
        arg_picker(&h).browse.as_ref().map(|b| b.root.clone()),
        Some(home.clone()),
        "the completion keeps the browse rooted at ~, not descended into proj",
    );
    assert_eq!(browse_dir_rows(&h), ["proj"]);
    assert!(
        arg_picker(&h)
            .selected_path()
            .is_some_and(|p| p.ends_with("proj")),
        "the completed name is the highlighted row",
    );

    // A further `/` now descends the browse into the completed dir.
    h.type_text("/");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert_eq!(
        arg_picker(&h).browse.as_ref().map(|b| b.root.clone()),
        Some(home.join("proj")),
        "typing `/` after the completion descends the browse into ~/proj",
    );
    assert_eq!(browse_dir_rows(&h), ["sub"]);
}

#[test]
fn tab_completes_workspace_dir() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    h.fake_fs().insert_dir(root.join("wsdir/kid"));

    h.type_text(":cd wsd");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert!(
        arg_picker(&h).browse.is_none(),
        "a bare tail lists the recursive workspace dirs"
    );

    h.type_keys("tab");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    assert_eq!(
        palette_arg_tail(&h).as_deref(),
        Some("wsdir"),
        "Tab completes the workspace directory with no trailing slash"
    );
    assert!(
        arg_picker(&h).browse.is_none(),
        "the completed bare tail stays a workspace list, no browse re-root",
    );
    assert!(
        arg_picker(&h)
            .selected_path()
            .is_some_and(|p| p == root.join("wsdir")),
        "the completed workspace dir is the highlighted row",
    );
}

/// A lone parameter takes the whole tail, so a path with a space filters as
/// one value and Tab completes it in one piece.
#[test]
fn a_lone_parameter_takes_its_tail_spaces_and_all() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("my notes.md", ""), ("other.md", "")]);

    h.type_text(":o my no");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    let typed = palette_arg_tail(&h);

    h.type_keys("tab");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    assert_eq!(
        (typed.as_deref(), palette_text(&h)),
        (Some("my no"), "o my notes.md".to_string()),
    );
}

#[test]
fn tab_then_enter_opens_the_completed_dir() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    let home = PathBuf::from("/fake-home");
    h.fake_fs()
        .insert_files([(home.join("proj/sub/f.rs"), "x".as_bytes())]);
    h.fake_env().set("HOME", home.to_str().unwrap());

    h.type_text(":cd ~/pr");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    // The completion refilters synchronously, so Enter opens the completed
    // dir rather than its first child even though the intervening capture
    // frame re-syncs the browse.
    h.type_keys("tab enter");

    assert_eq!(
        h.stoat.active_workspace().git_root,
        home.join("proj"),
        "tab-then-enter opens ~/proj, not ~/proj/sub",
    );
    assert!(
        h.stoat.command_palette.is_none(),
        "palette closes on submit"
    );
}

#[test]
fn tab_with_empty_list_leaves_input_unchanged() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);

    h.type_text(":cd zz/");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert_eq!(
        browse_dir_rows(&h),
        Vec::<String>::new(),
        "empty browse list"
    );

    h.type_keys("tab");
    let _ = h.snapshot();

    assert_eq!(
        palette_arg_tail(&h).as_deref(),
        Some("zz/"),
        "Tab with no selectable row leaves the input unchanged"
    );
}

#[test]
fn tab_completes_the_selected_command() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);

    h.type_text(":set-cw");
    let _ = h.snapshot();
    h.type_keys("tab");
    let _ = h.snapshot();
    assert_eq!(
        palette_text(&h),
        "set-cwd ",
        "a param-taking command completes with the space that opens its arg picker"
    );

    h.type_keys("escape");
    h.type_text(":quit-al");
    let _ = h.snapshot();
    h.type_keys("tab");
    let _ = h.snapshot();
    assert_eq!(
        palette_text(&h),
        "quit-all",
        "a parameterless command completes bare, ready for Enter"
    );
}

/// Tab in the argument of a two-token command completes the highlighted
/// branch and keeps both tokens of its head.
#[test]
fn tab_in_a_two_token_command_keeps_its_head() {
    let mut h = branch_harness();
    h.type_text(":git ls fe");
    let _ = h.snapshot();
    h.type_keys("tab");
    let _ = h.snapshot();
    assert_eq!(palette_text(&h), "git ls feature");
}

/// `:git br` opens the palette holding `git checkout `, with the branch
/// HEAD is on listed first.
#[test]
fn git_branch_opens_the_checkout_over_the_branches() {
    let mut h = branch_harness();
    h.type_text(":git br");
    h.type_keys("enter");
    let _ = h.snapshot();
    assert_eq!(
        (palette_text(&h), listed_arg_rows(&h)),
        (
            "git checkout ".to_string(),
            vec!["main".to_string(), "feature".to_string()]
        ),
    );
}

/// An argument list is a whole workspace walk, so its ranking is handed
/// back for a worker to run rather than done inside the keystroke.
///
/// That it went to a worker is what this states. Whether it did so
/// concurrently is not observable here, the test scheduler running blocking
/// work inline, so the structure is the thing to pin.
#[test]
fn an_argument_list_ranks_off_the_input_thread() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/alpha.rs", ""), ("wsdir/beta.rs", "")]);

    h.type_text(":OpenFile wsdir/al");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    let fs_host = h.stoat.fs_host.clone();
    let language_registry = h.stoat.language_registry.clone();
    let active_idx = h.stoat.active_workspace;
    let ws = &mut h.stoat.workspaces[active_idx];
    let palette = h.stoat.command_palette.as_mut().expect("palette open");

    // Invalidated so the tail is asked afresh, the sync driven by the
    // typing above having already answered this one.
    palette
        .arg_picker
        .as_mut()
        .expect("arg picker")
        .core
        .invalidate();
    assert_eq!(
        palette
            .sync_arg_picker("wsdir/al", ws, &*fs_host, &language_registry)
            .iter()
            .map(|scan| scan.target)
            .collect::<Vec<_>>(),
        [ScanTarget::List],
        "the ranking is handed back for a worker to run",
    );
}

/// How many times the fake fs listed `root`.
///
/// Every walk of the workspace starts with that listing. A directory
/// preview lists only the selected directory, which lies below the root,
/// so this counts walks and nothing else.
fn root_listings(h: &TestHarness, root: &Path) -> usize {
    h.fake_fs()
        .ops()
        .iter()
        .filter(|op| matches!(op, FakeFsOp::ListDir { path } if path == root))
        .count()
}

/// Open and close the file finder, which files the paths it walked as the
/// cached list. The workspace's root becomes a watched repository first, since
/// no list is kept of any other.
fn file_the_finder_cache(h: &mut TestHarness) {
    let root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(root);
    h.stoat.watch_active_root();

    h.type_keys("space p");
    h.type_keys("escape");
    h.stoat.drain_index_updates();
}

#[test]
fn a_file_argument_lists_the_finders_cached_paths_without_a_walk() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("wsdir/alpha.rs", ""), ("wsdir/beta.rs", "")]);
    file_the_finder_cache(&mut h);
    let walks = root_listings(&h, &root);

    h.type_text(":OpenFile wsdir/al");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    assert_eq!(
        root_listings(&h, &root),
        walks,
        "the argument walked nothing"
    );
    assert_eq!(
        arg_rows(&h),
        [root.join("wsdir/alpha.rs").display().to_string()],
        "and the cached list answers the tail",
    );
}

#[test]
fn a_directory_argument_derives_from_the_cached_paths() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(
        &mut h,
        &[("top.rs", ""), ("src/main.rs", ""), ("docs/readme.md", "")],
    );
    file_the_finder_cache(&mut h);
    let walks = root_listings(&h, &root);

    h.type_text(":cd ");
    let _ = h.snapshot();

    assert_eq!(
        root_listings(&h, &root),
        walks,
        "the argument walked nothing"
    );
    assert_eq!(
        arg_rows(&h),
        [
            root.join("docs").display().to_string(),
            root.join("src").display().to_string(),
        ],
        "src and docs; a root-level file contributes no directory",
    );
}

#[test]
fn a_stale_cache_still_walks_for_an_argument() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("wsdir/alpha.rs", ""), ("wsdir/beta.rs", "")]);
    file_the_finder_cache(&mut h);
    let walks = root_listings(&h, &root);
    h.stoat.finder_path_epoch += 1;

    h.type_text(":OpenFile wsdir/al");
    let _ = h.snapshot();

    assert_eq!(
        root_listings(&h, &root),
        walks + 1,
        "a retired cache leaves the argument to walk the tree",
    );
}

/// A folder without a watch raises no event for a file made there, so an
/// argument reads the disk and not the list that the index build left.
#[test]
fn an_argument_in_an_unwatched_folder_lists_what_came_later() {
    let cases = [
        (":OpenFile al", ["old/alpha.rs", "young/also.rs"]),
        (":cd ", ["old", "young"]),
    ];

    for (typed, rows) in cases {
        let mut h = TestHarness::default();
        let root = seed_palette_workspace(&mut h, &[("old/alpha.rs", "")]);
        h.fake_git().add_repo(&root);
        h.fake_fs_watcher().fail_watches_of(&root);
        h.stoat.start_index_build();
        h.settle();
        h.stoat.drain_index_updates();

        h.fake_fs().insert_file(root.join("young/also.rs"), "");
        h.type_text(typed);
        let _ = h.snapshot();
        h.settle();
        let _ = h.snapshot();

        assert_eq!(
            arg_rows(&h),
            rows.map(|row| root.join(row).display().to_string()),
            "{typed:?}",
        );
    }
}

#[test]
fn tab_completes_file_arg() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/alpha.rs", ""), ("wsdir/beta.rs", "")]);

    h.type_text(":OpenFile wsdir/al");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    h.type_keys("tab");
    let _ = h.snapshot();

    assert_eq!(
        palette_arg_tail(&h).as_deref(),
        Some("wsdir/alpha.rs"),
        "Tab completes the highlighted file row into the tail"
    );
}

#[test]
fn tab_completes_theme_arg() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);

    h.type_text(":SetTheme gruv");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    h.type_keys("tab");
    let _ = h.snapshot();

    assert_eq!(
        palette_arg_tail(&h).as_deref(),
        Some("gruvbox-dark"),
        "Tab completes the highlighted theme row into the tail"
    );
}

/// Press Tab and return the resulting argument tail.
fn tab_tail(h: &mut TestHarness) -> Option<String> {
    h.type_keys("tab");
    let _ = h.snapshot();
    palette_arg_tail(h)
}

#[test]
fn repeated_tab_cycles_values_and_wraps() {
    let mut h = TestHarness::default();
    h.type_text(":auto-reload ");
    let _ = h.snapshot();

    let cycled: Vec<String> = (0..4).filter_map(|_| tab_tail(&mut h)).collect();
    assert_eq!(cycled, ["follow", "off", "on", "follow"]);
}

#[test]
fn repeated_tab_cycles_only_matched_values() {
    let mut h = TestHarness::default();
    h.type_text(":auto-reload f");
    let _ = h.snapshot();

    let cycled: Vec<String> = (0..3).filter_map(|_| tab_tail(&mut h)).collect();
    assert_eq!(
        cycled,
        ["follow", "off", "follow"],
        "\"on\" never matched f"
    );
}

#[test]
fn editing_between_tabs_restarts_the_cycle() {
    let mut h = TestHarness::default();
    h.type_text(":auto-reload ");
    let _ = h.snapshot();
    assert_eq!(tab_tail(&mut h).as_deref(), Some("follow"));

    h.type_keys("backspace");
    let _ = h.snapshot();
    assert_eq!(
        tab_tail(&mut h).as_deref(),
        Some("follow"),
        "an edited tail completes afresh rather than advancing to \"off\""
    );
}

#[test]
fn repeated_tab_cycles_file_candidates() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/alpha.rs", ""), ("wsdir/beta.rs", "")]);
    h.type_text(":OpenFile wsdir/");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();

    let first = tab_tail(&mut h);
    let second = tab_tail(&mut h);
    assert_eq!(
        (first.as_deref(), second.as_deref()),
        (Some("wsdir/alpha.rs"), Some("wsdir/beta.rs"))
    );
}

#[test]
fn snapshot_palette_cd_browse_rows() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    let home = PathBuf::from("/fake-home");
    h.fake_fs().insert_files([
        (home.join("alpha/f.rs"), "a".as_bytes()),
        (home.join("beta/f.rs"), "b".as_bytes()),
    ]);
    h.fake_env().set("HOME", home.to_str().unwrap());

    h.type_text(":cd ~/");
    let _ = h.snapshot();
    h.settle();

    h.assert_snapshot("snapshot_palette_cd_browse_rows");
}

#[test]
fn dir_arg_browse_reroots_on_deeper_segment() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    let home = PathBuf::from("/fake-home");
    h.fake_fs()
        .insert_files([(home.join("alpha/nested/f.rs"), "d".as_bytes())]);
    h.fake_env().set("HOME", home.to_str().unwrap());

    h.type_text(":cd ~/");
    let _ = h.snapshot();
    assert_eq!(
        arg_picker(&h).browse.as_ref().map(|b| b.root.clone()),
        Some(home.clone()),
    );

    h.type_text("alpha/");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert_eq!(
        arg_picker(&h).browse.as_ref().map(|b| b.root.clone()),
        Some(home.join("alpha")),
        "a deeper path segment re-roots the browse walk",
    );
    assert_eq!(browse_dir_rows(&h), ["nested"]);
}

#[test]
fn dir_arg_browse_enter_sets_git_root() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    let home = PathBuf::from("/fake-home");
    h.fake_fs()
        .insert_files([(home.join("projects/f.rs"), "p".as_bytes())]);
    h.fake_env().set("HOME", home.to_str().unwrap());

    h.type_text(":cd ~/proj");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert!(
        arg_picker(&h)
            .selected_path()
            .is_some_and(|p| p.ends_with("projects")),
        "the browse walk surfaces ~/projects",
    );

    h.type_keys("enter");
    assert_eq!(h.stoat.active_workspace().git_root, home.join("projects"));
}

#[test]
fn dir_arg_browse_backspace_restores_workspace_dirs() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);

    h.type_text(":cd /");
    let _ = h.snapshot();
    assert!(
        arg_picker(&h).browse.is_some(),
        "a / tail enters browse mode"
    );

    h.type_keys("backspace");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    assert!(
        arg_picker(&h).browse.is_none(),
        "backspacing out of the path shape leaves browse mode"
    );
    let picker = arg_picker(&h);
    let idx = picker.core.picklist.filtered[0];
    assert!(
        picker.core.picklist.base[idx].ends_with("wsdir"),
        "the workspace directory list is restored"
    );
}

#[test]
fn dir_arg_picker_lists_workspace_dirs() {
    let mut h = TestHarness::default();
    seed_palette_workspace(
        &mut h,
        &[("top.rs", ""), ("src/main.rs", ""), ("docs/readme.md", "")],
    );
    h.type_text(":cd ");
    h.snapshot();
    assert_eq!(
        arg_picker(&h).core.picklist.filtered.len(),
        2,
        "lists src and docs; a root-level file contributes no directory",
    );
}

#[test]
fn set_theme_arg_picker_lists_themes_and_switches() {
    let mut h = TestHarness::default();
    let (cfg, errors) = stoat_config::parse("theme probe { ui.text.fg = \"#abcdef\"; }");
    assert!(errors.is_empty(), "seed theme parses");
    for block in cfg.expect("parsed config").themes {
        h.stoat.theme_pool.push_parsed(block);
    }

    h.type_text(":SetTheme ");
    h.snapshot();
    let listed: Vec<String> = {
        let picker = arg_picker(&h);
        picker
            .core
            .picklist
            .filtered
            .iter()
            .map(|&i| picker.core.picklist.base[i].to_string_lossy().into_owned())
            .collect()
    };
    assert!(
        listed.iter().any(|n| n == "default_dark"),
        "lists the embedded theme: {listed:?}",
    );
    assert!(
        listed.iter().any(|n| n == "probe"),
        "lists the injected theme: {listed:?}",
    );

    h.type_text("probe");
    h.snapshot();
    h.type_keys("enter");
    assert!(
        h.stoat.command_palette.is_none(),
        "submitting the theme closes the palette",
    );
    assert_eq!(
        h.stoat.theme.name, "probe",
        "selecting a theme switches to it"
    );
}

#[test]
fn theme_alias_reaches_set_theme() {
    let mut h = TestHarness::default();
    let (cfg, errors) = stoat_config::parse("theme probe { ui.text.fg = \"#abcdef\"; }");
    assert!(errors.is_empty(), "seed theme parses");
    for block in cfg.expect("parsed config").themes {
        h.stoat.theme_pool.push_parsed(block);
    }

    h.type_text(":theme ");
    h.snapshot();
    let listed: Vec<String> = {
        let picker = arg_picker(&h);
        picker
            .core
            .picklist
            .filtered
            .iter()
            .map(|&i| picker.core.picklist.base[i].to_string_lossy().into_owned())
            .collect()
    };
    assert!(
        listed.iter().any(|n| n == "probe"),
        "the alias opens the same theme arg picker: {listed:?}",
    );

    h.type_text("probe");
    h.snapshot();
    h.type_keys("enter");
    assert_eq!(
        h.stoat.theme.name, "probe",
        "`:theme NAME` dispatches SetTheme with the argument"
    );
}

#[test]
fn dir_arg_picker_narrows_on_typing() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("src/main.rs", ""), ("docs/readme.md", "")]);
    h.type_text(":cd ");
    h.snapshot();
    assert_eq!(arg_picker(&h).core.picklist.filtered.len(), 2);

    h.type_text("src");
    h.snapshot();
    let picker = arg_picker(&h);
    assert_eq!(picker.core.picklist.filtered.len(), 1);
    let idx = picker.core.picklist.filtered[0];
    assert!(picker.core.picklist.base[idx].ends_with("src"));
}

#[test]
fn dir_arg_submit_sets_git_root() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("src/main.rs", "")]);
    h.type_text(":cd src");
    h.snapshot();
    h.type_keys("enter");
    assert!(h.stoat.command_palette.is_none());
    assert_eq!(h.stoat.active_workspace().git_root, root.join("src"));
}

/// Replace the open palette's input text, standing in for the user editing
/// the command head, so the next sync re-parses it.
fn replace_palette_input(h: &mut TestHarness, text: &str) {
    let idx = h.stoat.active_workspace;
    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    let ws = &mut h.stoat.workspaces[idx];
    palette.input.replace_text(ws, text);
}

#[test]
fn arg_picker_follows_edited_command() {
    let mut h = TestHarness::default();
    seed_palette_workspace(
        &mut h,
        &[("top.rs", ""), ("src/main.rs", ""), ("docs/readme.md", "")],
    );
    h.type_text(":o ");
    h.snapshot();
    assert_eq!(arg_picker(&h).core.picklist.filtered.len(), 3);
    let stale_preview = arg_picker(&h).core.preview.buffer;

    replace_palette_input(&mut h, "cd ");
    h.snapshot();

    let picker = arg_picker(&h);
    assert_eq!(picker.source(), ValueSource::Directories);
    assert_eq!(
        picker.core.picklist.filtered.len(),
        2,
        "the picker follows the parsed command to the two directories",
    );
    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .get(stale_preview)
            .is_none(),
        "the stale Files preview buffer is evicted, not leaked",
    );
}

#[test]
fn arg_submit_after_flip_to_cd_sets_dir_not_file() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("src/main.rs", "")]);
    h.type_text(":o ");
    h.snapshot();

    replace_palette_input(&mut h, "cd src");
    h.snapshot();
    h.type_keys("enter");

    assert!(h.stoat.command_palette.is_none());
    assert_eq!(
        h.stoat.active_workspace().git_root,
        root.join("src"),
        "Enter after the flip sets cwd to the directory, not the stale file",
    );
}

/// Open the palette, type `typed`, and return the action name the Enter
/// handler dispatches, or `None` when it does not dispatch.
fn palette_dispatch_name(h: &mut TestHarness, typed: &str) -> Option<&'static str> {
    h.type_text(typed);
    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let ws = h.stoat.active_workspace_mut();
    match palette.handle_submit(ws) {
        PaletteOutcome::Dispatch(entry, _, _) => Some(entry.def.name()),
        _ => None,
    }
}

/// A harness whose workspace stores two walkthroughs, neither playing.
fn harness_with_walkthroughs() -> TestHarness {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/repo");
    h.stoat.active_workspace_mut().git_root = root.clone();

    for slug in ["startup", "rendering"] {
        let walkthrough =
            stoat::walkthrough::Walkthrough::new(slug.to_owned(), slug.to_owned(), None);
        h.fake_fs().insert_file(
            root.join(".stoat/walkthroughs")
                .join(format!("{slug}.json")),
            serde_json::to_string(&walkthrough).expect("serialize"),
        );
    }
    h
}

#[test]
fn walkthrough_arg_picker_lists_stored_slugs() {
    let mut h = harness_with_walkthroughs();

    h.type_text(":walkthrough ");
    h.snapshot();
    assert_eq!(
        arg_rows(&h),
        ["rendering", "startup"],
        "the picker offers what the workspace stores, so no slug is recalled",
    );
}

#[test]
fn tab_completes_a_walkthrough_slug() {
    let mut h = harness_with_walkthroughs();

    h.type_text(":walkthrough start");
    h.snapshot();
    h.type_keys("tab");
    h.snapshot();

    assert_eq!(palette_arg_tail(&h).as_deref(), Some("startup"));
}

/// A walkthrough with one stop, enough for a run to exist.
fn one_stop_walkthrough() -> stoat::walkthrough::Walkthrough {
    use stoat::walkthrough::{Location, Point, Range};

    let mut walkthrough =
        stoat::walkthrough::Walkthrough::new("tour".to_owned(), "Tour".to_owned(), None);
    walkthrough
        .add_stop(
            None,
            String::new(),
            Location {
                path: PathBuf::from("a.rs"),
                range: Range {
                    start: Point { line: 1, col: 1 },
                    end: Point { line: 1, col: 1 },
                },
                snippet: "x".to_owned(),
            },
            None,
            None,
        )
        .expect("append");
    walkthrough
}

/// A harness with a walkthrough playing and no review walk.
fn playing_harness() -> TestHarness {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().walkthrough =
        stoat::walkthrough::run::WalkthroughRun::new(one_stop_walkthrough(), 0);
    h
}

/// A harness sitting mid-walk over a two-commit `/repo`.
fn walking_harness() -> TestHarness {
    let mut h = TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "b2c3d4e5")
        .set_head_branch("main");
    h.stoat.active_workspace_mut().git_root = "/repo".into();

    h.type_text(":git review main");
    h.type_keys("enter");
    h.settle();
    h.type_keys("down");
    h.type_keys("enter");
    h.settle();
    assert!(
        h.stoat.active_workspace().review_walk.is_some(),
        "the walk must be running for the conditional tokens to resolve"
    );
    h
}

#[test]
fn conditional_tokens_dispatch_the_walk_actions() {
    for (token, action) in [
        ("next", "ReviewNextCommit"),
        ("prev", "ReviewPrevCommit"),
        ("done", "ReviewDone"),
    ] {
        let mut h = walking_harness();
        assert_eq!(
            palette_dispatch_name(&mut h, &format!(":{token}")),
            Some(action),
            "{token} resolves to {action} during a walk"
        );
    }
}

/// The walkthrough is the second claimant on these tokens, so it takes them
/// only where no review walk does.
#[test]
fn conditional_tokens_reach_the_walkthrough_without_a_review_walk() {
    for (token, action) in [
        ("next", "WalkthroughNext"),
        ("prev", "WalkthroughPrev"),
        ("done", "WalkthroughDone"),
    ] {
        let mut h = playing_harness();
        assert_eq!(
            palette_dispatch_name(&mut h, &format!(":{token}")),
            Some(action),
            "{token} resolves to {action} while a walkthrough plays"
        );
    }
}

/// The review walk claimed the tokens first, so it keeps them when both
/// contexts are live rather than the two fighting over the name.
#[test]
fn a_review_walk_keeps_the_tokens_from_a_walkthrough() {
    let mut h = walking_harness();
    h.stoat.active_workspace_mut().walkthrough =
        stoat::walkthrough::run::WalkthroughRun::new(one_stop_walkthrough(), 0);

    assert_eq!(
        palette_dispatch_name(&mut h, ":next"),
        Some("ReviewNextCommit"),
    );
}

/// Outside a walk the tokens are ordinary filter text, so Enter takes
/// whatever the fuzzy list highlights. What must not happen is a walk
/// action running with no walk to run it against.
#[test]
fn conditional_tokens_reach_no_walk_action_outside_their_context() {
    for token in ["next", "prev", "done"] {
        let mut h = TestHarness::default();
        let dispatched = palette_dispatch_name(&mut h, &format!(":{token}"));
        assert!(
            !matches!(
                dispatched,
                Some("ReviewNextCommit" | "ReviewPrevCommit" | "ReviewDone")
            ),
            "{token} dispatched {dispatched:?} without a walk"
        );
    }
}

/// History stores the resolved command, not the token, so a recalled line
/// replays as that command whatever the context is at recall time.
#[test]
fn a_conditional_token_is_recorded_as_its_command() {
    let mut h = walking_harness();
    h.type_text(":next");
    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let ws = h.stoat.active_workspace_mut();
    let PaletteOutcome::Dispatch(_, _, line) = palette.handle_submit(ws) else {
        panic!("next must dispatch during a walk");
    };
    assert_eq!(line, "review-next-commit");
    assert_eq!(
        registry::lookup_alias(&line).map(|e| e.def.name()),
        Some("ReviewNextCommit"),
        "the recorded line re-resolves without needing the walk context"
    );
}

#[test]
fn palette_alias_w_dispatches_save_buffer() {
    let mut h = TestHarness::default();
    assert_eq!(palette_dispatch_name(&mut h, ":w"), Some("SaveBuffer"));
}

#[test]
fn palette_alias_write_dispatches_save_buffer() {
    let mut h = TestHarness::default();
    assert_eq!(palette_dispatch_name(&mut h, ":write"), Some("SaveBuffer"));
}

#[test]
fn palette_alias_w_bang_dispatches_force_save_buffer() {
    let mut h = TestHarness::default();
    assert_eq!(
        palette_dispatch_name(&mut h, ":w!"),
        Some("ForceSaveBuffer"),
    );
}

#[test]
fn palette_optional_param_command_dispatches_bare() {
    let mut h = TestHarness::default();
    assert_eq!(
        palette_dispatch_name(&mut h, ":config"),
        Some("OpenConfig"),
        "an optional first argument still dispatches on a bare submit",
    );
}

#[test]
fn palette_optional_param_command_dispatches_with_its_arg() {
    let mut h = TestHarness::default();
    h.type_text(":config stoatty");
    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let ws = h.stoat.active_workspace_mut();
    match palette.handle_submit(ws) {
        PaletteOutcome::Dispatch(entry, args, _) => {
            assert_eq!(entry.def.name(), "OpenConfig");
            assert_eq!(args, vec![ParamValue::String("stoatty".to_string())]);
        },
        _ => panic!("`config stoatty` should dispatch with the target argument"),
    }
}

#[test]
fn palette_tab_alias_dispatches_goto_tab_with_its_number() {
    let mut h = TestHarness::default();
    h.type_text(":tab 2");
    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let ws = h.stoat.active_workspace_mut();
    match palette.handle_submit(ws) {
        PaletteOutcome::Dispatch(entry, args, _) => {
            assert_eq!(entry.def.name(), "GotoTab");
            assert_eq!(args, vec![ParamValue::Number(2.0)]);
        },
        _ => panic!("`tab 2` should dispatch GotoTab with the index"),
    }
}

#[test]
fn palette_partial_text_dispatches_fuzzy_selection() {
    let mut h = TestHarness::default();
    h.type_text(":qui");
    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let expected = entry_of(&palette.filtered[palette.selected]).def.name();
    let ws = h.stoat.active_workspace_mut();
    match palette.handle_submit(ws) {
        PaletteOutcome::Dispatch(entry, _, _) => assert_eq!(entry.def.name(), expected),
        _ => panic!("partial fuzzy text should dispatch the top candidate"),
    }
}

#[test]
fn palette_arrowed_selection_wins_over_alias() {
    let mut h = TestHarness::default();
    h.type_text(":w");
    let mut palette = h.stoat.command_palette.take().expect("palette open");
    assert!(
        palette.filtered.len() >= 2,
        "expected >=2 fuzzy candidates for `w`"
    );
    palette.selected = 1;
    let expected = entry_of(&palette.filtered[1]).def.name();
    assert_ne!(
        expected, "SaveBuffer",
        "SaveBuffer is not a fuzzy `w` match"
    );
    let ws = h.stoat.active_workspace_mut();
    match palette.handle_submit(ws) {
        PaletteOutcome::Dispatch(entry, _, _) => assert_eq!(entry.def.name(), expected),
        _ => panic!("an arrowed-to selection should dispatch that entry"),
    }
}

#[test]
fn palette_param_alias_expands_to_the_command_name() {
    let mut h = TestHarness::default();
    h.type_text(":o");
    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let ws = h.stoat.active_workspace_mut();
    assert!(matches!(palette.handle_submit(ws), PaletteOutcome::None));
    assert_eq!(palette.input.text(ws), "open ");
}

/// `:cd ` with no query lists the workspace's directories beside a cleared
/// preview pane.
#[test]
fn snapshot_command_palette_dir_arg() {
    let mut h = TestHarness::with_size(120, 30);
    seed_palette_workspace(
        &mut h,
        &[
            ("src/main.rs", ""),
            ("src/lib.rs", ""),
            ("docs/readme.md", ""),
        ],
    );
    h.type_text(":cd ");
    h.assert_snapshot("command_palette_dir_arg");
}

/// A free-typed argument command (no inline picker) shows the parameter it
/// is collecting -- the name and description, then the command's long
/// description -- instead of the emptied command list.
#[test]
fn snapshot_command_palette_free_arg() {
    let mut h = TestHarness::with_size(120, 30);
    h.type_text(":action rename-workspace ");
    h.assert_snapshot("command_palette_free_arg");
}

#[test]
fn free_arg_submit_dispatches() {
    let mut h = TestHarness::default();
    assert_eq!(
        palette_dispatch_name(&mut h, ":action rename-workspace newname"),
        Some("RenameWorkspace"),
    );
}

#[test]
fn palette_w_bang_routes_to_force_save_buffer() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/palette-force");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"original\n");
    h.stoat.active_workspace_mut().git_root = root.clone();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFile { path: path.clone() });
    h.settle();

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    buffer.write().expect("poisoned").edit(0..0, "edited ");
    // Advance the on-disk mtime so plain SaveBuffer would refuse. Only
    // ForceSaveBuffer clears the dirty flag here.
    h.fake_fs().insert_file(&path, b"external\n");

    h.type_text(":w!");
    h.type_keys("enter");

    let dirty = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .dirty;
    assert!(!dirty, ":w! force-saves despite the disk change");
}

/// `:w` over a buffer with no path writes nothing and shows no message.
#[test]
fn a_command_that_changes_nothing_takes_the_palette_off_the_screen() {
    let mut h = TestHarness::default();
    h.type_text(":w");
    let effect = h.stoat.update(Event::Key(KeyCode::Enter.into()));

    assert_eq!(
        (effect, h.stoat.command_palette.is_none()),
        (UpdateEffect::Redraw, true),
    );
}

#[test]
fn palette_reload_bang_routes_to_force_reload_buffer() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/palette-reload");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"disk\n");
    h.stoat.active_workspace_mut().git_root = root.clone();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFile { path: path.clone() });
    h.settle();

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    buffer.write().expect("poisoned").edit(0..0, "edited ");

    h.type_text(":reload!");
    h.type_keys("enter");

    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    let guard = buffer.read().expect("poisoned");
    assert!(!guard.dirty, ":reload! discards the buffer's unsaved edits");
    assert_eq!(
        guard.snapshot.visible_text.to_string(),
        "disk\n",
        ":reload! reverts the buffer to the on-disk content",
    );
}

#[test]
fn snapshot_command_palette_filter_empty() {
    let mut h = TestHarness::default();
    h.type_text(":");
    h.assert_snapshot("command_palette_filter_empty");
}

#[test]
fn snapshot_command_palette_scope_all_after_backtab() {
    let mut h = TestHarness::default();
    h.type_text(":");
    h.type_keys("backtab");
    h.assert_snapshot("command_palette_scope_all_after_backtab");
}

#[test]
fn backtab_toggles_scope_to_all_and_back() {
    let mut h = TestHarness::default();
    h.type_text(":");
    assert_eq!(
        h.stoat.command_palette.as_ref().unwrap().scope,
        PaletteScope::Active
    );
    h.type_keys("backtab");
    assert_eq!(
        h.stoat.command_palette.as_ref().unwrap().scope,
        PaletteScope::All
    );
    h.type_keys("backtab");
    assert_eq!(
        h.stoat.command_palette.as_ref().unwrap().scope,
        PaletteScope::Active
    );
}

/// S-Tab in the list of a file argument steps the file scope through the
/// cycle of the File Finder. Each step puts the selection on the first
/// row. AllWorkspaces shows each row under its root, and the return to
/// All drops the roots. A named scope stands after Modified. The palette
/// scope stays Active.
#[test]
fn backtab_in_the_file_argument_steps_the_file_scope() {
    let mut h = modified_harness();
    h.type_text(":o ");
    h.settle();
    let all = file_scope(&h);
    h.type_keys("down");
    let mut steps = Vec::new();
    for _ in 0..3 {
        h.type_keys("backtab");
        h.settle();
        let picker = arg_picker(&h);
        let selected = picker.active_core_ref().picklist.selected;
        let rooted = picker.core.picklist.display_roots.is_some();
        steps.push((file_scope(&h), selected, rooted));
    }
    let palette_scope = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .scope;

    let mut named = modified_harness();
    named.stoat.settings.finder_scopes =
        BTreeMap::from([("code".to_owned(), vec!["*.rs".to_owned()])]);
    named.type_text(":o ");
    let mut cycle = vec![file_scope(&named).0];
    for _ in 0..4 {
        named.type_keys("backtab");
        cycle.push(file_scope(&named).0);
    }

    let both = || vec!["a.rs".to_owned(), "b.rs".to_owned()];
    assert_eq!(
        (all, steps, cycle, palette_scope),
        (
            (FinderScope::All, both()),
            vec![
                ((FinderScope::Modified, vec!["b.rs".to_owned()]), 0, false),
                ((FinderScope::AllWorkspaces, both()), 0, true),
                ((FinderScope::All, both()), 0, false),
            ],
            vec![
                FinderScope::All,
                FinderScope::Modified,
                FinderScope::Named("code".to_owned()),
                FinderScope::AllWorkspaces,
                FinderScope::All,
            ],
            PaletteScope::Active,
        ),
    );
}

/// S-Tab flips the palette scope at the root and in the list of an
/// argument with no file scope, which keeps its rows.
#[test]
fn backtab_in_any_other_palette_stage_flips_the_palette_scope() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("src/a.rs", "")]);
    h.type_text(":");
    h.type_keys("backtab");
    let root = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .scope;
    h.type_keys("escape");
    h.type_text(":cd ");
    h.settle();
    let dirs = arg_rows(&h);
    h.type_keys("backtab");
    h.settle();

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (
            root,
            palette.scope,
            arg_rows(&h),
            arg_picker(&h).scopes.is_none()
        ),
        (PaletteScope::All, PaletteScope::All, dirs, true),
    );
}

/// The file argument starts at All at each install, and a step of its
/// scope leaves the scope that the File Finder remembers alone.
#[test]
fn the_file_argument_starts_at_all_each_time_and_leaves_the_remembered_scope() {
    let mut h = modified_harness();
    h.type_text(":o ");
    h.type_keys("backtab");
    let stepped = file_scope(&h).0;
    h.type_keys("escape");
    h.type_text(":o ");
    h.settle();

    let remembered = h.stoat.active_workspace().last_finder_scope.clone();
    assert_eq!(
        (stepped, file_scope(&h).0, remembered),
        (FinderScope::Modified, FinderScope::All, None),
    );
}

/// Over the changes view the file argument holds Diff in the place of
/// Modified, with the files that the diff shows.
#[test]
fn the_file_argument_over_a_diff_holds_diff_in_place_of_modified() {
    let mut h = TestHarness::with_size(100, 24);
    let root = PathBuf::from("/repo");
    h.fake_fs().insert_files(
        [("a.txt", "A\n"), ("b.txt", "B\n"), ("c.txt", "c\n")]
            .map(|(rel, text)| (root.join(rel), text.as_bytes())),
    );
    h.stoat.active_workspace_mut().git_root = root.clone();
    h.fake_git()
        .add_repo(&root)
        .with_fs(h.fake_fs())
        .modified("a.txt", "a\n", "A\n")
        .modified("b.txt", "b\n", "B\n")
        .head_file("c.txt", "c\n");
    h.open_file(&root.join("a.txt"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChanges);
    h.settle();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    h.type_text("o ");
    h.settle();
    h.type_keys("backtab");
    h.settle();
    let diff = file_scope(&h);
    h.type_keys("backtab");
    h.settle();

    assert_eq!(
        (diff, file_scope(&h).0),
        (
            (
                FinderScope::Diff,
                vec!["a.txt".to_owned(), "b.txt".to_owned()]
            ),
            FinderScope::AllWorkspaces,
        ),
    );
}

/// The row of a modified file ends in the `M` mark, and the row of an
/// unchanged file ends blank.
#[test]
fn a_modified_file_carries_its_mark_in_the_file_argument_list() {
    let mut h = modified_harness();
    h.type_text(":o ");
    h.settle();
    let _ = h.snapshot();

    let list = stoat::test_fixture::palette_arg_layout(&h).list;
    let buf = h.rendered_buffer();
    let rows: Vec<(String, String)> = (list.y..list.bottom())
        .filter_map(|y| {
            let label: String = (list.x..list.right() - 1)
                .map(|x| buf[(x, y)].symbol())
                .collect();
            let mark = buf[(list.right() - 1, y)].symbol().to_owned();
            let label = label.trim().to_owned();
            (!label.is_empty()).then_some((label, mark))
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("a.rs".to_owned(), " ".to_owned()),
            ("b.rs".to_owned(), "M".to_owned())
        ],
    );
}

/// The Cmd Line names a file scope other than All after the count, and
/// names no scope under All.
#[test]
fn the_cmd_line_names_a_file_scope_other_than_all() {
    let mut h = modified_harness();
    h.type_text(":o ");
    h.settle();
    let all = arg_header(&mut h);
    h.type_keys("backtab");
    h.settle();
    let modified = arg_header(&mut h);

    assert_eq!(
        (
            all.ends_with("2 of 2"),
            modified.ends_with("1 of 1 \u{b7} modified")
        ),
        (true, true),
        "the header reads {all:?}, then {modified:?}",
    );
}

/// A file scope other than All takes no fallback of ignored files. A
/// fallback built under All stays through the step, but stands in for no
/// other scope. The typing and the settles of that scope leave the query
/// of the fallback as it was.
#[test]
fn a_file_scope_other_than_all_takes_no_fallback() {
    let mut h = modified_harness();
    h.type_text(":o ");
    let built = has_fallback_after(&mut h, "zzz");
    let active = arg_picker(&h).fallback_active();
    h.type_keys("backtab");
    h.settle();
    let after_step = arg_picker(&h).fallback_active();
    h.type_text("q");
    h.settle();
    let typed = arg_fallback_query(&h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PickerComplete);
    let completed = arg_fallback_query(&h);

    let mut stepped = modified_harness();
    stepped.type_text(":o ");
    stepped.type_keys("backtab");
    let unbuilt = !has_fallback_after(&mut stepped, "zzz");
    let wanted = arg_picker(&stepped).wants_ignored_fallback("zzz");

    let kept = Some("zzz".to_owned());
    assert_eq!(
        (built, active, after_step, typed, completed, unbuilt, wanted),
        (true, true, false, kept.clone(), kept, true, None),
    );
}

/// An action that runs before a frame settles the list against the scope
/// on show. Under Modified, Tab over a tail that only an unmodified file
/// holds completes nothing.
#[test]
fn an_action_between_frames_settles_against_the_scope_on_show() {
    let mut h = modified_harness();
    h.type_text(":o ");
    h.type_keys("backtab");
    h.settle();
    let ws = &mut h.stoat.workspaces[h.stoat.active_workspace];
    let palette = h.stoat.command_palette.as_mut().expect("palette open");
    palette.input.replace_text(ws, "o a");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PickerComplete);
    assert_eq!(palette_text(&h), "o a");
}

/// Tab under Modified completes a modified file, and a run of presses
/// walks the Modified list alone.
#[test]
fn tab_under_the_modified_scope_completes_a_modified_file() {
    let mut h = modified_harness();
    h.type_text(":o ");
    h.type_keys("backtab");
    h.settle();
    h.type_keys("tab");
    let first = palette_text(&h);
    h.type_keys("tab tab");

    assert_eq!(
        (first, palette_text(&h)),
        ("o b.rs".to_owned(), "o b.rs".to_owned()),
    );
}

/// The step onto Modified asks git again, so a file that turns modified
/// after the list opened lists.
#[test]
fn backtab_onto_modified_asks_git_again() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("a.rs", "v1\n"), ("b.rs", "v1\n")]);
    h.fake_git()
        .add_repo(&root)
        .with_fs(h.fake_fs())
        .head_file("a.rs", "v1\n")
        .head_file("b.rs", "v1\n");
    h.type_text(":o ");
    h.settle();
    h.fake_git()
        .add_repo(&root)
        .with_fs(h.fake_fs())
        .modified("b.rs", "v1\n", "v2\n");
    h.type_keys("backtab");
    h.settle();

    assert_eq!(
        file_scope(&h),
        (FinderScope::Modified, vec!["b.rs".to_owned()])
    );
}

/// Asserts against the painted frame rather than the filtered entries, so
/// it covers the renderer reading the same string the matcher ranked on.
/// The doc region under the list names the action the command runs, so the
/// test reads the row line, which holds the command's short description.
#[test]
fn the_list_shows_kebab_command_names() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":auto");
    let _ = h.snapshot();

    let desc = registry::lookup_alias("auto-reload")
        .expect("auto-reload is a command")
        .def
        .short_desc();
    let text = h.rendered_text();
    let row = text
        .lines()
        .find(|line| line.contains(desc))
        .unwrap_or_default();
    assert_eq!(
        (row.contains("auto-reload"), row.contains("AutoReload")),
        (true, false),
        "the row reads as a user command, got:\n{text}",
    );
}

/// The doc region ends in the action the selected command runs and the key
/// that reaches the action from the state the palette opened in. The
/// description of `files` wraps to three lines at this width, so the action
/// line is the region's last row.
#[test]
fn the_doc_island_names_the_action_and_its_keys() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":files");
    let _ = h.snapshot();

    let text = h.rendered_text();
    assert!(
        text.lines()
            .any(|line| line.contains("runs action OpenFileFinder \u{b7} bound to Spc p")),
        "the doc names the action and its key, got:\n{text}",
    );
}

/// A row of the `action` list reads the PascalCase name, the kebab name,
/// and the keys bound to the action. The query's letters mark both names
/// in `ui.list.match`.
#[test]
fn the_action_list_shows_both_names_and_the_bound_keys() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":action undo");
    let _ = h.snapshot();

    let buf = h.rendered_buffer();
    let cells = |x: u16, y: u16, len: u16| -> String {
        (x..x + len).map(|x| buf[(x, y)].symbol()).collect()
    };
    let (x, y) = (0..buf.area.height)
        .find_map(|y| {
            (0..buf.area.width - 4)
                .find(|&x| cells(x, y, 4) == "Undo")
                .map(|x| (x, y))
        })
        .expect("a list row names Undo");
    let kebab = (x + 4..buf.area.width - 4)
        .find(|&kebab| cells(kebab, y, 4) == "undo")
        .expect("the row names undo");
    let words: Vec<String> = cells(x, y, buf.area.width - x)
        .split_whitespace()
        .take(3)
        .map(String::from)
        .collect();
    let marks: Vec<Option<Color>> = (x..x + 4)
        .chain(kebab..kebab + 4)
        .map(|x| Some(buf[(x, y)].fg))
        .collect();

    assert_eq!(
        (words, marks),
        (
            ["Undo", "undo", "u"].map(String::from).to_vec(),
            vec![h.stoat.theme.list_match().fg; 8],
        ),
    );
}

/// `C-d` scrolls the doc island down three lines, past the usage line, and
/// `C-u` scrolls it back to the doc's first line.
#[test]
fn ctrl_d_scrolls_the_doc_island_and_ctrl_u_scrolls_it_back() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":diff-files");
    let _ = h.snapshot();
    let first = h.rendered_text().contains("diff-files [rev]");

    h.type_keys("ctrl-d");
    let _ = h.snapshot();
    let scrolled = (
        doc_scroll(&h),
        h.rendered_text().contains("diff-files [rev]"),
    );

    h.type_keys("ctrl-u");
    assert_eq!((first, scrolled, doc_scroll(&h)), (true, (3, false), 0));
}

/// A doc scrolled one line shows its usage line on top with no Source Tag
/// after it. The tag ends the name line, which the scroll moved off. The
/// `built-in` tag of the list's one row stays.
#[test]
fn a_scrolled_doc_shows_no_source_tag() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":diff-files");
    let _ = h.snapshot();
    let tags = h.rendered_text().matches("built-in").count();

    h.stoat
        .command_palette
        .as_mut()
        .expect("palette open")
        .doc_scroll = 1;
    let _ = h.snapshot();
    let text = h.rendered_text();
    assert_eq!(
        (
            tags,
            text.contains("diff-files [rev]"),
            text.matches("built-in").count()
        ),
        (2, true, 1),
    );
}

/// The doc island holds its scroll where the doc's last line, the action
/// that `diff-files` runs, stands on the island's last row.
#[test]
fn the_doc_scroll_stops_at_the_last_line() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":diff-files");
    for _ in 0..10 {
        h.type_keys("ctrl-d");
        let _ = h.snapshot();
    }

    let (rows, zoom, header_rows, doc_rows) = stoat::test_fixture::palette_sizing(&h);
    let doc = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal")
    .doc;
    let text = h.rendered_text();
    let last_row = text
        .lines()
        .nth(usize::from(doc.bottom() - 1))
        .unwrap_or_default();
    assert!(
        last_row.contains("runs action DiffFiles"),
        "the island's last row holds the doc's last line, got:\n{text}",
    );
}

/// A new selection starts the doc island at the new entry's first line. A
/// step that the list's top stops keeps the doc where it is. The
/// query `diff-f` lists `diff-files` and then `diff-forward`, so a step
/// down moves the selection off the scrolled doc.
///
/// The steps dispatch with no frame after them, because a paint holds the
/// scroll inside the short doc of `diff-forward` and hides a missed reset.
#[test]
fn a_new_selection_starts_its_doc_at_the_top() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":diff-f");
    h.type_keys("ctrl-d");
    let _ = h.snapshot();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PickerPrev);
    let held = doc_scroll(&h);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PickerNext);
    assert_eq!((held, doc_scroll(&h)), (3, 0));
}

/// A new filter starts the doc island at its first line, although the
/// same entry stays selected.
#[test]
fn a_new_filter_starts_the_doc_at_the_top() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":diff-files");
    h.type_keys("ctrl-d");
    let _ = h.snapshot();
    let scrolled = doc_scroll(&h);

    h.type_keys("backspace");
    let _ = h.snapshot();
    assert_eq!((scrolled, doc_scroll(&h)), (3, 0));
}

/// The root's key line names its run, completion, history, and scope keys.
/// Over an empty input the history hint names the last command, and the
/// scope hint names the scope that `S-Tab` reaches next. The note at its
/// right end names the two namespaces, with `:action` in the key color.
#[test]
fn the_root_key_line_names_its_keys_the_next_scope_and_the_namespaces() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["w".to_string()]);
    h.type_text(":");
    let _ = h.snapshot();

    let (text, colors) = key_line(&h);
    let line = text.trim_end();
    let action = line.chars().count() - " = internals".len() - ":action".len();
    let key = h.stoat.theme.get(stoat::theme::scope::UI_KEY_LABEL).fg;
    assert_eq!(
        (
            line.contains("Enter run  Tab complete  \u{2191} last command  S-Tab all"),
            line.ends_with("root = commands \u{b7} :action = internals"),
            colors[action..action + 7]
                .iter()
                .map(|&color| Some(color))
                .collect::<Vec<_>>(),
        ),
        (true, true, vec![key; 7]),
        "the key line reads {text:?}",
    );
}

/// After `S-Tab` the scope hint names `applicable`, the scope that the key
/// reaches next from `all`. With no history line, the history hint drops
/// out.
#[test]
fn the_scope_hint_names_the_scope_that_shift_tab_reaches_next() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":");
    h.type_keys("backtab");
    let _ = h.snapshot();

    let (text, _) = key_line(&h);
    assert!(
        text.contains("Enter run  Tab complete  S-Tab applicable"),
        "the key line reads {text:?}",
    );
}

/// The `action` list's key line names its run, completion, doc scroll,
/// and back keys, with no note.
#[test]
fn the_action_list_key_line_names_run_complete_doc_and_back() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":action ");
    let _ = h.snapshot();

    assert_eq!(
        key_line(&h).0.trim(),
        "Enter run  Tab complete  C-d doc  Esc back"
    );
}

/// A key line too narrow for the root's note keeps its hints and leaves
/// the note out. Over typed text the history hint names `history`.
#[test]
fn a_narrow_palette_keeps_its_hints_and_drops_the_note() {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["pwd".to_string()]);
    h.type_text(":w");
    let _ = h.snapshot();

    assert_eq!(
        key_line(&h).0.trim(),
        "Enter run  Tab complete  \u{2191} history  S-Tab all"
    );
}

/// `Esc` under the `action` token returns to the root list. The palette
/// stays open with an empty input, and the root ends in the `action` row.
/// A second `Esc` closes the palette.
///
/// The first `Esc` dispatches with no frame after it. An `Enter` right
/// after the `Esc` reads the list, so the list follows the cleared input
/// at once.
#[test]
fn escape_in_the_action_list_returns_to_the_root_list() {
    let mut h = TestHarness::default();
    h.type_text(":action foc");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CancelPromptInput);
    let root = {
        let palette = h
            .stoat
            .command_palette
            .as_ref()
            .expect("the palette stays open");
        let last = palette
            .filtered
            .last()
            .map(|command| entry_of(command).command_name.as_str());
        (palette_text(&h), palette.namespace, last)
    };

    h.type_keys("escape");
    let closed = h.stoat.command_palette.is_none();
    let mode = h.snapshot().mode.clone();
    assert_eq!(
        (root, closed, mode.as_str()),
        (
            (String::new(), Namespace::Commands, Some(ACTION_TOKEN)),
            true,
            "normal"
        ),
    );
}

/// Up on the first row recalls the newest line and lists History, newest
/// first, under the chip `history 1 / 2`.
#[test]
fn up_on_the_first_row_recalls_the_newest_line_and_lists_history() {
    let mut h = history_harness();
    h.type_text(":");
    h.type_keys("up");
    let _ = h.snapshot();

    assert_eq!(
        (
            palette_text(&h),
            [history_list_row(&h, 0), history_list_row(&h, 1)],
            h.rendered_text().contains("history 1 / 2"),
        ),
        (
            "cd /beta".to_owned(),
            [
                "\u{21ba}  cd /beta".to_owned(),
                "\u{21ba}  cd /alpha".to_owned()
            ],
            true,
        ),
    );
}

/// Up and Down walk History older and newer. Down past the newest line
/// ends the walk, restores the typed text, and returns the list.
#[test]
fn up_and_down_walk_history_and_down_past_the_newest_returns_the_list() {
    let mut h = history_harness();
    h.type_text(":");
    h.type_keys("up up");
    let _ = h.snapshot();
    let oldest = (
        palette_text(&h),
        h.rendered_text().contains("history 2 / 2"),
    );
    h.type_keys("down");
    let newer = palette_text(&h);
    h.type_keys("down");
    let _ = h.snapshot();

    let last = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .filtered
        .last()
        .map(|command| entry_of(command).command_name.as_str());
    assert_eq!(
        (oldest, newer, palette_text(&h), walking(&h), last),
        (
            ("cd /alpha".to_owned(), true),
            "cd /beta".to_owned(),
            String::new(),
            false,
            Some(ACTION_TOKEN),
        ),
    );
}

/// An edit of the recalled line ends the walk, and the palette shows the
/// list for the edited line in place of History.
#[test]
fn typing_in_history_returns_the_list_for_the_edited_line() {
    let mut h = history_harness();
    h.type_text(":");
    h.type_keys("up");
    h.type_text("x");
    let _ = h.snapshot();

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (
            palette_text(&h),
            walking(&h),
            palette.history_rows.is_empty()
        ),
        ("cd /betax".to_owned(), false, true),
    );
}

/// `Esc` in History ends the walk, restores the typed text, and keeps the
/// palette open. A second `Esc` closes it.
#[test]
fn escape_in_history_restores_the_typed_text_and_keeps_the_palette_open() {
    let mut h = history_harness();
    h.type_text(":cd");
    h.type_keys("up escape");
    let restored = (palette_text(&h), walking(&h));
    h.type_keys("escape");

    assert_eq!(
        (restored, h.stoat.command_palette.is_none()),
        (("cd".to_owned(), false), true),
    );
}

/// `C-Up` from a lower row starts the walk, which shows History as Up's
/// walk does.
#[test]
fn ctrl_up_from_a_lower_row_shows_history() {
    let mut h = history_harness();
    h.type_text(":");
    h.type_keys("down ctrl-up");
    let _ = h.snapshot();

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (palette_text(&h), palette.history_rows.len()),
        ("cd /beta".to_owned(), 2),
    );
}

/// Tab in History completes nothing, so the recalled line and the walk
/// stay.
#[test]
fn tab_in_history_leaves_the_recalled_line() {
    let mut h = history_harness();
    h.type_text(":");
    h.type_keys("up tab");
    assert_eq!(
        (palette_text(&h), walking(&h)),
        ("cd /beta".to_owned(), true)
    );
}

/// Tab, `S-Tab`, the page keys, and `C-d` change nothing in History. The
/// recalled line is the start of the name `pwd`, so Tab has a name to
/// complete. The line names no argument, so `C-d` reaches the doc scroll
/// of the command list.
#[test]
fn tab_scope_page_and_doc_keys_do_nothing_in_history() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["pw".to_string()]);
    h.type_text(":");
    h.type_keys("up");
    let scope = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .scope;
    h.type_keys("tab backtab pagedown pageup ctrl-d");

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (
            palette_text(&h),
            walking(&h),
            palette.scope,
            palette.doc_scroll
        ),
        ("pw".to_owned(), true, scope, 0),
    );
}

/// History's key line names its walk, run, edit, and back keys. Over a
/// needle that holds a word, the chip and the back hint name the needle,
/// and the walk hint names the matches.
#[test]
fn history_names_its_keys_and_its_needle() {
    let mut h = history_harness();
    h.type_text(":");
    h.type_keys("up");
    let _ = h.snapshot();
    let bare = key_line(&h).0.trim().to_owned();
    h.type_keys("escape");
    h.type_text("cd");
    h.type_keys("up");
    let _ = h.snapshot();

    assert_eq!(
        (
            bare,
            key_line(&h).0.trim().to_owned(),
            h.rendered_text().contains("history \u{b7} cd \u{b7} 1 / 2"),
        ),
        (
            "\u{2191}\u{2193} older / newer  Enter run  type edit it  Esc back to commands"
                .to_owned(),
            "\u{2191}\u{2193} older / newer match  Enter run  Esc back to \"cd\"".to_owned(),
            true,
        ),
    );
}

/// The words typed before Up narrow History to the lines that hold each of
/// them, in any order. The chip names the words one space apart, although
/// the input holds two spaces. The words mark their chars in the recalled
/// input and in the row.
#[test]
fn typed_words_narrow_history_in_any_order() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.active_workspace_mut().palette_history = InputHistory::from_entries(vec![
        "git checkout -b foo-stoat-bar".to_string(),
        "git log".to_string(),
        "cd /x".to_string(),
    ]);
    h.type_text(":stoat  git");
    h.type_keys("up");
    let _ = h.snapshot();

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (
            palette_text(&h),
            palette.history_rows.len(),
            history_list_row(&h, 0),
            h.rendered_text()
                .contains("history \u{b7} stoat git \u{b7} 1 / 1"),
            palette_marks(&h),
        ),
        (
            "git checkout -b foo-stoat-bar".to_owned(),
            1,
            "\u{21ba}  git checkout -b foo-stoat-bar".to_owned(),
            true,
            ["gitstoat".to_owned(), "gitstoat".to_owned()],
        ),
    );
}

/// A walk out of an argument list drops its picker, so the box keeps the
/// rows of the command list for every recalled line. `Esc` restores the
/// typed argument and installs its picker again.
#[test]
fn a_walk_out_of_an_argument_list_keeps_the_box_of_the_command_list() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("a.rs", "a\n"), ("b.rs", "b\n")]);
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["zoo x".to_string(), "o b.rs".to_string()]);
    let palette = |h: &TestHarness| -> (String, Option<bool>, u16) {
        let palette = h.stoat.command_palette.as_ref().expect("palette open");
        (
            palette_text(h),
            palette.arg_source().map(|_| palette.arg_picker.is_some()),
            palette.list_rows_hint(),
        )
    };

    h.type_text(":");
    let commands = palette(&h).2;
    h.type_text("o ");
    h.settle();
    let files = palette(&h).2;
    h.type_keys("up");
    h.settle();
    let newest = palette(&h);
    h.type_keys("up");
    h.settle();
    let oldest = palette(&h);
    h.type_keys("escape");
    h.settle();

    assert_eq!(
        (files, newest, oldest, palette(&h)),
        (
            2,
            ("o b.rs".to_owned(), Some(false), commands),
            ("zoo x".to_owned(), None, commands),
            ("o ".to_owned(), Some(true), 2),
        ),
    );
}

/// Enter in History runs the recalled line as typed. The argument list's
/// selected row stands in for no argument, so the line opens `a/b.rs`
/// although `a.rs` heads the list. Up dispatches with no frame after it,
/// so the argument picker is still installed when Enter runs.
#[test]
fn enter_in_history_runs_the_recalled_line_as_typed() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("a.rs", "a\n"), ("a/b.rs", "b\n")]);
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["o a/b.rs".to_string()]);
    h.type_text(":o a");
    h.settle();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PaletteUp);

    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let installed = palette.arg_picker.is_some();
    let dispatched = match palette.handle_submit(h.stoat.active_workspace_mut()) {
        PaletteOutcome::Dispatch(entry, values, _) => Some((entry.def.name(), values)),
        _ => None,
    };
    assert_eq!(
        (installed, dispatched),
        (
            true,
            Some(("OpenFile", vec![ParamValue::String("a/b.rs".to_owned())]))
        ),
    );
}

/// Enter in History runs the recalled line at any selection, and never a
/// list row in its place. `C-Up` from the third row recalls `w`, whose
/// filter keeps that row, and Enter saves. The line `pw` names no command,
/// so Enter runs nothing, although its filter lists `pwd` first.
#[test]
fn enter_in_history_runs_the_line_and_never_a_list_row() {
    assert_eq!(
        [
            history_submit("w", "down down ctrl-up"),
            history_submit("pw", "up")
        ],
        [(2, Some("SaveBuffer")), (0, None)],
    );
}

/// A step that follows an edit in the same frame ends the old walk first.
/// Up then walks under the edited text, and Down finds no walk to step.
#[test]
fn a_step_after_an_edit_in_the_same_frame_ends_the_old_walk() {
    assert_eq!(
        [
            stepped_after_an_edit("up", &stoat_action::PaletteUp),
            stepped_after_an_edit("up up", &stoat_action::PickerNext),
        ],
        ["cd /beta", "cd"],
    );
}

/// A History row ends in the age of its line, two minutes after the line
/// ran.
#[test]
fn a_history_row_shows_its_age() {
    let mut h = TestHarness::with_size(160, 50);
    h.type_text(":pwd");
    h.type_keys("enter");
    h.advance_clock(Duration::from_secs(125));
    h.type_text(":");
    h.type_keys("up");
    let _ = h.snapshot();

    let row = history_list_row(&h, 0);
    assert_eq!(
        (row.starts_with("\u{21ba}  pwd"), row.ends_with("2m")),
        (true, true),
        "the History row reads {row:?}",
    );
}

/// A harness 160 by 50 whose palette history holds `cd /alpha` and then
/// `cd /beta`.
fn history_harness() -> TestHarness {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec!["cd /alpha".to_string(), "cd /beta".to_string()]);
    h
}

/// Whether the palette history walks.
fn walking(h: &TestHarness) -> bool {
    h.stoat.active_workspace().palette_history.is_walking()
}

/// The chars that draw in the foreground of `ui.list.match` on the Cmd
/// Line's first row and on the first row of the palette list.
fn palette_marks(h: &TestHarness) -> [String; 2] {
    let (rows, zoom, header_rows, doc_rows) = stoat::test_fixture::palette_sizing(h);
    let layout = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal");
    let fg = h.stoat.theme.list_match().fg;
    let buf = h.rendered_buffer();
    [layout.inner.y, layout.list.y].map(|y| {
        (layout.inner.x..layout.inner.right())
            .filter(|&x| Some(buf[(x, y)].fg) == fg)
            .map(|x| buf[(x, y)].symbol())
            .collect()
    })
}

/// The selection, and the name of the action that Enter dispatches, after
/// `keys` typed after `:` over a palette history that holds only `line`.
fn history_submit(line: &str, keys: &str) -> (usize, Option<&'static str>) {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().palette_history =
        InputHistory::from_entries(vec![line.to_string()]);
    h.type_text(":");
    h.type_keys(keys);

    let mut palette = h.stoat.command_palette.take().expect("palette open");
    let selected = palette.selected;
    match palette.handle_submit(h.stoat.active_workspace_mut()) {
        PaletteOutcome::Dispatch(entry, _, _) => (selected, Some(entry.def.name())),
        _ => (selected, None),
    }
}

/// The palette input after `walk`, an edit of the input to `cd`, and
/// `action`, with no frame between the edit and the action.
///
/// The history holds `cd /alpha`, `pwd`, and `cd /beta`.
fn stepped_after_an_edit(walk: &str, action: &dyn Action) -> String {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().palette_history = InputHistory::from_entries(vec![
        "cd /alpha".to_string(),
        "pwd".to_string(),
        "cd /beta".to_string(),
    ]);
    h.type_text(":");
    h.type_keys(walk);

    let ws = &mut h.stoat.workspaces[h.stoat.active_workspace];
    let palette = h.stoat.command_palette.as_mut().expect("palette open");
    palette.input.replace_text(ws, "cd");
    stoat::action_handlers::dispatch(&mut h.stoat, action);
    palette_text(&h)
}

/// The text of the palette list's row `row`, from its second cell, with
/// its trailing blanks cut. The first cell holds the selected row's bar.
fn history_list_row(h: &TestHarness, row: u16) -> String {
    let (rows, zoom, header_rows, doc_rows) = stoat::test_fixture::palette_sizing(h);
    let list = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal")
    .list;
    let buf = h.rendered_buffer();
    let text: String = (list.x + 1..list.right())
        .map(|x| buf[(x, list.y + row)].symbol())
        .collect();
    text.trim_end().to_owned()
}

/// The text of the palette's key line, and the foreground of each of its
/// cells. The text reads U+2500 as a space, because the cell look's rule
/// fills the line's blank cells with it.
fn key_line(h: &TestHarness) -> (String, Vec<Color>) {
    let (rows, zoom, header_rows, doc_rows) = stoat::test_fixture::palette_sizing(h);
    let footer = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal")
    .footer;
    let buf = h.rendered_buffer();
    let cells = || (footer.x..footer.right()).map(|x| &buf[(x, footer.y)]);
    let text = cells()
        .map(|cell| cell.symbol())
        .collect::<String>()
        .replace('\u{2500}', " ");
    (text, cells().map(|cell| cell.fg).collect())
}

/// The doc lines that the palette's doc island scrolls past.
fn doc_scroll(h: &TestHarness) -> u16 {
    h.stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .doc_scroll
}

#[test]
fn abort_rebase_hidden_by_default_visible_after_backtab() {
    let mut h = TestHarness::default();
    h.type_text(":action abort");
    {
        let palette = h.stoat.command_palette.as_ref().unwrap();
        let names: Vec<_> = palette
            .filtered
            .iter()
            .map(|e| entry_of(e).def.name())
            .collect();
        assert!(!names.contains(&"AbortRebase"), "got {names:?}");
    }
    h.type_keys("backtab");
    {
        let palette = h.stoat.command_palette.as_ref().unwrap();
        let names: Vec<_> = palette
            .filtered
            .iter()
            .map(|e| entry_of(e).def.name())
            .collect();
        assert!(names.contains(&"AbortRebase"), "got {names:?}");
    }
}

#[test]
fn snapshot_command_palette_filter_typing() {
    let mut h = TestHarness::default();
    h.type_text(":foc");
    h.assert_snapshot("command_palette_filter_typing");
}

#[test]
fn snapshot_command_palette_filter_narrows_to_one() {
    let mut h = TestHarness::default();
    h.type_text(":reloadenv");
    h.assert_snapshot("command_palette_filter_narrows_to_one");
}

/// `:git log` narrows the group to `log`, whose doc opens with the usage
/// line `git log [rev]`, then the alias, the parameter, and the
/// description.
#[test]
fn snapshot_command_palette_group_doc() {
    let mut h = repo_harness();
    h.type_text(":git log");
    h.assert_snapshot("command_palette_group_doc");
}

/// The argument picker's plate refits to the widest label on show each
/// time the rows change. The files hold no line, so the preview takes the
/// 60 columns of its floor. The tail `zz` shows the 66-char path, so the
/// plate grows from 96 to 132 columns. Clearing the tail fits the list back
/// to 33 columns, and the plate narrows back to 96.
#[test]
fn the_argument_plate_refits_when_its_rows_change() {
    let mut h = argument_plate_harness();
    let open = palette_plate(&h);
    h.type_text("zz");
    h.settle();
    h.stoat.render();
    let grown = palette_plate(&h);
    h.type_keys("backspace backspace");
    h.settle();
    h.stoat.render();

    assert_eq!(
        [open, grown, palette_plate(&h)],
        [(96, 33), (132, 69), (96, 33)],
    );
}

/// Each open of the palette fits the argument plate to the labels its list
/// shows, whatever plate the last open drew.
#[test]
fn the_argument_plate_starts_over_when_the_palette_opens() {
    let mut h = argument_plate_harness();
    h.type_text("zz");
    h.settle();
    h.stoat.render();
    let grown = palette_plate(&h).0;
    h.type_keys("escape");
    h.type_text(":o ");
    h.settle();
    h.stoat.render();

    assert_eq!((grown, palette_plate(&h).0), (132, 96));
}

/// The zoom steps walk the box on show, so the argument picker's zoom box
/// is its fitted plate and not the box of the command list.
#[test]
fn the_zoom_box_of_the_argument_picker_is_its_fitted_plate() {
    let h = argument_plate_harness();
    let zoom_box =
        stoat::render::modal_surfaces::open_modal_box(&h.stoat, stoat::app::ModalKind::Palette, 0);

    assert_eq!(
        zoom_box,
        Some(stoat::test_fixture::palette_arg_layout(&h).modal)
    );
}

/// Zoom steps shrink the argument picker's box down to the palette's
/// 20-column minimum. On a 300-column window four steps out take the
/// 96-column plate past it.
#[test]
fn zooming_out_stops_the_argument_box_at_twenty_columns() {
    let mut h = TestHarness::with_size(300, 40);
    h.type_text(":o ");
    h.settle();

    let width =
        stoat::render::modal_surfaces::open_modal_box(&h.stoat, stoat::app::ModalKind::Palette, -4)
            .map(|modal| modal.width);
    assert_eq!(width, Some(20));
}

/// The command list keeps the list modal's width, 160 columns of a
/// 200-column window, since only the argument picker fits its plate.
#[test]
fn the_command_list_keeps_the_list_modal_width() {
    let mut h = TestHarness::with_size(200, 40);
    h.type_text(":");
    h.settle();

    let modal =
        stoat::render::modal_surfaces::open_modal_box(&h.stoat, stoat::app::ModalKind::Palette, 0);
    assert_eq!(modal.map(|modal| modal.width), Some(160));
}

/// A 200 by 40 harness with `:o ` open over 35 short paths and one path of
/// 66 chars, which the list shows only under the tail `zz`.
fn argument_plate_harness() -> TestHarness {
    let mut h = TestHarness::with_size(200, 40);
    let names: Vec<String> = (0..35)
        .map(|n| format!("a{n:02}.rs"))
        .chain([format!("zz/{}.rs", "x".repeat(60))])
        .collect();
    let files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "")).collect();
    seed_palette_workspace(&mut h, &files);
    h.type_text(":o ");
    h.settle();
    h.stoat.render();
    h
}

/// The open argument picker's modal width and list width.
fn palette_plate(h: &TestHarness) -> (u16, u16) {
    let layout = stoat::test_fixture::palette_arg_layout(h);
    (layout.modal.width, layout.list.width)
}

/// `:o ` with no query lists every workspace file beside a live preview of
/// the selected one.
#[test]
fn snapshot_command_palette_arg_empty() {
    let mut h = TestHarness::with_size(120, 30);
    seed_palette_workspace(
        &mut h,
        &[
            ("src/main.rs", "fn main() {\n    run();\n}\n"),
            ("src/lib.rs", "pub fn run() {}\n"),
            ("README.md", "# project\n"),
        ],
    );
    h.type_text(":o ");
    h.assert_snapshot("command_palette_arg_empty");
}

/// Typing after `:o ` filters the file list and repoints the preview.
#[test]
fn snapshot_command_palette_arg_typing() {
    let mut h = TestHarness::with_size(120, 30);
    seed_palette_workspace(
        &mut h,
        &[
            ("src/main.rs", "fn main() {\n    run();\n}\n"),
            ("src/lib.rs", "pub fn run() {}\n"),
            ("README.md", "# project\n"),
        ],
    );
    h.type_text(":o main");
    h.assert_snapshot("command_palette_arg_typing");
}

/// The `:o ` arg-picker preview is syntax-highlighted once its parse lands,
/// the same as the file finder's. A freshly selected file has no prior tree
/// to carry, so the frames before its parse completes render in
/// `fallback_style`.
#[test]
fn snapshot_palette_arg_preview_highlighted_once_its_parse_lands() {
    let mut h = TestHarness::with_size(120, 16);
    seed_palette_workspace(
        &mut h,
        &[
            ("aaa.rs", "fn aaa() {}\n"),
            ("zzz.rs", "fn zzz() -> u32 { 0 }\n"),
        ],
    );
    h.type_text(":o ");
    h.settle();

    h.stoat
        .command_palette
        .as_mut()
        .expect("palette open")
        .arg_picker
        .as_mut()
        .expect("arg picker active")
        .core
        .picklist
        .move_selection(1);
    // Spawn the preview's parse and run it. The snapshot's own background
    // drive is the poll that installs the result.
    h.stoat.drive_background();
    h.settle();
    h.assert_snapshot_one_frame("palette_arg_preview_highlighted_after_parse");
}

#[test]
fn arg_picker_lists_workspace_files() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("a.rs", ""), ("b.rs", ""), ("sub/c.rs", "")]);
    h.type_text(":o ");
    h.snapshot();
    assert_eq!(arg_picker(&h).core.picklist.filtered.len(), 3);
}

#[test]
fn arg_picker_narrows_on_typing() {
    let mut h = TestHarness::default();
    seed_palette_workspace(
        &mut h,
        &[("alpha.rs", ""), ("beta.rs", ""), ("gamma.rs", "")],
    );
    h.type_text(":o ");
    h.snapshot();
    assert_eq!(arg_picker(&h).core.picklist.filtered.len(), 3);

    h.type_text("alp");
    h.snapshot();
    let picker = arg_picker(&h);
    assert_eq!(picker.core.picklist.filtered.len(), 1);
    let idx = picker.core.picklist.filtered[0];
    assert!(picker.core.picklist.base[idx].ends_with("alpha.rs"));
}

#[test]
fn arg_picker_ctrl_n_moves_selection() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("a.rs", ""), ("b.rs", ""), ("c.rs", "")]);
    h.type_text(":o ");
    h.snapshot();
    assert_eq!(arg_picker(&h).core.picklist.selected, 0);

    // Arg-picker navigation rides Up/Down and Ctrl-p/Ctrl-n. Ctrl-Up and
    // Ctrl-Down recall history.
    h.type_keys("ctrl-n");
    h.snapshot();
    assert_eq!(arg_picker(&h).core.picklist.selected, 1);
}

#[test]
fn arg_submit_opens_selected_candidate() {
    let mut h = TestHarness::default();
    seed_palette_workspace(
        &mut h,
        &[
            ("note.txt", "UNIQUE-PICKER-MARKER\n"),
            ("other.txt", "nope\n"),
        ],
    );
    h.type_text(":o note");
    h.snapshot();
    h.type_keys("enter");
    assert!(h.stoat.command_palette.is_none());

    let frame = h.snapshot();
    assert!(
        frame.content.contains("UNIQUE-PICKER-MARKER"),
        "selected candidate not opened:\n{}",
        frame.content
    );
}

/// Drive frames until a fallback of ignored files stands in with rows.
///
/// Active alone is a frame early, since the fallback's first scan lands a
/// frame after its walk.
fn settle_arg_fallback(h: &mut TestHarness) {
    for _ in 0..8 {
        let _ = h.snapshot();
        h.settle();
        if arg_picker(h).fallback_active() && !arg_rows(h).is_empty() {
            return;
        }
    }
    panic!("no fallback of ignored files stood in with rows after eight frames");
}

/// Drive the frames a tail with no listed match takes to settle, and
/// report whether the picker installed a fallback.
fn has_fallback_after(h: &mut TestHarness, text: &str) -> bool {
    h.type_text(text);
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    arg_picker(h).ignored.is_some()
}

#[test]
fn an_open_tail_no_listed_file_matches_lists_ignored_files() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(
        &mut h,
        &[
            ("src/main.rs", ""),
            (".gitignore", "out/\n"),
            ("out/main.toml", ""),
        ],
    );
    let toml = root.join("out/main.toml");

    h.type_text(":o main.toml");
    settle_arg_fallback(&mut h);
    assert_eq!(arg_rows(&h), [toml.display().to_string()]);

    h.type_keys("enter");
    assert_eq!(editor::focused_buffer_path(&h.stoat), toml);
}

/// While ignored files stand in for the list, the Cmd Line's count says so
/// at the row's right end.
#[test]
fn an_open_tail_fallback_marks_the_count_ignored() {
    let mut h = TestHarness::default();
    seed_palette_workspace(
        &mut h,
        &[
            ("src/main.rs", ""),
            (".gitignore", "out/\n"),
            ("out/main.toml", ""),
        ],
    );
    h.type_text(":o main.toml");
    settle_arg_fallback(&mut h);
    let _ = h.snapshot();
    let text = h.rendered_text();
    let cmd_line = text
        .lines()
        .find(|line| line.contains('\u{276f}'))
        .unwrap_or_default();
    assert!(
        cmd_line.contains(" ignored\u{2502}"),
        "the count names the fallback before the border:\n{text}"
    );
}

#[test]
fn an_open_tail_fallback_skips_what_stoatignore_lists() {
    let mut h = TestHarness::default();
    seed_palette_workspace(
        &mut h,
        &[
            (".stoatignore", "out/\n"),
            (".gitignore", "out/\n"),
            ("src/main.rs", ""),
            ("out/main.toml", ""),
        ],
    );

    h.type_text(":o main.toml");
    for _ in 0..8 {
        let _ = h.snapshot();
        h.settle();
    }

    assert_eq!(
        (
            arg_picker(&h).ignored.as_ref().map(|f| f.lists_nothing()),
            arg_rows(&h),
        ),
        (Some(true), vec![]),
        "the fallback walked and matched nothing, since .stoatignore hides out/",
    );
}

/// Seed a workspace whose `:o` fallback of ignored files stood in for
/// `main.toml`, with the tail then cut back to `main`, which the listed
/// `src/main.rs` matches. Returns the workspace root.
fn open_tail_back_on_a_listed_match(h: &mut TestHarness) -> PathBuf {
    let root = seed_palette_workspace(
        h,
        &[
            ("src/main.rs", ""),
            (".gitignore", "out/\n"),
            ("out/main.toml", ""),
        ],
    );
    h.type_text(":o main.toml");
    settle_arg_fallback(h);

    h.type_keys("backspace backspace backspace backspace backspace");
    for _ in 0..2 {
        let _ = h.snapshot();
        h.settle();
    }
    root
}

/// The tail the `:o` fallback last took, or `None` with no fallback.
fn arg_fallback_query(h: &TestHarness) -> Option<String> {
    arg_picker(h)
        .ignored
        .as_ref()
        .map(|f| f.last_filter_text.clone())
}

#[test]
fn a_listed_tail_leaves_the_open_fallback_idle() {
    let mut h = TestHarness::default();
    let root = open_tail_back_on_a_listed_match(&mut h);
    assert_eq!(
        (arg_rows(&h), arg_fallback_query(&h)),
        (
            vec![root.join("src/main.rs").display().to_string()],
            Some(String::new()),
        ),
        "the list shows its match and the fallback holds no tail",
    );
}

#[test]
fn settling_a_listed_tail_leaves_the_open_fallback_unsettled() {
    let mut h = TestHarness::default();
    open_tail_back_on_a_listed_match(&mut h);
    let palette = h.stoat.command_palette.as_mut().expect("palette open");
    let picker = palette.arg_picker.as_mut().expect("arg picker active");
    picker.settle_scan("main");
    assert_eq!(arg_fallback_query(&h), Some(String::new()));
}

#[test]
fn closing_with_a_fallback_leaves_the_registry_at_its_pre_open_size() {
    let mut h = TestHarness::default();
    seed_palette_workspace(
        &mut h,
        &[
            ("src/main.rs", ""),
            (".gitignore", "out/\n"),
            ("out/main.toml", ""),
        ],
    );
    let slots = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        (ws.buffers.len(), ws.editors.len())
    };
    let before = slots(&h);

    h.type_text(":o main.toml");
    settle_arg_fallback(&mut h);
    h.type_keys("escape");

    assert!(h.stoat.command_palette.is_none());
    assert_eq!(
        slots(&h),
        before,
        "the fallback's preview buffer and editor go with the palette",
    );
}

#[test]
fn an_absolute_open_tail_takes_no_fallback() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("src/main.rs", "")]);
    assert!(
        !has_fallback_after(&mut h, ":o /nowhere/x"),
        "an explicit path dispatches as typed",
    );
}

#[test]
fn a_cd_tail_takes_no_fallback() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("src/main.rs", "")]);
    assert!(
        !has_fallback_after(&mut h, ":cd zzz"),
        "only a file argument falls back",
    );
}

#[test]
fn arg_picker_lists_an_arguments_fixed_values() {
    let mut h = TestHarness::default();
    h.type_text(":auto-reload ");
    h.snapshot();
    assert_eq!(arg_rows(&h), ["follow", "off", "on"]);
}

#[test]
fn arg_picker_lists_open_config_targets() {
    let mut h = TestHarness::default();
    h.type_text(":config ");
    h.snapshot();
    assert_eq!(arg_rows(&h), ["stoat", "stoatty"]);
}

#[test]
fn arg_picker_lists_open_logs_targets() {
    let mut h = TestHarness::default();
    h.type_text(":logs ");
    h.snapshot();
    assert_eq!(arg_rows(&h), ["stoat", "stoatty"]);
}

#[test]
fn arg_picker_narrows_fixed_values_on_typing() {
    let mut h = TestHarness::default();
    h.type_text(":auto-reload ff");
    h.snapshot();
    assert_eq!(arg_rows(&h), ["off"]);
}

/// A ref argument lists the local branches with HEAD's first, and previews
/// nothing, since a branch row names no file. Outside a repository it lists
/// nothing, and the typed tail still dispatches.
#[test]
fn a_ref_argument_lists_the_branches_with_heads_first() {
    let shown = |mut h: TestHarness, text: &str| {
        h.type_text(text);
        h.snapshot();
        h.settle();
        (listed_arg_rows(&h), arg_preview_text(&h))
    };
    let branches = vec!["main".to_string(), "feature".to_string()];
    assert_eq!(
        [
            shown(branch_harness(), ":git log "),
            shown(branch_harness(), ":git review "),
            shown(TestHarness::default(), ":git log "),
        ],
        [
            (branches.clone(), String::new()),
            (branches, String::new()),
            (Vec::new(), String::new()),
        ],
    );
}

/// A checkout argument lists, between the local and the remote-tracking
/// branches, the name of each branch exactly one remote holds and no local
/// branch has. Other ref arguments list the branches alone. Neither previews,
/// as no row is a file.
#[test]
fn a_checkout_argument_lists_the_names_one_remote_holds() {
    let shown = |text: &str| {
        let mut h = branch_harness();
        for remote in [
            "origin/topic",
            "origin/main",
            "origin/shared",
            "fork/shared",
        ] {
            h.fake_git()
                .add_repo("/repo")
                .remote_branch(remote, "a1b2c3d4");
        }
        h.type_text(text);
        h.snapshot();
        h.settle();
        (listed_arg_rows(&h), arg_preview_text(&h))
    };
    let rows = |names: &[&str]| {
        let listed: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        (listed, String::new())
    };
    assert_eq!(
        [shown(":git co "), shown(":git log ")],
        [
            rows(&[
                "main",
                "feature",
                "topic",
                "fork/shared",
                "origin/main",
                "origin/shared",
                "origin/topic",
            ]),
            rows(&[
                "main",
                "feature",
                "fork/shared",
                "origin/main",
                "origin/shared",
                "origin/topic",
            ]),
        ],
    );
}

/// Tab on a checkout argument completes the bare name of a branch only a
/// remote holds, and the next press steps to the remote-tracking branch.
#[test]
fn tab_on_a_checkout_argument_completes_the_bare_name_then_the_remote_branch() {
    let mut h = branch_harness();
    h.fake_git()
        .add_repo("/repo")
        .remote_branch("origin/topic", "a1b2c3d4");
    h.type_text(":git co top");
    h.snapshot();
    h.type_keys("tab");
    let first = palette_text(&h);
    h.type_keys("tab");
    assert_eq!(
        (first.as_str(), palette_text(&h).as_str()),
        ("git co topic", "git co origin/topic"),
    );
}

/// A typed prefix narrows the branches, and Enter takes the highlighted
/// branch rather than the prefix.
#[test]
fn enter_on_a_narrowed_ref_takes_the_highlighted_branch() {
    let mut h = branch_harness();
    h.type_text(":git log feat");
    h.snapshot();
    let narrowed = listed_arg_rows(&h);
    h.type_keys("enter");
    h.settle();
    let label = h
        .stoat
        .commit_picker
        .as_ref()
        .and_then(|picker| picker.scope_label.clone());
    assert_eq!(
        (narrowed, label.as_deref()),
        (vec!["feature".to_string()], Some("git log feature")),
    );
}

/// A revision list keeps its rows in order on an empty query, and Tab on a
/// commit row writes its sha, with the next press stepping to the next row.
#[test]
fn a_revision_picker_keeps_its_order_and_tabs_in_shas() {
    let mut h = TestHarness::default();
    let executor = h.stoat.executor.clone();
    let root = PathBuf::from("/repo");
    let rows = ["main", "feature", "c2 chore: tweak a", "c1 commit c1"];
    let mut picker = ArgPicker::new(
        h.stoat.active_workspace_mut(),
        executor,
        ValueSource::Revisions,
        root.clone(),
        None,
        rows.map(PathBuf::from).to_vec(),
        None,
    );

    picker.active_core().refilter("");
    let listed: Vec<String> = {
        let picklist = &picker.core.picklist;
        picklist
            .filtered
            .iter()
            .map(|&i| picklist.base[i].display().to_string())
            .collect()
    };
    picker.active_core().picklist.selected = 2;
    let first = picker.advance_tab_cycle("", &root);
    let second = first
        .clone()
        .and_then(|tail| picker.advance_tab_cycle(&tail, &root));
    picker.dispose(h.stoat.active_workspace_mut());

    assert_eq!(
        (listed, first.as_deref(), second.as_deref()),
        (rows.map(String::from).to_vec(), Some("c2"), Some("c1")),
    );
}

/// A revision that matches no branch dispatches as typed. A sha opens its
/// history, and a name that resolves to nothing badges and opens nothing.
#[test]
fn a_ref_matching_no_branch_dispatches_as_typed() {
    let submit = |tail: &str| {
        let mut h = branch_harness();
        h.type_text(&format!(":git ls {tail}"));
        h.type_keys("enter");
        h.settle();
        let label = h
            .stoat
            .commit_picker
            .as_ref()
            .and_then(|picker| picker.scope_label.clone());
        let ws = h.stoat.active_workspace();
        let badge = ws
            .badges
            .find_by_source(BadgeSource::Review)
            .and_then(|id| ws.badges.get(id))
            .map(|badge| badge.label.clone());
        (label, badge)
    };
    assert_eq!(
        [submit("a1b2c3d4"), submit("junk")],
        [
            (Some("git log a1b2c3d4".to_string()), None),
            (None, Some("unknown revision".to_string())),
        ],
    );
}

#[test]
fn arg_submit_dispatches_selected_value() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("note.txt", "hello\n")]);
    h.type_text(":o note");
    h.snapshot();
    h.type_keys("enter");
    h.snapshot();
    let buffer = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor focused")
        .buffer_id;

    h.type_text(":auto-reload on");
    h.snapshot();
    h.type_keys("enter");
    assert_eq!(
        h.stoat.active_workspace().buffers.auto_reload_mode(buffer),
        AutoReloadMode::Tail
    );

    // "ff" parses as no valid state on its own, so a mode change here can
    // only have come from the picker's selected "off" row.
    h.type_text(":auto-reload ff");
    h.snapshot();
    h.type_keys("enter");
    assert_eq!(
        h.stoat.active_workspace().buffers.auto_reload_mode(buffer),
        AutoReloadMode::Off
    );
}

#[test]
fn arg_picker_preview_buffer_evicted_on_close() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("a.rs", "fn a() {}\n")]);
    h.type_text(":o ");
    h.snapshot();
    let preview_id = arg_picker(&h).core.preview.buffer;
    assert!(h.stoat.active_workspace().buffers.get(preview_id).is_some());

    h.type_keys("escape");
    assert!(h.stoat.command_palette.is_none());
    assert!(
        h.stoat.active_workspace().buffers.get(preview_id).is_none(),
        "preview buffer should be evicted on close",
    );
    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .preview_buffer_ids()
            .is_empty(),
    );
}

#[test]
fn arg_picker_scratch_not_left_dirty_on_close() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("main.rs", "fn main() {}\n")]);
    let baseline = h.stoat.active_workspace().buffers.dirty_buffers().len();

    h.type_text(":o main");
    h.snapshot();
    h.type_keys("escape");

    assert!(h.stoat.command_palette.is_none());
    assert_eq!(
        h.stoat.active_workspace().buffers.dirty_buffers().len(),
        baseline,
        "no dirty scratch should linger after the palette closes",
    );
}

fn open_buffers(h: &mut TestHarness, root: &Path, rels: &[&str]) {
    for rel in rels {
        stoat::action_handlers::dispatch(
            &mut h.stoat,
            &stoat_action::OpenFile {
                path: root.join(rel),
            },
        );
    }
    h.settle();
}

#[test]
fn buffer_arg_picker_lists_open_buffers() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("a.rs", ""), ("b.rs", ""), ("c.rs", "")]);
    open_buffers(&mut h, &root, &["a.rs", "b.rs"]);
    h.type_text(":b ");
    h.snapshot();
    assert_eq!(
        arg_picker(&h).core.picklist.filtered.len(),
        2,
        "lists only the two open buffers, not every workspace file",
    );
}

#[test]
fn buffer_arg_picker_previews_live_modified_text() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("note.txt", "on disk\n")]);
    open_buffers(&mut h, &root, &["note.txt"]);
    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join("note.txt"))
        .expect("open buffer");
    {
        let buffer = h.stoat.active_workspace().buffers.get(id).expect("buffer");
        let mut guard = buffer.write().expect("poisoned");
        let len = guard.snapshot.visible_text.len();
        guard.edit(0..len, "edited in memory\n");
    }

    h.type_text(":b ");
    h.snapshot();
    let preview_id = arg_picker(&h).core.preview.buffer;
    let shown = {
        let buffer = h
            .stoat
            .active_workspace()
            .buffers
            .get(preview_id)
            .expect("preview buffer");
        let guard = buffer.read().expect("poisoned");
        guard.rope().to_string()
    };
    assert_eq!(
        shown, "edited in memory\n",
        "buffer preview shows live in-memory text, not the disk file",
    );
}

/// What is rendered into the argument picker's preview pane.
fn arg_preview_text(h: &TestHarness) -> String {
    let preview_id = arg_picker(h).active_core_ref().preview.buffer;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(preview_id)
        .expect("preview buffer");
    let guard = buffer.read().expect("poisoned");
    guard.rope().to_string()
}

/// A directory row had nothing to preview, which is a gap rather than a
/// decision: what a reader wants to know about a directory is what is in
/// it. Directories lead, and the slash is what separates a name with a
/// directory behind it from one that merely has no extension.
#[test]
fn a_cd_row_previews_the_directorys_children() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    let home = PathBuf::from("/fake-home");
    h.fake_fs().insert_files([
        (home.join("alpha/zeta.rs"), "z".as_bytes()),
        (home.join("alpha/apple.rs"), "a".as_bytes()),
    ]);
    h.fake_fs().insert_dir(home.join("alpha/nested"));
    h.fake_env().set("HOME", home.to_str().unwrap());

    // The first browse row under `~/` is `alpha`, which the picker selects
    // and previews.
    h.type_text(":cd ~/");
    h.snapshot();
    h.settle();

    assert_eq!(
        arg_preview_text(&h),
        "nested/\napple.rs\nzeta.rs\n",
        "the directory lists, directories first and then by name",
    );
}

/// A listing past the cap says how much it left out. Silently stopping
/// would read as a directory holding exactly the cap.
#[test]
fn a_long_listing_says_how_much_it_left_out() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "")]);
    let home = PathBuf::from("/fake-home");
    h.fake_fs().insert_files(
        (0..PREVIEW_DIR_LIMIT + 3)
            .map(|i| (home.join(format!("big/f{i:04}.rs")), b"x".as_slice()))
            .collect::<Vec<_>>(),
    );
    h.fake_env().set("HOME", home.to_str().unwrap());

    h.type_text(":cd ~/");
    h.snapshot();
    h.settle();

    let shown = arg_preview_text(&h);
    assert_eq!(
        (
            shown.lines().count(),
            shown.lines().next(),
            shown.lines().last(),
        ),
        (
            PREVIEW_DIR_LIMIT + 1,
            Some("f0000.rs"),
            Some("... and 3 more"),
        ),
        "the cap holds and the tail names what is past it",
    );
}

/// A file row still reads the file. The directory listing is a fall-through
/// for a read that could not have worked, not a new answer for every row.
#[test]
fn a_file_row_still_previews_its_contents() {
    let mut h = TestHarness::default();
    seed_palette_workspace(&mut h, &[("wsdir/f.rs", "the file body\n")]);

    h.type_text(":o ");
    h.snapshot();
    h.settle();

    assert_eq!(arg_preview_text(&h), "the file body\n");
}

#[test]
fn a_gzip_row_previews_its_text() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[]);
    h.fake_fs().insert_file(
        root.join("f.rs.gz"),
        stoat::test_harness::gzip(b"fn a() {}\n"),
    );

    h.type_text(":o ");
    h.snapshot();
    h.settle();

    assert_eq!(arg_preview_text(&h), "fn a() {}\n");
}

#[test]
fn buffer_arg_submit_activates_selected_buffer() {
    let mut h = TestHarness::default();
    let root = seed_palette_workspace(&mut h, &[("alpha.rs", "ALPHA\n"), ("beta.rs", "BETA\n")]);
    open_buffers(&mut h, &root, &["alpha.rs", "beta.rs"]);

    h.type_text(":b alpha");
    h.snapshot();
    h.type_keys("enter");
    assert!(h.stoat.command_palette.is_none());

    let frame = h.snapshot();
    assert!(
        frame.content.contains("ALPHA"),
        "selected buffer not activated:\n{}",
        frame.content
    );
}

/// `:b ` lists the open buffers beside a live preview, mirroring `:o ` but
/// sourced from buffers rather than disk files.
#[test]
fn snapshot_command_palette_buffer_arg() {
    let mut h = TestHarness::with_size(120, 30);
    let root = seed_palette_workspace(
        &mut h,
        &[
            ("src/main.rs", "fn main() {\n    run();\n}\n"),
            ("README.md", "# project\n"),
        ],
    );
    open_buffers(&mut h, &root, &["src/main.rs", "README.md"]);
    h.type_text(":b ");
    h.assert_snapshot("command_palette_buffer_arg");
}

#[test]
fn snapshot_command_palette_multi_token_highlight() {
    let mut h = TestHarness::default();
    h.type_text(":action file open");
    h.assert_snapshot("command_palette_multi_token_highlight");
}

#[test]
fn snapshot_command_palette_filter_scrolls_to_selection() {
    let mut h = TestHarness::default();
    h.type_text(":");
    h.type_keys(
        "ctrl-n ctrl-n ctrl-n ctrl-n ctrl-n ctrl-n ctrl-n ctrl-n ctrl-n ctrl-n ctrl-n ctrl-n",
    );
    h.assert_snapshot("command_palette_filter_scrolls_to_selection");
}
