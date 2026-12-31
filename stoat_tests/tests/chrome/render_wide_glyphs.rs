//! Text with wide glyphs and marks beside the file, in the cells of a terminal without stoatty and
//! in stoatty's text runs.
//!
//! A wide glyph takes two cells, and a terminal shows nothing of the second. So each glyph of a
//! text shows only where the second cell is blank, and what stands behind the text starts at the
//! cell after its last glyph. Stoatty steps a run by the same cells.

use crate::{
    render_control_chars::{CURSOR_POPUPS, in_cells, open_seeded},
    render_data_text::{host_query, open_value_menu},
    render_table::{pixel_stoatty, ran_query, themed},
};
use crossterm::event::{MouseButton, MouseEventKind};
use lsp_types::{
    Diagnostic, HoverProviderCapability, MessageType, NumberOrString, Position, ServerCapabilities,
    WorkDoneProgress, WorkDoneProgressBegin,
};
use ratatui::{
    buffer::Cell,
    style::{Modifier, Style},
};
use serde_json::json;
use std::{
    collections::BTreeSet,
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};
use stoat::{
    EventLoop,
    action_handlers::{dispatch, lsp},
    app::DEFAULT_KEYMAP,
    badge::{Anchor, Badge, BadgeSource, BadgeState},
    commit_picker,
    completion::{CompletionItem, CompletionPopup},
    debounce::CODE_SEARCH_DEBOUNCE,
    host::{LspNotification, ShellOutput},
    keymap::Keymap,
    location_picker::LocationEntry,
    lsp::{hover::HoverPopup, signature_help::SignatureHelpPopup},
    review_walk::{ReturnRef, ReviewWalk, WalkStash},
    test_fixture::{mouse_event, render_completion::make_item, seed},
    test_harness::TestHarness,
    workspace::diff::WorktreeBase,
};
use stoat_action::{
    Conflict, DiffPair, Hover, NewTab, OpenCodeSearch, OpenFileFinder, OpenHelp,
    OpenJumplistPicker, OpenPaneFinder, OpenQueryFinder, OpenWalkthroughPicker,
    OpenWorkspaceDiagnosticsPicker, QuitAll, SaveSelection, SplitRight, SwitchWorkspace, TableView,
    ToggleLspStatus,
};
use stoat_config::{LineNumbers, TabBarMode, WrapMode};
use stoatty_protocol::command::{Command, decode_stream, text_run};

/// What a surface shows, and what opens it with a glyph in its names and its
/// messages.
type Surface = (&'static str, fn(&mut TestHarness, &str));

/// A box over the text of a file, and what opens it over the file at a path.
type TextBox = (&'static str, fn(&mut TestHarness, &Path));

/// A glyph of two cells.
const WIDE: &str = "\u{65e5}";

/// Two glyphs of one cell each, which take the cells of [`WIDE`].
const NARROW: &str = "\u{e4}\u{e4}";

/// A sign of one cell, and the selector that makes it an emoji and takes none.
const EMOJI: &str = "\u{26a0}\u{fe0f}";

/// The sign of [`EMOJI`] alone, which takes the same cell.
const SIGN: &str = "\u{26a0}";

/// The bars of the window and of its panes, with a name or a message in each.
const BARS: [Surface; 14] = [
    ("the tabs, a file name and a message", |h, glyph| {
        h.stoat.active_workspace_mut().name = format!("w{glyph}");
        open_seeded(h, &format!("{glyph}a.txt"), "a\n");
        dispatch(&mut h.stoat, &NewTab);
        let data = format!("{{\"{glyph}\":\n1}}");
        open_seeded(h, &format!("b{glyph}.json"), &data);
        h.type_keys("j");
        h.edit_focused(data.len()..data.len(), " ");
        h.stoat.set_status(format!("saved {glyph}x"));
    }),
    ("a message, a warning and a slow request", |h, glyph| {
        h.fake_lsp().set_capabilities(ServerCapabilities {
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            ..Default::default()
        });
        h.fake_lsp()
            .set_request_delay("textDocument/hover", Duration::from_secs(60));
        open_seeded(h, "a.rs", "fn a() {}\n");
        dispatch(&mut h.stoat, &Hover);
        h.settle();
        let warning = format!("cargo {glyph} check {glyph}");
        h.stoat.lsp_message = Some((MessageType::WARNING, warning));
        h.stoat.set_status(format!("saved {glyph}"));
    }),
    ("an error of a server", |h, glyph| {
        open_seeded(h, "a.rs", "fn a() {}\n");
        let message = format!("{glyph}oad of the workspace{glyph} failed {glyph}");
        h.stoat.lsp_message = Some((MessageType::ERROR, message));
    }),
    ("the progress of a server", |h, glyph| {
        let begin = WorkDoneProgressBegin {
            title: format!("{glyph}oad of the {glyph}workspace{glyph}"),
            ..Default::default()
        };
        h.fake_lsp().push_notification(LspNotification::Progress {
            token: NumberOrString::Number(1),
            value: WorkDoneProgress::Begin(begin),
        });
        h.drain_lsp();
        dispatch(&mut h.stoat, &ToggleLspStatus);
    }),
    ("the bar of a commits list", |h, glyph| {
        h.seed_linear_history("/repo", &[("c1", "first", &[("a.rs", "fn a() {}\n")])]);
        h.open_commits("/repo");
        h.stoat.active_workspace_mut().name = format!("w{glyph}");
        h.stoat.set_status(format!("no {glyph} there"));
    }),
    ("a search", |h, glyph| {
        open_seeded(h, "a.rs", "fn a() {}\n");
        h.type_keys("/");
        h.type_text(&format!("a{glyph}b{glyph}{glyph}cdefghijkl{glyph}mn"));
        h.type_keys("left");
    }),
    ("the directory of a run", |h, glyph| {
        h.open_run();
        h.stoat.active_workspace_mut().git_root = PathBuf::from(format!("/home/b{glyph}/a{glyph}"));
    }),
    ("the commit of a blamed line", |h, glyph| {
        h.seed_linear_history("/repo", &[("c1aaaaaaaa", "one", &[("a.rs", "one\n")])]);
        let now = commit_picker::now_epoch(&h.stoat.executor);
        h.fake_git().add_repo("/repo").authored(
            "c1aaaaaaaa",
            &format!("A{glyph}da Lovelace"),
            now - 86_400,
        );
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
        h.fake_fs().insert_file("/repo/a.rs", "one\n");
        h.open_file(Path::new("/repo/a.rs"));
        h.type_keys("space h a");
        h.settle();
    }),
    ("the branch and a message", |h, glyph| {
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
        h.fake_fs().insert_file("/repo/f.txt", "a\n");
        h.fake_git()
            .add_repo("/repo")
            .commit("a1000000", &[("f.txt", "a\n")])
            .head_file("f.txt", "a\n")
            .index_file("f.txt", "a\n")
            .set_head_branch(&format!("{glyph}/x"));
        h.stoat.set_diff_warm_auto(true);
        h.open_file(Path::new("/repo/f.txt"));
        h.settle_diff_jobs();
        h.stoat.set_status(format!("{glyph} saved"));
    }),
    ("the two files of a pair", |h, glyph| {
        let base = format!("/repo/{glyph}.txt");
        h.open_side_by_side((&base, "one\ntwo\n"), ("/repo/b.txt", "one\nTWO\n"));
        dispatch(&mut h.stoat, &DiffPair);
        h.settle();
    }),
    ("a merge", |h, glyph| {
        h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
        let [ours, theirs] = ["ours", "theirs"].map(|side| format!("a\n{side}\n"));
        h.fake_git()
            .add_repo("/repo")
            .with_fs(h.fake_fs())
            .conflicted_file(
                format!("a{glyph}/{glyph}b.txt"),
                Some("a\n"),
                Some(&ours),
                Some(&theirs),
            )
            .merge_in_progress("f00dfeed", Some(&format!("{glyph}x")), "Merge");
        dispatch(&mut h.stoat, &Conflict);
        h.settle();
    }),
    ("a merge in a changes view", |h, glyph| {
        h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
        let ws = h.stoat.active_workspace_mut();
        ws.name = format!("w{glyph}");
        ws.git_root = PathBuf::from("/repo");
        h.fake_git()
            .add_repo("/repo")
            .with_fs(h.fake_fs())
            .modified("a.txt", "x\n", "y\n")
            .conflicted_file("a.txt", Some("x\n"), Some("ours\n"), Some("theirs\n"))
            .merge_in_progress("f00dfeed", Some(&format!("{glyph}x")), "Merge");
        h.open_file(Path::new("/repo/a.txt"));
        h.cover_with_diff_changes(false);
        h.settle();
    }),
    ("the scope of a change", |h, glyph| {
        let base = format!(
            "mod {glyph}_of_the_crate {{\n    fn {glyph}() -> u32 {{\n        1\n    }}\n}}\n"
        );
        let text = base.replacen('1', "2", 1);
        h.stage_review_scenario("/repo", &[("a.rs", &base, &text)]);
        h.open_file(Path::new("/repo/a.rs"));
        h.cover_with_diff_changes(false);
        h.settle();
        h.render_composited();
        h.settle_diff_jobs();
        h.type_keys("] g");
        h.stoat.set_status(format!("saved {glyph}"));
    }),
    ("the job, the banner and a badge", |h, glyph| {
        h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
        h.push_job(&format!("{glyph}x 30"));
        open_seeded(h, "a.rs", "fn a() {}\n");
        let ws = h.stoat.active_workspace_mut();
        ws.review_walk = Some(ReviewWalk::blame_checkout(
            "c1",
            ReturnRef::Branch(format!("{glyph}/x")),
            Some(WalkStash {
                sha: "s1".to_owned(),
                changes: 2,
            }),
        ));
        ws.badges.insert(Badge {
            source: BadgeSource::Review,
            anchor: Anchor::BottomRight,
            state: BadgeState::Complete,
            label: format!("{glyph} 1/3"),
            detail: None,
        });
    }),
];

/// The pickers, with a glyph in each column that can hold one, and a query that
/// matches the start of the word `value` behind it.
const LISTS: [Surface; 12] = [
    ("the files of a tree", |h, glyph| {
        let nested = format!("src/{glyph}of_the_crate/in{glyph}/{glyph}name{glyph}value.md");
        let table = format!("{glyph}c/data_of_{glyph}value.csv");
        seed(h, &[(&nested, ""), (&table, "")]);
        dispatch(&mut h.stoat, &OpenFileFinder);
        h.settle();
        h.type_text("val");
    }),
    ("the problems of the files", |h, glyph| {
        let path = open_seeded(
            h,
            &format!("a_long_{glyph}of/the{glyph}b.rs"),
            "fn a() {}\n",
        );
        let start = Position::new(0, 3);
        let message = format!("{glyph}b unknown {glyph}name of a value{glyph}");
        let problem = Diagnostic::new_simple(lsp_types::Range::new(start, start), message);
        h.seed_diagnostics(path, vec![problem]);
        dispatch(&mut h.stoat, &OpenWorkspaceDiagnosticsPicker);
        h.type_text("val");
    }),
    ("the locations of a name", |h, glyph| {
        let root = seed(h, &[]);
        let entry = LocationEntry {
            path: root.join(format!("a_long_{glyph}of/the{glyph}b.rs")),
            offset: 0,
            line: 3,
            column: 7,
            text: format!("{glyph}b uses {glyph}name of a value{glyph}"),
            block: None,
        };
        let picker = lsp::open_location_picker(&mut h.stoat, vec![entry]);
        h.stoat.location_picker = Some(picker);
        h.type_text("val");
    }),
    ("the jumps", |h, glyph| {
        let text = format!("{glyph}b jump {glyph}name of a value{glyph}\nx\n");
        open_seeded(h, &format!("{glyph}of_the{glyph}b.txt"), &text);
        dispatch(&mut h.stoat, &SaveSelection);
        h.type_keys("j");
        dispatch(&mut h.stoat, &OpenJumplistPicker);
        h.type_text("val");
    }),
    ("the tours", |h, glyph| {
        let tour = json!({
            "slug": format!("{glyph}of_the{glyph}tour"),
            "title": format!("{glyph}b tour {glyph}name of a value{glyph}"),
            "git_head": null,
            "next_stop_id": 1,
            "next_annotation_id": 1,
            "stops": [],
        });
        seed(h, &[(".stoat/walkthroughs/tour.json", &tour.to_string())]);
        dispatch(&mut h.stoat, &OpenWalkthroughPicker);
        h.type_text("val");
    }),
    ("the panes", |h, glyph| {
        let name = format!("{glyph}b_{glyph}name_of_a_value{glyph}.rs");
        open_seeded(h, &name, "fn a() {}\n");
        h.type_action("SplitRight()");
        dispatch(&mut h.stoat, &OpenPaneFinder);
        h.type_text("val");
    }),
    ("the commits of a title", |h, glyph| {
        let title = format!("{glyph}b title {glyph}name of a value{glyph}");
        list_commit(
            h,
            &format!("{glyph}/x{glyph}"),
            &title,
            &format!("{glyph}da L"),
        );
    }),
    ("the commits of an author", |h, glyph| {
        let branch = format!("{glyph}/a_long_branch{glyph}");
        list_commit(
            h,
            &branch,
            &format!("{glyph}b"),
            &format!("{glyph}da{glyph} valentine"),
        );
    }),
    ("the jobs", |h, glyph| {
        h.push_job(&format!(
            "echo {glyph}b of a {glyph}name{glyph} and more of its value{glyph} and more"
        ));
        h.type_keys("escape space J j");
        h.type_text("val");
    }),
    ("the sessions", |h, glyph| {
        open_seeded(h, "a.rs", "fn a() {}\n");
        h.advance_clock(Duration::from_secs(1));
        h.type_action("CopyWorkspace()");
        for (_, ws) in h.stoat.workspaces.iter_mut() {
            ws.name = format!("{glyph}b the_value");
            ws.git_root = PathBuf::from(format!("/src/{glyph}of_the_tree/in{glyph}/{glyph}name"));
        }
        dispatch(&mut h.stoat, &SwitchWorkspace);
        h.type_text("val");
    }),
    ("a session to create", |h, glyph| {
        let ws = h.stoat.active_workspace_mut();
        ws.name = format!("{glyph}b");
        ws.git_root = PathBuf::from(format!("/src/{glyph}of_the_tree/in{glyph}/{glyph}name"));
        dispatch(&mut h.stoat, &SwitchWorkspace);
        h.type_text("val");
    }),
    ("the lines of a search", |h, glyph| {
        let text = format!("value {glyph}b of a {glyph}name{glyph}\n");
        seed(h, &[(&format!("{glyph}of/the{glyph}b.rs"), &text)]);
        dispatch(&mut h.stoat, &OpenCodeSearch);
        h.type_text("val");
        h.settle();
        h.advance_clock(CODE_SEARCH_DEBOUNCE);
    }),
];

/// The palette over each of its lists, the prompts of a list and of a run, and
/// the box of the key hints, with a glyph in each text that a config, a tool or
/// the reader gives them.
const PLATES: [Surface; 9] = [
    ("a command and its doc", |h, glyph| {
        h.stoat.active_workspace_mut().git_root = PathBuf::from(format!("/a{glyph}/b{glyph}"));
        greet_command(h, glyph);
        h.type_text(":value");
    }),
    ("the argument of a command", |h, glyph| {
        h.stoat.active_workspace_mut().git_root = PathBuf::from(format!("/a{glyph}/b{glyph}"));
        greet_command(h, glyph);
        h.type_text(&format!(
            ":value {glyph}b of a {glyph}name{glyph}{glyph} and the {glyph}value of it{glyph}x"
        ));
        h.type_keys("left");
    }),
    ("the lines of the history", |h, glyph| {
        let now = commit_picker::now_epoch(&h.stoat.executor);
        let history = &mut h.stoat.active_workspace_mut().palette_history;
        history.push(format!("{glyph}b the_value{glyph}"));
        history.push_at(
            format!("open {glyph}b of a {glyph}name value{glyph} and more{glyph} of it"),
            Some(now - 7200),
        );
        h.type_text(":val");
        h.type_keys("up");
    }),
    ("the flags of a tool", |h, glyph| {
        let help = format!(
            "Usage: tool [OPTIONS]\n\nOptions:\n  -v, --value <{glyph}ONE_{glyph}NAME>  \
             Print {glyph}b of a {glyph}name{glyph}\n  -h, --help  Print {glyph}\n"
        );
        h.fake_shell.set_response("tool --help", printed(&help));
        h.stoat
            .reload_user_config(r#"command tool = cli("tool", output: notify);"#);
        h.type_text(":tool -");
        h.settle();
    }),
    ("the rows of a pick", |h, glyph| {
        h.fake_shell.set_response(
            "ls",
            printed(&format!("{glyph}b of a {glyph}name value{glyph}\nb\n")),
        );
        h.stoat
            .reload_user_config(r#"command peek { arg f = pick("ls"); run = shell("cat {f}"); }"#);
        h.type_text(":peek ");
        let _ = h.snapshot();
        h.settle();
        h.type_text("val");
    }),
    ("the prompt of a list", |h, glyph| {
        seed(h, &[("a.txt", "")]);
        dispatch(&mut h.stoat, &OpenFileFinder);
        h.settle();
        h.type_text(&format!(
            "a{glyph}b of a {glyph}name{glyph} and the {glyph}value of it{glyph}x"
        ));
        h.type_keys("left");
    }),
    ("the saved queries", |h, glyph| {
        let query =
            format!("from \"{glyph}b.json\"\nfilter `a{glyph}` == \"{glyph}name{glyph}\"\n");
        let path = format!(".stoat/queries/{glyph}b_of_a{glyph}_long_name{glyph}xy.kit");
        seed(h, &[(&path, &query)]);
        dispatch(&mut h.stoat, &OpenQueryFinder);
        h.settle();
        h.type_text(&format!("{glyph}name{glyph}xy"));
        h.type_keys("left left");
    }),
    ("the prompt of a run", |h, glyph| {
        h.open_run();
        h.type_text(&format!(
            "echo {glyph}b of a {glyph}name{glyph}{glyph} and the {glyph}value of it{glyph}x"
        ));
        h.type_keys("left");
    }),
    ("the hints of a mode", |h, glyph| {
        bind(
            h,
            "pane == editor",
            &format!(
                "x -> MoveUp() \"to {glyph}b of a {glyph}name{glyph}\"; \
                 y -> MoveDown() \"down {glyph}\";"
            ),
        );
        h.stoat.key_hints_visible = true;
    }),
];

/// The screens over a repository, with a glyph in each name, path and message
/// that the repository gives them.
const GIT: [Surface; 9] = [
    ("the commits", |h, glyph| {
        commit_history(h, glyph);
        h.fake_git()
            .add_repo("/repo")
            .commit_with_parent_message("s1", "c1", &format!("fix: {glyph}s"), &[])
            .branch(&format!("{glyph}side"), "s1")
            .set_head("c3")
            .merge_commit("m1", "s1", &[])
            .branch(&format!("a{glyph}b"), "m1");
        h.open_commits("/repo");
        h.type_keys("j");
        h.settle();
    }),
    ("the steps of a rebase", |h, glyph| {
        commit_history(h, glyph);
        h.open_commits("/repo");
        for key in ["G", "i"] {
            h.type_keys(key);
        }
    }),
    ("the files of a stopped rebase", |h, glyph| {
        commit_history(h, glyph);
        h.fake_git().add_repo("/repo").simulate_conflict_at("c3");
        h.open_commits("/repo");
        for key in ["G", "i", "Enter"] {
            h.type_keys(key);
        }
        h.settle();
    }),
    ("the message of a commit", |h, glyph| {
        commit_history(h, glyph);
        change_files(h, glyph);
        h.type_text(":git commit");
        h.type_keys("enter");
        h.settle();
    }),
    ("the status of a merge", |h, glyph| {
        commit_history(h, glyph);
        change_files(h, glyph);
        h.fake_git()
            .add_repo("/repo")
            .merge_in_progress(
                "f00dfeed",
                Some(&format!("{glyph}topic")),
                &format!("Merge {glyph}topic into {glyph}b"),
            )
            .conflicted_file(
                format!("src/{glyph}dir/of_a{glyph}/the_{glyph}side_of_it{glyph}.txt"),
                Some("base\n"),
                Some("ours\n"),
                Some("theirs\n"),
            );
        h.type_text(":git status");
        h.type_keys("enter");
        h.settle();
    }),
    ("the commit behind a line", |h, glyph| {
        blame_file(h, glyph);
        h.type_keys("j enter");
        h.settle();
    }),
    ("the card of a line", blame_card),
    ("the question before a checkout", |h, glyph| {
        blame_file(h, glyph);
        change_files(h, glyph);
        h.type_keys("j c");
        h.settle();
    }),
    ("the changes of a moved file", |h, glyph| {
        let moved = format!("the_{glyph}name{glyph}.txt");
        h.stage_rename_scenario(
            "/repo",
            &format!("the_{glyph}dir/of_a{glyph}/former_{glyph}name.txt"),
            &moved,
            "one\n",
            "ONE\n",
        );
        h.fake_git().add_repo("/repo").similarity(&moved, 94);
        h.stoat
            .active_workspace_mut()
            .set_worktree_base(WorktreeBase::Head);
        h.open_file(&Path::new("/repo").join(&moved));
        h.cover_with_diff_changes(false);
        h.settle();
    }),
];

/// The runs of a pane, the box of a Job, the question before a quit, and a
/// hover, with a glyph in each command, each line of its output, and each name.
const MESSAGES: [Surface; 6] = [
    ("the runs of a pane", |h, glyph| {
        h.open_run();
        let build = h.submit_run("cargo build");
        let output = format!(
            "error[E0425]: no {glyph}name of a {glyph}value{glyph} in this scope\n  \
             --> src/{glyph}b.rs:3:7\n"
        );
        h.inject_cmd_output(build.cmd, output.as_bytes());
        h.inject_cmd_done(build.cmd, 101);
        let failed = h.submit_run("ls").cmd;
        h.inject_cmd_done(failed, 1);
        h.stoat.active_workspace_mut().cmds[failed].error = Some(format!(
            "no such file: /a{glyph}/the_{glyph}name{glyph}/of_a{glyph}/file_with_a_{glyph}long_path"
        ));
    }),
    ("the job behind a chip", |h, glyph| {
        let job = h.push_job(&format!(
            "echo {glyph}b of a {glyph}name{glyph} and more{glyph} of it"
        ));
        let output = format!("{glyph}b says {glyph}that it{glyph} ends{glyph} here, not there\n");
        h.inject_cmd_output(job.cmd, output.as_bytes());
        h.type_keys("escape space J k");
    }),
    ("the question before a quit", |h, glyph| {
        let name = format!("a{glyph}/the_{glyph}name{glyph}/of_a{glyph}/file_with_a_{glyph}path");
        open_seeded(h, &format!("{name}/that_does{glyph}_not_fit.txt"), "a\n");
        h.edit_focused(0..0, "b");
        dispatch(&mut h.stoat, &QuitAll);
    }),
    ("a hover", selected_hover),
    ("the keys of a hover", |h, glyph| {
        let footer = vec![(format!("{glyph}g{glyph} of a{glyph}"), "docs")];
        hover(h, vec!["a".into()], footer);
    }),
    ("a problem under the cursor", |h, glyph| {
        let message = format!(
            "{glyph}b says {glyph}that{glyph} it ends{glyph} here\n\
             {glyph}and that the {glyph}rest of the line{glyph} goes on past{glyph} its box{glyph}"
        );
        problem(h, &format!("{glyph}lint{glyph}"), &message);
    }),
];

/// The views of a data file, with a glyph in each name and each value that the
/// file gives them.
const DATA: [Surface; 12] = [
    ("the strip of a document", |h, glyph| {
        let notes = "// A line over the document.\n".repeat(40);
        let text = format!("{notes}Theme{glyph}s_of_a{glyph}(\n    a: 1,\n    b: 2,\n)\n");
        open_seeded(h, "a.ron", &text);
    }),
    ("the tree of a document", |h, glyph| {
        let text = format!(
            "Theme{glyph}s_of_a{glyph}_long_name(a: Some{glyph}(b: 1), c: One{glyph}_of_a{glyph}_long_name(d: 1))\n"
        );
        open_seeded(h, "a.ron", &text);
        dispatch(&mut h.stoat, &TableView);
        h.settle();
    }),
    ("the tree of an alias", |h, glyph| {
        let text =
            format!("a: &the_{glyph}name_of{glyph}_it\n  b: 1\nc: *the_{glyph}name_of{glyph}_it\n");
        open_seeded(h, "a.yaml", &text);
        dispatch(&mut h.stoat, &TableView);
        h.settle();
    }),
    ("the type of a column", |h, glyph| {
        let fields =
            format!("\"c{glyph}\" INTEGER, \"the_second{glyph}\" INTEGER, the_last INTEGER");
        let name = format!("\"a{glyph}\"");
        let columns = format!("b STRUCT({fields}), e INTEGER");
        open_database(
            h,
            &format!("{name}({columns}); INSERT INTO {name} VALUES (NULL, 1);"),
        );
    }),
    ("the keys of a catalog", |h, glyph| {
        let keys = format!(
            "x -> TableView() \"{glyph}b of {glyph}n\"; y -> TableFocusGrid() \"grid{glyph}\"; \
             z -> TableCatalogDrop() \"drop\";"
        );
        bind(h, "table_focus == catalog", &keys);
        open_database(h, "a(b INTEGER);");
    }),
    ("the join of two tables", |h, glyph| {
        open_nested(h, glyph);
        h.type_keys("End J");
    }),
    ("the parts of a value", |h, glyph| {
        open_nested(h, glyph);
        h.type_keys("h l j j");
    }),
    ("the editor over a cell", |h, glyph| {
        let note = format!("a {glyph}lamp with{glyph} a crack {glyph}along its base{glyph} x");
        let rows: String = (1..10).map(|row| format!("{row},{note},7\n")).collect();
        let text = format!("id,the_{glyph}note{glyph},qty\n{rows}10,b,x{glyph}\n");
        open_seeded(h, "a.csv", &text);
        h.type_keys("l Enter left");
    }),
    ("the table of a flatten", |h, glyph| {
        let value = format!("the {glyph}value of{glyph} it which takes{glyph} more than a column");
        let rows = format!(
            "{{\"n{glyph}ame\": \"{value}\", \"the_name_of{glyph}_it\": 1}}, {{\"n{glyph}ame\": 2}}"
        );
        let text = format!("[{{\"id\": 1, \"{glyph}b\": \"a{glyph}b\", \"rows\": [{rows}]}}]\n");
        open_seeded(h, "a.json", &text);
        host_query(h, "flatten rows");
        h.type_keys("Tab");
    }),
    ("the paths over the values of a step", |h, glyph| {
        let name = format!("the_{glyph}values{glyph}_of_a{glyph}");
        let text = format!("[{{\"b{glyph}c_id\": \"a{glyph}b\", \"{name}\": [1,\n2]}}]\n");
        open_seeded(h, "a.json", &text);
        host_query(h, &format!("at `{name}`"));
    }),
    ("the menu of a value", |h, glyph| {
        let value = format!("\"the {glyph}value of{glyph} it{glyph}\"");
        let text = format!("[{{\"n{glyph}ame\": {{\n\"b\": {value}}}}}]\n");
        open_seeded(h, "a.json", &text);
        open_value_menu(h, text.find("\"the").expect("the value"));
    }),
    ("the two sides of a file", |h, glyph| {
        let path = format!("a{glyph}/the_{glyph}name{glyph}/of_a{glyph}/file.csv");
        let value = format!("the {glyph}value of{glyph} it which takes{glyph} more than a column");
        let text = |count| format!("{glyph}b_of_a{glyph}_long_name,b{glyph}\n{value},{count}\n");
        h.stage_review_scenario("/repo", &[(&path, &text(2), &text(3))]);
        h.stoat.active_workspace_mut().repo_root = Some(PathBuf::from("/repo"));
        h.open_file(&Path::new("/repo").join(&path));
        h.settle();
        h.type_keys("space d f");
        h.settle();
    }),
];

/// The strips of tables whose query reads a name with a glyph.
const QUERIES: [Surface; 2] = [
    ("the notes of a run", |h, glyph| {
        let text = format!("a{glyph}\n1\n2\n3\n4\n5\n6\n7\n8\n9\nx\n");
        open_seeded(h, "a.csv", &text);
        ran_query(h, &format!("filter `a{glyph}` >= 3"));
    }),
    ("the notes and the time of a run", |h, glyph| {
        open_database(
            h,
            &format!("a(\"b{glyph}\" VARCHAR); INSERT INTO a VALUES ('1'), ('x');"),
        );
        ran_query(h, &format!("filter `b{glyph}` >= 3"));
    }),
];

/// The boxes over text that a plain terminal shows, one for each painter that
/// takes the cells under its box.
const BOXES: [TextBox; 5] = [
    ("the key hints", |h, _| h.type_keys("space")),
    ("the number of a pane", |h, _| h.type_keys("space a e")),
    ("the glance of a job", |h, path| {
        h.push_job("sleep 30");
        h.open_file(path);
        h.type_keys("space J k");
    }),
    ("three badges", |h, _| {
        for _ in 0..3 {
            h.stoat.active_workspace_mut().badges.insert(Badge {
                source: BadgeSource::Review,
                anchor: Anchor::BottomRight,
                state: BadgeState::Complete,
                label: "1/3".to_owned(),
                detail: None,
            });
        }
    }),
    ("an error of a server", |h, _| {
        let message = "no such crate, ".repeat(6);
        h.stoat.lsp_message = Some((MessageType::ERROR, message));
    }),
];

/// Every bar places and cuts its texts by their cells, and a press on a tab
/// meets the cells the tab draws in.
#[test]
fn the_bars_lay_out_a_wide_glyph_as_two_narrow_ones() {
    assert_same_cells(&BARS, [WIDE, NARROW], 24..=110);
    assert_same_runs(&BARS);
}

/// Every list cuts and wraps its columns by their cells.
#[test]
fn the_lists_lay_out_a_wide_glyph_as_two_narrow_ones() {
    assert_same_cells(&LISTS, [WIDE, NARROW], 40..=130);
    assert_same_runs(&LISTS);
}

/// The palette and the key hints place, cut and wrap their texts by their
/// cells.
#[test]
fn the_plates_lay_out_a_wide_glyph_as_two_narrow_ones() {
    assert_same_cells(&PLATES, [WIDE, NARROW], 40..=130);
    assert_same_runs(&PLATES);
}

/// The screens over a repository place, cut and wrap its names, its paths and
/// its messages by their cells.
#[test]
fn the_git_screens_lay_out_a_wide_glyph_as_two_narrow_ones() {
    assert_same_cells(&GIT, [WIDE, NARROW], 60..=130);
    assert_same_runs(&GIT);
}

/// The runs, the box of a Job, the question before a quit, a hover, and the
/// popover of a diagnostic place and cut their lines by their cells, and a
/// selection in a hover covers the cells the pointer passed.
#[test]
fn the_messages_lay_out_a_wide_glyph_as_two_narrow_ones() {
    assert_same_cells(&MESSAGES, [WIDE, NARROW], 40..=130);
    assert_same_runs(&MESSAGES);
}

/// The views of a data file place, cut and wrap its names, its notes and its
/// path by their cells.
#[test]
fn the_data_views_lay_out_a_wide_glyph_as_two_narrow_ones() {
    assert_same_cells(&DATA, [WIDE, NARROW], 40..=130);
    assert_same_cells(&QUERIES, [WIDE, NARROW], 40..=160);
    assert_same_runs(&DATA);
    assert_same_runs(&QUERIES);
}

/// The frame gives a sign the cell of its char, with a selector behind it and
/// without. So what stands behind an emoji stands where it does behind the sign
/// alone, on the same ground.
#[test]
fn an_emoji_lays_out_as_its_sign() {
    let card: [Surface; 1] = [("the card of a line", blame_card)];
    let tables: [&[Surface]; 5] = [&BARS, &card, &MESSAGES, &DATA, &QUERIES];
    for surfaces in tables {
        assert_same_cells(surfaces, [EMOJI, SIGN], (60..=130).step_by(35));
    }
}

/// A terminal shows no half of a glyph, so a box takes the whole of a glyph
/// that its left edge cuts, and the blank it leaves beside the edge keeps the
/// style of the text.
///
/// Every other row of the file starts one cell later. So a box starts on the
/// first cell of a glyph in one row and cuts a glyph in the next.
#[test]
fn a_box_takes_the_whole_glyph_that_its_left_edge_cuts() {
    let lines = format!("{0}\na{0}\n", WIDE.repeat(70));
    for (name, open) in BOXES {
        let mut h = in_cells();
        h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
        h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);
        h.stoat.settings.editor_wrap = Some(WrapMode::None);
        let path = open_seeded(&mut h, "wide.txt", &lines.repeat(20));
        dispatch(&mut h.stoat, &SplitRight);
        h.snapshot();
        let bare = h.rendered_buffer().clone();

        open(&mut h, &path);
        h.snapshot();

        let width = usize::from(bare.area.width);
        let boxed = h.rendered_buffer().content.chunks(width);
        let starts: BTreeSet<(&str, bool)> = (bare.content.chunks(width).zip(boxed))
            .filter(|(text, _)| text.iter().any(|cell| cell.symbol() == WIDE))
            .filter_map(|(text, boxed)| text.iter().zip(boxed).find(|(old, new)| old != new))
            .map(|(old, new)| {
                let blanked = new.symbol() == " " && new.style() == old.style();
                (old.symbol(), blanked)
            })
            .collect();
        assert_eq!(
            starts,
            BTreeSet::from([(WIDE, false), (WIDE, true)]),
            "the first cell of a row that {name} should change, and whether it is a blank of the text",
        );
    }
}

/// The help ends a wide key where it ends a narrow one, in its list and in the
/// table of an action's bindings.
#[test]
fn the_help_ends_a_wide_key_at_the_last_cell_of_its_column() {
    let mut h = in_cells();
    let keys = "\u{65e5} -> MoveUp(); k -> MoveUp();";
    bind(&mut h, "pane == editor", keys);
    dispatch(&mut h.stoat, &OpenHelp);
    h.type_text("moveup");
    let _ = h.snapshot();
    let screen = h.rendered_text();
    let shown = [
        "\u{2502}  k  MoveUp  ",
        "\u{2502} \u{65e5}   MoveUp  ",
        "\u{2502}  k  pane == editor ",
        "\u{2502} \u{65e5}   pane == editor ",
    ]
    .map(|row| screen.contains(row));
    assert_eq!(shown, [true; 4], "the help reads:\n{screen}");
}

/// A list colors the chars its query matches, and nothing past the end of their
/// column.
#[test]
fn the_lists_color_the_chars_that_match() {
    let colored = LISTS.map(|(list, open)| {
        let mut h = in_cells();
        open(&mut h, WIDE);
        let lit = h.stoat.theme.list_match();
        let texts: BTreeSet<String> = (40..=130)
            .map(|width| {
                h.resize(width, 30);
                (h.rendered_buffer().content.iter())
                    .filter(|cell| Some(cell.fg) == lit.fg && cell.modifier == lit.add_modifier)
                    .map(Cell::symbol)
                    .collect()
            })
            .collect();
        (list, texts.into_iter().collect::<Vec<_>>().join(" "))
    });
    assert_eq!(
        colored,
        [
            ("the files of a tree", " valval"),
            ("the problems of the files", " v va val"),
            ("the locations of a name", " v va val"),
            ("the jumps", " v va val"),
            ("the tours", " v va val"),
            ("the panes", " v va val"),
            ("the commits of a title", " v va val"),
            ("the commits of an author", " v va val"),
            ("the jobs", " v va val"),
            ("the sessions", " val vaval"),
            ("a session to create", ""),
            ("the lines of a search", ""),
        ]
        .map(|(list, texts)| (list, texts.to_owned()))
    );
}

/// A box that the cells draw closes at its bottom, under a key line as without
/// one. The card of a line is the one box whose text stands on its border.
#[test]
fn a_box_in_cells_closes_at_its_bottom() {
    let mut unclosed = Vec::new();
    let mut boxless = Vec::new();
    for &(surface, open) in LISTS.iter().chain(&PLATES).chain(&GIT) {
        let mut h = in_cells();
        open(&mut h, NARROW);
        h.snapshot();

        let shown = h.rendered_text();
        let mut bottoms = shown
            .lines()
            .filter_map(|row| row.split_once('\u{2514}')?.1.split_once('\u{2518}'))
            .map(|(bottom, _)| bottom)
            .peekable();
        if bottoms.peek().is_none() {
            boxless.push(surface);
        } else if bottoms.any(|bottom| !bottom.chars().all(|ch| ch == '\u{2500}')) {
            unclosed.push(surface);
        }
    }
    assert_eq!(
        (unclosed, boxless),
        (
            vec!["the card of a line"],
            vec![
                "the prompt of a run",
                "the commits",
                "the steps of a rebase",
                "the files of a stopped rebase",
            ],
        ),
        "the boxes with more than a line at their bottom, and the surfaces with no box",
    );
}

/// A line of a hover that its box cuts counts a mark with its char, and ends
/// before a glyph that does not fit. The row of its keys ends in the box too.
#[test]
fn a_cut_line_of_a_hover_fills_the_cells_of_its_box() {
    let mut h = in_cells();
    h.resize(40, 30);
    let glyphs = "\u{65e5}".repeat(17) + "aaa";
    let marks = "e\u{301}".repeat(40);
    let lines = vec![format!("{glyphs}\u{65e5} b"), marks.clone()];
    hover(&mut h, lines, vec![(marks, "docs")]);

    let shown = h.rendered_text();
    let rows: Vec<&str> = shown
        .lines()
        .filter(|row| row.contains('\u{2502}'))
        .collect();
    assert_eq!(
        rows,
        [
            format!("\u{2502}{}aaa \u{2502}", "\u{65e5} ".repeat(17)),
            format!("\u{2502}{}\u{2502}", "e\u{301}".repeat(38)),
            format!("\u{2502}{}\u{2502}", "e\u{301}".repeat(38)),
        ],
    );
}

/// A drag over a hover copies the chars between the two cells it ran between.
#[test]
fn a_drag_over_a_hover_copies_the_chars_it_passed() {
    let mut h = in_cells();
    selected_hover(&mut h, WIDE);
    assert_eq!(h.fake_clipboard().writes(), ["b of a \u{65e5}na"]);
}

/// Open a hover of `lines` at the 31st char of a file's line, each word of it a
/// span of its own, with the keys of `footer` under them.
///
/// The box ends at the right edge of a narrow frame, so its first cell shows its
/// width.
fn hover(h: &mut TestHarness, lines: Vec<String>, footer: Vec<(String, &'static str)>) {
    open_seeded(h, "a.txt", &"a".repeat(40));
    let editor = h.stoat.focused_editor_ids().expect("an editor").0;
    let words = |line: &String| {
        let words = line.split_inclusive(' ');
        words
            .map(|word| (word.to_owned(), Style::default()))
            .collect()
    };
    h.stoat.pending_hover = Some(HoverPopup {
        footer,
        ..HoverPopup::new(lines.iter().map(words).collect(), 30, editor)
    });
    h.snapshot();
}

/// Open a hover of two lines, the second wider than a narrow frame, and drag
/// over the first, from its fourth cell to its fifteenth.
fn selected_hover(h: &mut TestHarness, glyph: &str) {
    let lines = vec![
        format!("a{glyph}b of a {glyph}name"),
        format!("{glyph}b says {glyph}that{glyph} it ends{glyph} here, past a {glyph}narrow frame"),
    ];
    let footer = vec![(format!("g{glyph}"), "docs"), ("x".into(), "close")];
    hover(h, lines, footer);

    let text = h.stoat.pending_hover.as_ref().expect("a hover").inner;
    for (kind, x) in [
        (MouseEventKind::Down(MouseButton::Left), 3),
        (MouseEventKind::Drag(MouseButton::Left), 14),
        (MouseEventKind::Up(MouseButton::Left), 14),
    ] {
        h.stoat.update(mouse_event(kind, text.x + x, text.y));
    }
}

/// Open a file with a problem of `name` and `message` under the cursor, which
/// its popover shows.
fn problem(h: &mut TestHarness, name: &str, message: &str) {
    let path = open_seeded(h, "a.rs", "fn a() {}\n");
    let word = lsp_types::Range::new(Position::new(0, 0), Position::new(0, 2));
    let problem = Diagnostic {
        source: Some(name.to_owned()),
        ..Diagnostic::new_simple(word, message.to_owned())
    };
    h.seed_diagnostics(path, vec![problem]);
}

/// Seed `/repo` with three commits by one author under branches and a tag, the
/// last on HEAD's branch, over a file with a long path.
fn commit_history(h: &mut TestHarness, glyph: &str) {
    let path = format!("src/{glyph}dir/of_a{glyph}/the_{glyph}name_of_it{glyph}.txt");
    let message = |kind: &str| {
        format!(
            "{kind}: {glyph}b of a {glyph}name{glyph} over it\n\nThe {glyph}body of it{glyph} \
             and more words{glyph} of the {glyph}value, which wraps in all{glyph} four of the \
             {glyph}rows that a header has and past{glyph} their end with a few more{glyph} words \
             of the {glyph}same kind, so its last row is cut{glyph} and ends in an ellipsis."
        )
    };
    let mut repo = h.fake_git().add_repo("/repo").with_fs(h.fake_fs());
    repo.commit_with_message("c1", &message("feat"), &[(&path, "a\n")])
        .commit_with_parent_message("c2", "c1", &message("fix"), &[(&path, "a\nb\n")])
        .commit_with_parent_message("c3", "c2", &message("docs"), &[(&path, "a\nb\nc\n")])
        .branch(&format!("a{glyph}b"), "c3")
        .branch(&format!("{glyph}topic"), "c2")
        .remote_branch(&format!("origin/{glyph}b"), "c2")
        .tag(&format!("v{glyph}1"), "c1")
        .set_head_branch(&format!("a{glyph}b"))
        .upstream(&format!("origin/a{glyph}b"), 2, 1);
    for (sha, time) in [("c1", 1), ("c2", 2), ("c3", 3)] {
        repo.authored(sha, &format!("A{glyph}n Lee{glyph}"), 1_700_000_000 + time);
    }
    h.stoat.active_workspace_mut().git_root = "/repo".into();
}

/// Leave a file staged, one changed and one untracked in `/repo`, each under a
/// long path.
fn change_files(h: &TestHarness, glyph: &str) {
    let path = |name: &str| format!("lib/{glyph}dir/of_a{glyph}/the_{glyph}{name}_of_it{glyph}.rs");
    let staged = path("staged");
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .head_file(&staged, "a\n")
        .index_file(&staged, "b\n")
        .staged_file(&staged, "b\n")
        .lines(&staged, 12, 3)
        .modified(path("edited"), "a\n", "b\n")
        .lines(path("edited"), 1, 40)
        .untracked(path("loose"));
}

/// Open the last commit's file of [`commit_history`] with the Blame Column on.
fn blame_file(h: &mut TestHarness, glyph: &str) {
    commit_history(h, glyph);
    let path = format!("/repo/src/{glyph}dir/of_a{glyph}/the_{glyph}name_of_it{glyph}.txt");
    h.fake_fs().insert_file(&path, "a\nb\nc\n");
    h.open_file(Path::new(&path));
    h.type_keys("space h a");
    h.settle();
}

/// Open the card of the second line of the file that [`blame_file`] opens.
fn blame_card(h: &mut TestHarness, glyph: &str) {
    blame_file(h, glyph);
    h.type_keys("j K");
    h.settle();
}

/// Open a database that holds the table `table`, its name with its columns, and
/// what the statements after them write.
fn open_database(h: &mut TestHarness, table: &str) {
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    let path = h.write_file("a.duckdb", "");
    let sql = format!("CREATE TABLE {table}");
    h.fake_duck.seed(&path, &sql).expect("the database seeds");
    h.open_file(&path);
    h.settle();
}

/// Open a database whose one table has a glyph in its name, in the names of its
/// columns and in the values of its row, one of them a value of parts.
fn open_nested(h: &mut TestHarness, glyph: &str) {
    let name = format!("\"{glyph}b_of_a{glyph}_long_name{glyph}\"");
    let columns = format!(
        "\"n{glyph}ame\" VARCHAR, \"p{glyph}\" STRUCT(\"k{glyph}ey\" VARCHAR), \"e{glyph}\" INTEGER"
    );
    let part = format!("a {glyph}part{glyph} of it which takes{glyph} more than a column");
    let row = format!("'the {glyph}value of{glyph} it', {{'k{glyph}ey': '{part}'}}, 1");
    open_database(
        h,
        &format!("{name}({columns}); INSERT INTO {name} VALUES ({row});"),
    );
}

/// Bind `keys` while `place` holds, and no other key.
fn bind(h: &mut TestHarness, place: &str, keys: &str) {
    let (config, errors) = stoat_config::parse(&format!("on key {{ {place} {{ {keys} }} }}"));
    assert!(errors.is_empty(), "the keymap should parse: {errors:?}");
    h.stoat.keymap = Keymap::compile(&config.expect("a config"));
    h.stoat.hints_cache = None;
}

/// Load the user command `value`, whose doc and whose line hold `glyph`.
fn greet_command(h: &mut TestHarness, glyph: &str) {
    h.stoat.reload_user_config(&format!(
        "command value {{ doc = \"say {glyph}b to a {glyph}name of it{glyph}\"; \
         arg who = text; run = shell(\"echo {glyph}b {{who}} {glyph}\"); }}"
    ));
}

/// The answer of a command that prints `text` and exits well.
fn printed(text: &str) -> ShellOutput {
    ShellOutput {
        stdout: text.as_bytes().to_vec(),
        stderr: Vec::new(),
        exit_code: 0,
    }
}

/// Open the list of one commit, by `author` on `branch` with `title`, under a
/// query.
fn list_commit(h: &mut TestHarness, branch: &str, title: &str, author: &str) {
    const SHA: &str = "c1aaaaaaaa";
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    let now = commit_picker::now_epoch(&h.stoat.executor);
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message(SHA, title, &[("a.rs", "fn a() {}\n")])
        .authored(SHA, author, now - 86_400)
        .branch(branch, SHA)
        .set_head_branch(branch);
    h.type_text(":git ls");
    h.type_keys("enter");
    h.settle();
    h.type_text("val");
}

/// Check that each of `surfaces` draws the first of `glyphs` in the cells it
/// draws the second in, at each of `widths`.
///
/// A row that cuts a [`NARROW`] in half is left out, because no wide glyph draws
/// there.
fn assert_same_cells(
    surfaces: &[Surface],
    glyphs: [&str; 2],
    widths: impl Iterator<Item = u16> + Clone,
) {
    for &(surface, open) in surfaces {
        let mut frames = glyphs.map(|glyph| {
            let mut h = in_cells();
            open(&mut h, glyph);
            h
        });
        for width in widths.clone() {
            let [drawn, twin] = frames.each_mut().map(|h| painted_rows(h, width));
            let whole = |row: &[Cell]| {
                row.split(|cell| cell.symbol() != "\u{e4}")
                    .all(|run| run.len() % 2 == 0)
            };
            for (y, (row, twin_row)) in drawn.0.iter().zip(&twin.0).enumerate() {
                let text = |row: &[Cell]| row.iter().map(Cell::symbol).collect::<String>();
                assert!(
                    row == twin_row || !whole(twin_row),
                    "{surface} at width {width}, row {y}:\n{}\n{}",
                    text(row),
                    text(twin_row),
                );
            }
            assert_eq!(drawn.1, twin.1, "the tabs of {surface} at width {width}");
        }
    }
}

/// The rows of `h` at `width`, with a wide glyph read as the two narrow ones
/// that take its cells and an emoji as its sign, and the extents of its tabs.
fn painted_rows(h: &mut TestHarness, width: u16) -> (Vec<Vec<Cell>>, Vec<Range<u16>>) {
    h.resize(width, 30);
    let mut cells = h.rendered_buffer().content.clone();
    for at in 0..cells.len() {
        if cells[at].symbol() == WIDE && cells.get(at + 1).is_some_and(|next| next.symbol() == " ")
        {
            cells[at].set_symbol("\u{e4}");
            cells[at + 1] = cells[at].clone();
        }
        if cells[at].symbol() == EMOJI {
            cells[at].set_symbol(SIGN);
        }
    }
    (
        cells
            .chunks(usize::from(width))
            .map(<[Cell]>::to_vec)
            .collect(),
        h.stoat.surface.tab_bar_spans.clone(),
    )
}

/// Check that each of `surfaces` lays out a wide glyph as it does two narrow
/// ones where stoatty draws it in runs, panels and bars, in rows of cells and in
/// rows of pixels.
///
/// A frame that cuts a narrow pair in half is left out, because no wide glyph
/// draws there.
fn assert_same_runs(surfaces: &[Surface]) {
    for &(surface, open) in surfaces {
        for rows in ["cell", "pixel"] {
            let mut frames = [WIDE, NARROW].map(|glyph| {
                let h = TestHarness::with_size(120, 30);
                let mut h = themed(h, DEFAULT_KEYMAP, "ermine_night");
                if rows == "pixel" {
                    h = pixel_stoatty(h);
                }
                open(&mut h, glyph);
                h
            });

            let widths = (40..=130).step_by(3);
            let compared = widths.filter(|&width| {
                let [wide, mut narrow] = frames.each_mut().map(|h| painted_commands(h, width));
                if !narrow
                    .iter_mut()
                    .flat_map(texts)
                    .all(|text| whole_pairs(text))
                {
                    return false;
                }

                let differs = wide
                    .iter()
                    .zip(&narrow)
                    .find(|(wide, narrow)| wide != narrow);
                assert_eq!(
                    (differs, wide.len()),
                    (None, narrow.len()),
                    "{surface} in {rows} rows at width {width}",
                );
                true
            });
            assert!(
                compared.count() > 20,
                "most frames of {surface} in {rows} rows should cut no pair",
            );
        }
    }
}

/// The commands of `h`'s frame at `width`, with a wide glyph read as the two
/// narrow ones that take its cells, and each span of a popover over the chars
/// it then covers.
fn painted_commands(h: &mut TestHarness, width: u16) -> Vec<Command> {
    h.resize(width, 30);
    h.rendered_buffer();
    let mut commands = decode_stream(&h.stoat.surface.apc_scene.all_bytes());
    for command in &mut commands {
        if let Command::Popover(popover) = command {
            for span in &mut popover.spans {
                let line = popover.content.lines().nth(usize::from(span.line));
                let line = line.expect("a line under each span");
                let read = |chars: u16| {
                    let before = line.chars().take(usize::from(chars));
                    before.map(text_run::char_cells).sum::<usize>() as u16
                };
                let end = read(span.start + span.len);
                span.start = read(span.start);
                span.len = end - span.start;
            }
        }
    }
    for text in commands.iter_mut().flat_map(texts) {
        *text = text.replace(WIDE, NARROW);
    }
    commands
}

/// The texts that `command` draws.
fn texts(command: &mut Command) -> Vec<&mut String> {
    match command {
        Command::TextRun(run) => vec![&mut run.text],
        Command::TextRuns(batch) => batch.runs.iter_mut().map(|(_, _, text)| text).collect(),
        Command::Popover(popover) => vec![&mut popover.content],
        _ => Vec::new(),
    }
}

/// Whether `text` cuts no [`NARROW`] in half.
fn whole_pairs(text: &str) -> bool {
    text.split(|ch| ch != '\u{e4}')
        .all(|pairs| pairs.chars().count() % 2 == 0)
}

/// The text is the widest line of its popup, so the right border stands behind
/// its last cell.
#[test]
fn every_cursor_popup_fits_the_cells_of_its_text() {
    let ends = CURSOR_POPUPS.map(|(popup, open)| {
        let mut h = in_cells();
        open_seeded(&mut h, "main.rs", "fn main() {}\n");
        open(&mut h, "\u{65e5}\u{672c}e\u{301}b");
        h.snapshot();
        let shown = h.rendered_text();
        (
            popup,
            shown.matches("\u{65e5} \u{672c} e\u{301}b\u{2502}").count(),
        )
    });

    assert_eq!(
        ends,
        [
            ("signature help", 2),
            ("code action picker", 1),
            ("symbol picker", 1),
            ("completion", 1),
            ("hover", 1),
        ]
    );
}

/// The word that ends a completion row stands behind the cells of the label,
/// and the right border behind those of the word.
#[test]
fn a_completion_box_fits_the_cells_of_its_kind_word() {
    let mut h = in_cells();
    open_seeded(&mut h, "main.rs", "fn main() {}\n");
    h.stoat.pending_completion = Some(CompletionPopup::showing(vec![CompletionItem {
        detail: Some("\u{578b}x".into()),
        ..make_item("\u{65e5}b")
    }]));
    h.snapshot();

    let shown = h.rendered_text();
    let row = shown.lines().find(|row| row.contains('\u{65e5}'));
    assert_eq!(
        row.map(str::trim),
        Some("\u{2502}  \u{65e5} b  \u{578b} x\u{2502}")
    );
}

/// A signature gives its active parameter as chars, and the parameter stands
/// behind the cells of the chars before it.
#[test]
fn an_active_parameter_behind_a_wide_name_is_bold() {
    let mut h = in_cells();
    open_seeded(&mut h, "main.rs", "fn main() {}\n");
    h.stoat.pending_signature_help = Some(SignatureHelpPopup {
        label: "\u{65e5}\u{672c}(\u{540d}: u8)".to_string(),
        active_param: Some(3..8),
        doc: None,
        anchor_offset: 0,
    });
    h.snapshot();

    let buf = h.rendered_buffer();
    let label = (buf.content.chunks(usize::from(buf.area.width)))
        .find(|row| row.iter().any(|cell| cell.symbol() == "\u{65e5}"))
        .expect("the label's row");
    let read = |bold: bool| -> String {
        (label.iter())
            .filter(|cell| !bold || cell.modifier.contains(Modifier::BOLD))
            .map(Cell::symbol)
            .collect()
    };
    assert_eq!(
        (read(false).trim(), read(true).as_str()),
        (
            "\u{2502}\u{65e5} \u{672c} (\u{540d} : u8)\u{2502}",
            "\u{540d} : u8"
        )
    );
}
