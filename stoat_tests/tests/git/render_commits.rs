use std::path::{Path, PathBuf};
use stoat::{
    action_handlers::dispatch,
    commit_graph::GraphRow,
    commit_list::CommitListState,
    host::{CommitInfo, GitHost},
    render::{
        commit_picker::tip_colors,
        commits::{
            RING_PERCENT, RULE_STROKE, STAT_BAR_CELLS, STAT_BAR_HEIGHT, SWATCH_HEIGHT,
            SWATCH_WIDTH, TEXT_INSET, commits_detail_rect, commits_header_rect, legend_tips,
        },
    },
    test_harness::TestHarness,
    theme::scope,
    theme_colors::{blend, style_rgb},
};
use stoat_action::OpenCommits;
use stoatty_protocol::{
    command,
    command::{
        Command, Edge,
        panel::{CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT, CORNER_TOP_LEFT, CORNER_TOP_RIGHT},
    },
};

/// The legend takes the topmost tip of each lane, lanes in order, and four
/// lanes at most.
#[test]
fn the_legend_names_the_topmost_tip_of_each_lane_in_lane_order() {
    let h = TestHarness::default();
    h.fake_git().add_repo("/repo");
    let repo = h.fake_git.discover(Path::new("/repo")).expect("the repo");
    let mut state = CommitListState::new(PathBuf::from("/repo"), repo, 0);
    let lanes = [3, 1, 4, 1, 0, 2, 0];
    let sha = |row: usize| format!("c{row}");
    state.commits = (0..lanes.len())
        .map(|row| CommitInfo {
            sha: sha(row),
            short_sha: sha(row),
            summary: String::new(),
            author_name: String::new(),
            author_email: String::new(),
            time: 0,
            parents: Vec::new(),
        })
        .collect();
    let rows = lanes.map(|node_lane| GraphRow {
        node_lane,
        edges: Vec::new(),
    });
    state.graph = (rows.to_vec(), 5);
    state.refs.local = (0..6)
        .map(|row| (sha(row), vec![format!("tip{row}")]))
        .collect();

    assert_eq!(
        legend_tips(&state),
        [(0, "tip4"), (1, "tip1"), (2, "tip5"), (3, "tip0")],
    );
}

/// A legend entry wider than the room left in the list stays off the header
/// row, so the separator beside the list keeps its cell.
#[test]
fn a_legend_entry_past_the_list_stays_off_the_header() {
    let mut h = TestHarness::default();
    h.resize(40, 8);
    h.stoat.stoatty = false;
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message("a1000000", "feat: root", &[])
        .branch("a-branch-wider-than-the-list", "a1000000");
    h.open_commits("/repo");

    let text = h.rendered_text();
    let header: String = text
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(23)
        .collect();
    assert_eq!(header, format!("{:<22}\u{2502}", " graph"));
}

/// The rule beside the list stands whole in a pane of any width, with a history
/// that ends on the screen, a first page in flight, and a repo with no commits.
#[test]
fn a_message_in_the_list_leaves_the_rule_whole() {
    for (commits, landed) in [(1, true), (1, false), (0, true)] {
        let mut h = TestHarness::default();
        let history = [("a1000000", "feat: root", &[][..])];
        h.seed_linear_history("/repo", &history[..commits]);
        h.stoat.active_workspace_mut().git_root = "/repo".into();
        if !landed {
            h.hold_blocking();
        }
        dispatch(&mut h.stoat, &OpenCommits);
        h.settle();

        for width in 10..=40 {
            h.resize(width, 12);
            let buf = h.rendered_buffer();
            let ws = h.stoat.active_workspace();
            let pane = ws.panes.pane(ws.panes.focus()).area;
            let detail = commits_detail_rect(pane, None).expect("the pane shows the view");
            let rule: String = (pane.y..pane.bottom())
                .map(|y| buf[(detail.x - 1, y)].symbol())
                .collect();
            assert_eq!(
                rule,
                "\u{2502}".repeat(usize::from(pane.height)),
                "{commits} commits, landed: {landed}, {width} columns"
            );
        }
    }
}

/// Inside stoatty each legend swatch is a bar in its lane's tip color, set
/// in its cell, and a hairline in surface.raised underlines the header.
#[test]
fn the_graph_header_draws_its_swatches_and_rule_as_bars() {
    let mut h = TestHarness::default();
    h.resize(120, 12);
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message("a1000000", "feat: root", &[])
        .commit_with_parent_message("b2000000", "a1000000", "feat: side", &[])
        .commit_with_parent_message("c3000000", "a1000000", "feat: main", &[])
        .merge_commit("d4000000", "b2000000", &[])
        .branch("side", "b2000000")
        .branch("main", "d4000000");
    h.open_commits("/repo");
    h.render_composited();

    let theme = &h.stoat.theme;
    let tip = tip_colors(theme, 2);
    let raised = style_rgb(theme.get(scope::UI_SURFACE_RAISED).bg).expect("an RGB surface");
    let bars: Vec<(i16, i16, u16, u16, [u8; 3])> =
        command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
            .into_iter()
            .filter_map(|cmd| match cmd {
                Command::Bar(bar)
                    if bar.height == SWATCH_HEIGHT
                        || (bar.height == RULE_STROKE && bar.color == raised) =>
                {
                    Some((bar.x, bar.y, bar.width, bar.height, bar.color))
                },
                _ => None,
            })
            .collect();

    let pane = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let header = commits_header_rect(pane, None).expect("a header row");
    let text = h.rendered_text();
    let swatch = |name: &str, lane: u16| {
        let col = cell_of(&text, name).0 - 1;
        let x = (col * 16 + (16 - SWATCH_WIDTH) / 2) as i16;
        let y = (header.y * 16 + (16 - SWATCH_HEIGHT) / 2) as i16;
        (x, y, SWATCH_WIDTH, SWATCH_HEIGHT, tip(lane))
    };
    let rule = (
        (header.x * 16) as i16,
        (header.y * 16 + 16 - RULE_STROKE) as i16,
        header.width * 16,
        RULE_STROKE,
        raised,
    );
    assert_eq!(bars, [swatch("main", 0), swatch("side", 1), rule]);
}

/// The files table marks the file the preview stands on and the label names
/// it, so a scroll into the next file moves both.
#[test]
fn the_previewed_file_follows_the_preview_scroll() {
    let mut h = TestHarness::default();
    h.resize(120, 16);
    let lines = |tag: &str| -> String { (0..10).map(|n| format!("{tag} {n}\n")).collect() };
    let (a, b) = (lines("a"), lines("b"));
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message(
            "a1000000",
            "feat: root",
            &[("src/a.rs", ""), ("src/b.rs", "")],
        )
        .commit_with_parent_message(
            "b2000000",
            "a1000000",
            "feat: grow",
            &[("src/a.rs", &a), ("src/b.rs", &b)],
        );
    h.open_commits("/repo");

    let marks = |h: &mut TestHarness| {
        h.snapshot();
        let (buf, text) = (h.rendered_buffer(), h.rendered_text());
        let (col, row) = cell_of(&text, "src/a.rs");
        let raised = h.stoat.theme.get(scope::UI_LIST_CURRENT).bg;
        let current = [row, row + 1].map(|y| buf[(col, y)].bg == raised.unwrap_or_default());
        let label = text
            .lines()
            .find(|line| line.contains("C-d/C-u"))
            .and_then(|line| line.split('\u{2502}').nth(1))
            .and_then(|label| label.split_whitespace().nth(1))
            .unwrap_or_default()
            .to_string();
        (current, label)
    };
    let top = marks(&mut h);
    if let Some(list) = h.stoat.active_workspace_mut().focused_commits_mut() {
        list.preview_scroll = 10;
    }
    let scrolled = marks(&mut h);

    assert_eq!(
        [top, scrolled],
        [
            ([true, false], "src/a.rs".to_string()),
            ([false, true], "src/b.rs".to_string()),
        ],
    );
}

/// Inside stoatty a file row ends in a round-ended track, its added and
/// deleted shares over it in proportion to the commit's largest change. A
/// share rounds the corners where it meets an end of the track, and a share
/// between the ends stays square.
#[test]
fn a_file_rows_stat_bar_fills_its_shares_over_the_track() {
    let mut h = TestHarness::default();
    h.resize(120, 16);
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message(
            "a1000000",
            "feat: root",
            &[
                ("src/a.rs", ""),
                ("src/b.rs", "x\n"),
                ("src/c.rs", "u\nv\n"),
            ],
        )
        .commit_with_parent_message(
            "b2000000",
            "a1000000",
            "feat: grow",
            &[
                ("src/a.rs", "1\n2\n3\n4\n"),
                ("src/b.rs", "y\n"),
                ("src/c.rs", "w\nx\n"),
            ],
        );
    h.open_commits("/repo");
    h.render_composited();

    let theme = &h.stoat.theme;
    let rgb = |name: &str| style_rgb(theme.get(name).fg).expect("an RGB scope");
    let kinds = [
        (rgb(scope::UI_DIVIDER), "track"),
        (rgb(scope::DIFF_ADDED), "added"),
        (rgb(scope::DIFF_DELETED), "deleted"),
    ];
    let bars: Vec<(&str, i16, i16, u16, u8, u8)> =
        command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
            .into_iter()
            .filter_map(|cmd| match cmd {
                Command::Bar(bar) if bar.height == STAT_BAR_HEIGHT => kinds
                    .iter()
                    .find(|(color, _)| *color == bar.color)
                    .map(|(_, kind)| (*kind, bar.x, bar.y, bar.width, bar.radius, bar.corners)),
                _ => None,
            })
            .collect();

    let row = cell_of(&h.rendered_text(), "src/a.rs").1 as i16;
    let pane = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let detail = commits_detail_rect(pane, None).expect("a detail pane");
    let (x, a, b, c) = (
        ((detail.x + detail.width - TEXT_INSET - STAT_BAR_CELLS) * 16) as i16,
        row * 16 + 6,
        row * 16 + 22,
        row * 16 + 38,
    );
    let (left, right) = (
        CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT,
        CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT,
    );
    assert_eq!(
        bars,
        [
            ("track", x, a, 112, 2, left | right),
            ("added", x, a, 112, 2, left | right),
            ("track", x, b, 112, 2, left | right),
            ("added", x, b, 28, 2, left),
            ("deleted", x + 28, b, 28, 0, 0),
            ("track", x, c, 112, 2, left | right),
            ("added", x, c, 56, 2, left),
            ("deleted", x + 56, c, 56, 2, right),
        ],
        "the largest change fills its track, a smaller one fills its share, and \
         each share rounds where it meets an end of the track",
    );
}

/// Inside stoatty a remote or a tag badge frames its cells in hairline bars
/// a sixteenth inside its row.
#[test]
fn remote_and_tag_badges_ring_themselves_in_hairline_bars() {
    let mut h = TestHarness::default();
    h.resize(160, 12);
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message("a1000000", "feat: root", &[])
        .commit_with_parent_message("b2000000", "a1000000", "feat: next", &[])
        .commit_with_parent_message("c3000000", "b2000000", "feat: last", &[])
        .tag("v1.0", "a1000000")
        .remote_branch("origin/main", "b2000000");
    h.open_commits("/repo");
    h.render_composited();

    let theme = &h.stoat.theme;
    let ground = style_rgb(theme.get(scope::UI_BACKGROUND).bg).expect("an RGB ground");
    let ring_of = |name: &str| {
        let fg = style_rgb(theme.get(name).fg).expect("an RGB badge");
        blend(ground, fg, RING_PERCENT)
    };
    let commands = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes());
    let bars_in = |color: [u8; 3]| -> Vec<(i16, i16, u16, u16)> {
        commands
            .iter()
            .filter_map(|cmd| match cmd {
                Command::Bar(bar) if bar.color == color => {
                    Some((bar.x, bar.y, bar.width, bar.height))
                },
                _ => None,
            })
            .collect()
    };
    let frame_of = |name: &str, lead: u16| {
        let (col, row) = cell_of(&h.rendered_text(), name);
        let cells = name.chars().count() as u16 + lead + 2;
        let (x, y, span) = (
            ((col - lead - 1) * 16) as i16,
            (row * 16) as i16,
            cells * 16,
        );
        vec![
            (x, y + 1, span, 1),
            (x, y + 14, span, 1),
            (x, y + 1, 1, 14),
            (x + span as i16 - 1, y + 1, 1, 14),
        ]
    };
    assert_eq!(
        [
            bars_in(ring_of(scope::VCS_REF_REMOTE)),
            bars_in(ring_of(scope::VCS_REF_TAG)),
        ],
        [frame_of("origin/main", 0), frame_of("v1.0", 2)],
        "four hairlines around each ringed badge, inset from the row's top and bottom",
    );
}

/// The commits screen draws the mode chip's box and the HEAD badge's box as
/// chip panels, each on its own row. The mode chip's panel stands inside
/// its cells. A pool page of the list paints the badge's box into its cells
/// and sends no panel.
#[test]
fn the_commits_screen_draws_its_chip_boxes_as_panels() {
    let mut h = TestHarness::default();
    h.resize(160, 12);
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message("a1000000", "feat: root", &[]);
    h.open_commits("/repo");
    h.render_composited();

    let theme = h.stoat.theme.clone();
    let text = h.rendered_text();
    let ((badge, badge_row), (mode, mode_row)) = (cell_of(&text, "HEAD"), cell_of(&text, "NOR"));
    let (_, mode_color) = stoat::render::pane::mode_segment("normal", &theme, &Default::default());
    let chip_edges = [
        Edge::symmetric(0, 1),
        [
            Edge::Inset(1),
            Edge::Inset(6),
            Edge::Inset(1),
            Edge::Inset(5),
        ],
    ];
    let mut panels: Vec<_> = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Panel(panel) if panel.height == 1 && chip_edges.contains(&panel.edges) => {
                Some((panel.top, panel.left, panel.fill, panel.edges))
            },
            _ => None,
        })
        .collect();
    panels.sort_by_key(|&(top, left, ..)| (top, left));

    let list = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("the commit list");
    let page = stoat::smooth_scroll::render_commits_page(list, 0, &theme, 60, 4);
    let page_panels = command::decode_stream(&page)
        .into_iter()
        .filter(|command| matches!(command, Command::Panel(_)))
        .count();
    assert_eq!(
        (panels, page_panels),
        (
            vec![
                (
                    badge_row,
                    badge - 1,
                    style_rgb(theme.get(scope::VCS_REF_HEAD).bg),
                    chip_edges[0]
                ),
                (
                    mode_row,
                    mode - 1,
                    style_rgb(Some(mode_color)),
                    chip_edges[1]
                ),
            ],
            0,
        ),
    );
}

/// The cell where `needle` first starts in `text`, as `(column, row)`.
fn cell_of(text: &str, needle: &str) -> (u16, u16) {
    text.lines()
        .enumerate()
        .find_map(|(row, line)| {
            let byte = line.find(needle)?;
            Some((line[..byte].chars().count() as u16, row as u16))
        })
        .unwrap_or_else(|| panic!("{needle:?} is on screen"))
}
