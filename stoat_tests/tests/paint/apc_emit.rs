use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::sync::Arc;
use stoat::{
    EventLoop,
    apc_emit::{
        FILL_DECORATIONS_PROTOCOL, LANE_PROTOCOL, RESIDENT_POOL_PROTOCOL, composited_pages,
        composited_stacks, diff_changes_pool_panes, editor_pool_panes, emit_apc_scene,
        emit_config_reload, emit_font_step, emit_reset_default_colors, emit_smooth_scroll,
        emit_theme_default_colors, emit_windows, emit_zoom_capture, osc_default_colors,
        render_terminal_page, resident_pool_rects, subtract_rect, terminal_pool_panes,
    },
    app::{
        MessageKind, ModalKind, Stoat, modal_split_share, modal_zoom_steps, raise_detached_window,
    },
    badge::{Anchor as BadgeAnchor, Badge, BadgeSource, BadgeState},
    cursor_motion, debounce, diff_changes,
    display_map::{GutterNumbering, InlayKind},
    editor_state::{EditorId, ScrollGlide},
    editor_view,
    lsp::hover::HoverFrame,
    pane::{FloatSize, Placement, View},
    render::TypeScale,
    term_session::TermId,
    test_fixture::fake_term_session,
    ui::ApcBatch,
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME},
    workspace::{Workspace, diff},
};
use stoat_config::{DataOpen, LineNumbers, WrapMode};
use stoat_text::{Bias, Point};
use stoat_widgets::{ApcScene, pool};
use stoatty_protocol::{
    BATCHED_DECORATIONS_PROTOCOL, GRID_INSET_PROTOCOL, PAGE_ICONS_PROTOCOL, POOL_POINTER_PROTOCOL,
    command::{PoolKind, PoolRegionCommand},
};

/// The rich review gutter engages only when every color resolves to RGB, so
/// tests need a hex theme. The default theme uses named colors.
fn rgb_review_theme() -> stoat::theme::Theme {
    let src = r##"theme rgbtest {
            diff.context.fg = "#808080";
            diff.added.fg = "#00ff00";
            diff.deleted.fg = "#ff0000";
            diff.current_hunk.fg = "#00ffff";
            ui.text.muted.fg = "#606060";
            ui.background.bg = "#282c34";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme config parses"), "rgbtest")
        .expect("rgb theme builds")
}

fn rgb_diagnostic_theme() -> stoat::theme::Theme {
    let src = r##"theme rgbdiag {
            ui.diagnostic.error.fg = "#ff0000";
            ui.diagnostic.warning.fg = "#ffff00";
            ui.diagnostic.info.fg = "#00ffff";
            ui.diagnostic.hint.fg = "#808080";
            ui.text.muted.fg = "#606060";
            ui.background.bg = "#282c34";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme config parses"), "rgbdiag")
        .expect("rgb theme builds")
}

/// [`rgb_diagnostic_theme`] with the diff scopes, so both the page gutter colors
/// and the diff gutter colors resolve and a diff page lays its numbers out as
/// runs.
fn rgb_relative_diff_theme() -> stoat::theme::Theme {
    let src = r##"theme rgbreldiff {
            ui.diagnostic.error.fg = "#ff0000";
            ui.diagnostic.warning.fg = "#ffff00";
            ui.diagnostic.info.fg = "#00ffff";
            ui.diagnostic.hint.fg = "#808080";
            ui.text.muted.fg = "#606060";
            ui.background.bg = "#282c34";
            diff.context.fg = "#808080";
            diff.added.fg = "#00ff00";
            diff.modified.fg = "#ffff00";
            diff.deleted.fg = "#ff0000";
            diff.moved.fg = "#0000ff";
            diff.staged.fg = "#00ffff";
            diff.unstaged.fg = "#ff00ff";
            diff.approved.fg = "#ff8000";
            diff.unapproved.fg = "#8000ff";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme config parses"), "rgbreldiff")
        .expect("rgb theme builds")
}

/// modal_frame's rich arm engages only when the border fg and the mask bg
/// both resolve to RGB, so the modal APC tests need a hex theme. The default
/// theme uses named colors and would fall back to glyphs.
fn rgb_modal_theme() -> stoat::theme::Theme {
    let src = r##"theme rgbmodal {
            ui.modal.help.fg = "#8899aa";
            ui.modal.hints.fg = "#8899aa";
            ui.text.fg = "#c8ccd4";
            ui.text.muted.fg = "#606060";
            ui.border.inactive.fg = "#606060";
            ui.key_label.fg = "#d19a66";
            ui.background.bg = "#282c34";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme config parses"), "rgbmodal")
        .expect("rgb theme builds")
}

/// A hex theme for the pane-divider APC test, so the border colors resolve
/// to RGB and the stoatty arm emits bars instead of glyphs.
fn rgb_border_theme() -> stoat::theme::Theme {
    let src = r##"theme rgbborder {
            ui.border.focused.fg = "#aabbcc";
            ui.border.inactive.fg = "#556677";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme config parses"), "rgbborder")
        .expect("rgb theme builds")
}

use futures::FutureExt;
use std::path::PathBuf;
use stoat::{
    action_handlers, app, auto_reload, event_loop,
    test_fixture::{
        drain_apc, drain_apc_window, finder_layout, help_layout, open_with_minimap_strip,
        palette_arg_layout, palette_sizing,
        table::{SALES_CSV, catalog_sql},
    },
    ui::FrameBatches,
};
use stoat_action::{Conflict, DetachPane, OpenFile};
use stoat_config::MinimapMode;
use stoatty_protocol::{command, window_ipc::WindowIpcEvent};

/// A fill frame carries raw ANSI between its APC markers, so a terminal that
/// drops the markers prints the payload over the screen. Nothing may reach
/// the wire before a listener is confirmed.
#[test]
fn a_frame_emits_nothing_until_a_stoatty_is_confirmed() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = false;

    let root = PathBuf::from("/gate");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    emit_apc_scene(&mut h.stoat);
    assert_eq!(
        drain_apc(&mut rx),
        Vec::new(),
        "no pool is declared, so nothing is left needing a drop either"
    );

    h.stoat.stoatty = true;
    emit_smooth_scroll(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter().any(|cmd| matches!(cmd, Command::PoolRegion(_))),
        "and the same frame declares the editor pool once one answers, got {cmds:?}"
    );
}

#[test]
fn detach_emits_window_open_and_reattach_emits_window_close() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;

    let path = PathBuf::from("/w/a.txt");
    h.fake_fs().insert_file(&path, b"hello\n");
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.resize(80, 24);
    h.type_action("SplitRight()");
    h.settle();

    h.type_action("DetachPane()");
    emit_windows(&mut h.stoat);
    let opened = drain_apc(&mut rx);
    assert!(
        opened.iter().any(|c| matches!(c, Command::WindowOpen(_))),
        "detach opens a window, got {opened:?}"
    );

    emit_windows(&mut h.stoat);
    assert!(
        drain_apc(&mut rx).is_empty(),
        "an unchanged frame emits no window commands"
    );

    h.type_action("ReattachPane()");
    emit_windows(&mut h.stoat);
    let closed = drain_apc(&mut rx);
    assert!(
        closed.iter().any(|c| matches!(c, Command::WindowClose(_))),
        "reattach closes the window, got {closed:?}"
    );
}

#[test]
fn editor_pool_pane_region_is_content_rect() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let pane_id = h.stoat.active_workspace().panes.focus();
    h.stoat.active_workspace_mut().panes.pane_mut(pane_id).area = Rect::new(2, 1, 76, 23);

    let panes = editor_pool_panes(&h.stoat);
    assert_eq!(panes.len(), 1, "one editor pane is pooled");
    let (_, _, region) = panes[0];
    // The content rect is the whole pane area, since the window's status row
    // sits below the pane tree.
    assert_eq!(
        (region.top, region.left, region.width, region.height),
        (1, 2, 76, 23)
    );
}

#[test]
fn editor_pool_pane_region_excludes_the_minimap_strip() {
    let mut h = stoat::test_harness::TestHarness::default();
    let editor_id = open_with_minimap_strip(&mut h);

    let pane_id = h.stoat.active_workspace().panes.focus();
    h.stoat.active_workspace_mut().panes.pane_mut(pane_id).area = Rect::new(2, 1, 76, 23);

    let (_, _, region) = editor_pool_panes(&h.stoat)[0];
    // The 8-column strip is reserved so a glide's pool composite cannot paint
    // over it, leaving content width 76 minus the strip's 8 columns.
    assert_eq!(
        (region.top, region.left, region.width, region.height),
        (1, 2, 68, 23)
    );

    h.stoat.active_workspace_mut().editors[editor_id].minimap_rect = None;
    let (_, _, region) = editor_pool_panes(&h.stoat)[0];
    assert_eq!(region.width, 76, "no strip restores the full content width");
}

/// A pane whose text rows rise under its data strip pools from its last head
/// row with the inset that the rows rise by, so a glide's pages land on them.
/// Under a stoatty before protocol 45 it pools from its first text row with
/// none.
#[test]
fn a_text_strip_pane_pools_from_its_last_head_row() {
    let pooled = |protocol| {
        let (mut h, _) = strip_at(protocol);
        h.stoat.render();

        let ws = h.stoat.active_workspace();
        let area = ws.panes.pane(ws.panes.focus()).area;
        let (_, _, region) = editor_pool_panes(&h.stoat)[0];
        (
            area,
            (
                region.top,
                region.left,
                region.width,
                region.height,
                region.inset,
            ),
        )
    };
    let (area, risen) = pooled(GRID_INSET_PROTOCOL);
    let (_, kept) = pooled(GRID_INSET_PROTOCOL - 1);

    assert_eq!(
        [risen, kept],
        [
            (area.y + 1, area.x, area.width, area.height - 1, [0, 9]),
            (area.y + 2, area.x, area.width, area.height - 2, [0, 0]),
        ],
    );
}

#[test]
fn no_pool_pane_when_pane_is_not_an_editor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let pane_id = h.stoat.active_workspace().panes.focus();
    h.stoat.active_workspace_mut().panes.pane_mut(pane_id).view = View::Label("scratch".into());
    assert!(editor_pool_panes(&h.stoat).is_empty());
}

#[test]
fn emit_smooth_scroll_retires_pools_in_overlay_mode() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    let first = drain_apc(&mut rx);
    assert!(
        first
            .iter()
            .any(|cmd| matches!(cmd, Command::PoolRegion(_))),
        "first emit declares the editor pool, got {first:?}"
    );

    // Entering a rebase screen retires the editor pool.
    h.stoat.active_workspace_mut().rebase = Some(stoat::rebase::RebaseState::new(
        PathBuf::from("/pool"),
        "onto".into(),
        vec![],
    ));
    emit_smooth_scroll(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert!(
        !cmds.is_empty() && cmds.iter().all(|cmd| matches!(cmd, Command::PoolDrop(_))),
        "overlay mode only drops pools, got {cmds:?}"
    );
}

#[test]
fn emit_smooth_scroll_pools_the_hover_and_retires_it_on_close() {
    use ratatui::style::Style;
    use stoat::lsp::hover::HoverPopup;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.stoat.render();

    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(
        vec![vec![("hovered".to_string(), Style::default())]],
        0,
        editor_id,
    ));
    emit_smooth_scroll(&mut h.stoat);
    let opened = drain_apc(&mut rx);
    assert!(
        opened.iter().any(|cmd| matches!(
            cmd,
            Command::PoolRegion(r) if r.pool == stoat::pool_state::non_pane_pool::HOVER
        )),
        "an open hover emits its pool region, got {opened:?}"
    );

    h.stoat.pending_hover = None;
    emit_smooth_scroll(&mut h.stoat);
    let closed = drain_apc(&mut rx);
    assert!(
        closed.iter().any(|cmd| matches!(
            cmd,
            Command::PoolDrop(d) if d.pool == stoat::pool_state::non_pane_pool::HOVER
        )),
        "closing the hover retires its pool, got {closed:?}"
    );
}

#[test]
fn a_live_hover_selection_retires_the_pool() {
    use ratatui::style::Style;
    use stoat::lsp::hover::{HoverPopup, HoverSelection};
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.stoat.render();

    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(
        vec![vec![("hovered".to_string(), Style::default())]],
        0,
        editor_id,
    ));
    emit_smooth_scroll(&mut h.stoat);
    let opened = drain_apc(&mut rx);
    assert!(
        opened.iter().any(|cmd| matches!(
            cmd,
            Command::PoolRegion(r) if r.pool == stoat::pool_state::non_pane_pool::HOVER
        )),
        "an unselected hover pools its body, got {opened:?}",
    );

    if let Some(popup) = h.stoat.pending_hover.as_mut() {
        popup.selection = Some(HoverSelection {
            anchor: (0, 0),
            head: (0, 3),
            dragging: false,
        });
    }
    emit_smooth_scroll(&mut h.stoat);
    let dropped = drain_apc(&mut rx);
    assert!(
        dropped.iter().any(|cmd| matches!(
            cmd,
            Command::PoolDrop(d) if d.pool == stoat::pool_state::non_pane_pool::HOVER
        )),
        "a live selection retires the pool so the live frame owns it, got {dropped:?}",
    );
}

/// A hover harness with the popup open and rendered once, so the stamped
/// rects and anchor are what a live frame left behind.
fn hover_harness() -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    EditorId,
) {
    use ratatui::style::Style;
    use stoat::lsp::hover::HoverPopup;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    h.fake_fs()
        .insert_file(&path, b"alpha\nbravo\ncharlie\ndelta\necho\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(
        vec![vec![("hovered".to_string(), Style::default())]],
        0,
        editor_id,
    ));
    h.snapshot();
    (h, rx, editor_id)
}

#[test]
fn a_hover_inside_its_pane_ships_the_pool_anchor() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, _) = hover_harness();
    let stamped = h
        .stoat
        .pending_hover
        .as_ref()
        .expect("popup")
        .anchor
        .expect("a popup inside the pane stamps an anchor");

    emit_smooth_scroll(&mut h.stoat);
    let batch = drain_apc(&mut rx);

    assert!(
        batch.iter().any(|cmd| matches!(
            cmd,
            Command::PoolAnchor(a)
                if a.pool == stoat::pool_state::non_pane_pool::HOVER
                    && (a.host, a.top_rows) == stamped
        )),
        "the hover pool names the pane it rides, got {batch:?}"
    );
}

/// A modal hover's frame fills with the `ui.modal.hints` background, the
/// surface a theme gives its modal boxes, and not the editor background.
#[test]
fn a_modal_hover_fills_with_its_modal_background() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, _) = hover_harness();
    drain_apc(&mut rx);
    let src = r##"theme t {
            ui.background.bg = "#101010";
            ui.modal.hints = { fg: "#ffffff", bg: "#010203" };
        }"##;
    let (config, _) = stoat_config::parse(src);
    h.stoat.theme = Arc::new(
        stoat::theme::Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads"),
    );

    let size = h.stoat.size();
    let mut buf = Buffer::empty(size);
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let fills: Vec<Option<[u8; 3]>> = drain_apc(&mut rx)
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Panel(p) if p.anchor.is_some() => Some(p.fill),
            _ => None,
        })
        .collect();
    assert_eq!(fills, [Some([1, 2, 3])], "the hover's anchored frame fill");
}

/// A walkthrough card's box and body carry the pane's anchor themselves.
/// Its pool keeps the region for a scroll inside the card. A ride composites
/// the page's unfaded text before the pen closes the box.
#[test]
fn a_sketch_card_pools_its_body_without_riding_the_pane() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, _) = hover_harness();
    h.stoat.pending_hover.as_mut().expect("popup").frame = HoverFrame::Sketch {
        id: 1,
        stroke: [0; 3],
        fill: [0; 3],
    };
    h.snapshot();
    assert!(
        h.stoat
            .pending_hover
            .as_ref()
            .expect("popup")
            .anchor
            .is_some(),
        "the card's body still stamps the pane it rides"
    );

    emit_smooth_scroll(&mut h.stoat);
    let batch = drain_apc(&mut rx);
    let hover_pool: Vec<&str> = batch
        .iter()
        .filter_map(|cmd| match cmd {
            Command::PoolRegion(r) if r.pool == stoat::pool_state::non_pane_pool::HOVER => {
                Some("region")
            },
            Command::PoolAnchor(_) => Some("anchor"),
            _ => None,
        })
        .collect();

    assert_eq!(
        hover_pool,
        ["region"],
        "the card declares its pool and rides nothing, got {batch:?}"
    );
}

#[test]
fn a_hover_overflowing_its_pane_ships_no_anchor() {
    use ratatui::style::Style;
    use stoat::lsp::hover::HoverPopup;
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, _) = hover_harness();
    // The popup is window-bounded, not pane-bounded, so a line wider than
    // half the terminal overflows a vertically split pane into its
    // neighbour. That is the case the anchor has to decline.
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(
        vec![vec![("w".repeat(70), Style::default())]],
        0,
        editor_id,
    ));
    h.snapshot();

    assert_eq!(
        h.stoat.pending_hover.as_ref().expect("popup").anchor,
        None,
        "a popup past the pane's region stamps no anchor"
    );

    emit_smooth_scroll(&mut h.stoat);
    let batch = drain_apc(&mut rx);
    assert!(
        !batch
            .iter()
            .any(|cmd| matches!(cmd, Command::PoolAnchor(_))),
        "and nothing tells the terminal to ride it, got {batch:?}"
    );
}

#[test]
fn a_gliding_pane_freezes_the_hover_region_at_the_stamped_rect() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, editor_id) = hover_harness();
    let stamped = h.stoat.pending_hover.as_ref().expect("popup").inner;

    // Arm a glide and jump the scroll target past where the popup was laid
    // out. Re-laying against that target is exactly what the freeze avoids.
    {
        let editor = h
            .stoat
            .active_workspace_mut()
            .editors
            .get_mut(editor_id)
            .expect("editor");
        editor.scroll_glide = ScrollGlide::Wheel;
        editor.scroll_row = 2;
    }

    emit_smooth_scroll(&mut h.stoat);
    let batch = drain_apc(&mut rx);

    let region = batch
        .iter()
        .find_map(|cmd| match cmd {
            Command::PoolRegion(r) if r.pool == stoat::pool_state::non_pane_pool::HOVER => Some(*r),
            _ => None,
        })
        .expect("the hover pool stays declared through the glide");

    assert_eq!(
        (region.top, region.left, region.width, region.height),
        (stamped.y, stamped.x, stamped.width, stamped.height),
        "the region holds the rect the live frame stamped"
    );
    assert!(
        !batch.iter().any(|cmd| matches!(
            cmd,
            Command::PoolDrop(d) if d.pool == stoat::pool_state::non_pane_pool::HOVER
        )),
        "and the pool stays in the active set, got {batch:?}"
    );
}

/// The hover pool covers the body alone, so a glide never draws the body over
/// the footer row under it.
#[test]
fn the_hover_pool_leaves_out_the_footer_row() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, _) = hover_harness();
    h.stoat.pending_hover.as_mut().expect("popup").footer = vec![("gd".to_string(), "definition")];
    h.snapshot();
    let area = h.stoat.pending_hover.as_ref().expect("popup").area;

    emit_smooth_scroll(&mut h.stoat);
    let region = drain_apc(&mut rx)
        .iter()
        .find_map(|cmd| match cmd {
            Command::PoolRegion(r) if r.pool == stoat::pool_state::non_pane_pool::HOVER => Some(*r),
            _ => None,
        })
        .expect("the hover pool is declared");
    assert_eq!(
        (region.top, region.left, region.width, region.height),
        (area.y + 1, area.x + 1, area.width - 2, 1),
        "the region is the one body row above the footer"
    );
}

/// A hover over a strip pane's risen text pools its body a row higher with
/// the rows' inset and one row more, so a glide's pages land where the body
/// draws. Under a stoatty before protocol 45 it pools its body rows as they
/// are.
#[test]
fn a_hover_over_risen_text_pools_its_body_where_it_draws() {
    use ratatui::style::Style;
    use stoat::lsp::hover::HoverPopup;

    let pooled = |protocol| {
        let (mut h, mut rx) = strip_at(protocol);
        let editor = h.stoat.focused_editor_ids().expect("focused editor").0;
        h.stoat.pending_hover = Some(HoverPopup::new(
            vec![vec![("hovered".to_string(), Style::default())]],
            0,
            editor,
        ));
        h.stoat.render();
        let inner = h.stoat.pending_hover.as_ref().expect("the hover").inner;
        let region = pooled_region(&mut h, &mut rx, stoat::pool_state::non_pane_pool::HOVER);
        (inner, region)
    };
    let (inner, risen) = pooled(GRID_INSET_PROTOCOL);
    let (kept_inner, kept) = pooled(GRID_INSET_PROTOCOL - 1);

    assert_eq!(
        [risen, kept],
        [
            (inner.y - 1, inner.x, inner.width, inner.height + 1, [0, 9]),
            (
                kept_inner.y,
                kept_inner.x,
                kept_inner.width,
                kept_inner.height,
                [0, 0]
            ),
        ],
    );
}

/// A hover taller than its box over a strip pane's risen text pages its body
/// in its region's rows, one more than the box shows, so a page covers the
/// whole region that composites it.
#[test]
fn a_risen_hover_pages_its_body_in_its_region_s_rows() {
    use ratatui::style::Style;
    use stoat::lsp::hover::HoverPopup;
    use stoatty_protocol::command::Command;

    let (mut h, mut rx) = strip_at(GRID_INSET_PROTOCOL);
    let editor = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(
        vec![vec![("hovered".to_string(), Style::default())]; 30],
        0,
        editor,
    ));
    h.stoat.render();
    let inner = h.stoat.pending_hover.as_ref().expect("the hover").inner;
    let hover = stoat::pool_state::non_pane_pool::HOVER;
    let rows: Vec<i16> = command::decode_stream(&emit_raw(&mut h, &mut rx))
        .into_iter()
        .skip_while(|command| {
            !matches!(command, Command::Fill(fill) if fill.pool == hover && fill.index == 0)
        })
        .take_while(|command| !matches!(command, Command::FillEnd))
        .filter_map(|command| match command {
            Command::TextRun(run) => Some(run.row),
            _ => None,
        })
        .collect();

    assert_eq!(
        rows,
        (0..=inner.height as i16)
            .map(|row| row * 16)
            .collect::<Vec<_>>()
    );
}

/// A completion list over a strip pane's risen text pools a row higher with
/// the rows' inset and one row more, as a hover's body does.
#[test]
fn a_completion_over_risen_text_pools_its_list_where_it_draws() {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};

    let (mut h, mut rx) = strip_at(GRID_INSET_PROTOCOL);
    h.stoat.pending_completion = Some(CompletionPopup::showing(vec![CompletionItem {
        label: "alpha".into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: stoat::completion::unused_replace_range(),
        insert_text: "alpha".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }]));
    h.stoat.render();
    let (_, layout) = stoat::render::completion::completion_popup_layout(&mut h.stoat)
        .expect("the popup anchors");
    let inner = layout.inner;

    assert_eq!(
        pooled_region(
            &mut h,
            &mut rx,
            stoat::pool_state::non_pane_pool::COMPLETION
        ),
        (inner.y - 1, inner.x, inner.width, inner.height + 1, [0, 9]),
    );
}

/// A harness at 120 by 24 on a stoatty at `protocol` with a 9 by 18 px cell,
/// whose focused pane shows a CSV file as Text under its strip, and the
/// receiver of its emits.
fn strip_at(
    protocol: u32,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = protocol;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_owned(), DataOpen::Text);
    let path = h.write_file("sales.csv", "region,qty\nnorth,3\n");
    h.open_file(&path);
    h.settle();
    (h, rx)
}

/// The rows and the inset of the region that the next emit of `h` declares
/// for the pool `pool`.
fn pooled_region(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    pool: u32,
) -> (u16, u16, u16, u16, [u8; 2]) {
    use stoatty_protocol::command::Command;

    emit_smooth_scroll(&mut h.stoat);
    drain_apc(rx)
        .iter()
        .find_map(|command| match command {
            Command::PoolRegion(region) if region.pool == pool => Some((
                region.top,
                region.left,
                region.width,
                region.height,
                region.inset,
            )),
            _ => None,
        })
        .expect("the emit declares the pool")
}

#[test]
fn apc_scene_emits_nothing_for_a_plain_editor_frame() {
    let mut h = stoat::test_harness::TestHarness::default();
    // The default theme resolves status colors to RGB, which drives the
    // status bar into the scene as sub-cell components. A theme without RGB
    // status colors keeps the status bar in cells, so with line numbers off
    // the frame stays genuinely widget-free.
    h.stoat.theme = Arc::new(rgb_review_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    // Line numbers off so the paint carries no off-grid gutter, and the
    // minimap off so no strip declare rides the scene. Both keep the frame
    // genuinely widget-free.
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);

    let root = PathBuf::from("/scene");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    assert!(
        drain_apc(&mut rx).is_empty(),
        "a widget-free paint appends nothing, so the scene flush stays silent"
    );
}

#[test]
fn status_bar_emits_sub_cell_components_inside_stoatty() {
    use stoatty_protocol::command::{BorderStyle, Command, Edge, PanelCommand, PanelShadow};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    // Line numbers off so the only off-grid components are the status bar's.
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);

    let root = PathBuf::from("/status");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::TextRun(t) if t.col == 0 && t.bg.is_none())),
        "the mode segment emits as a box-less text run at col 0, got {cmds:?}"
    );
    let chip = PanelCommand {
        top: 23,
        left: 0,
        width: 5,
        height: 1,
        style: BorderStyle::None_,
        border: [127, 176, 255],
        corner_radius: 4,
        fill: Some([127, 176, 255]),
        shadow: PanelShadow::None_,
        edges: [
            Edge::Inset(1),
            Edge::Inset(6),
            Edge::Inset(1),
            Edge::Inset(5),
        ],
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: false,
        anchor: None,
    };
    assert!(
        cmds.contains(&Command::Panel(chip)),
        "the mode chip's box emits as a panel over its five cells, 5 px inside its start, \
         6 px inside its end, and 1 px inside the row, got {cmds:?}"
    );
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, Command::Bar(b) if b.height == 16)),
        "and no segment emits a full-row bar, got {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Bar(b) if b.height == 1)),
        "the status hairline emits as a one-sixteenth bar, got {cmds:?}"
    );
}

/// Open `a.txt` in a harness that confirmed a stoatty at the lane protocol,
/// with the scene's flushes going to the returned receiver.
fn lane_harness(
    dir: &str,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = LANE_PROTOCOL;

    let root = PathBuf::from(dir);
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    (h, rx)
}

/// The commands of one painted and flushed frame.
fn flushed_frame(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) -> Vec<command::Command> {
    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);
    drain_apc(rx)
}

/// A cursor move along a line redraws only the window's status row, so only
/// that row's lane goes out, and no reset clears the rest of the scene.
#[test]
fn a_status_only_change_flushes_its_lane_alone() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx) = lane_harness("/lanes");
    flushed_frame(&mut h, &mut rx);

    h.type_keys("l");
    let structure: Vec<Command> = flushed_frame(&mut h, &mut rx)
        .into_iter()
        .filter(|c| matches!(c, Command::Reset | Command::LaneBegin(_) | Command::LaneEnd))
        .collect();

    assert_eq!(
        structure,
        [
            Command::LaneBegin(stoat::render::STATUS_LANE),
            Command::LaneEnd
        ],
        "the status row's lane alone, with no reset"
    );
}

/// stoatty occludes by declaration order across lanes, so a modal that covers
/// the panes has to reach it after every pane's components.
#[test]
fn a_modal_flushes_in_the_lane_after_every_pane() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx) = lane_harness("/overlay");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.settle();

    let cmds = flushed_frame(&mut h, &mut rx);
    let modal = help_layout(&h).modal;
    let lanes: Vec<u32> = cmds
        .iter()
        .filter_map(|c| match c {
            Command::LaneBegin(id) => Some(*id),
            _ => None,
        })
        .collect();
    let overlay = cmds
        .iter()
        .position(|c| *c == Command::LaneBegin(stoat::render::OVERLAY_LANE));
    let panel = cmds
        .iter()
        .position(|c| matches!(c, Command::Panel(p) if p.top == modal.y && p.left == modal.x));

    assert_eq!(
        lanes.last(),
        Some(&stoat::render::OVERLAY_LANE),
        "the overlay lane goes out after every pane lane, got {lanes:?}"
    );
    assert!(
        matches!((overlay, panel), (Some(overlay), Some(panel)) if overlay < panel),
        "the help panel rides the overlay lane, got {cmds:?}"
    );
}

/// A bottom-right badge's panel covers the status row's right end, so the
/// rich bar's right segments end where the badge starts. The cursor position
/// is the rightmost of them, and a run past that edge is one the panel hides.
///
/// A frame before the badge rises records the bar's encoded frame. The badge
/// changes nothing else the bar draws from, so that record has to miss.
#[test]
fn rich_status_segments_end_where_a_corner_badge_starts() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);

    let root = PathBuf::from("/status");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);
    drain_apc(&mut rx);

    h.stoat.active_workspace_mut().badges.insert(Badge {
        source: BadgeSource::Review,
        anchor: BadgeAnchor::BottomRight,
        state: BadgeState::Complete,
        label: "reviewing 1/3".to_owned(),
        detail: None,
    });
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    // The 15-wide box sits one column in from the right edge of 80, so it
    // starts at column 64. A glyph advances one cell under test.
    let cmds = drain_apc(&mut rx);
    let cursor_end = cmds.iter().find_map(|c| match c {
        Command::TextRun(t) if t.text == " 1:1 " => Some(t.col + 16 * t.text.len() as i16),
        _ => None,
    });
    assert_eq!(
        cursor_end,
        Some(64 * 16),
        "the cursor position ends at the badge's left edge, got {cmds:?}"
    );
}

/// The overlay screens' status row keeps its message clear of a bottom-right
/// badge the same way a pane's row does.
#[test]
fn overlay_status_message_ends_where_a_corner_badge_starts() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.active_workspace_mut().rebase = Some(stoat::rebase::RebaseState::new(
        PathBuf::from("/overlay"),
        "onto".into(),
        vec![],
    ));
    h.stoat.set_status("no stops");
    h.stoat.active_workspace_mut().badges.insert(Badge {
        source: BadgeSource::Review,
        anchor: BadgeAnchor::BottomRight,
        state: BadgeState::Complete,
        label: "reviewing 1/3".to_owned(),
        detail: None,
    });

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    // The 15-wide box starts at column 64 of 80.
    let cmds = drain_apc(&mut rx);
    let message_end = cmds.iter().find_map(|c| match c {
        Command::TextRun(t) if t.text == "no stops" => Some(t.col + 16 * t.text.len() as i16),
        _ => None,
    });
    assert_eq!(
        message_end,
        Some(64 * 16),
        "the message ends at the badge's left edge, got {cmds:?}"
    );
}

#[test]
fn overlay_status_bar_emits_sub_cell_components_inside_stoatty() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    // A rebase overlay routes its status row through render_overlay_status.
    h.stoat.active_workspace_mut().rebase = Some(stoat::rebase::RebaseState::new(
        PathBuf::from("/overlay"),
        "onto".into(),
        vec![],
    ));

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::TextRun(t) if t.col == 0)),
        "the overlay status row emits a text run at col 0, got {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Bar(b) if b.height == 1)),
        "the overlay status hairline emits as a one-sixteenth bar, got {cmds:?}"
    );
}

#[test]
fn diagnostic_gutter_emits_sub_cell_bars_inside_stoatty() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_diagnostic_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/diag-rich");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    h.seed_diagnostics(
        path,
        vec![lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 1,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::ERROR),
            ..Default::default()
        }],
    );

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter().any(|c| matches!(c, Command::Bar(_))),
        "a severity mark emits a sub-cell bar, got {cmds:?}"
    );
}

/// A pooled editor page marks a diagnostic with its icon for a terminal that
/// stores page icons. An earlier terminal drops a page's icons, so the page
/// marks the diagnostic with the hint's dot run.
#[test]
fn a_pooled_page_marks_its_diagnostic_by_the_terminal_protocol() {
    use stoatty_protocol::command::Command;

    let marks = |protocol: u32| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.stoatty_protocol = protocol;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);

        let root = PathBuf::from("/page-marks");
        let path = root.join("a.txt");
        h.fake_fs().insert_file(&path, b"alpha\nbravo\n");
        h.stoat.active_workspace_mut().git_root = root;
        action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
        h.settle();
        h.seed_diagnostics(
            path,
            vec![lsp_types::Diagnostic {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 1,
                    },
                },
                severity: Some(lsp_types::DiagnosticSeverity::ERROR),
                ..Default::default()
            }],
        );
        h.stoat.render();

        emit_smooth_scroll(&mut h.stoat);
        h.settle();
        let cmds = drain_apc(&mut rx);
        let icons = cmds
            .iter()
            .filter(|cmd| matches!(cmd, Command::Icon(_)))
            .count();
        let dots = cmds
            .iter()
            .filter(|cmd| match cmd {
                Command::TextRun(run) => run.text == "\u{b7}",
                Command::TextRuns(batch) => batch.runs.iter().any(|(_, _, text)| text == "\u{b7}"),
                _ => false,
            })
            .count();
        (icons, dots)
    };

    assert_eq!(
        [marks(PAGE_ICONS_PROTOCOL), marks(PAGE_ICONS_PROTOCOL - 1)],
        [(1, 0), (0, 1)],
        "one icon at the page icon protocol, and one dot before it",
    );
}

/// A pooled editor page carries the curly line under its diagnostic in the
/// severity color, so a glide over the page keeps the line the live grid draws.
#[test]
fn a_glide_page_carries_the_undercurl_of_its_diagnostic() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.theme = Arc::new(rgb_diagnostic_theme());
    let path = h.write_file("a.txt", "alpha bravo\ncharlie\n");
    h.open_file(&path);
    h.settle();
    h.seed_diagnostics(
        &path,
        vec![lsp_types::Diagnostic {
            range: lsp_types::Range::new(
                lsp_types::Position::new(0, 0),
                lsp_types::Position::new(0, 5),
            ),
            severity: Some(lsp_types::DiagnosticSeverity::ERROR),
            ..Default::default()
        }],
    );
    h.stoat.render();

    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    let bytes = emit_raw(&mut h, &mut rx);
    let curl = b"4:3;58:2::255:0:0m";
    assert!(
        fill_payload(&bytes, pool, 0)
            .windows(curl.len())
            .any(|window| window == curl),
        "page 0 stamps the curly line in the theme's error color",
    );
}

/// A blamed pane's pooled page carries the Blame Column at its left, each
/// line's bar and surface and its run's short sha, so a glide over the page
/// keeps the column the live grid draws.
/// The cursor's line selects the file's one commit, so its lines carry the
/// selected bar and surface.
#[test]
fn a_blamed_pane_page_carries_the_blame_column() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let text = "fn alpha() {}\nfn beta() {}\n";
    h.seed_linear_history("/repo", &[("c1", "one", &[("a.rs", text)])]);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_fs().insert_file("/repo/a.rs", text);
    h.open_file(&PathBuf::from("/repo/a.rs"));
    h.type_keys("space h a");
    h.settle();
    h.stoat.render();

    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    let bytes = emit_raw(&mut h, &mut rx);
    let shas: Vec<(i16, i16)> = command::decode_stream(fill_payload(&bytes, pool, 0))
        .into_iter()
        .flat_map(|command| match command {
            Command::TextRun(run) if run.text == "c1" => vec![(run.col, run.row)],
            Command::TextRuns(group) => group
                .runs
                .into_iter()
                .filter(|(_, _, text)| text == "c1")
                .map(|(col, row, _)| (col, row))
                .collect(),
            _ => Vec::new(),
        })
        .collect();

    let (bar, selected, surface) = ([0x7f, 0xb0, 0xff], [0x1b, 0x22, 0x30], [0x14, 0x16, 0x1a]);
    assert_eq!(
        (page_column_bars(&bytes, pool), shas),
        (
            vec![
                (0, 0, 4, 16, bar),
                (4, 0, 277, 16, selected),
                (0, 16, 4, 16, bar),
                (4, 16, 277, 16, selected),
                (0, 32, 281, 16, surface),
            ],
            vec![(14, 0)],
        ),
    );
}

/// An unfocused pane's pooled page selects no commit, as the pane's live paint
/// selects none. Each line keeps its commit's age color and the plain surface.
#[test]
fn an_unfocused_blamed_page_selects_no_commit() {
    let (mut h, mut rx) = buffered_blamed_pool(
        stoatty_protocol::PROTOCOL_VERSION,
        "a\nb\nc\nd\n",
        "a\nB\nc\nD\n",
    );
    h.stoat.pane_fade_override = Some(false);
    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    h.type_action("SplitRight()");
    h.settle();
    h.stoat.render();
    // The harness sizes itself through a resize, which arms the pool settle,
    // and a pool whose rectangle moves fills no page until the settle passes.
    h.stoat.pool_settle = None;
    let bytes = emit_raw(&mut h, &mut rx);

    let (old, new, surface, divider) = (
        [0x4f, 0x5a, 0x6e],
        [0xa9, 0xc8, 0xff],
        [0x14, 0x16, 0x1a],
        [0x22, 0x25, 0x2b],
    );
    assert_eq!(
        page_column_bars(&bytes, pool),
        [
            (0, 0, 4, 16, old),
            (4, 0, 277, 16, surface),
            (0, 16, 4, 16, new),
            (4, 16, 277, 1, divider),
            (4, 17, 277, 15, surface),
            (0, 32, 4, 16, old),
            (4, 32, 277, 1, divider),
            (4, 33, 277, 15, surface),
            (0, 48, 4, 16, new),
            (4, 48, 277, 1, divider),
            (4, 49, 277, 15, surface),
            (0, 64, 281, 16, surface),
        ],
    );
}

/// The Blame Column's bars on page 0 of `pool` in `bytes`, in place order.
fn page_column_bars(bytes: &[u8], pool: u32) -> Vec<(i16, i16, u16, u16, [u8; 3])> {
    use stoatty_protocol::command::Command;

    let mut bars: Vec<_> = command::decode_stream(fill_payload(bytes, pool, 0))
        .into_iter()
        .flat_map(|command| match command {
            Command::Bar(bar) => vec![(bar.x, bar.y, bar.width, bar.height, bar.color)],
            Command::Bars(group) => group
                .bars
                .into_iter()
                .map(|(x, y, width, height)| (x, y, width, height, group.color))
                .collect(),
            _ => Vec::new(),
        })
        .filter(|&(x, ..)| x < 18 * 16)
        .collect();
    bars.sort_by_key(|&(x, y, ..)| (y, x));
    bars
}

/// A move of the cursor and the scroll row inside one commit's lines refills
/// no page. A move onto another commit's line moves the selection, which the
/// window takes as decorations over the cells it keeps.
#[test]
fn a_move_onto_another_commit_redecorates_the_blamed_window() {
    assert_eq!(
        blame_selection_fills(stoatty_protocol::PROTOCOL_VERSION),
        [(Vec::new(), Vec::new()), (Vec::new(), vec![0, 1])],
        "a move to line 2, then a move to line 3",
    );
}

/// A step onto the next line moves the cursor line's fill, which a page holds
/// among its decorations. Once the target moves, the window takes it as
/// decorations-only fills over the cells it keeps and refills no page.
///
/// The lines number absolutely and no column blames, so the fill is the only
/// decoration the step moves.
#[test]
fn a_cursor_step_redecorates_the_held_pages_and_refills_none() {
    let text: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let path = h.write_file("a.rs", &text);
    h.open_file(&path);
    h.settle();
    h.stoat.render();
    emit_smooth_scroll(&mut h.stoat);
    let _ = drain_apc(&mut rx);

    h.stoat.collapse_focused_cursor_to("line 0\n".len());
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 1;
        editor.scroll_glide = ScrollGlide::None;
    }
    emit_smooth_scroll(&mut h.stoat);
    assert_eq!(
        fill_pages(drain_apc(&mut rx)),
        (Vec::new(), vec![0, 1]),
        "the whole fills, then the decorations-only fills",
    );
}

/// Under `line:column` numbering the cursor fill covers the cursor's display
/// row, so a step onto the next row of one wrapped line redecorates the held
/// pages. Under line numbering the fill covers the whole line and holds still,
/// and a wheel glide holds the row it baked as it holds the line.
#[test]
fn a_step_between_rows_of_one_line_redecorates_under_line_column_numbering() {
    assert_eq!(
        [
            wrap_row_step_fills(GutterNumbering::LineColumn, ScrollGlide::None),
            wrap_row_step_fills(GutterNumbering::Line, ScrollGlide::None),
            wrap_row_step_fills(GutterNumbering::LineColumn, ScrollGlide::Wheel),
        ],
        [
            (Vec::new(), vec![0, 1]),
            (Vec::new(), Vec::new()),
            (Vec::new(), Vec::new()),
        ],
    );
}

/// The whole fills and the decorations-only fills that a step from the first
/// row of a wrapped line onto its second sends under `numbering`, emitted
/// with the pool's target moved one row under `glide`.
fn wrap_row_step_fills(numbering: GutterNumbering, glide: ScrollGlide) -> (Vec<u64>, Vec<u64>) {
    let lines: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let path = h.write_file("a.txt", &format!("{}\n{lines}", "word ".repeat(30)));
    h.open_file(&path);
    h.set_gutter_numbering(numbering);
    h.settle();
    h.stoat.render();
    emit_smooth_scroll(&mut h.stoat);
    let _ = drain_apc(&mut rx);

    h.stoat.collapse_focused_cursor_to(140);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 1;
        editor.scroll_offset = 1.0;
        editor.scroll_glide = glide;
    }
    emit_smooth_scroll(&mut h.stoat);
    fill_pages(drain_apc(&mut rx))
}

/// Before the decorations-only fill, the window takes a move of the
/// selection as a refill of the pages the move composites.
#[test]
fn a_move_onto_another_commit_refills_an_undecorated_window() {
    assert_eq!(
        blame_selection_fills(FILL_DECORATIONS_PROTOCOL - 1),
        [(Vec::new(), Vec::new()), (vec![0, 1], Vec::new())],
        "a move to line 2, then a move to line 3",
    );
}

/// A wheel glide drags the cursor off the first commit's line, and the
/// window holds the line the selection came from until the glide settles. So
/// the drag redecorates no page mid-glide, and the settle redecorates the
/// window once.
#[test]
fn a_wheel_glide_holds_the_blame_selection_until_it_settles() {
    let base: String = (0..400).map(|i| format!("line {i}\n")).collect();
    let text = base
        .replace("line ", "LINE ")
        .replacen("LINE 0\n", "line 0\n", 1);
    let (mut h, mut rx) = buffered_blamed_pool(stoatty_protocol::PROTOCOL_VERSION, &base, &text);
    let cursor_commit = |h: &mut stoat::test_harness::TestHarness| {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let (line, _) = stoat::render::editor::editor_cursor_position(editor)?;
        let id = editor.buffer_id;
        h.stoat.active_workspace().blame.commit_index(id, line - 1)
    };

    editor_view::wheel_scroll(
        app::focused_editor_mut(&mut h.stoat).expect("focused editor"),
        true,
    );
    for _ in 0..1000 {
        if cursor_commit(&mut h) != Some(0) || !app::animating(&h.stoat) {
            break;
        }
        app::tick_animation(&mut h.stoat, 0.016);
    }
    let dragged = (cursor_commit(&mut h), app::animating(&h.stoat));
    emit_smooth_scroll(&mut h.stoat);
    let mid = fill_pages(drain_apc(&mut rx)).1;

    for _ in 0..1000 {
        if !app::animating(&h.stoat) {
            break;
        }
        app::tick_animation(&mut h.stoat, 0.016);
    }
    emit_smooth_scroll(&mut h.stoat);
    let settled = fill_pages(drain_apc(&mut rx)).1;

    assert_eq!(
        (dragged, mid, settled),
        ((Some(1), true), Vec::new(), vec![0, 1, 2, 3, 4]),
        "a drag onto the second commit mid-glide, no decorations then, and the settle's",
    );
}

/// Buffer the pool window of a blamed pane for a terminal at `protocol`, then
/// move the cursor and the scroll row to line 2 and then to line 3, and report
/// the pages each kind of fill in each move named.
///
/// Line 3 of the 40-line file holds the second of two commits, and every other
/// line the first. A move of the scroll row carries each change, since a pool
/// at rest defers it.
fn blame_selection_fills(protocol: u32) -> Vec<(Vec<u64>, Vec<u64>)> {
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let text = base.replace("line 2\n", "LINE 2\n");
    let (mut h, mut rx) = buffered_blamed_pool(protocol, &base, &text);

    [1, 2]
        .into_iter()
        .map(|line| {
            h.stoat
                .collapse_focused_cursor_to("line 0\n".len() * line as usize);
            {
                let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
                editor.scroll_row = line;
                editor.scroll_glide = ScrollGlide::None;
            }
            emit_smooth_scroll(&mut h.stoat);
            fill_pages(drain_apc(&mut rx))
        })
        .collect()
}

/// A 120-cell window over `a.rs` of a repository whose first commit holds
/// `base` and whose second holds `text`, for a terminal at `protocol`, with
/// the pane's pool window buffered and the receiver drained.
///
/// The Blame Column is on and the cursor rests on line 1. The lines number
/// absolutely and the theme fills no cursor line, so a cursor move reaches a
/// page only through the commit the column selects.
fn buffered_blamed_pool(
    protocol: u32,
    base: &str,
    text: &str,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    h.stoat.theme = Arc::new(ermine_without_cursor_line());
    h.stoat.stoatty_protocol = protocol;
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("a.rs", base)]),
            ("c2", "two", &[("a.rs", text)]),
        ],
    );
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_fs().insert_file("/repo/a.rs", text.as_bytes());
    h.open_file(&PathBuf::from("/repo/a.rs"));
    h.type_keys("space h a");
    h.settle();
    h.stoat.render();
    emit_smooth_scroll(&mut h.stoat);
    let _ = drain_apc(&mut rx);
    (h, rx)
}

/// The shipped ermine_night with no cursor line fill, for a test of the
/// decorations that a moving fill also redecorates.
fn ermine_without_cursor_line() -> stoat::theme::Theme {
    let line = "    ui.cursorline.bg       = cursor_line;\n";
    let src = app::DEFAULT_KEYMAP.replacen(line, "", 1);
    assert_ne!(
        src,
        app::DEFAULT_KEYMAP,
        "the shipped config fills the cursor line"
    );
    let (config, _) = stoat_config::parse(&src);
    stoat::theme::Theme::from_config(&config.expect("the config parses"), "ermine_night")
        .expect("the theme builds")
}

/// The pages that the whole fills of `commands` name, and then the pages that
/// its decorations-only fills name.
fn fill_pages(commands: Vec<command::Command>) -> (Vec<u64>, Vec<u64>) {
    use stoatty_protocol::command::{Command, FillCommand};

    let (mut fills, mut decorations) = (Vec::new(), Vec::new());
    for command in commands {
        match command {
            Command::Fill(FillCommand { index, .. }) => fills.push(index),
            Command::FillDecorations(FillCommand { index, .. }) => decorations.push(index),
            _ => {},
        }
    }
    (fills, decorations)
}

/// A pooled page of the focused editor prints each line's diagnostic message
/// as the live grid prints it, and the error that the popover shows on no line.
#[test]
fn a_glide_page_prints_the_messages_of_the_focused_pane() {
    let (mut h, mut rx, _, region) = message_page_harness();
    let live = h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);

    let rect = Rect::new(region.left, region.top, region.width, region.height);
    let page = page_cells(
        fill_payload(&bytes, region.pool, 0),
        region.width,
        region.height,
    );
    let live = buffer_cells(&live, rect);
    let rows = [0, 6].map(|row| row_text(&page, row));
    assert_eq!(
        rows,
        [0, 6].map(|row| row_text(&live, row)),
        "the page prints the live rows"
    );
    assert_eq!(
        (
            rows[0].contains("bad"),
            rows[1].trim_end().ends_with("unused `y`")
        ),
        (false, true),
        "the popover's error prints on no line, and line 6 prints its warning",
    );
}

/// An unfocused pane's live grid prints no diagnostic message, and neither do
/// its pages. The focus move changes no other page input, so the messages'
/// stamp alone refills the page that the next glide reads.
#[test]
fn an_unfocused_pane_s_page_prints_no_message() {
    let (mut h, mut rx, editor_id, region) = message_page_harness();
    let row_6 = |bytes: &[u8]| {
        let page = page_cells(
            fill_payload(bytes, region.pool, 0),
            region.width,
            region.height,
        );
        let row = row_text(&page, 6);
        (row.contains("let y = 2;"), row.contains("unused `y`"))
    };
    h.stoat.render();
    let focused = row_6(&emit_raw(&mut h, &mut rx));

    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    h.stoat.render();
    let editor = &mut h.stoat.active_workspace_mut().editors[editor_id];
    editor.scroll_offset = 0.5;
    editor.scroll_glide = ScrollGlide::Page;
    let unfocused = row_6(&emit_raw(&mut h, &mut rx));

    assert_eq!([focused, unfocused], [(true, true), (true, false)]);
}

/// Under `line:column` numbering a pooled page of a laid-out line prints the
/// rows the live grid prints. Each note stands after its own row, and the
/// object's notes hold back only their own line's message, so the warning on
/// the third line still prints after that line's text.
#[test]
fn a_laid_out_page_holds_back_only_the_noted_line_s_message() {
    let expected = [
        "          {   object \u{b7} 2 keys",
        "          \u{258f} \"id\":10245,",
        "          \u{258f} \"tags\":[1,2],   trailing comma  Space T a remove",
        "          }",
        "",
        "          \u{258f}    blank line",
    ]
    .map(String::from)
    .to_vec();

    assert_eq!(
        laid_out_page_and_live_rows(
            "order.json",
            "{\"id\":10245,\"tags\":[1,2],}\n\n  \n",
            vec![warning_over((2, 0), (2, 2), "blank line")],
            &[(1, 2), (12, 2), (25, 0)],
            6,
        ),
        [expected.clone(), expected],
    );
}

/// Under `line:column` numbering a pooled page of a line that a layout inlay
/// breaks over two rows prints the line's warning once, after the row that
/// shows its first byte, as the live grid does.
#[test]
fn a_laid_out_page_prints_a_message_once() {
    let expected = ["          let x = 1;", "          let y = 2;   unused y"]
        .map(String::from)
        .to_vec();

    assert_eq!(
        laid_out_page_and_live_rows(
            "a.txt",
            "let x = 1; let y = 2;\n",
            vec![warning_over((0, 15), (0, 16), "unused y")],
            &[(11, 0)],
            2,
        ),
        [expected.clone(), expected],
    );
}

/// The first `count` rows of the focused editor's first pooled page and of
/// its live grid, each trimmed at the end, for `text` written to `name` with
/// `diagnostics`, after layout inlays break it at `breaks` under
/// `line:column` numbering.
///
/// Each break is an offset with the blanks that open its row.
fn laid_out_page_and_live_rows(
    name: &str,
    text: &str,
    diagnostics: Vec<lsp_types::Diagnostic>,
    breaks: &[(usize, usize)],
    count: usize,
) -> [Vec<String>; 2] {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    h.seed_diagnostics(&path, diagnostics);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let inlays = {
            let buffer = editor.display_map.buffer_snapshot();
            breaks
                .iter()
                .map(|&(offset, blanks)| {
                    let anchor = buffer.anchor_at(offset, Bias::Right);
                    let text = format!("\n{}", " ".repeat(blanks));
                    (anchor, text, InlayKind::Layout)
                })
                .collect()
        };
        editor.display_map.splice_inlays(Vec::new(), inlays);
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);
    }

    let live = h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);
    let ws = h.stoat.active_workspace();
    let pool = ws.panes.pane(ws.panes.focus()).index;
    let (_, _, region) = editor_pool_panes(&h.stoat)
        .into_iter()
        .find(|(index, _, _)| *index == pool)
        .expect("the focused editor pools");
    let rect = Rect::new(region.left, region.top, region.width, region.height);
    let page = page_cells(
        fill_payload(&bytes, region.pool, 0),
        region.width,
        region.height,
    );
    let live = buffer_cells(&live, rect);
    let rows = |cells: &CellRows| {
        (0..count)
            .map(|row| row_text(cells, row).trim_end().to_string())
            .collect::<Vec<_>>()
    };
    [rows(&page), rows(&live)]
}

/// A warning over `start..end`, each a `(line, character)` pair, that reads
/// `message`.
fn warning_over(start: (u32, u32), end: (u32, u32), message: &str) -> lsp_types::Diagnostic {
    let at = |(line, character)| lsp_types::Position::new(line, character);
    lsp_types::Diagnostic {
        range: lsp_types::Range::new(at(start), at(end)),
        severity: Some(lsp_types::DiagnosticSeverity::WARNING),
        message: message.to_string(),
        ..Default::default()
    }
}

/// [`editor_page_around`]'s split under [`rgb_diagnostic_theme`], over the
/// file and the diagnostics of the editor's popover message test, with the
/// focused editor and its pool region.
///
/// The cursor sits in the error's span, so the popover shows the error and its
/// message prints on no line, while line 6 prints the warning's. The inactive
/// fade is 0, so a focus move changes no page input but the messages.
fn message_page_harness() -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    EditorId,
    PoolRegionCommand,
) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.theme = Arc::new(rgb_diagnostic_theme());
    h.stoat.settings.ui_inactive_dim = Some(0.0);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    let path = h.write_file("a.txt", "let x = 1;\n\n\n\n\n\nlet y = 2;\n");
    h.type_action("SplitRight()");
    h.open_file(&path);
    h.settle();

    let diagnostic =
        |start: (u32, u32), end: (u32, u32), severity, message: &str| lsp_types::Diagnostic {
            range: lsp_types::Range::new(
                lsp_types::Position::new(start.0, start.1),
                lsp_types::Position::new(end.0, end.1),
            ),
            severity: Some(severity),
            message: message.to_string(),
            ..Default::default()
        };
    h.seed_diagnostics(
        &path,
        vec![
            diagnostic((0, 0), (0, 3), lsp_types::DiagnosticSeverity::ERROR, "bad"),
            diagnostic(
                (6, 4),
                (6, 5),
                lsp_types::DiagnosticSeverity::WARNING,
                "unused `y`",
            ),
        ],
    );

    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let View::Editor(editor_id) = pane.view else {
        panic!("the focused pane shows no editor");
    };
    let (_, _, region) = editor_pool_panes(&h.stoat)
        .into_iter()
        .find(|(pool, _, _)| *pool == pane.index)
        .expect("the focused editor pools");
    (h, rx, editor_id, region)
}

/// The symbols of row `row` of `rows`.
fn row_text(rows: &CellRows, row: usize) -> String {
    rows[row].iter().map(|&(ch, _, _)| ch).collect()
}

#[test]
fn diagnostic_popover_emits_a_popover_frame_inside_stoatty() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_diagnostic_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/diag-popover");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"let x = 1;\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    // A span covering the start, so the cursor at offset zero sits inside it.
    h.seed_diagnostics(
        path,
        vec![lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 5,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::ERROR),
            message: "unexpected token".to_string(),
            ..Default::default()
        }],
    );

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter().any(|c| matches!(c, Command::Popover(_))),
        "a diagnostic under the cursor emits a popover frame, got {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Icon(icon) if icon.offset == [3, 6])),
        "the severity icon carries the popover offset so it sits inside the card, got {cmds:?}"
    );
}

/// The popover a warning under the cursor emits, painted under `theme`.
fn warning_popover(
    theme: Option<stoat::theme::Theme>,
    diagnostic: lsp_types::Diagnostic,
) -> (command::PopoverCommand, Arc<stoat::theme::Theme>) {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    if let Some(theme) = theme {
        h.stoat.theme = Arc::new(theme);
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/diag-popover-header");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"let x = 1;\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    // A span covering the start, so the cursor at offset zero sits inside it.
    let span = lsp_types::Range {
        start: lsp_types::Position {
            line: 0,
            character: 0,
        },
        end: lsp_types::Position {
            line: 0,
            character: 5,
        },
    };
    h.seed_diagnostics(
        path,
        vec![lsp_types::Diagnostic {
            range: span,
            severity: Some(lsp_types::DiagnosticSeverity::WARNING),
            ..diagnostic
        }],
    );

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);
    let popover = drain_apc(&mut rx)
        .into_iter()
        .find_map(|command| match command {
            Command::Popover(popover) => Some(popover),
            _ => None,
        })
        .expect("the warning under the cursor draws a popover");
    (popover, h.stoat.theme.clone())
}

/// The popover reads as the design's overlay. A header row names the
/// diagnostic in the severity color at bold weight and gives its severity at
/// the right in the muted color, over the message in the dim text color, in
/// the `ui.popover` box.
#[test]
fn the_diagnostic_popover_heads_its_message_with_its_name_and_severity() {
    use stoat::{theme::scope as s, theme_colors::style_rgb as rgb};
    use stoatty_protocol::command::PopoverSpan;

    let (popover, theme) = warning_popover(
        None,
        lsp_types::Diagnostic {
            source: Some("clippy".into()),
            code: Some(lsp_types::NumberOrString::String(
                "clippy::clone_on_copy".into(),
            )),
            message: "using `clone` on type `Rect`".into(),
            ..Default::default()
        },
    );

    let fg = |scope| rgb(theme.get(scope).fg).expect("the shipped theme colors it");
    let box_style = theme
        .try_get(s::UI_POPOVER)
        .expect("the shipped theme sets the box");
    assert_eq!(
        (
            popover.content.as_str(),
            &popover.spans[..],
            [popover.fill, popover.border, popover.content_fg],
            [popover.width, popover.height],
        ),
        (
            "  clippy::clone_on_copy  warning\n  using `clone` on type `Rect`",
            &[
                PopoverSpan {
                    line: 0,
                    start: 2,
                    len: 21,
                    fg: fg(s::UI_DIAGNOSTIC_WARNING),
                    bold: true,
                },
                PopoverSpan {
                    line: 0,
                    start: 25,
                    len: 7,
                    fg: fg(s::UI_TEXT_MUTED),
                    bold: false,
                },
            ][..],
            [
                rgb(box_style.bg).expect("a box fill"),
                rgb(box_style.fg).expect("a box border"),
                fg(s::UI_TEXT_DIM),
            ],
            [34, 4],
        ),
    );
}

/// A theme without `ui.popover` keeps the box a shade darker than the editor
/// with a border in the severity color. A line past the popover's width clips
/// there, and a diagnostic with no source or code heads with its severity
/// alone.
#[test]
fn a_theme_without_the_popover_scope_keeps_the_darkened_box() {
    let (popover, _) = warning_popover(
        Some(rgb_diagnostic_theme()),
        lsp_types::Diagnostic {
            message: "a".repeat(70),
            ..Default::default()
        },
    );

    let yellow = [255, 255, 0];
    assert_eq!(
        (
            popover.content,
            popover
                .spans
                .iter()
                .map(|span| (span.start, span.len, span.fg))
                .collect::<Vec<_>>(),
            [popover.fill, popover.border, popover.content_fg],
        ),
        (
            format!("  {:49}warning\n  {}", "", "a".repeat(56)),
            vec![(2, 0, yellow), (51, 7, [96, 96, 96])],
            [[32, 36, 42], yellow, yellow],
        ),
    );
}

#[test]
fn pane_display_mode_renders_a_bold_digit_badge_per_unfocused_pane() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    h.type_keys("space a s");
    assert_eq!(h.stoat.active_workspace().panes.pane_count(), 2);

    h.type_keys("space a e");
    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    let popovers: Vec<_> = cmds
        .iter()
        .filter_map(|c| match c {
            Command::Popover(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(
        popovers.len(),
        1,
        "every pane but the focused one gets a badge, got {cmds:?}"
    );
    assert!(popovers.iter().all(|p| p.bold), "badges shape bold");
    let digits: Vec<&str> = popovers.iter().map(|p| p.content.as_str()).collect();
    assert_eq!(
        digits,
        ["1"],
        "the badge of the pane without the focus carries its digit"
    );

    let hint_box_shown = (buf.area.y..buf.area.y + buf.area.height).any(|y| {
        let row: String = (buf.area.x..buf.area.x + buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect();
        row.contains(" space_pane_display ")
    });
    assert!(
        !hint_box_shown,
        "the chord suppresses the keybinding-hints box, leaving only the badges"
    );

    // Selecting a pane focuses it and returns to normal, so the next frame
    // draws no badges.
    h.type_keys("2");
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);
    assert!(
        !drain_apc(&mut rx)
            .iter()
            .any(|c| matches!(c, Command::Popover(_))),
        "selecting a pane clears the badges"
    );

    // Escape from the chord mode also clears the badges.
    h.type_keys("space a e");
    h.type_keys("escape");
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);
    assert!(
        !drain_apc(&mut rx)
            .iter()
            .any(|c| matches!(c, Command::Popover(_))),
        "escape clears the badges"
    );
}

#[test]
fn diagnostic_popover_dodges_a_cursor_under_the_below_placement() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_diagnostic_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/diag-popover-dodge");
    let path = root.join("a.txt");
    h.fake_fs()
        .insert_file(&path, b"aaaaa\nbbbbb\nccccc\nddddd\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    // A multi-line span keeps the cursor inside the diagnostic after it moves
    // down, and a multi-line message makes the below-anchor popover tall
    // enough to sit over the row beneath the diagnostic's start.
    h.seed_diagnostics(
        path,
        vec![lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 3,
                    character: 0,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::ERROR),
            message: "line one\nline two\nline three".to_string(),
            ..Default::default()
        }],
    );

    // Drop the cursor onto the row the below-anchor popover would occupy.
    action_handlers::dispatch(&mut h.stoat, &stoat_action::MoveDown);

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let (cx, cy) = h
        .stoat
        .primary_cursor_screen_pos()
        .expect("primary cursor on screen");
    let cmds = drain_apc(&mut rx);
    let popover = cmds
        .iter()
        .find_map(|c| match c {
            Command::Popover(p) => Some(p),
            _ => None,
        })
        .expect("a diagnostic popover frame");

    let covers_cursor = cx >= popover.left
        && cx < popover.left + popover.width
        && cy >= popover.top
        && cy < popover.top + popover.height;
    assert!(
        !covers_cursor,
        "popover rect {popover:?} must not cover the cursor cell {:?}",
        (cx, cy)
    );
}

#[test]
fn help_modal_emits_a_panel_inside_stoatty() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    h.stoat.theme = Arc::new(rgb_modal_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.settle();

    let size = h.stoat.size();
    let mut buf = Buffer::empty(size);
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let modal = help_layout(&h).modal;
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Panel(p)
                if p.top == modal.y
                    && p.left == modal.x
                    && p.width == modal.width
                    && p.height == modal.height
        )),
        "the help modal emits a panel at its layout rect, got {cmds:?}"
    );
}

#[test]
fn help_modal_emits_a_panel_under_the_default_theme() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.settle();

    let size = h.stoat.size();
    let mut buf = Buffer::empty(size);
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let modal = help_layout(&h).modal;
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Panel(p)
                if p.top == modal.y
                    && p.left == modal.x
                    && p.width == modal.width
                    && p.height == modal.height
        )),
        "the shipped default theme resolves named colors to RGB, so the \
             help modal takes the rich arm and emits a panel, got {cmds:?}"
    );
}

#[test]
fn help_separator_emits_a_hairline_bar_inside_stoatty() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    h.stoat.theme = Arc::new(rgb_modal_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.settle();

    let size = h.stoat.size();
    let mut buf = Buffer::empty(size);
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let list = help_layout(&h).list;
    let sep_x = (list.x + list.width) as i16 * 16 + 8;
    let sep_y = list.y as i16 * 16;
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Bar(b)
                if b.x == sep_x
                    && b.y == sep_y
                    && b.width == 1
                    && b.height == list.height * 16
        )),
        "the help list/detail separator emits a hairline bar, got {cmds:?}"
    );
}

/// The text runs on the interior rows of the hints box, the one panel drawn
/// above the pools.
///
/// Every type role draws at a full cell under the harness, so the box's rect,
/// not a scale, picks its runs out.
fn hints_box_runs(cmds: &[command::Command]) -> Vec<&command::TextRunCommand> {
    let Some(panel) = cmds.iter().find_map(|cmd| match cmd {
        command::Command::Panel(p) if p.above_pools => Some(p),
        _ => None,
    }) else {
        return Vec::new();
    };
    let rows = (panel.top + 1)..(panel.top + panel.height).saturating_sub(1);
    let cols = panel.left..panel.left + panel.width;
    cmds.iter()
        .filter_map(|cmd| match cmd {
            command::Command::TextRun(t)
                if rows.contains(&((t.row / 16) as u16))
                    && cols.contains(&((t.col / 16) as u16)) =>
            {
                Some(t)
            },
            _ => None,
        })
        .collect()
}

#[test]
fn hints_overlay_emits_scaled_text_runs_inside_stoatty() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_modal_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    // Help shows its hints box on the hints toggle alone.
    h.stoat.key_hints_visible = true;

    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.settle();

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    let scales: Vec<u16> = hints_box_runs(&cmds).iter().map(|t| t.scale).collect();
    let ui = h.stoat.theme.type_scale(stoat::theme::TypeRole::Ui);
    assert!(
        !scales.is_empty(),
        "the hints overlay emits hint-row text runs"
    );
    assert_eq!(
        scales,
        vec![ui; scales.len()],
        "every hint row draws at the theme's Ui scale"
    );
}

/// The hint rows paint over the box's modal surface, so their runs back
/// themselves in it. A run backed in the editor background shows as a band
/// behind its row.
#[test]
fn the_hint_rows_back_their_runs_with_the_modal_fill() {
    let mut h = stoat::test_harness::TestHarness::default();
    let src = r##"theme t {
            ui.background.bg = "#282c34";
            ui.modal.hints = { fg: "#8899aa", bg: "#010203" };
            ui.text.fg = "#c8ccd4";
            ui.key_label.fg = "#d19a66";
        }"##;
    let (config, _) = stoat_config::parse(src);
    h.stoat.theme = Arc::new(
        stoat::theme::Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads"),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.type_keys("space");

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    let backings: Vec<Option<[u8; 3]>> = hints_box_runs(&cmds).iter().map(|t| t.bg).collect();
    assert!(!backings.is_empty(), "the hint rows emit text runs");
    assert_eq!(
        backings,
        vec![Some([1, 2, 3]); backings.len()],
        "every hint run backs itself in the modal fill"
    );
}

/// A theme whose window ground, `#010203`, differs from its editor surface,
/// `#102030`.
fn chrome_ground_theme() -> stoat::theme::Theme {
    let src = r##"theme chromeground {
            ui.background.bg = "#102030";
            ui.surface.chrome.bg = "#010203";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme parses"), "chromeground")
        .expect("theme loads")
}

/// Split panes sit on the window ground. The gap between them shows the chrome
/// surface, and each pane's content clears to the editor surface.
#[test]
fn split_panes_clear_to_the_surface_over_a_chrome_ground() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(chrome_ground_theme());
    h.type_action("SplitRight()");
    h.settle();

    let size = h.stoat.size();
    let mut buf = Buffer::empty(size);
    event_loop::paint_frame(&mut h.stoat, &mut buf);

    let mut panes: Vec<Rect> = h
        .stoat
        .active_workspace()
        .panes
        .split_panes()
        .map(|(_, pane)| pane.area)
        .collect();
    panes.sort_by_key(|area| area.x);
    let [left, right] = panes[..] else {
        panic!("two side by side panes, got {panes:?}");
    };
    let middle = |area: Rect| (area.x + area.width / 2, area.y + area.height / 2);
    let gap = (left.x + left.width, left.y + left.height / 2);

    let base = Color::Rgb(0x10, 0x20, 0x30);
    assert_eq!(
        [gap, middle(left), middle(right)].map(|cell| buf[cell].bg),
        [Color::Rgb(1, 2, 3), base, base],
        "the gap on the chrome ground, then each pane's content on the background",
    );
}

/// An open dock holds an editor, so its interior clears to the editor surface
/// over the chrome ground, as a pane's content does.
#[test]
fn an_open_dock_clears_to_the_surface_over_a_chrome_ground() {
    use stoat::pane::{DockPanel, DockSide, DockVisibility, View};

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(chrome_ground_theme());
    h.stoat.active_workspace_mut().docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Right,
        visibility: DockVisibility::Open { width: 30 },
        default_width: 30,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Rect::default(),
    });
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    let mut buf = Buffer::empty(size);
    event_loop::paint_frame(&mut h.stoat, &mut buf);

    let dock = h
        .stoat
        .active_workspace()
        .docks
        .values()
        .next()
        .expect("the dock")
        .area;
    assert_eq!(
        buf[(dock.x + dock.width / 2, dock.y + dock.height / 2)].bg,
        Color::Rgb(0x10, 0x20, 0x30),
        "the dock's interior on the background",
    );
}

/// Under islands, each split pane declares a backdrop halo over its content in
/// the editor surface's fill, and the gap between the panes draws no divider
/// hairline. A halo reaches 8 px from the window's sides and from a sibling
/// beside it, so a side at the window takes a margin edge and a side at the gap
/// a gap edge. Stacked halos meet the upper pane's status row, so their facing
/// edges stay flush. A theme with no chrome surface keeps the flush layout,
/// with no halo and the gap hairline.
#[test]
fn split_panes_declare_island_halos_in_place_of_the_gap_hairline() {
    use stoatty_protocol::{
        BACKDROP_PANEL_PROTOCOL,
        command::{BorderStyle, Command, Edge, PanelCommand, PanelShadow},
    };

    let paint = |chrome: &str, split: &str| {
        let src = format!(
            r##"theme t {{
                ui.background.bg = "#102030";
                ui.border.focused.fg = "#aabbcc";
                ui.border.inactive.fg = "#556677";
                {chrome}
            }}"##
        );
        let (config, _) = stoat_config::parse(&src);
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.theme = Arc::new(
            stoat::theme::Theme::from_config(&config.expect("theme parses"), "t")
                .expect("theme loads"),
        );
        h.stoat.stoatty_protocol = BACKDROP_PANEL_PROTOCOL;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.type_action(split);
        h.settle();

        let mut buf = Buffer::empty(h.stoat.size());
        event_loop::paint_frame(&mut h.stoat, &mut buf);
        emit_apc_scene(&mut h.stoat);

        let mut contents: Vec<Rect> = h
            .stoat
            .active_workspace()
            .panes
            .split_panes()
            .map(|(_, pane)| pane.area)
            .collect();
        contents.sort_by_key(|area| (area.x, area.y));
        let gap = (contents[0].x + contents[0].width) as i16 * 16 + 8;

        let cmds = drain_apc(&mut rx);
        let mut halos: Vec<PanelCommand> = cmds
            .iter()
            .filter_map(|cmd| match cmd {
                Command::Panel(panel) if panel.backdrop => Some(*panel),
                _ => None,
            })
            .collect();
        halos.sort_by_key(|panel| (panel.left, panel.top));
        let gap_bars: Vec<(i16, u16)> = cmds
            .iter()
            .filter_map(|cmd| match cmd {
                Command::Bar(bar) if bar.x == gap => Some((bar.x, bar.width)),
                _ => None,
            })
            .collect();
        (contents, halos, gap_bars, gap)
    };
    let halo = |area: Rect, edges: [Edge; 4]| PanelCommand {
        top: area.y,
        left: area.x,
        width: area.width,
        height: area.height,
        style: BorderStyle::None_,
        border: [1, 2, 3],
        corner_radius: 6,
        fill: Some([0x10, 0x20, 0x30]),
        shadow: PanelShadow::None_,
        edges,
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: true,
        anchor: None,
    };

    let chrome = r##"ui.surface.chrome.bg = "#010203";"##;
    let (beside, beside_halos, island_bars, _) = paint(chrome, "SplitRight()");
    let (stacked, stacked_halos, _, _) = paint(chrome, "SplitDown()");
    let (_, flush_halos, flush_bars, gap) = paint("", "SplitRight()");
    let (inset, margin, gap8) = (Edge::Inset(0), Edge::Margin(8), Edge::Gap(8));
    assert_eq!(
        (
            beside_halos,
            stacked_halos,
            island_bars,
            flush_halos,
            flush_bars
        ),
        (
            vec![
                halo(beside[0], [inset, gap8, inset, margin]),
                halo(beside[1], [inset, margin, inset, gap8]),
            ],
            vec![
                halo(stacked[0], [inset, margin, inset, margin]),
                halo(stacked[1], [inset, margin, inset, margin]),
            ],
            vec![],
            vec![],
            vec![(gap, 1)],
        ),
        "a halo per pane that reaches into the margins and the gap, and no gap hairline under \
         islands, the hairline alone without",
    );
}

/// Under islands the minimap band is an island of its own, one gap column
/// right of the panes, whether one pane spans the band's rows or two stacked
/// panes share them.
#[test]
fn the_minimap_band_is_an_island_beside_the_panes() {
    let halos = |split_down: bool| {
        let (mut h, mut rx) = islands_harness();
        h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
        h.resize(200, 24);
        if split_down {
            h.type_action("SplitDown()");
            h.settle();
        }
        let mut halos = island_halos(&mut h, &mut rx);
        halos.sort_by_key(|halo| (halo.x, halo.y));
        let spans: Vec<(u16, u16)> = halos
            .into_iter()
            .map(|halo| (halo.x, halo.x + halo.width))
            .collect();
        let band = h
            .stoat
            .surface
            .single_minimap_rect
            .expect("single mode reserves a band");
        (spans, band.x, band.x + band.width)
    };

    let (single, band_x, band_end) = halos(false);
    let (stacked, ..) = halos(true);
    assert_eq!(
        (single, stacked),
        (
            vec![(1, band_x - 1), (band_x, band_end)],
            vec![(1, band_x - 1), (1, band_x - 1), (band_x, band_end)],
        ),
        "the pane islands stop at the gap column, and the band takes an island of its own",
    );
}

/// The rebase screen paints over its pane in place of the pane's view, and the
/// pane keeps its island halo over the content.
#[test]
fn a_rebase_screen_keeps_its_pane_island() {
    let (mut h, mut rx) = islands_harness();
    h.stoat.active_workspace_mut().rebase = Some(stoat::rebase::RebaseState::new(
        PathBuf::from("/islands"),
        "onto".into(),
        vec![],
    ));

    let halos = island_halos(&mut h, &mut rx);
    let (_, pane) = h
        .stoat
        .active_workspace()
        .panes
        .split_panes()
        .next()
        .expect("the pane under the screen");
    assert_eq!(halos, vec![pane.area], "one halo, over the pane's content",);
}

/// A harness at the protocol that turns islands on under the shipped theme,
/// with its APC channel open.
fn islands_harness() -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::BACKDROP_PANEL_PROTOCOL;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    (h, rx)
}

/// The rects of the backdrop panels that one painted frame of `h` declares.
fn island_halos(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) -> Vec<Rect> {
    use stoatty_protocol::command::Command;

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);
    drain_apc(rx)
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Panel(panel) if panel.backdrop => {
                Some(Rect::new(panel.left, panel.top, panel.width, panel.height))
            },
            _ => None,
        })
        .collect()
}

const READ_ONLY_FRAME: [u8; 3] = [0x8a, 0x76, 0x50];
const READ_ONLY_LABEL: [u8; 3] = [0xc9, 0xb3, 0x83];
const READ_ONLY_BASE: [u8; 3] = [0x17, 0x19, 0x1e];

/// The shipped dark theme's ring and label colors over an RGB editor surface.
fn read_only_theme() -> stoat::theme::Theme {
    let src = r##"theme readonly {
            ui.background.bg = "#17191e";
            ui.readonly.label.fg = "#c9b383";
            ui.readonly.frame.fg = "#8a7650";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme parses"), "readonly")
        .expect("theme loads")
}

/// A harness at the backdrop protocol under `theme`, focused on the file
/// `name`, which holds `bytes`. A file that is not `writable` opens read-only.
fn read_only_harness(
    theme: stoat::theme::Theme,
    name: &str,
    bytes: &[u8],
    writable: bool,
) -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(theme);
    h.stoat.stoatty_protocol = stoatty_protocol::BACKDROP_PANEL_PROTOCOL;
    let root = PathBuf::from("/ro");
    let path = root.join(name);
    h.fake_fs().insert_file(&path, bytes);
    h.fake_fs().set_read_only(&path, !writable);
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    // A gzip file reads on the blocking pool, and the read installs here.
    stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);
    h.settle();
    h
}

/// The ring, the label's chip, and the label's run that one painted frame of
/// `h` holds in its scene, in scene order, and the frame's cells.
fn read_only_paint(h: &mut stoat::test_harness::TestHarness) -> (Vec<command::Command>, Buffer) {
    use stoatty_protocol::command::{self, BorderStyle, Command};

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    let marks = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter(|cmd| match cmd {
            Command::Panel(panel) => {
                panel.style == BorderStyle::Dashed || panel.border == READ_ONLY_LABEL
            },
            Command::TextRun(run) => run.color == READ_ONLY_LABEL,
            _ => false,
        })
        .collect();
    (marks, buf)
}

/// The marks of a read-only pane whose text fills `text` and whose ring reads
/// `label`. The ring is one cell narrower than the text, the chip ends one
/// cell inside the ring's right end, and the run starts one cell into the
/// chip.
fn ring_and_label(text: Rect, label: &str, theme: &stoat::theme::Theme) -> Vec<command::Command> {
    use stoat::{render::pane::READ_ONLY_RING_RADIUS, theme::TypeRole};
    use stoatty_protocol::command::{
        BorderStyle, Command, Edge, PanelCommand, PanelShadow, TextRunCommand,
    };

    let ring = Rect {
        width: text.width - 1,
        ..text
    };
    let chip = label.chars().count() as u16 + 2;
    let x = ring.right().saturating_sub(chip + 1);
    vec![
        Command::Panel(PanelCommand {
            top: ring.y,
            left: ring.x,
            width: ring.width,
            height: ring.height,
            style: BorderStyle::Dashed,
            border: READ_ONLY_FRAME,
            corner_radius: READ_ONLY_RING_RADIUS,
            fill: None,
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: true,
            anchor: None,
        }),
        Command::Panel(PanelCommand {
            top: ring.y,
            left: x,
            width: chip,
            height: 1,
            style: BorderStyle::None_,
            border: READ_ONLY_LABEL,
            corner_radius: 0,
            fill: Some(READ_ONLY_BASE),
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        }),
        Command::TextRun(TextRunCommand {
            col: (x as i16 + 1) * 16,
            row: ring.y as i16 * 16,
            scale: theme.type_scale(TypeRole::Small),
            color: READ_ONLY_LABEL,
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: label.to_string(),
        }),
    ]
}

/// A read-only pane rings its text in a dashed hairline and names why on the
/// ring. A gzip file's text has no file to write back to, and a file without
/// write access refuses the write. The first line's text under the chip
/// blanks, since a cell glyph draws above a panel's fill.
#[test]
fn a_read_only_pane_rings_its_text_and_names_why() {
    let line = format!("{}\n", "notes ".repeat(20));
    let gz = stoat::test_harness::gzip(line.as_bytes());
    for (name, bytes, writable, label) in [
        ("a.md.gz", &gz[..], true, "read only \u{b7} gzip"),
        (
            "a.txt",
            line.as_bytes(),
            false,
            "read only \u{b7} no write access",
        ),
    ] {
        let mut h = read_only_harness(read_only_theme(), name, bytes, writable);
        let (marks, buf) = read_only_paint(&mut h);
        let text = app::focused_editor_mut(&mut h.stoat)
            .expect("the focused editor")
            .text_rect
            .expect("the painted text");

        let expected = ring_and_label(text, label, &h.stoat.theme);
        let chip = match &expected[1] {
            command::Command::Panel(chip) => *chip,
            other => panic!("the chip's panel follows the ring, got {other:?}"),
        };
        let under_chip: String = (chip.left..chip.left + chip.width)
            .map(|x| buf[(x, chip.top)].symbol())
            .collect();
        assert_eq!(
            (marks, under_chip),
            (expected, " ".repeat(chip.width.into())),
            "{name}: the marks, then the cells under the chip",
        );
    }
}

/// A revision buffer rings its text and names itself a revision on the ring,
/// as a read-only file names why.
#[test]
fn a_revision_pane_rings_its_text_and_names_it_a_revision() {
    let mut h = read_only_harness(read_only_theme(), "a.txt", b"notes\n", true);
    let path = PathBuf::from("/ro/a.txt");
    stoat::buffer_lifecycle::show_revision(&mut h.stoat, &path, "a1b2c3d4e5", "notes\n");

    let (marks, _) = read_only_paint(&mut h);
    let text = app::focused_editor_mut(&mut h.stoat)
        .expect("the focused editor")
        .text_rect
        .expect("the painted text");
    assert_eq!(
        marks,
        ring_and_label(text, "read only \u{b7} revision", &h.stoat.theme),
    );
}

/// No ring draws under a theme that leaves the read-only scopes unset, nor for
/// a terminal that reads a backdrop panel as one above every pool.
#[test]
fn a_read_only_pane_draws_no_ring_without_its_colors_or_the_backdrop_protocol() {
    let mut unthemed = read_only_harness(chrome_ground_theme(), "a.txt", b"notes\n", false);
    let mut older = read_only_harness(read_only_theme(), "a.txt", b"notes\n", false);
    older.stoat.stoatty_protocol = stoatty_protocol::BACKDROP_PANEL_PROTOCOL - 1;

    assert_eq!(
        [
            read_only_paint(&mut unthemed).0,
            read_only_paint(&mut older).0
        ],
        [vec![], vec![]],
    );
}

/// A buffer whose read-only tag lifts drops its ring on the next frame, though
/// nothing else its pane paints moved.
#[test]
fn a_lifted_read_only_tag_drops_the_ring() {
    let mut h = read_only_harness(read_only_theme(), "a.txt", b"notes\n", false);
    // A pane captures only on a frame whose key held since the frame before,
    // so the second frame captures what the third replays on an equal key.
    read_only_paint(&mut h);
    let ringed = read_only_paint(&mut h).0.len();
    let id = app::focused_editor_mut(&mut h.stoat)
        .expect("the focused editor")
        .buffer_id;
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_read_only(id, None);

    assert_eq!((ringed, read_only_paint(&mut h).0), (3, vec![]));
}

/// A ring too narrow for its label's chip still draws, with no label on it. At
/// 32 columns the chip fits the row but starts left of the ring's left edge.
#[test]
fn a_ring_too_narrow_for_its_label_draws_no_label() {
    let mut h = read_only_harness(read_only_theme(), "a.txt", b"notes\n", false);
    h.resize(32, 10);

    let marks = read_only_paint(&mut h).0;
    let text = app::focused_editor_mut(&mut h.stoat)
        .expect("the focused editor")
        .text_rect
        .expect("the painted text");
    let mut ring = ring_and_label(text, "read only \u{b7} no write access", &h.stoat.theme);
    ring.truncate(1);
    assert_eq!(marks, ring);
}

#[test]
fn the_hints_box_anchors_to_the_bottom_right_corner() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_modal_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.type_keys("space");

    let size = h.stoat.size();
    let mut buf = Buffer::empty(size);
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let panel = drain_apc(&mut rx)
        .into_iter()
        .find_map(|c| match c {
            Command::Panel(p) => Some(p),
            _ => None,
        })
        .expect("the standing hints box emits a panel");
    assert_eq!(
        panel.top + panel.height,
        size.height - 1,
        "the hints box's bottom edge sits just above the reserved status row"
    );
    assert_eq!(
        panel.left + panel.width,
        size.width,
        "the hints box's right edge lands on the window's last column"
    );
}

/// The box is declared after every modal, so it lands over the commit
/// picker's pooled list and preview. Layered with the grid it would be
/// painted over by their composites for the length of every glide, which is
/// what made it blink out mid-scroll.
#[test]
fn the_hints_box_panel_floats_above_pooled_surfaces() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_modal_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.type_keys("space");

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let flags: Vec<bool> = drain_apc(&mut rx)
        .into_iter()
        .filter_map(|c| match c {
            Command::Panel(p) => Some(p.above_pools),
            _ => None,
        })
        .collect();
    assert_eq!(
        flags,
        [true],
        "the standing hints box is the frame's one panel, flagged above pools"
    );
}

#[test]
fn hover_body_emits_scaled_text_runs_inside_stoatty() {
    use lsp_types::{HoverProviderCapability, ServerCapabilities};
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.fake_lsp().set_capabilities(ServerCapabilities {
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        ..Default::default()
    });

    let root = PathBuf::from("/hover-apc");
    let path = root.join("main.rs");
    h.fake_fs().insert_file(&path, b"fn foo() {}\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 0, "fn foo() -> u32");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    let ui = h.stoat.theme.type_scale(stoat::theme::TypeRole::Ui);
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::TextRun(t) if t.scale == ui && t.text == "fn foo() -> u32"
        )),
        "the hover body emits its text runs at the theme's Ui scale, got {cmds:?}"
    );
}

#[test]
fn pane_divider_emits_a_hairline_bar_inside_stoatty() {
    use stoat::pane::DividerOrientation;
    use stoatty_protocol::command::{BarCommand, Command};

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_border_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);

    let size = h.stoat.size();
    let mut buf = Buffer::empty(size);
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let dividers = h.stoat.active_workspace().panes.dividers();
    let d = dividers
        .iter()
        .find(|d| matches!(d.orientation, DividerOrientation::Vertical))
        .expect("the split has a vertical divider");
    let end_y = d.y.saturating_add(d.len).min(size.height);
    let expected = BarCommand {
        x: d.x as i16 * 16 + 8,
        y: d.y as i16 * 16,
        width: 1,
        height: (end_y - d.y) * 16,
        color: if d.touches_focus {
            [0xaa, 0xbb, 0xcc]
        } else {
            [0x55, 0x66, 0x77]
        },
        occludes: false,
        hatch: None,
        radius: 0,
        corners: 0,
    };
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.contains(&Command::Bar(expected)),
        "the split divider emits a hairline bar in the border color, got {cmds:?}"
    );
}

#[test]
fn completion_popup_emits_a_panel_inside_stoatty() {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_modal_theme());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/complete");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.type_keys("i");

    h.stoat.pending_completion = Some(CompletionPopup::showing(vec![CompletionItem {
        label: "println".into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: stoat::completion::unused_replace_range(),
        insert_text: "println".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }]));

    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
    emit_apc_scene(&mut h.stoat);

    let popup_area = stoat::render::completion::completion_popup_layout(&mut h.stoat)
        .expect("completion popup lays out")
        .1
        .popup_area;
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Panel(p)
                if p.top == popup_area.y
                    && p.left == popup_area.x
                    && p.width == popup_area.width
                    && p.height == popup_area.height
        )),
        "the completion popup emits a panel at its layout rect, got {cmds:?}"
    );
}

#[test]
fn editor_pool_pages_fill_asynchronously() {
    use stoatty_protocol::command::{Command, FillCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/async-pool");
    let path = root.join("a.txt");
    let body = (0..150).map(|i| format!("line {i}\n")).collect::<String>();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);

    // The first batch carries the pool geometry and scroll, but no editor fill:
    // plain editor pages are rendered off the run loop, not inline.
    let first = rx.try_recv().expect("region/scroll batch");
    let first_cmds = command::decode_stream(&first);
    assert!(
        first_cmds
            .iter()
            .any(|c| matches!(c, Command::PoolRegion(_))),
        "first batch declares the pool, got {first_cmds:?}"
    );
    assert!(
        !first_cmds.iter().any(|c| matches!(c, Command::Fill(_))),
        "first batch carries no synchronous editor fill, got {first_cmds:?}"
    );

    // The blocking renders run inline under the test scheduler, so their fills
    // arrive as later batches on the same channel. The initial visible page is 0,
    // whose buffered window is pages 0..5.
    let mut filled = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        for cmd in command::decode_stream(&batch) {
            if let Command::Fill(FillCommand { index, .. }) = cmd {
                filled.push(index);
            }
        }
    }
    filled.sort_unstable();
    assert_eq!(
        filled,
        vec![0, 1, 2, 3, 4],
        "the initial window's pages fill asynchronously, got {filled:?}"
    );

    fn drain_fills(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<u64> {
        let mut filled = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            for cmd in command::decode_stream(&batch) {
                if let Command::Fill(FillCommand { index, .. }) = cmd {
                    filled.push(index);
                }
            }
        }
        filled.sort_unstable();
        filled
    }

    // A resize moves the pane's rectangle, and its next event would drop
    // whatever page this one rendered, so the pool holds the page back.
    let size = h.stoat.size();
    h.resize(size.width, size.height - 2);
    emit_smooth_scroll(&mut h.stoat);
    assert_eq!(
        drain_fills(&mut rx),
        Vec::<u64>::new(),
        "the resize frame renders no page"
    );

    // The settle frame finds the rectangle where the resize left it, and a
    // resting pool fills the visible page alone.
    h.advance_clock(debounce::POOL_SETTLE_DEBOUNCE);
    emit_smooth_scroll(&mut h.stoat);
    assert_eq!(
        drain_fills(&mut rx),
        vec![0],
        "the settle frame fills the page the resize held back"
    );
}

#[test]
fn detached_editor_ships_a_window_bound_pool() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;

    let root = PathBuf::from("/detach-emit");
    let path = root.join("a.txt");
    let body = (0..150).map(|i| format!("line {i}\n")).collect::<String>();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    h.type_action("SplitRight()");
    h.settle();
    h.type_action("DetachPane()");
    while rx.try_recv().is_ok() {}

    emit_smooth_scroll(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::PoolRegion(r) if r.window != 0)),
        "the detached editor declares a window-bound pool, got {cmds:?}"
    );
}

#[test]
fn detached_focus_ships_a_pool_cursor_that_goes_quiet_when_idle() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;

    let root = PathBuf::from("/detach-cursor");
    let path = root.join("a.txt");
    let body = (0..30).map(|i| format!("line {i}\n")).collect::<String>();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    h.type_action("SplitRight()");
    h.settle();
    h.type_action("DetachPane()");
    while rx.try_recv().is_ok() {}

    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_apc(&mut rx)
            .iter()
            .any(|c| matches!(c, Command::PoolCursor(_))),
        "the detached focus ships a pool cursor"
    );

    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !drain_apc(&mut rx)
            .iter()
            .any(|c| matches!(c, Command::PoolCursor(_))),
        "an unchanged frame ships no pool cursor"
    );
}

/// Acting on an unchanged version now skips `emit_into` outright, and with
/// it the region declaration that used to go out regardless. So the region
/// has to be part of what the version is computed from.
///
/// Only the row count changes here. The segments are laid out against the
/// row's width, so they come back identical and the region is the only thing
/// that moved.
#[test]
fn a_moved_status_row_redeclares_its_region_though_its_segments_match() {
    use stoatty_protocol::command::Command;

    let status_base = stoat::pool_state::non_pane_pool::WINDOW_STATUS;
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;

    let root = PathBuf::from("/status-move");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"hello\nworld\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    h.type_action("SplitRight()");
    h.settle();
    h.type_action("DetachPane()");

    let panes = &h.stoat.active_workspace().panes;
    let window = match &panes.pane(panes.focus()).placement {
        Placement::Window(window) => *window,
        other => panic!("the pane detaches into a window, got {other:?}"),
    };
    event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Resized {
            window,
            cols: 80,
            rows: 24,
            cell: (9, 18),
            scale: 1000,
        },
    );
    emit_smooth_scroll(&mut h.stoat);
    while rx.try_recv().is_ok() {}

    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !drain_apc(&mut rx)
            .iter()
            .any(|c| matches!(c, Command::PoolRegion(r) if r.pool >= status_base)),
        "an unchanged status row re-declares nothing"
    );

    event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Resized {
            window,
            cols: 80,
            rows: 18,
            cell: (9, 18),
            scale: 1000,
        },
    );
    emit_smooth_scroll(&mut h.stoat);
    let moved = drain_apc(&mut rx);
    assert!(
        moved
            .iter()
            .any(|c| matches!(c, Command::PoolRegion(r) if r.pool >= status_base)),
        "a shorter window moves the status row up, got {moved:?}"
    );
}

#[test]
fn detached_pane_ships_a_window_status_row_that_goes_quiet_when_idle() {
    use stoatty_protocol::command::Command;

    let status_base = stoat::pool_state::non_pane_pool::WINDOW_STATUS;
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;

    let root = PathBuf::from("/detach-status");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"hello\nworld\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    h.type_action("SplitRight()");
    h.settle();
    h.type_action("DetachPane()");
    while rx.try_recv().is_ok() {}

    emit_smooth_scroll(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::PoolRegion(r) if r.pool >= status_base && r.window != 0)),
        "the detached pane declares a window-bound status pool, got {cmds:?}"
    );

    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !drain_apc(&mut rx)
            .iter()
            .any(|c| matches!(c, Command::PoolRegion(r) if r.pool >= status_base)),
        "an unchanged status bar re-declares nothing"
    );
}

/// A detached plain editor's status row names its file and runs whole, with no
/// diff sides in it.
#[test]
fn detached_pane_status_row_names_its_file_and_no_sides() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;

    let root = PathBuf::from("/detach-row");
    let path = root.join("named.txt");
    h.fake_fs().insert_file(&path, b"hello\nworld\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    h.type_action("SplitRight()");
    h.settle();
    h.type_action("DetachPane()");
    while rx.try_recv().is_ok() {}

    emit_smooth_scroll(&mut h.stoat);
    let mut raw = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        raw.extend(batch);
    }
    let text = String::from_utf8_lossy(&raw);
    assert_eq!(
        (text.contains("named.txt"), text.contains("working tree")),
        (true, false),
        "the row names the file and no diff sides",
    );
}

/// A detached Run pane's status row counts its Cmds in Jobs after its Cmds,
/// as the row of a Run pane in the main window counts them.
#[test]
fn a_detached_run_pane_s_row_counts_its_cmds_in_jobs() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    h.type_action("SplitRight()");
    h.push_job("sleep 30");
    h.type_action("DetachPane()");
    while rx.try_recv().is_ok() {}

    emit_smooth_scroll(&mut h.stoat);
    let mut raw = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        raw.extend(batch);
    }
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.contains(" 1 Cmd \u{b7} 1 in Jobs "),
        "the row counts the Cmd in Jobs",
    );
}

/// A detached pane's status row paints a message in the color of its kind.
#[test]
fn a_window_status_row_paints_a_message_in_the_color_of_its_kind() {
    let (config, _) = stoat_config::parse(app::DEFAULT_KEYMAP);
    let theme = Arc::new(
        stoat::theme::Theme::from_config(&config.expect("the config parses"), "ermine_night")
            .expect("the theme loads"),
    );
    let ink = |kind: MessageKind| {
        let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.stoat.window_ipc_connected = true;
        h.stoat.theme = theme.clone();
        let path = PathBuf::from("/detach-message/a.txt");
        h.fake_fs().insert_file(&path, b"hello\n");
        action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
        h.settle();
        h.type_action("SplitRight()");
        h.settle();
        action_handlers::dispatch(&mut h.stoat, &DetachPane);

        let (window, pool) = focused_window_status_pool(&h);
        event_loop::deliver_window_event(
            &mut h.stoat,
            WindowIpcEvent::Resized {
                window,
                cols: 120,
                rows: 10,
                cell: (9, 18),
                scale: 1000,
            },
        );
        h.stoat.notify(kind, "zq");
        let row = page_cells(fill_payload(&emit_raw(&mut h, &mut rx), pool, 0), 120, 1).remove(0);
        row.windows(2)
            .find(|pair| (pair[0].0, pair[1].0) == ('z', 'q'))
            .and_then(|pair| pair[0].1)
    };

    let rgb = |[r, g, b]: [u8; 3]| Some(Color::Rgb(r, g, b));
    assert_eq!(
        [
            ink(MessageKind::Alert),
            ink(MessageKind::Info),
            ink(MessageKind::Success)
        ],
        [
            rgb([0xf2, 0x77, 0x7f]),
            rgb([0xa3, 0xa9, 0xb5]),
            rgb([0x8f, 0xd1, 0x8a])
        ],
        "ermine_night's ui.message.error, ui.message.info, and ui.message.success",
    );
}

/// The window that the focused pane detached into, and the pool of that
/// window's status row.
fn focused_window_status_pool(h: &stoat::test_harness::TestHarness) -> (u32, u32) {
    let panes = &h.stoat.active_workspace().panes;
    let pane = panes.pane(panes.focus());
    let window = match &pane.placement {
        Placement::Window(window) => *window,
        other => panic!("the pane detaches into a window, got {other:?}"),
    };
    (
        window,
        stoat::pool_state::non_pane_pool::WINDOW_STATUS + pane.index,
    )
}

/// A detached diff view's status row splits at the diff's divider into the
/// diff's metrics and the pane's own row, as a split row in the main window
/// does, and so does a detached changes view's row. Both halves and the
/// divider's cell sit on the window ground, and the mode chip leads the
/// target half.
#[test]
fn a_detached_diff_view_s_row_splits_at_the_divider() {
    let split = detached_diff_row(|h| {
        app::focused_editor_mut(&mut h.stoat)
            .expect("focused editor")
            .set_diff_view(true);
    });
    let changes = detached_diff_row(|h| {
        action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChanges);
        h.settle_diff_jobs();
    });

    let rgb = |hex: u32| Some(Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8));
    let halves = vec![(rgb(0x0c0e11), 60), (rgb(0x7fb0ff), 5), (rgb(0x0c0e11), 55)];
    let row = |metrics: &str| {
        (
            halves.clone(),
            [metrics.to_string(), "NOR repo a.rs 1:1".into()],
        )
    };
    assert_eq!(
        [split, changes],
        [
            row("vs HEAD \u{b7} structural diff \u{b7} hunk - / 1 +1 \u{2212}1"),
            row("vs HEAD \u{b7} 1 file \u{b7} hunk - / 1 +1 \u{2212}1"),
        ],
    );
}

/// The status row of a detached 120-column window whose pane `show` turns to a
/// diff of `/repo/a.rs`, as the runs of its background and the words of each
/// half.
///
/// The halves lie either side of column 59, the divider of a 120-column diff
/// body.
fn detached_diff_row(
    show: impl FnOnce(&mut stoat::test_harness::TestHarness),
) -> (Vec<(Option<Color>, usize)>, [String; 2]) {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;
    h.stage_review_scenario("/repo", &[("a.rs", "a\nb\nc\nold\n", "a\nb\nc\nnew\n")]);
    h.stoat.set_diff_warm_auto(true);
    h.open_file(&PathBuf::from("/repo/a.rs"));
    h.settle_diff_jobs();
    h.type_action("SplitRight()");
    h.settle();
    show(&mut h);
    action_handlers::dispatch(&mut h.stoat, &DetachPane);

    let (window, pool) = focused_window_status_pool(&h);
    event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Resized {
            window,
            cols: 120,
            rows: 10,
            cell: (9, 18),
            scale: 1000,
        },
    );
    let bytes = emit_raw(&mut h, &mut rx);
    let row = page_cells(fill_payload(&bytes, pool, 0), 120, 1).remove(0);

    let mut runs: Vec<(Option<Color>, usize)> = Vec::new();
    for &(_, _, bg) in &row {
        match runs.last_mut() {
            Some((color, count)) if *color == bg => *count += 1,
            _ => runs.push((bg, 1)),
        }
    }
    let words = |cells: &[(char, Option<Color>, Option<Color>)]| {
        let text: String = cells.iter().map(|cell| cell.0).collect();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    (runs, [words(&row[..59]), words(&row[60..])])
}

/// A detached run pane that holds focus reads the run chip, counts its Cmds,
/// and names its directory whole, as a run pane's row in the main window does. The prompt
/// shortens the same directory to `/d/r/dir`.
#[test]
fn a_focused_detached_run_pane_s_row_reads_run_and_its_directory() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;
    h.type_action("SplitRight()");
    h.settle();
    h.open_run();
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/detach/run/dir");
    action_handlers::dispatch(&mut h.stoat, &DetachPane);
    while rx.try_recv().is_ok() {}

    emit_smooth_scroll(&mut h.stoat);
    let mut raw = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        raw.extend(batch);
    }
    let text = String::from_utf8_lossy(&raw);
    assert_eq!(
        (
            text.contains(" RUN "),
            text.contains(" 0 Cmds "),
            text.contains("/detach/run/dir")
        ),
        (true, true, true),
        "the row leads with the run chip, counts its Cmds, and names the directory whole",
    );
}

#[test]
fn detached_terminal_ships_a_content_pool_that_repaints_then_goes_quiet() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;
    h.resize(80, 24);
    h.type_action("SplitRight()");
    h.settle();

    // Point the focused split pane at a terminal. Its keys go to the child,
    // so the detach is dispatched rather than typed.
    let (term, _) = fake_term_session(24, 80);
    let (focused, term_id, index) = {
        let ws = h.stoat.active_workspace_mut();
        let focused = ws.panes.focus();
        let term_id = ws.terms.insert(term);
        ws.panes.pane_mut(focused).view = View::Terminal(term_id);
        (focused, term_id, ws.panes.pane(focused).index)
    };

    action_handlers::dispatch(&mut h.stoat, &DetachPane);
    assert!(
        matches!(
            h.stoat.active_workspace().panes.pane(focused).placement,
            Placement::Window(_)
        ),
        "a terminal pane detaches into its own window"
    );
    while rx.try_recv().is_ok() {}

    emit_smooth_scroll(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::PoolRegion(r) if r.pool == index && r.window != 0)),
        "the detached terminal declares a window-bound content pool, got {cmds:?}"
    );

    emit_smooth_scroll(&mut h.stoat);
    let idle = drain_apc(&mut rx);
    assert!(
        !idle
            .iter()
            .any(|c| matches!(c, Command::PoolRegion(r) if r.pool == index)),
        "an idle terminal re-declares no content pool, got {idle:?}"
    );

    h.stoat
        .active_workspace_mut()
        .terms
        .get_mut(term_id)
        .expect("terminal session")
        .term
        .feed(b"detached output");
    emit_smooth_scroll(&mut h.stoat);
    let after = drain_apc(&mut rx);
    assert!(
        after
            .iter()
            .any(|c| matches!(c, Command::Fill(f) if f.pool == index)),
        "terminal output repaints the content pool, got {after:?}"
    );
}

/// Under a terminal that paints row patches, an echo in a detached terminal
/// sends the echoed row as one patch and no whole page.
#[test]
fn a_detached_terminal_echo_ships_one_row_patch() {
    let (mut h, mut rx, term_id, index) = detached_terminal_sent(b"");
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"x");
    let bytes = emit_raw(&mut h, &mut rx);

    assert_eq!(
        (pool_fills(&bytes, index), pool_patches(&bytes, index)),
        (vec![], vec![(0, 1)]),
        "the echo ships its row alone",
    );
}

/// A title change moves a detached terminal's version but none of its cells,
/// so it sends nothing.
#[test]
fn a_detached_terminal_title_change_sends_nothing() {
    let (mut h, mut rx, term_id, index) = detached_terminal_sent(b"hello");
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"\x1b]0;a title\x07");
    let bytes = emit_raw(&mut h, &mut rx);

    assert_eq!(
        (pool_commands(&bytes, index), pool_patches(&bytes, index)),
        (vec![], vec![]),
        "the title sends nothing for the content pool",
    );
}

/// A detached pane that shows another terminal sends that terminal's page
/// whole, since stoatty holds a page of another view.
#[test]
fn a_detached_pane_view_change_ships_a_whole_page() {
    let (mut h, mut rx, _, index) = detached_terminal_sent(b"hello");
    {
        let (term, _) = fake_term_session(24, 80);
        let ws = h.stoat.active_workspace_mut();
        let other = ws.terms.insert(term);
        ws.terms[other].term.feed(b"other");
        let (pane, _) = ws.panes.windowed_panes()[0];
        ws.panes.pane_mut(pane).view = View::Terminal(other);
    }
    let bytes = emit_raw(&mut h, &mut rx);

    assert_eq!(
        (pool_fills(&bytes, index), pool_patches(&bytes, index)),
        (vec![0], vec![]),
        "the other terminal's page goes out whole",
    );
}

/// A stoat at protocol 10 whose split pane holds a fresh terminal fed `output`.
/// The pane is detached into its own window, and its first content page is
/// sent. The terminal's id and the pane's pool id come with it.
fn detached_terminal_sent(
    output: &[u8],
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    TermId,
    u32,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;
    h.stoat.stoatty_protocol = 10;
    h.resize(80, 24);
    h.type_action("SplitRight()");
    h.settle();

    let (term, _) = fake_term_session(24, 80);
    let (term_id, index) = {
        let ws = h.stoat.active_workspace_mut();
        let focused = ws.panes.focus();
        let term_id = ws.terms.insert(term);
        ws.panes.pane_mut(focused).view = View::Terminal(term_id);
        (term_id, ws.panes.pane(focused).index)
    };
    action_handlers::dispatch(&mut h.stoat, &DetachPane);
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(output);
    emit_raw(&mut h, &mut rx);
    (h, rx, term_id, index)
}

/// A fresh terminal in the focused split pane, fit to that pane by a render and
/// then fed `output`, and the pane's index, which is its pool id.
fn terminal_in_focused_pane(
    h: &mut stoat::test_harness::TestHarness,
    output: &[u8],
) -> (TermId, u32) {
    let (term, _) = fake_term_session(24, 80);
    let (term_id, index) = {
        let ws = h.stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        let term_id = ws.terms.insert(term);
        ws.panes.pane_mut(pane).view = View::Terminal(term_id);
        (term_id, ws.panes.pane(pane).index)
    };
    let _ = h.stoat.render();
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(output);
    (term_id, index)
}

/// Everything one [`emit_smooth_scroll`] sends, raw, with what came before it
/// thrown away.
fn emit_raw(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) -> Vec<u8> {
    while rx.try_recv().is_ok() {}
    emit_smooth_scroll(&mut h.stoat);
    let mut bytes = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        bytes.extend(batch);
    }
    bytes
}

/// The batches one [`emit_smooth_scroll`] sends, apart and in order, with what
/// came before them thrown away.
fn emit_batches(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) -> Vec<Vec<u8>> {
    while rx.try_recv().is_ok() {}
    emit_smooth_scroll(&mut h.stoat);
    let mut batches = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        batches.push(batch);
    }
    batches
}

/// The commands in `bytes` that declare or fill pool `pool`.
fn pool_commands(bytes: &[u8], pool: u32) -> Vec<command::Command> {
    use stoatty_protocol::command::Command;

    command::decode_stream(bytes)
        .into_iter()
        .filter(|command| match command {
            Command::PoolRegion(region) => region.pool == pool,
            Command::Fill(fill) => fill.pool == pool,
            _ => false,
        })
        .collect()
}

/// The pages filled for pool `pool` in `bytes`, in wire order.
fn pool_fills(bytes: &[u8], pool: u32) -> Vec<u64> {
    use stoatty_protocol::command::Command;

    pool_commands(bytes, pool)
        .into_iter()
        .filter_map(|command| match command {
            Command::Fill(fill) => Some(fill.index),
            _ => None,
        })
        .collect()
}

/// The drops and declarations of pool `pool` in `bytes`, in wire order.
fn pool_lifecycle(bytes: &[u8], pool: u32) -> Vec<&'static str> {
    use stoatty_protocol::command::Command;

    command::decode_stream(bytes)
        .into_iter()
        .filter_map(|command| match command {
            Command::PoolDrop(drop) if drop.pool == pool => Some("drop"),
            Command::PoolRegion(region) if region.pool == pool => Some("declare"),
            _ => None,
        })
        .collect()
}

/// The row patches of pool `pool` in `bytes`, as `(first_row, rows)` in wire
/// order.
fn pool_patches(bytes: &[u8], pool: u32) -> Vec<(u16, u16)> {
    use stoatty_protocol::command::Command;

    command::decode_stream(bytes)
        .into_iter()
        .filter_map(|command| match command {
            Command::FillRows(patch) if patch.pool == pool => Some((patch.first_row, patch.rows)),
            _ => None,
        })
        .collect()
}

/// A terminal pane pools as a terminal kind over its content area under a
/// terminal at protocol 9, and pools nothing under an older one, which draws
/// the pane on the live grid.
#[test]
fn a_terminal_pane_pools_as_a_terminal_kind_under_protocol_nine() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let (_, index) = terminal_in_focused_pane(&mut h, b"");
    let content = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };

    h.stoat.stoatty_protocol = 8;
    let older = pool_commands(&emit_raw(&mut h, &mut rx), index);
    h.stoat.stoatty_protocol = 9;
    let current = pool_commands(&emit_raw(&mut h, &mut rx), index);

    assert_eq!(
        (older, current),
        (
            vec![],
            vec![Command::PoolRegion(PoolRegionCommand {
                pool: index,
                top: content.y,
                left: content.x,
                width: content.width,
                height: content.height,
                window: 0,
                kind: PoolKind::Terminal,
                dim: 0,
                resident: true,
                inset: [0, 0],
            })]
        ),
        "only a terminal that composites terminal pools gets one, with no page yet",
    );
}

/// A terminal pool sends no page until its grid is reported, then fills page 0
/// with the emulator drawn at that grid, and sends nothing while nothing moves.
#[test]
fn a_terminal_pool_fills_its_page_once_its_grid_is_reported() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 9;
    let (term_id, index) = terminal_in_focused_pane(&mut h, b"hello");
    let fills = |bytes: &[u8]| {
        pool_commands(bytes, index)
            .into_iter()
            .filter(|command| matches!(command, Command::Fill(fill) if fill.index == 0))
            .count()
    };

    let waiting = emit_raw(&mut h, &mut rx);
    h.stoat
        .active_workspace_mut()
        .term_pool_grids
        .insert(term_id, (6, 30));
    let _ = h.stoat.render();
    let sized = emit_raw(&mut h, &mut rx);
    let idle = emit_raw(&mut h, &mut rx);

    let page = {
        let area = Rect::new(0, 0, 30, 6);
        let mut page = stoat::smooth_scroll::page_buffer(area, &h.stoat.theme);
        let term = &h.stoat.active_workspace().terms[term_id];
        stoat::render::term_pane::render_term_pane(term, &h.stoat.theme, area, true, &mut page);
        stoat::render::serialize_buffer(&page)
    };
    assert_eq!(
        (
            fills(&waiting),
            fills(&sized),
            sized.windows(page.len()).any(|window| window == page),
            pool_commands(&idle, index)
        ),
        (0, 1, true, vec![]),
        "the page waits for the grid, fills once at it, and then holds",
    );
}

/// A terminal page rides a batch of its own behind the frame's shared batch,
/// so a later page of the pool that supersedes it on a backed-up link drops
/// nothing else. The shared batch declares the pool and carries no fill.
#[test]
fn a_terminal_page_rides_its_own_batch() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 9;
    let (term_id, index) = terminal_in_focused_pane(&mut h, b"hello");
    h.stoat
        .active_workspace_mut()
        .term_pool_grids
        .insert(term_id, (6, 30));
    let _ = h.stoat.render();

    while rx.try_recv().is_ok() {}
    emit_smooth_scroll(&mut h.stoat);
    let mut batches = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        batches.push(batch);
    }

    let page = {
        let area = Rect::new(0, 0, 30, 6);
        let mut page = stoat::smooth_scroll::page_buffer(area, &h.stoat.theme);
        let term = &h.stoat.active_workspace().terms[term_id];
        stoat::render::term_pane::render_term_pane(term, &h.stoat.theme, area, true, &mut page);
        stoat::render::serialize_buffer(&page)
    };
    let mut page_batch = Vec::new();
    command::encode_fill_scope(&mut page_batch, index, 0, |out| {
        out.extend_from_slice(&page)
    });
    let shared = batches.first().map(|batch| {
        let commands = command::decode_stream(batch);
        (
            commands
                .iter()
                .any(|c| matches!(c, Command::PoolRegion(r) if r.pool == index)),
            commands.iter().any(|c| matches!(c, Command::Fill(_))),
        )
    });
    assert_eq!(
        (batches.len(), shared, batches.last() == Some(&page_batch)),
        (2, Some((true, false)), true),
        "the shared batch declares the pool with no fill, and the page rides alone after it",
    );
}

/// A feed that changes nothing the page shows, such as a title, sends no page
/// though it moves the terminal's generation. Output that paints sends one.
#[test]
fn a_feed_that_paints_nothing_sends_nothing() {
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"hello");
    let mut feed = |h: &mut stoat::test_harness::TestHarness, bytes: &[u8]| {
        h.stoat.active_workspace_mut().terms[term_id]
            .term
            .feed(bytes);
        pool_fills(&emit_raw(h, &mut rx), index)
    };

    let titled = feed(&mut h, b"\x1b]0;a title\x07");
    let painted = feed(&mut h, b" world");

    assert_eq!(
        (titled, painted),
        (vec![], vec![0]),
        "a title sends no page, and output that paints sends one",
    );
}

/// A grid that changes sends a whole page at the new grid.
#[test]
fn a_new_grid_sends_a_whole_page() {
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"hello");
    h.stoat
        .active_workspace_mut()
        .term_pool_grids
        .insert(term_id, (5, 30));
    let _ = h.stoat.render();

    assert_eq!(
        pool_fills(&emit_raw(&mut h, &mut rx), index),
        vec![0],
        "the new grid sends its page",
    );
}

/// A pane that passes to another terminal sends that terminal's whole page,
/// though it draws the same cells as the page stoatty holds.
#[test]
fn a_pane_that_shows_another_terminal_sends_a_whole_page() {
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"");
    {
        let (term, _) = fake_term_session(24, 80);
        let ws = h.stoat.active_workspace_mut();
        let other = ws.terms.insert(term);
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(other);
        let grid = ws.term_pool_grids[&term_id];
        ws.term_pool_grids.insert(other, grid);
    }
    let _ = h.stoat.render();

    assert_eq!(
        pool_fills(&emit_raw(&mut h, &mut rx), index),
        vec![0],
        "the other terminal sends its page",
    );
}

/// A pane that moves declares its pool again and sends its page, though the
/// page draws the same cells, since the rectangle stoatty holds the pool at
/// moved with it.
#[test]
fn a_moved_pane_declares_its_pool_again() {
    let (mut h, mut rx, _, index) = pooled_terminal_sent(b"hello");
    let size = h.stoat.size();
    h.resize(size.width, size.height - 2);
    let _ = h.stoat.render();

    let bytes = emit_raw(&mut h, &mut rx);
    assert_eq!(
        (pool_lifecycle(&bytes, index), pool_fills(&bytes, index)),
        (vec!["declare"], vec![0]),
        "the moved pane declares its pool and sends its page",
    );
}

/// A click on a focused terminal pane leaves a zero-width selection, which
/// paints no cell, so it sends nothing. A drag that extends it sends the page.
#[test]
fn a_click_on_a_focused_terminal_pane_sends_nothing() {
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"hello");
    let mut select = |h: &mut stoat::test_harness::TestHarness, head: (usize, usize)| {
        let term = &mut h.stoat.active_workspace_mut().terms[term_id].term;
        term.start_selection(0, 0);
        term.extend_selection(head.0, head.1);
        pool_commands(&emit_raw(h, &mut rx), index)
    };

    let clicked = select(&mut h, (0, 0));
    let dragged = select(&mut h, (0, 3));

    assert_eq!(
        (
            clicked.len(),
            dragged
                .iter()
                .filter(|c| matches!(c, command::Command::Fill(_)))
                .count()
        ),
        (0, 1),
        "the click sends nothing, and the drag sends the page",
    );
}

/// Under a terminal that paints row patches, an echo sends the echoed row as
/// one patch in a batch of its own, and no whole page.
#[test]
fn an_echo_ships_one_row_patch() {
    use stoatty_protocol::command::{Command, FillRowsCommand};

    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"hello");
    h.stoat.stoatty_protocol = 10;
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"x");
    let batches = emit_batches(&mut h, &mut rx);

    let patch = FillRowsCommand {
        pool: index,
        index: 0,
        first_row: 0,
        rows: 1,
        grid_rows: 6,
        grid_cols: 30,
    };
    let opens = batches
        .iter()
        .map(|batch| command::decode_stream(batch).into_iter().next())
        .collect::<Vec<_>>();
    assert_eq!(
        (
            opens,
            batches
                .first()
                .is_some_and(|batch| batch.windows(6).any(|window| window == b"hellox"))
        ),
        (vec![Some(Command::FillRows(patch))], true),
        "the echo ships its row alone, as one patch",
    );
}

/// Under a terminal that predates row patches, the same echo sends the page
/// whole.
#[test]
fn a_protocol_9_terminal_gets_whole_pages() {
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"hello");
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"x");
    let bytes = emit_raw(&mut h, &mut rx);

    assert_eq!(
        (pool_fills(&bytes, index), pool_patches(&bytes, index)),
        (vec![0], vec![]),
        "the echo refills the whole page",
    );
}

/// A pane whose region moves sends a whole page, even under a terminal that
/// paints row patches, since stoatty holds no page at the new rectangle.
#[test]
fn a_region_change_ships_a_whole_page() {
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"hello");
    h.stoat.stoatty_protocol = 10;
    let size = h.stoat.size();
    h.resize(size.width, size.height - 2);
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"x");
    let _ = h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);

    assert_eq!(
        (
            pool_lifecycle(&bytes, index),
            pool_fills(&bytes, index),
            pool_patches(&bytes, index)
        ),
        (vec!["declare"], vec![0], vec![]),
        "the moved region declares its pool and takes a whole page",
    );
}

/// Rows that change apart ship as separate patches, one for each run of
/// adjacent changed rows. The next change is measured against the patched
/// page, so it ships only the rows it changed.
#[test]
fn separate_changed_rows_ship_separate_patches() {
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"a\r\nb\r\nc");
    h.stoat.stoatty_protocol = 10;
    let mut feed = |h: &mut stoat::test_harness::TestHarness, bytes: &[u8]| {
        h.stoat.active_workspace_mut().terms[term_id]
            .term
            .feed(bytes);
        let bytes = emit_raw(h, &mut rx);
        (pool_fills(&bytes, index), pool_patches(&bytes, index))
    };

    let apart = feed(&mut h, b"\x1b[1;1HA\x1b[3;1HC");
    let between = feed(&mut h, b"\x1b[2;1HB\x1b[3;2H");

    assert_eq!(
        [apart, between],
        [(vec![], vec![(0, 1), (2, 1)]), (vec![], vec![(1, 1)])],
        "rows 0 and 2 ship as two patches, then row 1 alone",
    );
}

/// The `(rows, cols)` grid page of `term_id`'s pooled pane as a fresh render
/// draws it.
fn fresh_terminal_page(
    h: &stoat::test_harness::TestHarness,
    term_id: TermId,
    (rows, cols): (u16, u16),
) -> Buffer {
    let inactive_dim = h.stoat.settings.ui_inactive_dim.unwrap_or(0.25) as f32;
    let pane = terminal_pool_panes(&h.stoat, inactive_dim, 0.0, None)
        .into_iter()
        .find(|pane| pane.term_id == term_id)
        .expect("the terminal pane pools");
    let mut page = Buffer::empty(Rect::default());
    let term = &h.stoat.active_workspace().terms[term_id];
    render_terminal_page(term, &h.stoat.theme, rows, cols, &pane, &mut page);
    page
}

/// An echo renders and compares only the rows the screen damaged since the
/// held page. A held row outside the damage is poisoned and ships no patch,
/// so no whole compare ran, and every other row matches a fresh render.
#[test]
fn an_echo_compares_only_the_damaged_rows() {
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(b"one\r\ntwo");
    h.stoat.stoatty_protocol = 10;
    {
        let held = &mut h
            .stoat
            .surface
            .ledger
            .terminal_pages
            .get_mut(&index)
            .expect("a held page")
            .page;
        let mut poison = held[(0, 4)].clone();
        poison.set_symbol("#");
        held[(0, 4)] = poison;
    }
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"x");
    let bytes = emit_raw(&mut h, &mut rx);

    let fresh = fresh_terminal_page(&h, term_id, (6, 30));
    let held = &h.stoat.surface.ledger.terminal_pages[&index].page;
    let differing: Vec<(u16, u16)> = (0..6)
        .flat_map(|y| (0..30).map(move |x| (x, y)))
        .filter(|&cell| held[cell] != fresh[cell])
        .collect();
    assert_eq!(
        (pool_patches(&bytes, index), differing),
        (vec![(1, 1)], vec![(0, 4)]),
        "the echo's row ships alone, and only the poisoned cell differs from a fresh page",
    );
}

/// A scroll of the terminal's view moves every row, and a selection changes
/// rows that no screen damage names, so each compares the whole page and
/// ships the rows that changed.
#[test]
fn a_view_scroll_or_a_selection_compares_the_whole_page() {
    let output: String = (0..12).map(|line| format!("{line}\r\n")).collect();
    let (mut h, mut rx, term_id, index) = pooled_terminal_sent(output.as_bytes());
    h.stoat.stoatty_protocol = 10;
    let mut patches = |h: &mut stoat::test_harness::TestHarness| {
        let bytes = emit_raw(h, &mut rx);
        pool_patches(&bytes, index)
    };

    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .scroll_lines(1);
    let scrolled = patches(&mut h);
    {
        let term = &mut h.stoat.active_workspace_mut().terms[term_id].term;
        term.start_selection(0, 0);
        term.extend_selection(0, 1);
    }
    let selected = patches(&mut h);

    assert_eq!(
        (scrolled, selected),
        (vec![(0, 6)], vec![(0, 1)]),
        "the scroll ships every row, and the selection its own row",
    );
}

/// A stoat at protocol 9 whose focused pane pools a fresh terminal fed
/// `output`, with the pane's grid reported and its first page sent, the
/// terminal's id, and the pane's pool id.
fn pooled_terminal_sent(
    output: &[u8],
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    TermId,
    u32,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 9;
    let (term_id, index) = terminal_in_focused_pane(&mut h, output);
    h.stoat
        .active_workspace_mut()
        .term_pool_grids
        .insert(term_id, (6, 30));
    let _ = h.stoat.render();
    emit_raw(&mut h, &mut rx);
    (h, rx, term_id, index)
}

/// A terminal page draws its pane as the live grid draws it, the cursor cell
/// included, when the reported grid is the pane's own cells. An unfocused
/// pane's fade lands in the page's cells under protocol 10. Under 11 it rides
/// the region instead, and the page that stoatty fades by it draws the pane as
/// the live grid does.
#[test]
fn a_terminal_page_draws_its_pane_as_the_live_grid_does_and_the_region_carries_its_fade() {
    let drawn = |protocol| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.stoatty_protocol = protocol;
        h.stoat.theme = Arc::new(rgb_review_theme());
        h.stoat.settings.ui_inactive_dim = Some(0.2);
        h.resize(80, 24);
        h.type_action("SplitRight()");
        h.settle();
        let (term_id, _) =
            terminal_in_focused_pane(&mut h, b"\x1b[38;2;200;180;40mhi\x1b[0m there");

        let pages_and_live = |h: &mut stoat::test_harness::TestHarness| {
            let live = h.stoat.render();
            let inactive_dim = h.stoat.settings.ui_inactive_dim.unwrap_or(0.25) as f32;
            let pane = terminal_pool_panes(&h.stoat, inactive_dim, 0.0, None)
                .into_iter()
                .find(|pane| pane.term_id == term_id)
                .expect("the terminal pane pools");
            let region = pane.region;
            let term = &h.stoat.active_workspace().terms[term_id];
            let mut page = Buffer::empty(Rect::default());
            render_terminal_page(
                term,
                &h.stoat.theme,
                region.height,
                region.width,
                &pane,
                &mut page,
            );

            // stoatty composites the page faded by the region's dim.
            let area = Rect::new(0, 0, region.width, region.height);
            if region.dim > 0 {
                let bg = stoat::theme_colors::style_rgb(
                    h.stoat
                        .theme
                        .try_get(stoat::theme::scope::UI_BACKGROUND)
                        .and_then(|style| style.bg),
                )
                .expect("the theme's background is rgb");
                let amount = f32::from(region.dim) / 255.0;
                stoat::render::pane::dim_pane_content(&mut page, area, bg, amount);
            }

            let mut live_page = Buffer::empty(area);
            for y in 0..region.height {
                for x in 0..region.width {
                    live_page[(x, y)] = live[(region.left + x, region.top + y)].clone();
                }
            }
            (
                pane.is_focused,
                region.dim,
                stoat::render::serialize_buffer(&page)
                    == stoat::render::serialize_buffer(&live_page),
            )
        };

        let focused = pages_and_live(&mut h);
        action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
        let unfocused = pages_and_live(&mut h);
        (focused, unfocused)
    };

    assert_eq!(
        [drawn(10), drawn(11)],
        [
            ((true, 0, true), (false, 0, true)),
            ((true, 0, true), (false, 51, true)),
        ],
        "the page paints the pane as the live grid does, with the fade in its cells \
         under 10 and on its region under 11",
    );
}

/// A focus move between two terminal panes changes each pane's dim and its
/// cursor cell alone. Under protocol 11 the dim rides the region, so each pool
/// takes its region again and a patch of its cursor row, and no page goes out
/// whole.
#[test]
fn a_focus_move_between_terminal_panes_sends_their_cursor_rows_alone() {
    assert_eq!(
        focus_move_sent(11),
        [
            (vec![51], vec![], vec![(1, 1)]),
            (vec![0], vec![], vec![(1, 1)]),
        ],
        "each pool takes its new dim and a patch of its cursor row",
    );
}

/// `:pane-fade` off declares an unfocused terminal pane's region unfaded, as
/// the live grid paints it.
#[test]
fn a_pane_fade_turned_off_declares_an_unfaded_region() {
    assert_eq!(
        unfocused_region_dims(|h| h.stoat.pane_fade_override = Some(false)),
        (vec![51], vec![0]),
    );
}

/// A window in the background declares an unfocused terminal pane's region
/// unfaded, as the live grid paints it.
#[test]
fn a_window_out_of_focus_declares_an_unfaded_region() {
    assert_eq!(
        unfocused_region_dims(|h| h.stoat.window_focused = false),
        (vec![51], vec![0]),
    );
}

/// A modal that paints its own box declares an unfocused terminal pane's
/// region at the modal fade, the deeper of the pane's two fades.
#[test]
fn a_boxed_modal_declares_its_fade_on_a_terminal_region() {
    assert_eq!(
        unfocused_region_dims(|h| {
            h.stoat.settings.ui_modal_dim = Some(0.65);
            h.type_action("SwitchWorkspace()");
        }),
        (vec![51], vec![166]),
    );
}

/// The dims an unfocused terminal pane's region declares under a fade of 0.2,
/// before and after `change`.
fn unfocused_region_dims(
    change: impl FnOnce(&mut stoat::test_harness::TestHarness),
) -> (Vec<u8>, Vec<u8>) {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 11;
    h.stoat.theme = Arc::new(rgb_review_theme());
    h.stoat.settings.ui_inactive_dim = Some(0.2);
    h.resize(80, 24);
    h.type_action("SplitRight()");
    h.settle();
    let (term, pool) = terminal_in_focused_pane(&mut h, b"right\r\n");
    h.stoat
        .active_workspace_mut()
        .term_pool_grids
        .insert(term, (6, 30));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);

    let mut dims = |h: &mut stoat::test_harness::TestHarness| -> Vec<u8> {
        let _ = h.stoat.render();
        command::decode_stream(&emit_raw(h, &mut rx))
            .into_iter()
            .filter_map(|command| match command {
                Command::PoolRegion(region) if region.pool == pool => Some(region.dim),
                _ => None,
            })
            .collect()
    };
    let faded = dims(&mut h);
    change(&mut h);
    (faded, dims(&mut h))
}

/// Under protocol 10 an unfocused pane's fade lands in its page's cells, so a
/// focus move repaints the colored row above each cursor row too, and declares
/// no region.
#[test]
fn an_unfocused_terminal_pane_bakes_its_fade_under_protocol_ten() {
    assert_eq!(
        focus_move_sent(10),
        [
            (vec![], vec![], vec![(0, 2)]),
            (vec![], vec![], vec![(0, 2)])
        ],
        "each pool patches its faded row and its cursor row, and its region holds still",
    );
}

/// The dims one emit's regions declare for a pool, the pages it fills whole,
/// and its row patches as `(first_row, rows)`.
type PoolSent = (Vec<u8>, Vec<u64>, Vec<(u16, u16)>);

/// What a focus move from the left terminal pane to the right one sends each
/// pane's pool under `protocol`, left then right.
///
/// Each terminal shows a line in an RGB color on row 0, which a fade in the
/// page's cells reaches, and holds its cursor on row 1.
fn focus_move_sent(protocol: u32) -> [PoolSent; 2] {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = protocol;
    h.stoat.theme = Arc::new(rgb_review_theme());
    h.stoat.settings.ui_inactive_dim = Some(0.2);
    h.resize(80, 24);
    h.type_action("SplitRight()");
    h.settle();
    let (right_term, right) =
        terminal_in_focused_pane(&mut h, b"\x1b[38;2;200;180;40mright\x1b[0m\r\n");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    let (left_term, left) =
        terminal_in_focused_pane(&mut h, b"\x1b[38;2;200;180;40mleft\x1b[0m\r\n");
    for term in [left_term, right_term] {
        h.stoat
            .active_workspace_mut()
            .term_pool_grids
            .insert(term, (6, 30));
    }
    let _ = h.stoat.render();
    emit_raw(&mut h, &mut rx);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusRight);
    let _ = h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);

    [left, right].map(|pool| {
        let dims = command::decode_stream(&bytes)
            .into_iter()
            .filter_map(|command| match command {
                Command::PoolRegion(region) if region.pool == pool => Some(region.dim),
                _ => None,
            })
            .collect();
        (dims, pool_fills(&bytes, pool), pool_patches(&bytes, pool))
    })
}

/// A pane keeps its index when it opens another file, and the root pane of a
/// new tab takes index 0, so a pane pool's id outlives the editor it showed.
/// The pool starts over for the next editor, or the terminal composites the
/// pages of the last one over it.
#[test]
fn a_pane_pool_starts_over_for_another_editor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/p");
    for name in ["a.txt", "b.txt"] {
        h.fake_fs()
            .insert_file(root.join(name), b"alpha\nbravo\ncharlie\n");
    }
    h.stoat.active_workspace_mut().git_root = root.clone();
    let open = |h: &mut stoat::test_harness::TestHarness, name: &str| {
        let path = root.join(name);
        action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
        h.settle();
    };
    open(&mut h, "a.txt");
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    emit_raw(&mut h, &mut rx);

    open(&mut h, "b.txt");
    assert_eq!(
        pool_lifecycle(&emit_raw(&mut h, &mut rx), pool),
        ["drop", "declare"],
        "another file in the pane retires the pool before the pass declares it again"
    );
    assert_eq!(
        pool_lifecycle(&emit_raw(&mut h, &mut rx), pool),
        Vec::<&str>::new(),
        "and the next pass keeps it"
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    assert_eq!(
        pool_lifecycle(&emit_raw(&mut h, &mut rx), 0),
        ["drop", "declare"],
        "the scratch editor in the root pane of a new tab takes pool 0 over"
    );
}

/// Shown ranges lay every row of the pane out again, so the scroll they move
/// lands as a swap. The pool starts over on the new rows rather than easing
/// across pages of the rows it showed.
#[test]
fn a_shown_range_change_starts_the_pane_pool_over() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let path = h.seed_long_file("long.txt", 200);
    h.open_file(&path);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        stoat::test_harness::editor::place_cursor(editor, 120, 0);
        editor.scroll_row = 110;
    }
    h.snapshot();
    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    emit_raw(&mut h, &mut rx);

    h.show_line_ranges(&[(120..130, None)], None);
    assert_eq!(
        pool_lifecycle(&emit_raw(&mut h, &mut rx), pool),
        ["drop", "declare"],
        "the view moved from row 110 to the top of the shown rows"
    );
}

/// A terminal pool's version leaves out which shell it draws, so a pane that
/// passes to another shell at the same generation keeps the page of the first
/// shell unless the pool starts over.
#[test]
fn a_pane_pool_starts_over_for_another_terminal() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 9;
    let (_, pool) = terminal_in_focused_pane(&mut h, b"");
    emit_raw(&mut h, &mut rx);

    terminal_in_focused_pane(&mut h, b"");
    assert_eq!(
        pool_lifecycle(&emit_raw(&mut h, &mut rx), pool),
        ["drop", "declare"],
        "another shell in the pane retires the pool before the pass declares it again"
    );
}

/// The commits list is a pane view, so a terminal beside it keeps painting,
/// and the live grid leaves a pooled terminal blank. The terminal keeps its
/// pool while the list is up.
#[test]
fn a_terminal_beside_the_commits_list_keeps_its_pool() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 9;
    h.type_action("SplitRight()");
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    let (_, pool) = terminal_in_focused_pane(&mut h, b"");
    emit_raw(&mut h, &mut rx);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusRight);
    open_commits_list(&mut h);
    assert_eq!(
        pool_lifecycle(&emit_raw(&mut h, &mut rx), pool),
        Vec::<&str>::new(),
        "the terminal pool is neither dropped nor declared again"
    );
}

/// Two changed files, whose excerpts fit a 24-row screen.
const TWO_FILES: &[(&str, &str, &str)] = &[("a.txt", "a\nx\n", "A\nx\n"), ("b.txt", "b\n", "B\n")];

/// A focused changes view over `files` staged in /repo, at 120 by 24 under a
/// stoatty that keeps resident pools composited, painted once. Answers the
/// pool id its pane takes.
///
/// It numbers lines absolutely, so a step sends what its selection changed
/// alone. The selection tests count those rows, and relative numbers move every
/// numbered row with the cursor.
fn resident_stack(
    files: &[(&str, &str, &str)],
    minimap: MinimapMode,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    u32,
) {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stoat.settings.editor_minimap = Some(minimap);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    // The changes view keeps its hints box up, a panel over the lower right
    // that cuts the stack pool's mask.
    h.stoat.screen_hints_hidden = true;
    h.stage_review_scenario("/repo", files);
    h.open_file(&PathBuf::from("/repo/a.txt"));
    h.cover_with_diff_changes(false);
    h.settle();
    h.stoat.render();
    let ws = h.stoat.active_workspace();
    let pool = ws.panes.pane(ws.panes.focus()).index;
    (h, rx, pool)
}

/// The content area of the focused pane.
fn focused_content(h: &stoat::test_harness::TestHarness) -> Rect {
    let ws = h.stoat.active_workspace();
    ws.panes.pane(ws.panes.focus()).area
}

/// `rects` less the cell the ghost cursor outlines, cut as the mask cuts it.
///
/// The ghost is a panel, and the terminal shows the live grid under every
/// panel, so the mask leaves its cell out. The stack fixtures put the cursor
/// on a paired row, whose base line takes the ghost.
fn less_ghost(h: &stoat::test_harness::TestHarness, rects: Vec<Rect>) -> Vec<Rect> {
    let ws = h.stoat.active_workspace();
    let (editor, _) = ws.focused_editor().expect("the focused excerpt");
    let (x, y) = ws.editors[editor]
        .ghost_cursor_cell
        .expect("the cursor's row shows a base line");
    rects
        .into_iter()
        .flat_map(|rect| subtract_rect(rect, Rect::new(x, y, 1, 1)))
        .collect()
}

/// What `bytes` sends pool `pool`, by command, in wire order.
fn pool_verbs(bytes: &[u8], pool: u32) -> Vec<&'static str> {
    use stoatty_protocol::command::Command;

    command::decode_stream(bytes)
        .into_iter()
        .filter_map(|command| match command {
            Command::PoolDrop(drop) if drop.pool == pool => Some("drop"),
            Command::PoolRegion(region) if region.pool == pool => Some("declare"),
            Command::Fill(fill) if fill.pool == pool => Some("fill"),
            Command::FillRows(patch) if patch.pool == pool => Some("patch"),
            Command::Scroll(scroll) if scroll.pool == pool => Some("scroll"),
            Command::Reposition(jump) if jump.pool == pool => Some("reposition"),
            Command::PoolCursor(cursor) if cursor.pool == pool => Some("cursor"),
            Command::PoolCursorRelease(release) if release.pool == pool => Some("release"),
            _ => None,
        })
        .collect()
}

/// The cursor anchors `bytes` gives pool `pool` as `(row, col)`, and its
/// releases as `None`, in wire order.
fn pool_cursors(bytes: &[u8], pool: u32) -> Vec<Option<(u64, u16)>> {
    use stoatty_protocol::command::Command;

    command::decode_stream(bytes)
        .into_iter()
        .filter_map(|command| match command {
            Command::PoolCursor(cursor) if cursor.pool == pool => {
                Some(Some((cursor.row, cursor.col)))
            },
            Command::PoolCursorRelease(release) if release.pool == pool => Some(None),
            _ => None,
        })
        .collect()
}

/// A changes view pools its stack as one resident grid pool over its content
/// area less the minimap strip.
#[test]
fn a_changes_view_declares_a_resident_pool_over_its_stack() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::PerPane);
    let content = focused_content(&h);
    let strip = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .and_then(|state| state.minimap_rect)
        .expect("a strip at 120 columns");

    let declared: Vec<PoolRegionCommand> = command::decode_stream(&emit_raw(&mut h, &mut rx))
        .into_iter()
        .filter_map(|command| match command {
            Command::PoolRegion(region) if region.pool == pool => Some(region),
            _ => None,
        })
        .collect();
    assert_eq!(
        declared,
        [PoolRegionCommand {
            pool,
            top: content.y,
            left: content.x,
            width: content.width - strip.width,
            height: content.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: true,
            inset: [0, 0],
        }]
    );
}

/// A step that scrolls the stack ships the scroll and the cursor anchor and no
/// page, since a bare cursor that the terminal draws paints no cell.
#[test]
fn a_scrolling_step_sends_the_scroll_and_no_held_page() {
    let base: String = (1..=30).map(|i| format!("{i}\n")).collect();
    let text: String = (1..=30).map(|i| format!("L{i}\n")).collect();
    let (mut h, mut rx, pool) = resident_stack(&[("a.txt", &base, &text)], MinimapMode::Off);
    emit_raw(&mut h, &mut rx);

    let scrolled = (0..30).find_map(|_| {
        h.type_action("DiffChangesNext()");
        h.stoat.render();
        let bytes = emit_raw(&mut h, &mut rx);
        let state = h.stoat.active_workspace().focused_diff_changes();
        (state.expect("the changes view").scroll > 0).then_some(bytes)
    });
    assert_eq!(
        scrolled.map(|bytes| pool_verbs(&bytes, pool)),
        Some(vec!["scroll", "cursor"])
    );
}

/// A landing that moves an excerpt's folds refills the page that the resting
/// composite reads, and leaves the other pages the terminal holds.
#[test]
fn a_landing_refills_the_composited_page() {
    let base: String = (1..=60).map(|i| format!("{i}\n")).collect();
    let text = base
        .replace("\n11\n", "\nELEVEN\n")
        .replace("\n51\n", "\nFIFTY-ONE\n");
    let (mut h, mut rx, pool) = resident_stack(&[("a.txt", &base, &text)], MinimapMode::Off);
    h.stoat.set_diff_warm_auto(true);
    let held = pool_fills(&emit_raw(&mut h, &mut rx), pool);
    let folds = |h: &stoat::test_harness::TestHarness| {
        let state = h.stoat.active_workspace().focused_diff_changes();
        state.expect("the changes view").excerpts[0].folded_version
    };
    let before = folds(&h);

    let buffer_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&PathBuf::from("/repo/a.txt"))
        .expect("an open buffer");
    let start = h.buffer_text(buffer_id).find("ELEVEN").expect("the hunk");
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("a buffer")
        .write()
        .expect("buffer poisoned")
        .edit(start..start + "ELEVEN".len(), "ELEVEN!");
    h.settle_diff_jobs();
    h.stoat.render();

    let refilled = pool_fills(&emit_raw(&mut h, &mut rx), pool);
    assert_eq!(
        (folds(&h) != before, held.len() > 1, refilled),
        (true, true, vec![0]),
        "the folds moved, the terminal held more than the page under the rest, and only that page refills",
    );
}

/// An editor beside a changes view keeps its pool, and the pane the changes
/// view covers trades its editor pool for the stack's.
///
/// Focus moves to the editor, since a focused changes view widens over the
/// tab and covers it.
#[test]
fn an_editor_beside_a_changes_view_keeps_its_pool() {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stage_review_scenario("/repo", TWO_FILES);
    h.open_file(&PathBuf::from("/repo/a.txt"));
    h.type_action("SplitRight()");
    h.settle();
    h.stoat.render();
    emit_raw(&mut h, &mut rx);
    let (covered, beside, beside_id) = {
        let ws = h.stoat.active_workspace();
        let focus = ws.panes.focus();
        let (id, other) = ws
            .panes
            .split_panes()
            .find(|(id, _)| *id != focus)
            .expect("two panes");
        (ws.panes.pane(focus).index, other.index, id)
    };

    h.cover_with_diff_changes(false);
    h.stoat.active_workspace_mut().panes.set_focus(beside_id);
    h.settle();
    h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);
    assert_eq!(
        (
            pool_lifecycle(&bytes, covered),
            pool_lifecycle(&bytes, beside)
        ),
        (vec!["drop", "declare"], vec![]),
    );
}

/// A stack pool's rect reaches the UI thread's mask once the terminal holds
/// the pool, and only under a stoatty that keeps it composited.
#[test]
fn resident_rects_name_a_held_stack_pool() {
    let (mut h, mut rx, _) = resident_stack(TWO_FILES, MinimapMode::Off);
    let content = focused_content(&h);
    let first = resident_pool_rects(&h.stoat);
    emit_raw(&mut h, &mut rx);
    let held = resident_pool_rects(&h.stoat);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL - 1;
    let older = resident_pool_rects(&h.stoat);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stoat.stoatty = false;
    let plain = resident_pool_rects(&h.stoat);

    assert_eq!(
        (first, held, older, plain),
        (vec![], less_ghost(&h, vec![content]), vec![], vec![])
    );
}

/// A pinned header's cover leaves the stack's first row out of the mask, so
/// the UI thread writes the header's cells over the held pool.
#[test]
fn resident_rects_leave_a_pinned_header_to_the_live_grid() {
    let base: String = (1..=30).map(|i| format!("{i}\n")).collect();
    let text: String = (1..=30).map(|i| format!("L{i}\n")).collect();
    let (mut h, mut rx, _) = resident_stack(&[("a.txt", &base, &text)], MinimapMode::Off);
    emit_raw(&mut h, &mut rx);
    {
        let ws = h.stoat.active_workspace_mut();
        let id = ws.focused_diff_changes_id().expect("the changes view");
        let Workspace {
            diff_changes_views,
            editors,
            ..
        } = ws;
        let state = &mut diff_changes_views[id];
        state.scroll = 3;
        let editor = &mut editors[state.excerpts[0].editor_id];
        diff_changes::place_cursor(editor, Point::new(8, 0));
    }
    h.stoat.render();
    let content = focused_content(&h);

    assert_eq!(
        resident_pool_rects(&h.stoat),
        less_ghost(
            &h,
            vec![Rect {
                y: content.y + 1,
                height: content.height - 1,
                ..content
            }]
        ),
    );
}

/// A composited stack's paint sends the rows' runs and bars to a scene it
/// drops, but the ghost cursor still outlines the base cell beside the cursor
/// in the pane's own scene, riding the stack's pool from its scroll.
#[test]
fn a_composited_stack_outlines_the_ghost_cursor_in_the_pane_s_scene() {
    use stoatty_protocol::command::{BorderStyle, Command};

    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::Off);
    emit_raw(&mut h, &mut rx);
    h.stoat.render();

    let ghost = {
        let ws = h.stoat.active_workspace();
        let (editor, _) = ws.focused_editor().expect("the focused excerpt");
        ws.editors[editor].ghost_cursor_cell
    };
    let outlines: Vec<_> = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Panel(panel) if panel.style == BorderStyle::Dashed => Some((
                (panel.left, panel.top, panel.width, panel.height),
                panel.anchor,
            )),
            _ => None,
        })
        .collect();
    let composited = composited_stacks(&h.stoat)
        .iter()
        .any(|&(id, _)| id == pool);

    let (x, y) = ghost.expect("the cursor's row shows a base line");
    assert_eq!(
        (composited, outlines),
        (true, vec![((x, y, 1, 1), Some((pool, 0.0)))]),
    );
}

/// A panel over a stack pool leaves the mask, since the terminal shows the
/// live grid under every panel.
#[test]
fn a_panel_over_a_stack_pool_leaves_the_mask() {
    let (mut h, mut rx, _) = resident_stack(TWO_FILES, MinimapMode::Off);
    emit_raw(&mut h, &mut rx);
    let rect = focused_content(&h);
    let hole = Rect::new(rect.x + 10, rect.y + 2, 20, 5);
    command::encode_panel_into(
        h.stoat.surface.apc_scene.buffer(),
        &command::PanelCommand {
            top: hole.y,
            left: hole.x,
            width: hole.width,
            height: hole.height,
            style: command::BorderStyle::Rounded,
            border: [1, 2, 3],
            corner_radius: 6,
            fill: None,
            shadow: command::PanelShadow::None_,
            edges: command::Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        },
    );

    assert_eq!(
        resident_pool_rects(&h.stoat),
        less_ghost(
            &h,
            vec![
                Rect::new(rect.x, rect.y, rect.width, 2),
                Rect::new(
                    rect.x,
                    hole.bottom(),
                    rect.width,
                    rect.bottom() - hole.bottom()
                ),
                Rect::new(rect.x, hole.y, 10, hole.height),
                Rect::new(
                    hole.right(),
                    hole.y,
                    rect.right() - hole.right(),
                    hole.height
                ),
            ]
        ),
    );
}

/// A theme whose modal borders, the file finder's and the key hints', are
/// `color`.
fn modal_border_theme(color: &str) -> stoat::theme::Theme {
    let src = format!(
        r#"theme modalborder {{
            ui.modal.palette.fg = "{color}";
            ui.modal.hints.fg = "{color}";
        }}"#
    );
    let (config, _) = stoat_config::parse(&src);
    stoat::theme::Theme::from_config(&config.expect("theme config parses"), "modalborder")
        .expect("modal theme builds")
}

/// A modal whose border is a named color frames itself in the cells, and it
/// leaves the mask as a modal with an RGB border does, so the pool's composite
/// never covers it.
#[test]
fn a_modal_with_a_named_border_leaves_the_mask() {
    use stoat_action::OpenFileFinder;

    let mask = |color: &str| {
        let (mut h, mut rx, _) = resident_stack(TWO_FILES, MinimapMode::Off);
        emit_raw(&mut h, &mut rx);
        h.stoat.theme = Arc::new(modal_border_theme(color));
        h.stoat.paint_generation += 1;
        action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
        h.settle();
        h.stoat.render();
        (resident_pool_rects(&h.stoat), finder_layout(&h).modal)
    };

    let (named, finder) = mask("blue");
    assert_eq!(
        (named.iter().any(|rect| rect.intersects(finder)), named),
        (false, mask("#8899aa").0)
    );
}

/// A float over a composited changes view leaves its whole box to the live
/// grid, the plate's ring around its inner cells included, so the stack
/// pool's composite never covers the float.
#[test]
fn a_float_over_a_changes_view_leaves_the_resident_mask() {
    let (mut h, mut rx, _) = resident_stack(TWO_FILES, MinimapMode::Off);
    emit_raw(&mut h, &mut rx);
    let float = h
        .stoat
        .active_workspace_mut()
        .panes
        .open_float(FloatSize::Medium);
    h.stoat.render();

    let outer = h
        .stoat
        .active_workspace()
        .panes
        .float_outer(float)
        .expect("the float's box");
    let mask = resident_pool_rects(&h.stoat);
    assert_eq!(
        (
            mask.is_empty(),
            mask.iter().any(|rect| rect.intersects(outer))
        ),
        (false, false),
    );
}

/// A stack that a resize burst moves leaves the mask, before its emit and
/// after it, and that emit fills no page into a rect the next event replaces.
/// The terminal shows the live grid there until a fill lands. The emit after
/// the burst settles fills the window and masks the rect.
#[test]
fn a_stack_a_resize_burst_moves_waits_for_the_settle() {
    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::Off);
    emit_raw(&mut h, &mut rx);
    h.resize(100, 20);
    let moved = resident_pool_rects(&h.stoat);
    let burst = pool_fills(&emit_raw(&mut h, &mut rx), pool);
    let during = resident_pool_rects(&h.stoat);

    h.advance_clock(debounce::POOL_SETTLE_DEBOUNCE);
    h.stoat.render();
    let settled = pool_fills(&emit_raw(&mut h, &mut rx), pool);
    assert_eq!(
        (moved, burst, during, settled, resident_pool_rects(&h.stoat)),
        (
            vec![],
            vec![],
            vec![],
            vec![0, 1],
            less_ghost(&h, vec![focused_content(&h)])
        )
    );
}

/// A changes view over a pane whose editor pool the terminal holds masks
/// nothing on its first frame, since an editor pool shows the live grid at
/// rest.
#[test]
fn a_changes_view_over_a_held_editor_pool_leaves_the_mask() {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    // The changes view keeps its hints box up, a panel over the lower right
    // that cuts the stack pool's mask.
    h.stoat.screen_hints_hidden = true;
    h.stage_review_scenario("/repo", TWO_FILES);
    h.open_file(&PathBuf::from("/repo/a.txt"));
    h.settle();
    h.stoat.render();
    emit_raw(&mut h, &mut rx);

    h.cover_with_diff_changes(false);
    h.settle();
    h.stoat.render();
    let first = resident_pool_rects(&h.stoat);
    emit_raw(&mut h, &mut rx);
    assert_eq!(
        (first, resident_pool_rects(&h.stoat)),
        (vec![], less_ghost(&h, vec![focused_content(&h)]))
    );
}

/// The focused changes view anchors the cursor on its stack pool, follows each
/// move of it, sends nothing while it holds still, and releases the pool when
/// focus leaves for a modal.
#[test]
fn the_stack_pool_holds_the_cursor_anchor_while_focused() {
    use stoat_action::OpenFileFinder;

    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::Off);
    let col = h
        .stoat
        .primary_cursor_screen_pos()
        .expect("a terminal cursor")
        .0;
    let first = pool_cursors(&emit_raw(&mut h, &mut rx), pool);
    h.type_action("DiffChangesNext()");
    h.stoat.render();
    let stepped = pool_cursors(&emit_raw(&mut h, &mut rx), pool);
    let idle = pool_cursors(&emit_raw(&mut h, &mut rx), pool);
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    h.stoat.render();
    let left = pool_cursors(&emit_raw(&mut h, &mut rx), pool);

    assert_eq!(
        (first, stepped, idle, left),
        (
            vec![Some((1, col))],
            vec![Some((2, col))],
            vec![],
            vec![None]
        ),
    );
}

/// A changes view with no excerpts paints a line of text that no page holds,
/// so it pools nothing.
#[test]
fn a_changes_view_with_no_excerpts_pools_nothing() {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.cover_with_diff_changes(false);
    h.settle();
    h.stoat.render();
    assert_eq!(diff_changes_pool_panes(&h.stoat, None), []);
}

/// A rebase screen paints over the focused pane, so the stack pool under it
/// retires and leaves the mask.
#[test]
fn a_rebase_screen_retires_the_stack_pool_it_covers() {
    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::Off);
    emit_raw(&mut h, &mut rx);

    h.stoat.active_workspace_mut().rebase = Some(stoat::rebase::RebaseState::new(
        PathBuf::from("/repo"),
        "onto".into(),
        vec![],
    ));
    let rects = resident_pool_rects(&h.stoat);
    let bytes = emit_raw(&mut h, &mut rx);
    assert_eq!(
        (rects, pool_lifecycle(&bytes, pool)),
        (vec![], vec!["drop"])
    );
}

/// A pane whose changes view gives way to another one keeps the pool id, so
/// the pool drops, declares again, and takes the cursor anchor again.
#[test]
fn a_pane_that_swaps_its_changes_view_starts_its_pool_over() {
    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::Off);
    emit_raw(&mut h, &mut rx);

    h.cover_with_diff_changes(false);
    h.settle();
    h.stoat.render();
    let col = h
        .stoat
        .primary_cursor_screen_pos()
        .expect("a terminal cursor")
        .0;
    let bytes = emit_raw(&mut h, &mut rx);
    assert_eq!(
        (pool_lifecycle(&bytes, pool), pool_cursors(&bytes, pool)),
        (vec!["drop", "declare"], vec![Some((1, col))])
    );
}

/// A terminal that comes back holds no pool, so the stack pool's next emit
/// declares it and anchors the cursor on it again.
#[test]
fn a_returned_terminal_takes_the_stack_anchor_again() {
    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::Off);
    let first = emit_raw(&mut h, &mut rx);
    stoat::ssh_session::retire_terminal_state(&mut h.stoat);
    let again = emit_raw(&mut h, &mut rx);
    assert_eq!(
        (pool_cursors(&again, pool), pool_cursors(&first, pool).len()),
        (pool_cursors(&first, pool), 1)
    );
}

/// The bytes that `bytes` fills page `index` of pool `pool` with, between its
/// fill frame and the frame that closes it.
fn fill_payload(bytes: &[u8], pool: u32, index: u64) -> &[u8] {
    use stoatty_protocol::command::Command;

    let (mut at, mut begun) = (0, None);
    while let Some(span) = stoatty_protocol::frame::apc_span(&bytes[at..]) {
        let (start, end) = (at + span.start, at + span.end);
        match (command::decode(&bytes[start..end]), begun) {
            (Some(Command::Fill(fill)), None) if fill.pool == pool && fill.index == index => {
                begun = Some(end);
            },
            (Some(Command::FillEnd), Some(from)) => return &bytes[from..start],
            _ => {},
        }
        at = end;
    }
    panic!("no fill of page {index} of pool {pool}");
}

/// The symbol, foreground, and background of each cell in a run of rows, by
/// row.
type CellRows = Vec<Vec<(char, Option<Color>, Option<Color>)>>;

/// The cells a `width` by `height` page payload paints, as a terminal reads
/// them back.
///
/// The decorations after the cells stream their text between APC frames, and a
/// plain terminal prints that text, so the read stops at the first frame.
fn page_cells(payload: &[u8], width: u16, height: u16) -> CellRows {
    let cells = payload
        .windows(2)
        .position(|pair| pair == b"\x1b_")
        .map_or(payload, |end| &payload[..end]);
    let mut screen = stoat::term_screen::TermScreen::new(height, width);
    screen.feed(cells);
    (0..usize::from(height))
        .map(|row| {
            let cells = screen.row(row).into_iter();
            cells.map(|cell| (cell.ch, cell.fg, cell.bg)).collect()
        })
        .collect()
}

/// The cells of `rect` in `buf`, as [`page_cells`] reads a page's, with the
/// reset color as no color.
fn buffer_cells(buf: &Buffer, rect: Rect) -> CellRows {
    let color = |color: Color| (color != Color::Reset).then_some(color);
    (rect.y..rect.bottom())
        .map(|y| {
            (rect.x..rect.right())
                .map(|x| {
                    let cell = &buf[(x, y)];
                    let ch = cell.symbol().chars().next().unwrap_or(' ');
                    (ch, color(cell.fg), color(cell.bg))
                })
                .collect()
        })
        .collect()
}

/// A hex theme under which the diff view's gutter draws as sub-cell runs, which
/// takes every diff color and the background in RGB.
fn rgb_diff_gutter_theme() -> stoat::theme::Theme {
    let src = r##"theme rgbgutter {
            diff.context.fg = "#808080";
            diff.added.fg = "#00ff00";
            diff.modified.fg = "#ffff00";
            diff.deleted.fg = "#ff0000";
            diff.moved.fg = "#0000ff";
            diff.staged.fg = "#00ffff";
            diff.unstaged.fg = "#ff00ff";
            ui.background.bg = "#282c34";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme config parses"), "rgbgutter")
        .expect("rgb theme builds")
}

/// [`rgb_diff_gutter_theme`] with a selection color, so a selection washes the
/// cells it covers past its cursor's character.
fn rgb_selecting_gutter_theme() -> stoat::theme::Theme {
    let src = r##"theme rgbselgutter {
            diff.context.fg = "#808080";
            diff.added.fg = "#00ff00";
            diff.modified.fg = "#ffff00";
            diff.deleted.fg = "#ff0000";
            diff.moved.fg = "#0000ff";
            diff.staged.fg = "#00ffff";
            diff.unstaged.fg = "#ff00ff";
            ui.background.bg = "#282c34";
            ui.selection.bg = "#3e4451";
        }"##;
    let (config, _) = stoat_config::parse(src);
    stoat::theme::Theme::from_config(&config.expect("theme config parses"), "rgbselgutter")
        .expect("rgb theme builds")
}

/// A page of an unfocused changes view holds the cells that the live paint
/// shows on its rows, fade included, and the gutter runs that the live scene
/// lays over them.
#[test]
fn an_unfocused_stack_page_shows_what_the_live_paint_shows() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stoat.theme = Arc::new(rgb_diff_gutter_theme());
    h.stoat.settings.ui_inactive_dim = Some(0.2);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    h.stage_review_scenario("/repo", TWO_FILES);
    h.open_file(&PathBuf::from("/repo/a.txt"));
    h.type_action("SplitRight()");
    h.cover_with_diff_changes(false);
    // A focus action off the changes view closes it, so the focus moves on the
    // pane tree alone.
    let panes = &mut h.stoat.active_workspace_mut().panes;
    panes.unwiden();
    panes.focus_next();
    h.settle();
    let live = h.stoat.render();
    let (pool, _, region) = diff_changes_pool_panes(&h.stoat, None)[0];
    let lane = h
        .stoat
        .surface
        .apc_scene
        .lane_bytes(stoat::render::content_lane(pool))
        .to_vec();
    let bytes = emit_raw(&mut h, &mut rx);
    let page = fill_payload(&bytes, pool, 0);

    let runs = |bytes: &[u8]| -> Vec<String> {
        command::decode_stream(bytes)
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some(run.text),
                _ => None,
            })
            .collect()
    };
    let (page_runs, live_runs) = (runs(page), runs(&lane));
    let rect = Rect::new(region.left, region.top, region.width, region.height);
    assert_eq!(
        (
            page_cells(page, region.width, region.height),
            page_runs.is_empty(),
            page_runs
        ),
        (buffer_cells(&live, rect), false, live_runs),
    );
}

/// A page of a changes view tags its file with the kind the repository's tally
/// names. A tally that changes the kind and nothing else, as a new similarity
/// for a move does, refills the page that holds the file's header.
#[test]
fn a_stack_page_tags_the_kind_its_tally_names_and_refills_when_it_changes() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    h.stoat.screen_hints_hidden = true;
    h.stage_rename_scenario("/repo", "old.txt", "moved.txt", "one\ntwo\n", "one\nTWO\n");
    h.fake_git().add_repo("/repo").similarity("moved.txt", 94);
    h.stoat
        .active_workspace_mut()
        .set_worktree_base(diff::WorktreeBase::Head);
    h.open_file(&PathBuf::from("/repo/moved.txt"));
    h.cover_with_diff_changes(false);
    h.settle();
    h.stoat.render();
    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    let tags = |bytes: &[u8]| -> Vec<String> {
        command::decode_stream(fill_payload(bytes, pool, 0))
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.text.starts_with("moved ") => Some(run.text),
                _ => None,
            })
            .collect()
    };
    let before = tags(&emit_raw(&mut h, &mut rx));

    h.fake_git().add_repo("/repo").similarity("moved.txt", 80);
    h.stoat.active_workspace_mut().stale_hunk_tally();
    h.settle_diff_jobs();
    h.stoat.render();
    let after = tags(&emit_raw(&mut h, &mut rx));

    assert_eq!(
        (before, after),
        (
            vec!["moved \u{b7} 94%".to_string()],
            vec!["moved \u{b7} 80%".to_string()]
        ),
    );
}

/// A page of a changes view tags a conflicted file during a merge, as the live
/// paint does. A resolve that takes the file off the unmerged list and keeps
/// its kind refills the page that holds the file's header with the merged tag.
#[test]
fn a_stack_page_tags_a_merge_and_refills_when_a_resolve_lands() {
    use std::path::Path;
    use stoat::host::git::GitHost;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    h.stoat.screen_hints_hidden = true;
    h.stage_review_scenario("/repo", &[("a.txt", "a\n", "A\n")]);
    h.fake_git()
        .add_repo("/repo")
        .merge_in_progress("f00dfeed", Some("main"), "Merge branch 'main'")
        .conflicted_file("a.txt", Some("a\n"), Some("A\n"), Some("Z\n"));
    h.stoat
        .active_workspace_mut()
        .set_worktree_base(diff::WorktreeBase::Head);
    h.open_file(&PathBuf::from("/repo/a.txt"));
    h.cover_with_diff_changes(false);
    h.settle();
    h.stoat.render();
    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    let tags = |bytes: &[u8]| -> Vec<String> {
        command::decode_stream(fill_payload(bytes, pool, 0))
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if ["conflict", "merged"].contains(&run.text.as_str()) => {
                    Some(run.text)
                },
                _ => None,
            })
            .collect()
    };
    let before = tags(&emit_raw(&mut h, &mut rx));

    h.fake_git()
        .discover(Path::new("/repo"))
        .expect("the repo")
        .mark_resolved(Path::new("a.txt"))
        .expect("a resolve");
    h.stoat.active_workspace_mut().stale_hunk_tally();
    h.settle_diff_jobs();
    h.stoat.render();
    let after = tags(&emit_raw(&mut h, &mut rx));

    assert_eq!(
        (before, after),
        (vec!["conflict".to_string()], vec!["merged".to_string()]),
    );
}

/// A fold of the stack's last file refills the page that holds it. The fold
/// moves no excerpt's header, so the page refills because the file shows its
/// header alone.
#[test]
fn a_fold_of_the_last_file_refills_its_page() {
    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::Off);
    emit_raw(&mut h, &mut rx);
    {
        let ws = h.stoat.active_workspace_mut();
        let id = ws.focused_diff_changes_id().expect("a changes view");
        let Workspace {
            diff_changes_views,
            editors,
            ..
        } = ws;
        let state = &mut diff_changes_views[id];
        let last = state.excerpts.len() - 1;
        diff_changes::toggle_file(state, editors, last);
    }
    h.stoat.render();

    assert_eq!(pool_fills(&emit_raw(&mut h, &mut rx), pool), vec![0]);
}

/// A page of a changes view under a modal that paints its own box holds the
/// fade the live paint shows on its rows. The pool is resident, so its pages
/// are what the terminal shows behind the modal.
#[test]
fn a_stack_page_under_a_boxed_modal_shows_its_fade() {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stoat.theme = Arc::new(rgb_diff_gutter_theme());
    h.stoat.settings.ui_modal_dim = Some(0.65);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    h.stage_review_scenario("/repo", TWO_FILES);
    h.open_file(&PathBuf::from("/repo/a.txt"));
    h.cover_with_diff_changes(false);
    h.settle();
    h.stoat.render();
    let _ = emit_raw(&mut h, &mut rx);

    h.type_action("SwitchWorkspace()");
    let live = h.stoat.render();
    let (pool, _, region) = diff_changes_pool_panes(&h.stoat, None)[0];
    let bytes = emit_raw(&mut h, &mut rx);
    let page = fill_payload(&bytes, pool, 0);

    // The modal's box covers the middle rows, so the top two stand for the page.
    let top = Rect::new(region.left, region.top, region.width, 2);
    assert_eq!(
        page_cells(page, region.width, region.height)[..2],
        buffer_cells(&live, top)[..]
    );
}

/// An editor page carries its pane's fade in its cells, so a glide over an
/// unfocused pane or under a boxed modal never flashes the pane bright.
///
/// Each page equals the pane's own page from an emit with no fade, blended to
/// the fade. The fade is 0.2 once the focus leaves the pane, and the modal's
/// deeper 0.65 while a boxed modal is up.
#[test]
fn an_editor_page_carries_its_pane_fade() {
    let (focused, unfocused) = editor_page_around(|h| {
        action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    });
    let (open, boxed) = editor_page_around(|h| {
        h.stoat.settings.ui_modal_dim = Some(0.65);
        h.type_action("SwitchWorkspace()");
    });

    let theme = rgb_review_theme();
    assert_eq!(
        [unfocused, boxed],
        [faded(&focused, &theme, 0.2), faded(&open, &theme, 0.65)],
    );
}

/// Page 0 of the focused editor pane's pool, emitted while the pane shows a
/// file with no fade, then again once `fade` gives the pane a fade and its
/// target moves, since the emit holds a refill while the target rests.
fn editor_page_around(
    fade: impl FnOnce(&mut stoat::test_harness::TestHarness),
) -> (CellRows, CellRows) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.theme = Arc::new(rgb_review_theme());
    h.stoat.settings.ui_inactive_dim = Some(0.2);
    // Relative numbers follow the focused editor's cursor line, which a focus
    // change moves along with the fade.
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    let text: String = (1..=60).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("a.txt", &text);
    h.type_action("SplitRight()");
    h.open_file(&path);
    h.settle();
    let _ = h.stoat.render();

    let (pool, editor_id, region) = {
        let ws = h.stoat.active_workspace();
        let pane = ws.panes.pane(ws.panes.focus());
        let View::Editor(editor_id) = pane.view else {
            panic!("the focused pane shows no editor");
        };
        let (_, _, region) = editor_pool_panes(&h.stoat)
            .into_iter()
            .find(|(pool, _, _)| *pool == pane.index)
            .expect("the focused editor pools");
        (pane.index, editor_id, region)
    };
    let mut page = |h: &mut stoat::test_harness::TestHarness| {
        let bytes = emit_raw(h, &mut rx);
        page_cells(fill_payload(&bytes, pool, 0), region.width, region.height)
    };

    let plain = page(&mut h);
    fade(&mut h);
    let editor = &mut h.stoat.active_workspace_mut().editors[editor_id];
    editor.scroll_offset = 0.5;
    editor.scroll_glide = ScrollGlide::Page;
    (plain, page(&mut h))
}

/// `rows` with each RGB color blended `dim` of the way toward `theme`'s
/// background, as [`stoat::render::pane::dim_pane_content`] fades a pane.
fn faded(rows: &CellRows, theme: &stoat::theme::Theme, dim: f32) -> CellRows {
    let width = rows.first().map_or(0, Vec::len) as u16;
    let area = Rect::new(0, 0, width, rows.len() as u16);
    let mut buf = Buffer::empty(area);
    for (y, row) in (0..).zip(rows) {
        for (x, &(ch, fg, bg)) in (0..).zip(row) {
            buf[(x, y)]
                .set_char(ch)
                .set_fg(fg.unwrap_or(Color::Reset))
                .set_bg(bg.unwrap_or(Color::Reset));
        }
    }
    let bg = stoat::theme_colors::style_rgb(
        theme
            .try_get(stoat::theme::scope::UI_BACKGROUND)
            .and_then(|style| style.bg),
    )
    .expect("the theme background is RGB");
    stoat::render::pane::dim_pane_content(&mut buf, area, bg, dim);
    buffer_cells(&buf, area)
}

/// [`resident_stack`] under [`rgb_diff_gutter_theme`], painted again, so the
/// stack's gutter draws as runs and bars in the pane's content lane.
fn gutter_stack(
    files: &[(&str, &str, &str)],
    minimap: MinimapMode,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    u32,
) {
    let (mut h, rx, pool) = resident_stack(files, minimap);
    h.stoat.theme = Arc::new(rgb_diff_gutter_theme());
    h.stoat.paint_generation += 1;
    h.stoat.render();
    (h, rx, pool)
}

/// What the last paint put in the content lane of pool `pool`'s pane.
fn content_lane_bytes(h: &stoat::test_harness::TestHarness, pool: u32) -> Vec<u8> {
    let lane = stoat::render::content_lane(pool);
    h.stoat.surface.apc_scene.lane_bytes(lane).to_vec()
}

/// A step that scrolls a held stack leaves the stack's runs and bars out of
/// the pane's content lane. The minimap strip's declaration stays, and the
/// pinned header's cover joins it. The pool's pages carry the runs, and its
/// composite covers the live grid.
#[test]
fn a_scrolling_step_over_a_held_stack_keeps_its_runs_out_of_its_lane() {
    use stoatty_protocol::command::{Command, PanelShadow};

    let base: String = (1..=30).map(|i| format!("{i}\n")).collect();
    let text: String = (1..=30).map(|i| format!("L{i}\n")).collect();
    let (mut h, mut rx, pool) = gutter_stack(&[("a.txt", &base, &text)], MinimapMode::PerPane);
    let (runs, rest): (Vec<Command>, Vec<Command>) =
        command::decode_stream(&content_lane_bytes(&h, pool))
            .into_iter()
            .partition(|command| {
                matches!(
                    command,
                    Command::TextRun(_) | Command::TextRunEnd | Command::Bar(_)
                )
            });
    emit_raw(&mut h, &mut rx);

    let scrolled = (0..30).find_map(|_| {
        h.type_action("DiffChangesNext()");
        h.stoat.render();
        let lane = command::decode_stream(&content_lane_bytes(&h, pool));
        emit_raw(&mut h, &mut rx);
        let state = h.stoat.active_workspace().focused_diff_changes();
        (state.expect("the changes view").scroll > 0).then_some(lane)
    });
    // The scrolled stack pins its file's header, whose cover leaves the
    // stack's first row to the live grid and casts a shadow under it. This
    // theme sets no RGB border color, so the header draws no hairlines.
    let cover = {
        let state = h.stoat.active_workspace().focused_diff_changes();
        let content = state.expect("the changes view").content_rect;
        let mut scene = ApcScene::new();
        stoat::render::chrome::cover_cells(
            Rect {
                height: 1,
                ..content.expect("a painted stack")
            },
            false,
            PanelShadow::Cast,
            &mut scene,
        );
        command::decode_stream(scene.bytes())
    };
    assert_eq!(
        (runs.is_empty(), scrolled),
        (false, Some([cover, rest].concat()))
    );
}

/// A stack that the terminal stops holding paints its runs again, though
/// nothing else about the pane moved since a capture painted under the
/// composite.
///
/// While the terminal holds the stack, the pool's pages carry all that the
/// stack draws, so the lane keeps nothing.
#[test]
fn a_stack_the_terminal_lets_go_paints_its_runs_again() {
    let (mut h, mut rx, pool) = gutter_stack(TWO_FILES, MinimapMode::Off);
    let first = content_lane_bytes(&h, pool);
    emit_raw(&mut h, &mut rx);
    h.stoat.render();
    h.stoat.render();
    let held = content_lane_bytes(&h, pool);

    stoat::ssh_session::retire_terminal_state(&mut h.stoat);
    h.stoat.render();
    assert_eq!(
        (first.is_empty(), held, content_lane_bytes(&h, pool)),
        (false, Vec::new(), first)
    );
}

/// One file of `lines` lines, each changed, as `(head, working)` texts, so its
/// excerpt shows one paired row per line.
fn changed_lines(lines: usize) -> (String, String) {
    let head = (1..=lines).map(|line| format!("{line}\n")).collect();
    let working = (1..=lines).map(|line| format!("L{line}\n")).collect();
    (head, working)
}

/// A focused changes view over `lines` changed lines, emitted once, with a
/// select-mode selection one character wide painted and emitted.
fn selecting_stack(
    lines: usize,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    u32,
) {
    let (head, working) = changed_lines(lines);
    let (mut h, mut rx, pool) = resident_stack(&[("a.txt", &head, &working)], MinimapMode::Off);
    emit_raw(&mut h, &mut rx);
    h.type_keys("v l");
    h.stoat.render();
    emit_raw(&mut h, &mut rx);
    (h, rx, pool)
}

/// [`resident_stack`] over `lines` changed lines under `theme` and relative
/// numbering, painted and emitted, so the pool holds pages that count from the
/// cursor.
///
/// The shipped theme and [`rgb_diff_gutter_theme`] resolve the diff gutter
/// colors, so the stack numbers its rows with runs. [`rgb_diagnostic_theme`]
/// leaves them out, so it numbers its rows in cells.
fn relative_stack(
    lines: usize,
    theme: stoat::theme::Theme,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    u32,
) {
    let (head, working) = changed_lines(lines);
    let (mut h, mut rx, pool) = resident_stack(&[("a.txt", &head, &working)], MinimapMode::Off);
    h.stoat.theme = Arc::new(theme);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Relative);
    h.stoat.paint_generation += 1;
    h.stoat.render();
    emit_raw(&mut h, &mut rx);
    (h, rx, pool)
}

/// A cursor step to another line under relative numbering moves every number
/// of the focused excerpt, so in an ASCII gutter the live rows that change are
/// more than the cursor's two. The pool patches exactly those rows of page 0,
/// the window's page, and the numbered rows of page 1, the held page below the
/// window. The live change also proves the stack pane's cache key carries the
/// line, since a bare cursor that the terminal draws paints no cell.
#[test]
fn a_cursor_step_under_relative_numbering_patches_the_numbered_rows() {
    let (mut h, mut rx, pool) = relative_stack(30, rgb_diagnostic_theme());
    let before = h.stoat.render();
    h.type_keys("j");
    let after = h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);

    let content = focused_content(&h);
    let row = |buf: &Buffer, row: u16| {
        let rect = Rect {
            y: content.y + row,
            height: 1,
            ..content
        };
        buffer_cells(buf, rect)
    };
    let changed: Vec<u16> = (0..content.height)
        .filter(|&r| row(&before, r) != row(&after, r))
        .collect();
    let pages = pool_patches_by_page(&bytes, pool);
    let window_rows: Vec<u16> = pages
        .iter()
        .zip(pool_patches(&bytes, pool))
        .filter(|(page, _)| **page == 0)
        .flat_map(|(_, (first, rows))| first..first + rows)
        .collect();
    assert_eq!(
        (
            changed.len() > 2,
            window_rows == changed,
            pages,
            pool_fills(&bytes, pool)
        ),
        (true, true, vec![0, 1], vec![]),
        "the live rows the step changed {changed:?}, page 0's patched rows {window_rows:?}",
    );
}

/// A cursor step to another line under relative numbering sends a rich stack
/// page's runs again as a decorations-only fill, with the numbers counted from
/// the new line, and fills no page whole. Page 0 starts with the header row,
/// then each row's buffer number and base number.
#[test]
fn a_cursor_step_under_relative_numbering_redecorates_a_rich_stack_page() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, pool) = relative_stack(30, rgb_diff_gutter_theme());
    h.type_keys("j");
    h.stoat.render();
    let commands = command::decode_stream(&emit_raw(&mut h, &mut rx));

    let texts = decoration_texts(&commands, pool, 0);
    let fills = commands
        .iter()
        .filter(|c| matches!(c, Command::Fill(fill) if fill.pool == pool))
        .count();
    assert_eq!(
        (
            texts.iter().take(6).map(String::as_str).collect::<Vec<_>>(),
            fills
        ),
        (vec!["1", "1", "2", "2", "1", "3"], 0),
        "the cursor on line 2: (buffer, base) per row is (1, 1), (2, 2), (1, 3)",
    );
}

/// A step onto a wrapped line's continuation row keeps the cursor's line and
/// moves every step count by one, so the rich stack page takes new
/// decorations with the counts from the new row.
#[test]
fn a_step_onto_a_continuation_row_redecorates_a_rich_stack_page() {
    let long = "x".repeat(70);
    let (head, working) = (format!("{long}\n2\n3\n"), format!("L{long}\n2\n3\n"));
    let (mut h, mut rx, pool) = resident_stack(&[("a.txt", &head, &working)], MinimapMode::Off);
    h.stoat.theme = Arc::new(rgb_diff_gutter_theme());
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Relative);
    h.stoat.settings.editor_wrap = Some(WrapMode::EditorWidth);
    h.stoat.paint_generation += 1;
    h.stoat.render();
    emit_raw(&mut h, &mut rx);
    h.type_keys("j");
    h.stoat.render();
    let commands = command::decode_stream(&emit_raw(&mut h, &mut rx));

    let texts = decoration_texts(&commands, pool, 0);
    assert_eq!(
        texts.iter().take(6).map(String::as_str).collect::<Vec<_>>(),
        ["1", "1", "1", "2", "2", "3"],
        "the cursor on line 1's second row: (buffer, base) per numbered row is \
         (1, 1), (1, 2), (2, 3)",
    );
}

/// An emit paints a stack page in the mode of the window it runs in, not in
/// the mode the last window's paint settled. Under relative numbering a page
/// painted in insert numbers its rows absolutely, so a stale insert would
/// change the numbered rows a cursor step repaints.
#[test]
fn an_emit_settles_the_mode_of_its_own_window() {
    let emit_after_a_step = |frame_mode: &str| {
        let (mut h, mut rx, pool) = relative_stack(30, rgb_diagnostic_theme());
        h.type_keys("j");
        h.stoat.render();
        h.stoat.frame_mode = frame_mode.to_owned();
        emit_raw(&mut h, &mut rx);
        (h.stoat.frame_mode.clone(), held_stack_cells(&h, pool))
    };

    let (mode, pages) = emit_after_a_step("insert");
    assert_eq!(
        (mode.as_str(), pages),
        ("normal", emit_after_a_step("normal").1),
    );
}

/// The text of each run in the decorations-only fill of page `index` of
/// `pool` among `commands`, empty when no such fill went out.
fn decoration_texts(commands: &[command::Command], pool: u32, index: u64) -> Vec<String> {
    use stoatty_protocol::command::{Command, FillCommand};

    commands
        .iter()
        .skip_while(|c| {
            !matches!(c, Command::FillDecorations(FillCommand { pool: p, index: i, .. })
                if *p == pool && *i == index)
        })
        .take_while(|c| !matches!(c, Command::FillEnd))
        .filter_map(|c| match c {
            Command::TextRun(run) => Some(run.text.clone()),
            _ => None,
        })
        .collect()
}

/// The cells of each page of `pool` that the changes view holds, by index.
fn held_stack_cells(h: &stoat::test_harness::TestHarness, pool: u32) -> Vec<(u64, Buffer)> {
    let mut pages: Vec<(u64, Buffer)> = h
        .stoat
        .surface
        .ledger
        .diff_changes_pages
        .iter()
        .filter(|((page_pool, _), _)| *page_pool == pool)
        .map(|((_, index), held)| (*index, held.page.clone()))
        .collect();
    pages.sort_by_key(|(index, _)| *index);
    pages
}

/// A bare cursor's step to another line under relative numbering moves only
/// the runs of a rich stack gutter. Both composited pages take new
/// decorations, no row patch goes out, and the held cells stay.
#[test]
fn a_bare_cursor_step_redecorates_rich_stack_pages_and_keeps_their_cells() {
    use stoatty_protocol::command::{Command, FillCommand};

    let (mut h, mut rx, pool) = relative_stack(30, rgb_diff_gutter_theme());
    let held = held_stack_cells(&h, pool);
    h.type_keys("j");
    h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);

    let redecorated: Vec<u64> = command::decode_stream(&bytes)
        .into_iter()
        .filter_map(|c| match c {
            Command::FillDecorations(FillCommand { pool: p, index, .. }) if p == pool => {
                Some(index)
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        (
            redecorated,
            pool_patches_by_page(&bytes, pool),
            held_stack_cells(&h, pool) == held,
        ),
        (vec![0, 1], vec![], true),
        "the redecorated pages, the patched pages, and whether the held cells stayed",
    );
}

/// A selection that grows past its cursor's character on the cursor's line
/// paints cells under relative numbering too, so the rich stack page that
/// holds it takes row patches. A selection one character wide paints none,
/// since the terminal draws its cursor.
#[test]
fn a_selection_step_under_relative_numbering_patches_a_rich_stack_page() {
    let (mut h, mut rx, pool) = relative_stack(30, rgb_selecting_gutter_theme());
    h.type_keys("v l l");
    h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);
    assert_eq!(
        pool_patches_by_page(&bytes, pool),
        vec![0],
        "the patched pages"
    );
}

/// A select-mode step inside the window patches the two rows whose cells the
/// selection changed, and fills no page.
#[test]
fn a_selection_step_inside_the_window_patches_its_two_rows() {
    let (mut h, mut rx, pool) = selecting_stack(30);
    let before = h.stoat.render();
    h.type_keys("j");
    let after = h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);

    let content = focused_content(&h);
    let row = |buf: &Buffer, row: u16| {
        let rect = Rect {
            y: content.y + row,
            height: 1,
            ..content
        };
        buffer_cells(buf, rect)
    };
    let changed: Vec<u16> = (0..content.height)
        .filter(|&r| row(&before, r) != row(&after, r))
        .collect();
    assert_eq!(
        (
            changed,
            pool_patches(&bytes, pool),
            pool_fills(&bytes, pool)
        ),
        (vec![1, 2], vec![(1, 2)], vec![]),
        "the live rows the step changed, the patches, and the fills",
    );
}

/// A select-mode step that scrolls the stack ships the scroll, the cursor
/// anchor, and patches of the two rows it changed, and fills no page.
///
/// The step that puts the selection's head on the first row of page 1 changes
/// the last row of page 0 too, so each page takes a patch of its own.
#[test]
fn a_selection_step_that_scrolls_patches_its_two_rows() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx, pool) = selecting_stack(60);
    let rows = focused_content(&h).height;
    let crossing = (0..60).find_map(|_| {
        h.type_keys("j");
        h.stoat.render();
        let bytes = emit_raw(&mut h, &mut rx);
        let state = h.stoat.active_workspace().focused_diff_changes();
        let head = state.expect("the changes view").last_cursor_row;
        (head == Some(usize::from(rows))).then_some(bytes)
    });

    let bytes = crossing.expect("a step puts the head on page 1");
    let patches: Vec<(u64, u16, u16)> = command::decode_stream(&bytes)
        .into_iter()
        .filter_map(|command| match command {
            Command::FillRows(patch) if patch.pool == pool => {
                Some((patch.index, patch.first_row, patch.rows))
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        (pool_verbs(&bytes, pool), patches),
        (
            vec!["scroll", "cursor", "patch", "patch"],
            vec![(0, rows - 1, 1), (1, 0, 1)]
        ),
    );
}

/// A bare cursor that the terminal draws steps into the next excerpt and fills
/// no page, since the focused excerpt paints no cell either side.
#[test]
fn a_bare_step_into_the_next_excerpt_fills_nothing() {
    let (mut h, mut rx, pool) = resident_stack(TWO_FILES, MinimapMode::Off);
    emit_raw(&mut h, &mut rx);
    let steps: Vec<(usize, Vec<u64>)> = (0..6)
        .map(|_| {
            h.type_action("DiffChangesNext()");
            h.stoat.render();
            let fills = pool_fills(&emit_raw(&mut h, &mut rx), pool);
            let state = h.stoat.active_workspace().focused_diff_changes();
            (state.expect("the changes view").focused, fills)
        })
        .collect();
    assert_eq!(
        (
            steps.iter().any(|(focused, _)| *focused == 1),
            steps.iter().all(|(_, fills)| fills.is_empty())
        ),
        (true, true),
        "the focused excerpt and the fills of each step: {steps:?}",
    );
}

/// A select-mode jump patches the page its cursor left while the terminal
/// holds that page, and patches none once the page leaves the window.
///
/// The first jump moves the composite off page 0, which the window still
/// holds. The second moves the window off page 2, where the head sat.
#[test]
fn a_selection_jump_patches_the_page_it_left_while_it_is_held() {
    let (mut h, mut rx, pool) = selecting_stack(200);
    let mut jump = |keys: &str| {
        h.type_keys(keys);
        h.stoat.render();
        let bytes = emit_raw(&mut h, &mut rx);
        let state = h.stoat.active_workspace().focused_diff_changes();
        let scroll = state.expect("the changes view").scroll;
        let mut pages: Vec<u64> = pool_patches_by_page(&bytes, pool);
        pages.dedup();
        (scroll, pages)
    };
    let (near, near_pages) = jump("4 5 j");
    let (far, far_pages) = jump("1 0 0 j");

    let height = focused_content(&h).height;
    assert_eq!(
        (
            composited_pages(near as f32, height).contains(&0),
            near_pages.contains(&0),
            composited_pages(far as f32, height).contains(&2),
            far_pages
        ),
        (false, true, false, vec![]),
        "the scrolls {near} and {far}, and the pages patched after the first jump {near_pages:?}",
    );
}

/// The page index of each row patch that `bytes` gives pool `pool`, in wire
/// order.
fn pool_patches_by_page(bytes: &[u8], pool: u32) -> Vec<u64> {
    use stoatty_protocol::command::Command;

    command::decode_stream(bytes)
        .into_iter()
        .filter_map(|command| match command {
            Command::FillRows(patch) if patch.pool == pool => Some(patch.index),
            _ => None,
        })
        .collect()
}

/// A page that enters the window after a selection change fills whole with
/// that selection, so no patch follows it under the composite.
#[test]
fn a_page_entering_after_a_selection_change_fills_whole() {
    let (mut h, mut rx, pool) = selecting_stack(200);
    action_handlers::diff_changes::diff_changes_scroll(&mut h.stoat, 150);
    h.stoat.render();
    let bytes = emit_raw(&mut h, &mut rx);

    let fills = pool_fills(&bytes, pool);
    let shown = composited_pages(150.0, focused_content(&h).height);
    assert_eq!(
        (
            shown.clone().all(|page| fills.contains(&page)),
            pool_patches(&bytes, pool)
        ),
        (true, vec![]),
        "pages {shown:?} under the composite, filled {fills:?}",
    );
}

/// A rebase screen paints over the focused pane alone. The terminal under it
/// gives up its pool, or the page composites over the screen, and the
/// terminal beside it keeps its pool.
#[test]
fn a_rebase_screen_retires_only_the_terminal_pool_it_covers() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 9;
    h.type_action("SplitRight()");
    h.settle();
    let (_, covered) = terminal_in_focused_pane(&mut h, b"");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    let (_, beside) = terminal_in_focused_pane(&mut h, b"");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusRight);
    emit_raw(&mut h, &mut rx);

    h.stoat.active_workspace_mut().rebase = Some(stoat::rebase::RebaseState::new(
        PathBuf::from("/work"),
        "onto".into(),
        vec![],
    ));
    let bytes = emit_raw(&mut h, &mut rx);
    assert_eq!(
        (
            pool_lifecycle(&bytes, covered),
            pool_lifecycle(&bytes, beside)
        ),
        (vec!["drop"], vec![]),
        "the covered terminal retires its pool, and the terminal beside it keeps one"
    );
}

#[test]
fn focus_pane_by_number_reaches_and_raises_a_detached_window() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;
    h.resize(80, 24);
    h.type_action("SplitRight()");
    h.settle();
    h.type_action("DetachPane()");
    h.settle();

    let detached = h.stoat.active_workspace().panes.windowed_panes()[0].0;
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusPane { index: 1 });
    while rx.try_recv().is_ok() {}

    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusPane { index: 2 });
    assert_eq!(
        h.stoat.active_workspace().panes.focus(),
        detached,
        "FocusPane reaches the detached pane at selectable position 2"
    );
    assert!(
        drain_apc(&mut rx)
            .iter()
            .any(|c| matches!(c, Command::WindowFocus(_))),
        "focusing a detached pane raises its OS window"
    );
}

#[test]
fn detached_pane_status_badge_continues_the_split_count() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;
    h.resize(80, 24);
    h.type_action("SplitRight()");
    h.settle();
    h.type_action("DetachPane()");
    h.settle();
    let mut shows_two = |h: &mut stoat::test_harness::TestHarness| {
        h.stoat.set_focused_mode("space_pane_display".to_string());
        while rx.try_recv().is_ok() {}
        emit_smooth_scroll(&mut h.stoat);
        let mut bytes = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            bytes.extend(chunk);
        }
        bytes.windows(3).any(|w| w == b"[2]")
    };

    // The detached pane keeps the focus after the detach.
    let focused_window = shows_two(&mut h);
    let split = h
        .stoat
        .active_workspace()
        .panes
        .split_panes()
        .next()
        .map(|(id, _)| id)
        .expect("a split pane stays in the layout");
    h.stoat.active_workspace_mut().panes.set_focus(split);
    let unfocused_window = shows_two(&mut h);

    assert_eq!(
        (focused_window, unfocused_window),
        (false, true),
        "the focused window shows no badge, and from the split pane the window's badge continues the split count to 2"
    );
}

#[test]
fn the_modal_preview_is_pooled_and_retired() {
    use stoat_action::OpenFileFinder;
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/preview-pool");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs()
            .insert_file(root.join(name), b"one\ntwo\nthree\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    let preview = finder_layout(&h)
        .preview
        .expect("the test terminal is wide enough for a preview");
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::MODAL_PREVIEW,
        top: preview.y,
        left: preview.x,
        width: preview.width,
        height: preview.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the finder preview declares a pool at its preview rect"
    );

    // The pool has to stay in the active set while the modal is up, or the
    // next frame retires it out from under the open preview.
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::MODAL_PREVIEW,
        })),
        "and keeps it across a frame the modal stays open for"
    );

    h.stoat.file_finder = None;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::MODAL_PREVIEW,
        })),
        "closing the finder retires its preview pool"
    );
}

/// The whole point of the pool: a wheel over the preview has to move the
/// pool's scroll target, or the terminal has nothing to ease toward and the
/// glide paints nothing.
#[test]
fn a_wheel_over_the_preview_moves_the_pool_scroll_target() {
    use crossterm::event::{MouseEvent, MouseEventKind};
    use stoat_action::OpenFileFinder;
    use stoatty_protocol::command::Command;

    // A short glide moves within one page, so the fraction carries it. The
    // page index alone reads as standing still.
    fn scroll_targets(cmds: &[Command]) -> Vec<(u64, u16)> {
        cmds.iter()
            .filter_map(|cmd| match cmd {
                Command::Scroll(scroll)
                    if scroll.pool == stoat::pool_state::non_pane_pool::MODAL_PREVIEW =>
                {
                    Some((scroll.page, scroll.fraction))
                },
                _ => None,
            })
            .collect()
    }

    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/preview-wheel");
    let long: String = (0..400).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(root.join("a.rs"), long.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    h.stoat.drive_background();
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    let before = scroll_targets(&drain_apc(&mut rx));

    let preview = finder_layout(&h)
        .preview
        .expect("the test terminal is wide enough for a preview");
    for _ in 0..12 {
        h.stoat.update(crossterm::event::Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: preview.x + 2,
            row: preview.y + 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }));
    }
    h.settle();
    // The wheel arms a glide and the pool follows the eased offset, not the
    // jumped row, so the target only moves once the animation ticks.
    h.stoat.tick_scroll_anim(0.016);

    emit_smooth_scroll(&mut h.stoat);
    let after = scroll_targets(&drain_apc(&mut rx));
    assert!(
        after.last() > before.last(),
        "the wheel moved the pool target past {before:?}, got {after:?}"
    );
}

/// A page of the preview pool numbers a file's lines in the preview's own
/// column, as the live preview paints them, though the panes number none.
///
/// The numbers ride the page as text runs, and the text starts past the
/// column's five cells.
#[test]
fn a_preview_page_numbers_a_file_s_lines_with_the_pane_numbers_off() {
    use stoatty_protocol::command::{Command, decode_stream};

    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);
    let root = PathBuf::from("/preview-page-numbers");
    h.fake_fs()
        .insert_file(root.join("a.txt"), b"alpha\nbeta\ngamma");
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();
    h.stoat.render();

    let preview = finder_layout(&h)
        .preview
        .expect("the test terminal is wide enough for a preview");
    let bytes = emit_raw(&mut h, &mut rx);
    let payload = fill_payload(&bytes, stoat::pool_state::non_pane_pool::MODAL_PREVIEW, 0);
    let numbers: Vec<String> = decode_stream(payload)
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) => Some(run.text),
            _ => None,
        })
        .collect();
    let first_row: String = page_cells(payload, preview.width, preview.height)
        .remove(0)
        .into_iter()
        .map(|(ch, ..)| ch)
        .collect();

    assert_eq!(
        (numbers.join(" "), first_row.trim_end()),
        ("1 2 3".to_owned(), "     alpha"),
        "the page numbers the file's lines and starts its text past the column",
    );
}

#[test]
fn file_finder_list_is_pooled_and_retired() {
    use stoat_action::OpenFileFinder;
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/finder");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    let list = finder_layout(&h).list;
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::FINDER,
        top: list.y,
        left: list.x,
        width: list.width,
        height: list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the finder list declares a pool at its list rect"
    );

    h.stoat.file_finder = None;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::FINDER,
        })),
        "closing the finder retires its pool"
    );
}

/// A finder list whose labels wrap scrolls its pool by document rows.
///
/// Each of the 30 files wraps onto `h` rows at any list width. With result 10
/// selected, the window starts at the first result that keeps result 10 whole
/// at the bottom of the list, and the pool's scroll target names that result's
/// first document row, `first * h`.
#[test]
fn a_wrapped_finder_list_scrolls_its_pool_by_document_rows() {
    use stoat_action::OpenFileFinder;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let root = PathBuf::from("/wrapped");
    let stem = "x".repeat(300);
    for n in 0..30 {
        let name = format!("d/{stem}{n:02}.rs");
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let finder = h.stoat.file_finder.as_mut().expect("the finder is open");
    finder.active_core().picklist.selected = 10;
    emit_smooth_scroll(&mut h.stoat);

    let list = finder_layout(&h).list;
    let rows = 1 + 305usize.div_ceil(stoat::render::picker::label_columns(list.width) - 4);
    let first = 11 - (usize::from(list.height) / rows).max(1);
    let pool = stoat::pool_state::non_pane_pool::FINDER;
    let scroll = drain_apc(&mut rx)
        .into_iter()
        .find_map(|command| match command {
            Command::Scroll(scroll) if scroll.pool == pool => Some(scroll),
            _ => None,
        })
        .expect("the finder pool takes a scroll target");
    let height = u64::from(list.height);
    let row = scroll.page * height + (u64::from(scroll.fraction) * height + 32768) / 65536;
    assert_eq!(row, (first * rows) as u64);
}

/// The palette's argument list scrolls its pool by document rows when its
/// labels wrap, as the finder's list does.
#[test]
fn a_wrapped_argument_list_scrolls_its_pool_by_document_rows() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let root = PathBuf::from("/wrapped-arg");
    let stem = "x".repeat(300);
    for n in 0..30 {
        let name = format!("d/{stem}{n:02}.rs");
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    h.type_text(":o ");
    h.snapshot();
    let picker = h
        .stoat
        .command_palette
        .as_mut()
        .and_then(|palette| palette.arg_picker.as_mut())
        .expect("the argument picker is open");
    picker.active_core().picklist.selected = 10;
    let _ = drain_apc(&mut rx);
    emit_smooth_scroll(&mut h.stoat);

    let list = palette_arg_layout(&h).list;
    let rows = 1 + 305usize.div_ceil(stoat::render::picker::label_columns(list.width) - 4);
    let first = 11 - (usize::from(list.height) / rows).max(1);
    let pool = stoat::pool_state::non_pane_pool::PALETTE;
    let scroll = drain_apc(&mut rx)
        .into_iter()
        .find_map(|command| match command {
            Command::Scroll(scroll) if scroll.pool == pool => Some(scroll),
            _ => None,
        })
        .expect("the argument pool takes a scroll target");
    let height = u64::from(list.height);
    let row = scroll.page * height + (u64::from(scroll.fraction) * height + 32768) / 65536;
    assert_eq!(row, (first * rows) as u64);
}

/// A finder list laid out by pixels is a resident pool, whose first page
/// draws each 21 px row's text under a nudge 3 px deeper than the last, and
/// the live scene draws no text over the list.
#[test]
fn a_pixel_finder_list_fills_a_resident_pool_with_nudged_runs() {
    use stoatty_protocol::command::{Command, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_fixture::pixel_finder(40);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.render();
    let pooled = emit_raw(&mut h, &mut rx);

    let list = finder_layout(&h).list;
    let pool = stoat::pool_state::non_pane_pool::FINDER;
    let region = command::decode_stream(&pooled)
        .into_iter()
        .find_map(|command| match command {
            Command::PoolRegion(region) if region.pool == pool => Some(region),
            _ => None,
        });
    let page = command::decode_stream(fill_payload(&pooled, pool, 0));
    let nudges: Vec<[i16; 2]> = page
        .iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => Some(*offset),
            _ => None,
        })
        .take(4)
        .collect();
    let runs = page
        .iter()
        .filter(|command| matches!(command, Command::TextRun(_)))
        .count();
    let live_runs = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter(|command| match command {
            Command::TextRun(run) => {
                (list.y * 16..list.bottom() * 16).contains(&(run.row as u16))
                    && (list.x * 16..list.right() * 16).contains(&(run.col as u16))
            },
            _ => false,
        })
        .count();

    assert_eq!(
        (region, nudges, runs > 0, live_runs),
        (
            Some(PoolRegionCommand {
                pool,
                top: list.y,
                left: list.x,
                width: list.width,
                height: list.height,
                window: 0,
                kind: PoolKind::Grid,
                dim: 0,
                resident: true,
                inset: [0, 0],
            }),
            vec![[0, 1], [0, 4], [0, 7], [0, 10]],
            true,
            0,
        )
    );
}

/// The palette's command list laid out by pixels is a resident pool. Its first
/// page draws each 21 px row's tag 2 px and its text 1 px under the row's top,
/// so the nudges step 3 px deeper a row, and the live scene draws no text over
/// the list. The selected first row's box stands on the page's top, where no
/// nudge is needed.
#[test]
fn a_pixel_palette_list_fills_a_resident_pool() {
    use stoatty_protocol::command::{Command, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h.type_text(":");
    h.snapshot();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let pooled = emit_raw(&mut h, &mut rx);

    let list = {
        let palette = h
            .stoat
            .command_palette
            .as_ref()
            .expect("the palette is open");
        stoat::render::command_palette::palette_filter_layout(
            h.stoat.size(),
            palette.list_rows_hint(),
            modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::Palette),
            palette.header_rows,
            palette.doc_rows(),
        )
        .expect("the palette lays out")
        .list
    };
    let pool = stoat::pool_state::non_pane_pool::PALETTE;
    let region = command::decode_stream(&pooled)
        .into_iter()
        .find_map(|command| match command {
            Command::PoolRegion(region) if region.pool == pool => Some(region),
            _ => None,
        });
    let page = command::decode_stream(fill_payload(&pooled, pool, 0));
    let nudges: Vec<[i16; 2]> = page
        .iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => Some(*offset),
            _ => None,
        })
        .take(6)
        .collect();
    let runs = page
        .iter()
        .filter(|command| matches!(command, Command::TextRun(_)))
        .count();
    let live_runs = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter(|command| match command {
            Command::TextRun(run) => {
                (list.y * 16..list.bottom() * 16).contains(&(run.row as u16))
                    && (list.x * 16..list.right() * 16).contains(&(run.col as u16))
            },
            _ => false,
        })
        .count();

    assert_eq!(
        (region, nudges, runs > 0, live_runs),
        (
            Some(PoolRegionCommand {
                pool,
                top: list.y,
                left: list.x,
                width: list.width,
                height: list.height,
                window: 0,
                kind: PoolKind::Grid,
                dim: 0,
                resident: true,
                inset: [0, 0],
            }),
            vec![[0, 2], [0, 1], [0, 5], [0, 4], [0, 8], [0, 7]],
            true,
            0,
        )
    );
}

/// The marks of a finder list read the scopes' lists, which land after the
/// first fill, so a list that lands refills the resident pool's pages and the
/// first result ends in its `M`.
#[test]
fn a_pixel_finder_list_refills_when_its_marks_land() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_fixture::pixel_finder(3);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.render();
    let _ = emit_raw(&mut h, &mut rx);

    let finder = h.stoat.file_finder.as_mut().expect("the finder is open");
    let first = {
        let picklist = &finder.active_core_ref().picklist;
        picklist.base[picklist.filtered[0]].clone()
    };
    finder.scopes.modified_paths = vec![first];
    finder.scopes.base_generation = stoat::picker::next_generation();
    h.stoat.render();
    let pooled = emit_raw(&mut h, &mut rx);

    let list = finder_layout(&h).list;
    let pool = stoat::pool_state::non_pane_pool::FINDER;
    let marks: Vec<(i16, i16)> = command::decode_stream(fill_payload(&pooled, pool, 0))
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) if run.text == "M" => Some((run.col, run.row)),
            _ => None,
        })
        .collect();
    // The mark ends 11 px, 20 sixteenths of the 9 px cell, inside the list's
    // right edge, and one char at the test build's full-cell Caption scale
    // advances 16.
    assert_eq!(marks, [(list.width as i16 * 16 - 36, 0)]);
}

/// The `opens as` tags of a pixel list read the `data_view.open` setting,
/// which a config reload swaps, so a setting that opens csv files as Text
/// refills the finder's and the argument list's resident pools, and the csv
/// file's row draws no tag.
#[test]
fn a_pixel_list_refills_when_the_data_view_setting_changes() {
    use stoat_action::OpenFileFinder;

    let finder = data_tag_refill(stoat::pool_state::non_pane_pool::FINDER, |h| {
        action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
        h.settle();
    });
    let argument = data_tag_refill(stoat::pool_state::non_pane_pool::PALETTE, |h| {
        h.type_text(":o ");
    });

    let refilled = [
        vec!["sales", ".csv", "opens as", "table"],
        vec!["sales", ".csv"],
    ];
    assert_eq!([finder, argument], [refilled.clone(), refilled]);
}

/// The text runs of the first page of `pool`, a pixel list that `open` shows
/// over `sales.csv`, before and after the setting opens csv files as Text.
fn data_tag_refill(
    pool: u32,
    open: impl FnOnce(&mut stoat::test_harness::TestHarness),
) -> [Vec<String>; 2] {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);

    let root = PathBuf::from("/data-tag");
    h.fake_fs().insert_file(root.join("sales.csv"), b"a,b\n");
    h.stoat.active_workspace_mut().git_root = root;
    open(&mut h);
    h.snapshot();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let mut runs = |h: &mut stoat::test_harness::TestHarness| -> Vec<String> {
        let pooled = emit_raw(h, &mut rx);
        command::decode_stream(fill_payload(&pooled, pool, 0))
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some(run.text),
                _ => None,
            })
            .collect()
    };

    let tagged = runs(&mut h);
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_owned(), DataOpen::Text);
    h.stoat.render();
    [tagged, runs(&mut h)]
}

/// A pixel finder list asks one time for each declaration of its pool to have
/// a press reported with the pointer's pixel, after the region that declares
/// the pool. A terminal before protocol 41, and a session with no window
/// socket to carry the report, are not asked.
#[test]
fn a_pixel_list_asks_for_the_pixel_pointer_one_time() {
    use stoatty_protocol::command::Command;

    let pool = stoat::pool_state::non_pane_pool::FINDER;
    let emits = |protocol: u32, socket: bool| {
        let mut h = stoat::test_fixture::pixel_finder(3);
        h.stoat.stoatty_protocol = protocol;
        h.stoat.window_ipc_connected = socket;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.stoat.render();
        [emit_raw(&mut h, &mut rx), emit_raw(&mut h, &mut rx)].map(|bytes| {
            command::decode_stream(&bytes)
                .into_iter()
                .filter_map(|command| match command {
                    Command::PoolRegion(region) if region.pool == pool => Some("region"),
                    Command::PoolPointer(pointer) if pointer.pool == pool => match pointer.pixels {
                        true => Some("pixels"),
                        false => Some("cells"),
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
    };

    assert_eq!(
        [
            emits(stoatty_protocol::PROTOCOL_VERSION, true),
            emits(stoatty_protocol::DISPLAY_SCALE_PROTOCOL, true),
            emits(stoatty_protocol::PROTOCOL_VERSION, false),
        ],
        [
            [vec!["region", "pixels"], vec![]],
            [vec!["region"], vec![]],
            [vec!["region"], vec![]],
        ]
    );
}

/// The palette's argument list asks for the pixel pointer of its pool as the
/// finder's list does, when its rows lay out by pixels.
#[test]
fn a_pixel_argument_list_asks_for_the_pixel_pointer() {
    use stoatty_protocol::command::{Command, PoolPointerCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h.stoat.window_ipc_connected = true;
    let root = PathBuf::from("/pixel-argument");
    h.fake_fs().insert_file(root.join("a.rs"), b"x\n");
    h.stoat.active_workspace_mut().git_root = root;
    h.type_text(":o ");
    h.snapshot();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let pooled = emit_raw(&mut h, &mut rx);

    let asks: Vec<PoolPointerCommand> = command::decode_stream(&pooled)
        .into_iter()
        .filter_map(|command| match command {
            Command::PoolPointer(pointer) => Some(pointer),
            _ => None,
        })
        .collect();
    assert_eq!(
        asks,
        [PoolPointerCommand {
            pool: stoat::pool_state::non_pane_pool::PALETTE,
            pixels: true,
        }]
    );
}

/// A pixel finder list whose display scale changes refills its first page at
/// the new measure. At scale 2 on the 18 px cell a row stands 24 px from the
/// next, so the lines of the fourth and fifth results stand 1 and 4 logical px
/// into their cell rows, where at scale 1 they stand 10 and 13.
#[test]
fn a_pixel_finder_list_refills_at_another_scale() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_fixture::pixel_finder(5);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.render();
    let _ = emit_raw(&mut h, &mut rx);

    h.stoat.surface.display_scale = Some(2.0);
    h.stoat.render();
    let pooled = emit_raw(&mut h, &mut rx);

    let pool = stoat::pool_state::non_pane_pool::FINDER;
    let nudges: Vec<[i16; 2]> = command::decode_stream(fill_payload(&pooled, pool, 0))
        .into_iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => Some(offset),
            _ => None,
        })
        .take(5)
        .collect();
    assert_eq!(nudges, [[0, 1], [0, 4], [0, 7], [0, 1], [0, 4]]);
}

/// A pixel finder list scrolls its pool to the pixel top of its window's
/// first result, in cell rows. With result 30 selected, the window ends on it
/// and holds the `fit` results whose 21 px rows fit the list's px and one gap.
#[test]
fn a_pixel_finder_list_scrolls_by_pixels() {
    let mut h = stoat::test_fixture::pixel_finder(40);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let finder = h.stoat.file_finder.as_mut().expect("the finder is open");
    finder.active_core().picklist.selected = 30;
    h.stoat.render();
    let _ = emit_raw(&mut h, &mut rx);

    let list = finder_layout(&h).list;
    let fit = (u32::from(list.height) * 18 + 1) / 21;
    let pool = stoat::pool_state::non_pane_pool::FINDER;
    assert_eq!(
        h.stoat.surface.ledger.smooth_scroll.last_target(pool),
        Some(((31 - fit) * 21) as f32 / 18.0)
    );
}

/// A finder whose query matches nothing paints a message in place of its
/// rows. The emit then declares no list pool and retires the one the matches
/// had.
#[test]
fn a_finder_with_no_match_retires_its_list_pool() {
    use stoatty_protocol::command::{Command, PoolDropCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/finder");
    h.fake_fs().insert_file(root.join("a.rs"), b"x\n");
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();
    emit_smooth_scroll(&mut h.stoat);
    drain_apc(&mut rx);

    h.type_text("zzqxj");
    h.settle();
    emit_smooth_scroll(&mut h.stoat);
    let finder_pool: Vec<_> = drain_apc(&mut rx)
        .into_iter()
        .filter(|command| match command {
            Command::PoolRegion(region) => region.pool == stoat::pool_state::non_pane_pool::FINDER,
            Command::PoolDrop(retired) => retired.pool == stoat::pool_state::non_pane_pool::FINDER,
            _ => false,
        })
        .collect();
    assert_eq!(
        finder_pool,
        [Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::FINDER,
        })],
        "the finder pool's only command is its drop",
    );
}

/// A finder whose query matches nothing paints `no preview` in its preview's
/// cells. The emit then declares no preview pool and retires the one the
/// matches had. The 200-column harness gives the finder a preview pane.
#[test]
fn a_finder_with_no_match_retires_its_preview_pool() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(200, 50);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/finder-preview");
    h.fake_fs().insert_file(root.join("a.rs"), b"x\n");
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();
    let preview_pool = |commands: Vec<Command>| {
        commands
            .into_iter()
            .filter_map(|command| match command {
                Command::PoolRegion(region)
                    if region.pool == stoat::pool_state::non_pane_pool::MODAL_PREVIEW =>
                {
                    Some("region")
                },
                Command::PoolDrop(retired)
                    if retired.pool == stoat::pool_state::non_pane_pool::MODAL_PREVIEW =>
                {
                    Some("drop")
                },
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    emit_smooth_scroll(&mut h.stoat);
    let open = preview_pool(drain_apc(&mut rx));

    h.type_text("zzqxj");
    h.settle();
    emit_smooth_scroll(&mut h.stoat);
    assert_eq!(
        (open, preview_pool(drain_apc(&mut rx))),
        (vec!["region"], vec!["drop"]),
        "the preview pool declared with matches, then only dropped",
    );
}

/// A terminal that draws scaled pools takes the finder's preview as a resident
/// pool at Preview Scale over the preview rect, in the grid of scaled cells the
/// rect holds. The emit that declares it fills the two pages its composite
/// reads in its own batch, since the live cells under the pool are blank.
#[test]
fn a_modal_preview_declares_a_scaled_resident_pool() {
    use stoatty_protocol::command::{Command, FillCommand, PoolKind, PoolRegionCommand};

    let (mut h, mut rx) = scaled_preview_harness(stoatty_protocol::POOL_SCALE_PROTOCOL);
    let preview = finder_layout(&h)
        .preview
        .expect("the test terminal is wide enough for a preview");
    let (rows, cols) = pool::scaled_grid(preview.width, preview.height, [9, 18], 154);
    let pool = stoat::pool_state::non_pane_pool::MODAL_PREVIEW;
    let batches = emit_batches(&mut h, &mut rx);

    let region = PoolRegionCommand {
        pool,
        top: preview.y,
        left: preview.x,
        width: preview.width,
        height: preview.height,
        window: 0,
        kind: PoolKind::Scaled {
            scale: 154,
            rows,
            cols,
        },
        dim: 0,
        resident: true,
        inset: [0, 0],
    };
    let fill = |index| Command::Fill(FillCommand { pool, index });
    assert_eq!(
        batches.first().map(|batch| pool_commands(batch, pool)),
        Some(vec![Command::PoolRegion(region), fill(0), fill(1)]),
    );
}

/// A terminal below the scaled pool protocol keeps the grid preview pool, over
/// the preview rect and not resident.
#[test]
fn an_older_terminal_keeps_the_grid_preview_pool() {
    use stoatty_protocol::command::{Command, PoolKind, PoolRegionCommand};

    let (mut h, mut rx) = scaled_preview_harness(stoatty_protocol::POOL_SCALE_PROTOCOL - 1);
    let preview = finder_layout(&h)
        .preview
        .expect("the test terminal is wide enough for a preview");
    let pool = stoat::pool_state::non_pane_pool::MODAL_PREVIEW;

    let regions: Vec<Command> = pool_commands(&emit_raw(&mut h, &mut rx), pool)
        .into_iter()
        .filter(|command| matches!(command, Command::PoolRegion(_)))
        .collect();
    assert_eq!(
        regions,
        vec![Command::PoolRegion(PoolRegionCommand {
            pool,
            top: preview.y,
            left: preview.x,
            width: preview.width,
            height: preview.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        })],
    );
}

/// A selection step loads another file into the scaled preview, and the next
/// emit refills the page on show in its own batch. A grid preview holds its
/// pages at rest, but under a scaled pool the live cells are blank. The rest
/// on the first row shows no row of page 1, so page 1 keeps its fill until a
/// move reads it.
#[test]
fn a_selection_step_refills_the_scaled_preview_in_the_same_emit() {
    let (mut h, mut rx) = scaled_preview_harness(stoatty_protocol::POOL_SCALE_PROTOCOL);
    emit_raw(&mut h, &mut rx);

    h.type_keys("down");
    h.settle();
    h.stoat.render();
    let batches = emit_batches(&mut h, &mut rx);

    let pool = stoat::pool_state::non_pane_pool::MODAL_PREVIEW;
    assert_eq!(
        batches.first().map(|batch| pool_fills(batch, pool)),
        Some(vec![0]),
    );
}

/// Page 0 of the scaled preview's pool rules off its number column. One bar
/// goes down the whole page, 13 sixteenths into the cell past the four digit
/// cells.
#[test]
fn a_scaled_preview_page_rules_off_its_numbers() {
    use stoatty_protocol::command::Command;

    let (mut h, mut rx) = scaled_preview_harness(stoatty_protocol::POOL_SCALE_PROTOCOL);
    let preview = finder_layout(&h)
        .preview
        .expect("the test terminal is wide enough for a preview");
    let (rows, _) = pool::scaled_grid(preview.width, preview.height, [9, 18], 154);
    let bytes = emit_raw(&mut h, &mut rx);

    let pool = stoat::pool_state::non_pane_pool::MODAL_PREVIEW;
    let bars: Vec<_> = command::decode_stream(fill_payload(&bytes, pool, 0))
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) => Some((bar.x, bar.y, bar.width, bar.height)),
            _ => None,
        })
        .collect();
    assert_eq!(bars, vec![(77, 0, 3, rows * 16)]);
}

/// A step between two matches in one file refills the scaled preview's page,
/// and the page marks the new match's row.
///
/// Both matches sit near the file's top, so the step leaves the preview's
/// scroll at row 0, and only the mark's line tells the two pages apart. The
/// mark's bar is the one 6 sixteenths wide.
#[test]
fn a_step_between_matches_in_one_file_moves_the_preview_mark() {
    use stoat_action::OpenCodeSearch;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = stoatty_protocol::POOL_SCALE_PROTOCOL;
    h.stoat.surface.cell_pixels = Some((9, 18));
    let root = PathBuf::from("/marked-step");
    h.fake_fs()
        .insert_file(root.join("a.txt"), b"one\nneedle two\nthree\nneedle four\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenCodeSearch);
    h.type_text("needle");
    h.settle();
    h.advance_clock(debounce::CODE_SEARCH_DEBOUNCE);
    h.stoat.render();
    let first = emit_raw(&mut h, &mut rx);

    h.type_keys("down");
    h.settle();
    h.stoat.render();
    let second = emit_raw(&mut h, &mut rx);

    let pool = stoat::pool_state::non_pane_pool::MODAL_PREVIEW;
    let marks = |bytes: &[u8]| {
        command::decode_stream(fill_payload(bytes, pool, 0))
            .into_iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if bar.width == 6 => Some(bar.y),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!((marks(&first), marks(&second)), (vec![16], vec![48]));
}

/// The preview's half-page keys step by the scaled rows its render laid out,
/// which a scaled preview holds more of than its rect has grid rows.
#[test]
fn the_preview_keys_page_by_the_scaled_rows() {
    let (h, _rx) = scaled_preview_harness(stoatty_protocol::POOL_SCALE_PROTOCOL);
    let preview = finder_layout(&h)
        .preview
        .expect("the test terminal is wide enough for a preview");
    let (rows, _) = pool::scaled_grid(preview.width, preview.height, [9, 18], 154);

    assert_eq!(
        stoat::render::modal_surfaces::modal_preview_rows(&h.stoat),
        Some(rows as usize)
    );
}

/// A pixel finder at the inset protocol starts its preview's pool on the row
/// under its one-row path header, the row of the header's rule, with a top
/// inset of 5 px, and its pages hold the scaled rows under that inset. At
/// protocol 41 the header keeps two rows, and the pool starts under them with
/// no inset. So does a finder at the inset protocol whose lists keep their
/// cell rows, under a terminal that states no display scale.
#[test]
fn the_finder_preview_region_states_its_top_inset() {
    use stoat::render::picker::preview_grid;
    use stoatty_protocol::command::{Command, PoolKind};

    let pool = stoat::pool_state::non_pane_pool::MODAL_PREVIEW;
    let declared = |protocol: u32, scale: Option<f32>| {
        let (mut h, mut rx) = scaled_preview_harness(protocol);
        h.stoat.surface.display_scale = scale;
        h.stoat.render();
        let layout = finder_layout(&h);
        let header = layout.preview_header.expect("a preview header");
        let preview = layout.preview.expect("a preview beside the list");
        let region = pool_commands(&emit_raw(&mut h, &mut rx), pool)
            .into_iter()
            .find_map(|command| match command {
                Command::PoolRegion(region) => Some(region),
                _ => None,
            })
            .expect("the preview declares its pool");
        let rows = match region.kind {
            PoolKind::Scaled { rows, .. } => Some(rows),
            PoolKind::Grid | PoolKind::Terminal => None,
        };
        ((region.inset, region.top - header.y, rows), preview)
    };

    let (inset, inset_preview) = declared(stoatty_protocol::PROTOCOL_VERSION, Some(1.0));
    let (plain, plain_preview) = declared(POOL_POINTER_PROTOCOL, Some(1.0));
    let (cells, cells_preview) = declared(stoatty_protocol::PROTOCOL_VERSION, None);
    let rows = |preview, pad| preview_grid(preview, Some([9, 18]), pad).map(|(rows, _)| rows);
    assert_eq!(
        [inset, plain, cells],
        [
            ([0, 5], 1, rows(inset_preview, [0, 5, 0, 0])),
            ([0, 0], 2, rows(plain_preview, [0; 4])),
            ([0, 0], 2, rows(cells_preview, [0; 4])),
        ],
    );
}

/// A pixel pick list's preview at the inset protocol states the board's pad
/// inside its Island as its pool's inset, 12 px at the left and 4 px at the
/// top on the 9 by 18 px cell. At protocol 41 it states none.
#[test]
fn the_pick_preview_region_states_its_pad() {
    use stoatty_protocol::command::Command;

    let pool = stoat::pool_state::non_pane_pool::MODAL_PREVIEW;
    let inset = |protocol: u32| {
        let mut h = stoat::test_harness::TestHarness::with_size(120, 30);
        h.stoat.stoatty = true;
        h.stoat.stoatty_protocol = protocol;
        h.stoat.surface.cell_pixels = Some((9, 18));
        h.stoat.surface.display_scale = Some(1.0);
        h.stoat.reload_user_config(concat!(
            r#"command peek { arg f = pick("ls", preview: "cat {line}"); "#,
            r#"run = shell("cat {f}"); }"#,
        ));
        h.fake_shell.set_response(
            "ls",
            stoat::host::ShellOutput {
                stdout: b"a\nb\n".to_vec(),
                stderr: Vec::new(),
                exit_code: 0,
            },
        );
        h.type_text(":peek ");
        let _ = h.snapshot();
        h.settle();
        let _ = h.snapshot();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        command::decode_stream(&emit_raw(&mut h, &mut rx))
            .into_iter()
            .find_map(|command| match command {
                Command::PoolRegion(region) if region.pool == pool => Some(region.inset),
                _ => None,
            })
    };

    assert_eq!(
        [
            inset(stoatty_protocol::PROTOCOL_VERSION),
            inset(POOL_POINTER_PROTOCOL)
        ],
        [Some([12, 4]), Some([0, 0])],
    );
}

/// A 160 by 40 harness under a stoatty at `protocol` with 9 by 18 pixel cells,
/// its file finder open over two 120-line files and painted, and the channel
/// its emits go to.
fn scaled_preview_harness(
    protocol: u32,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = protocol;
    h.stoat.surface.cell_pixels = Some((9, 18));

    let root = PathBuf::from("/scaled-preview");
    for name in ["a.txt", "b.txt"] {
        let text: String = (1..=120).map(|n| format!("{name} line {n}\n")).collect();
        h.fake_fs().insert_file(root.join(name), text.as_bytes());
    }
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();
    h.stoat.render();
    (h, rx)
}

#[test]
fn code_search_list_is_pooled_and_retired() {
    use stoat_action::OpenCodeSearch;
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/codesearch");
    h.fake_fs().insert_file(root.join("a.rs"), b"needle\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenCodeSearch);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    let list = stoat::render::file_finder::file_finder_layout(
        size,
        (u16::MAX, u16::MAX),
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::CodeSearch),
        modal_split_share(&h.stoat.modal_split, ModalKind::CodeSearch),
    )
    .expect("code search fits the test terminal")
    .list;
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::CODE_SEARCH_LIST,
        top: list.y,
        left: list.x,
        width: list.width,
        height: list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the match list declares a pool at its list rect"
    );

    // The pool has to stay in the active set while the modal is up, or the
    // next frame retires it out from under the open list.
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::CODE_SEARCH_LIST,
        })),
        "and keeps it across a frame the modal stays open for"
    );

    h.stoat.code_search = None;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::CODE_SEARCH_LIST,
        })),
        "closing code search retires its pool"
    );
}

/// A landed scan plus a selection past the visible page refills the pool.
///
/// Both halves are load-bearing. The pool holds its refill while the scroll
/// target sits still, since the live grid paints those rows anyway, so a
/// version that never moved would also emit nothing here. Scrolling past the
/// page is what makes the deferred window observable.
#[test]
fn a_scrolled_code_search_list_refills_its_pool() {
    use stoat_action::OpenCodeSearch;
    use stoatty_protocol::command::Command;

    fn fills(cmds: &[Command]) -> Vec<u64> {
        cmds.iter()
            .filter_map(|cmd| match cmd {
                Command::Fill(fill)
                    if fill.pool == stoat::pool_state::non_pane_pool::CODE_SEARCH_LIST =>
                {
                    Some(fill.index)
                },
                _ => None,
            })
            .collect()
    }

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/codesearch-fill");
    for i in 0..200 {
        h.fake_fs()
            .insert_file(root.join(format!("f{i}.rs")), b"needle here\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenCodeSearch);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    h.type_text("needle");
    h.settle();
    h.advance_clock(debounce::CODE_SEARCH_DEBOUNCE);
    h.settle();
    let landed = h.stoat.code_search.as_ref().expect("open").matches.len();
    assert!(landed > 100, "the scan landed matches to scroll: {landed}");

    // The first display prefills the whole window, which is the state the
    // scroll arrives into.
    emit_smooth_scroll(&mut h.stoat);
    let _ = drain_apc(&mut rx);

    let finder = h.stoat.code_search.as_mut().expect("open");
    finder.selected = landed - 1;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !fills(&drain_apc(&mut rx)).is_empty(),
        "a selection past the visible page refills the pool"
    );
}

#[test]
fn symbol_finder_list_is_pooled_and_retired() {
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    stoat::test_fixture::enable_document_symbols(&h);
    let root = stoat::test_fixture::seed(&mut h, &[("main.rs", "fn one() {}\nfn two() {}\n")]);
    let path = root.join("main.rs");
    stoat::test_fixture::open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        lsp_types::DocumentSymbolResponse::Flat(vec![
            stoat::test_fixture::flat_symbol("one", path.to_str().unwrap(), 0, 3),
            stoat::test_fixture::flat_symbol("two", path.to_str().unwrap(), 1, 3),
        ]),
    );
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    let list = {
        let finder = h.stoat.symbol_finder.as_ref().expect("the finder is open");
        stoat::render::symbol_finder::symbol_finder_layout(
            size,
            finder.content_rows,
            modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::SymbolFinder),
            modal_split_share(&h.stoat.modal_split, ModalKind::SymbolFinder),
        )
        .expect("the finder fits the test terminal")
        .2
    };
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::SYMBOL_FINDER_LIST,
        top: list.y,
        left: list.x,
        width: list.width,
        height: list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the symbol list declares a pool at its list rect"
    );

    // The pool has to stay in the active set while the modal is up, or the
    // next frame retires it out from under the open list.
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::SYMBOL_FINDER_LIST,
        })),
        "and keeps it across a frame the modal stays open for"
    );

    h.stoat.symbol_finder = None;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::SYMBOL_FINDER_LIST,
        })),
        "closing the symbol finder retires its pool"
    );
}
/// The pool paints rows the live grid paints anyway, so a keystroke that
/// re-filters the list has nothing worth filling until the target moves.
///
/// Both halves are load-bearing. A pool that stopped refilling altogether
/// would satisfy the first assertion, so the second moves the selection past
/// the visible page and requires the deferred window back.
#[test]
fn typing_in_the_finder_defers_its_pool_refill_until_the_list_scrolls() {
    use stoat_action::OpenFileFinder;
    use stoatty_protocol::command::Command;

    fn finder_fills(cmds: &[Command]) -> Vec<u64> {
        cmds.iter()
            .filter_map(|cmd| match cmd {
                Command::Fill(fill) if fill.pool == stoat::pool_state::non_pane_pool::FINDER => {
                    Some(fill.index)
                },
                _ => None,
            })
            .collect()
    }

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/holdfinder");
    for i in 0..200 {
        h.fake_fs()
            .insert_file(root.join(format!("a{i}.rs")), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    // The first display prefills the whole window, which is the state a
    // keystroke arrives into.
    emit_smooth_scroll(&mut h.stoat);
    let _ = drain_apc(&mut rx);

    h.type_text("a");
    h.settle();
    emit_smooth_scroll(&mut h.stoat);
    let typed = finder_fills(&drain_apc(&mut rx));
    assert!(
        typed.is_empty(),
        "a keystroke into a resting finder fills no page, got {typed:?}"
    );

    // Selecting past the visible page moves the scroll target, which is
    // where the deferred content change applies.
    let list_height = finder_layout(&h).list.height as usize;
    h.stoat
        .file_finder
        .as_mut()
        .expect("the finder is open")
        .active_core()
        .picklist
        .selected = list_height;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !finder_fills(&drain_apc(&mut rx)).is_empty(),
        "the deferred window fills once the list scrolls"
    );
}

/// The finder's selected row draws as one rounded box in the live frame, with
/// 4 px corners and no accent bar. The pool page that holds the row captures
/// no panel, so it keeps the accent bar at the row's first cell.
#[test]
fn the_finder_rounds_its_live_selected_row_and_keeps_the_bar_on_its_page() {
    use stoat::{
        render::picker::test_support::{rounded_row_boxes, row_boxes},
        theme::scope,
    };
    use stoat_action::OpenFileFinder;
    use stoatty_protocol::command::{BarCommand, Command};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/finder-bar");
    for name in ["a.rs", "b.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    let list = finder_layout(&h).list;
    let bar = |col: u16, row: u16| BarCommand {
        x: col as i16 * 16,
        y: row as i16 * 16,
        width: 3,
        height: 16,
        color: [0x7f, 0xb0, 0xff],
        occludes: false,
        hatch: None,
        radius: 0,
        corners: 0,
    };
    // The header's hairline and the footer's rule start at the list's column
    // too, above and below the list, so only the bars on the list's rows count.
    let list_bars = |bytes: &[u8], col: u16, (top, bottom): (u16, u16)| -> Vec<BarCommand> {
        let rows = top as i16 * 16..bottom as i16 * 16;
        command::decode_stream(bytes)
            .into_iter()
            .filter_map(|cmd| match cmd {
                Command::Bar(found) if found.x == col as i16 * 16 && rows.contains(&found.y) => {
                    Some(found)
                },
                _ => None,
            })
            .collect()
    };

    let select =
        stoat::theme_colors::style_rgb(h.stoat.theme.list_selected(scope::UI_SELECTION).bg)
            .expect("an RGB select fill");

    h.stoat.render();
    let live = h.stoat.surface.apc_scene.all_bytes();
    let pooled = emit_raw(&mut h, &mut rx);
    let page = fill_payload(&pooled, stoat::pool_state::non_pane_pool::FINDER, 0);

    assert_eq!(
        (
            list_bars(&live, list.x, (list.y, list.bottom())),
            row_boxes(&live, Rect::new(list.x, list.y, list.width, 1)),
            list_bars(page, 0, (0, list.height)),
        ),
        (Vec::new(), rounded_row_boxes(select), vec![bar(0, 0)],),
        "the live row is one rounded box with no bar, and the page keeps one bar at its origin",
    );
}

#[test]
fn finder_pool_region_spans_the_full_window_over_the_band() {
    use stoat_action::OpenFileFinder;
    use stoatty_protocol::command::{Command, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/bandfinder");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);

    // Paint one frame so the single-minimap band is stamped. Single is the
    // default mode and the test terminal is wide enough to reserve the strip.
    h.snapshot();
    assert_ne!(
        h.stoat.layout_size(),
        h.stoat.size(),
        "the single-minimap band must be reserved so the test proves the modal ignores it"
    );
    let _ = drain_apc(&mut rx);

    emit_smooth_scroll(&mut h.stoat);
    let list = finder_layout(&h).list;
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::FINDER,
        top: list.y,
        left: list.x,
        width: list.width,
        height: list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the finder pool spans the full window even with the band reserved, so the modal takes precedence over the strip"
    );
}

#[test]
fn palette_list_is_pooled_and_retired() {
    use stoat_action::OpenCommandPalette;
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    action_handlers::dispatch(&mut h.stoat, &OpenCommandPalette);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    let (rows, zoom, header_rows, doc_rows) = palette_sizing(&h);
    let list = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal")
    .list;
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::PALETTE,
        top: list.y,
        left: list.x,
        width: list.width,
        height: list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the palette list declares a pool at its list rect"
    );

    h.stoat.command_palette = None;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::PALETTE,
        })),
        "closing the palette retires its pool"
    );
}

#[test]
fn palette_arg_list_is_pooled_and_retired() {
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/argpool");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    // Typing `:o ` opens the palette and installs the Files arg picker. The
    // snapshot drives drive_background so the picker is live before emit.
    h.type_text(":o ");
    h.snapshot();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    let _ = drain_apc(&mut rx);

    emit_smooth_scroll(&mut h.stoat);
    let list = palette_arg_layout(&h).list;
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::PALETTE,
        top: list.y,
        left: list.x,
        width: list.width,
        height: list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the arg-picker list declares a pool at its list rect"
    );

    h.stoat.command_palette = None;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::PALETTE,
        })),
        "closing the palette retires its pool"
    );
}

/// A pooled page of the `:o` list ends the row of a modified file in the `M`
/// mark, as the live list does. The row of an unchanged file ends blank.
#[test]
fn a_file_argument_page_marks_its_modified_rows() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let root = PathBuf::from("/marked-arg");
    for name in ["a.rs", "b.rs"] {
        h.fake_fs().insert_file(root.join(name), b"v1\n");
    }
    h.stoat.active_workspace_mut().git_root = root.clone();
    h.fake_git()
        .add_repo(&root)
        .with_fs(h.fake_fs())
        .head_file("a.rs", "v1\n")
        .modified("b.rs", "v1\n", "v2\n");
    h.type_text(":o ");
    h.settle();
    h.snapshot();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    let list = palette_arg_layout(&h).list;
    let bytes = emit_raw(&mut h, &mut rx);
    let page = fill_payload(&bytes, stoat::pool_state::non_pane_pool::PALETTE, 0);
    let rows: Vec<(String, char)> = page_cells(page, list.width, list.height)
        .into_iter()
        .filter_map(|row| {
            let (&(mark, _, _), label) = row.split_last()?;
            let label: String = label.iter().map(|&(ch, _, _)| ch).collect();
            let label = label.trim().to_owned();
            (!label.is_empty()).then_some((label, mark))
        })
        .collect();
    assert_eq!(rows, [("a.rs".to_owned(), ' '), ("b.rs".to_owned(), 'M')]);
}

/// A Cmd Line that wraps onto a second row lowers the argument list's pool
/// with the list. The region keeps its columns, starts one row lower, and is
/// one row shorter.
#[test]
fn the_palette_pool_follows_a_wrapped_header() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/wrappool");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;

    let (one_rows, one) = typed_palette_region(&mut h, &mut rx, ":o a");
    let (two_rows, two) = typed_palette_region(&mut h, &mut rx, &" ".repeat(80));
    assert_eq!(
        (
            (one_rows, two_rows),
            (two.left, two.width),
            two.top,
            two.height
        ),
        ((1, 2), (one.left, one.width), one.top + 1, one.height - 1),
    );
}

/// A Cmd Line that wraps onto a second row lowers the command list's pool
/// with the list. The region keeps its columns and its height and starts one
/// row lower, because the doc region under the list gives up the row.
#[test]
fn the_command_list_pool_follows_a_wrapped_header() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let (one_rows, one) = typed_palette_region(&mut h, &mut rx, ":");
    let query = format!("{}q", " ".repeat(50));
    let (two_rows, two) = typed_palette_region(&mut h, &mut rx, &query);
    assert_eq!(
        (
            (one_rows, two_rows),
            (two.left, two.width, two.height),
            two.top
        ),
        ((1, 2), (one.left, one.width, one.height), one.top + 1),
    );
}

/// The rows of the palette's header and the pool region that the palette's
/// list declares, after `text` types into `h` and a frame paints.
fn typed_palette_region(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    text: &str,
) -> (u16, PoolRegionCommand) {
    use stoatty_protocol::command::Command;

    h.type_text(text);
    h.settle();
    h.snapshot();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    let _ = drain_apc(rx);

    emit_smooth_scroll(&mut h.stoat);
    let region = drain_apc(rx)
        .into_iter()
        .find_map(|command| match command {
            Command::PoolRegion(region)
                if region.pool == stoat::pool_state::non_pane_pool::PALETTE =>
            {
                Some(region)
            },
            _ => None,
        })
        .expect("the palette's list declares its pool");
    let palette = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette is open");
    (palette.header_rows, region)
}

#[test]
fn palette_filter_to_arg_flip_repools() {
    use stoat_action::OpenCommandPalette;
    use stoatty_protocol::command::{Command, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/argflip");
    for name in ["a.rs", "b.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;

    // Filter mode holds the PALETTE pool through the command list.
    action_handlers::dispatch(&mut h.stoat, &OpenCommandPalette);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    emit_smooth_scroll(&mut h.stoat);
    let _ = drain_apc(&mut rx);

    // Flipping to arg mode re-declares the same pool at the arg-list rect.
    h.type_text("o ");
    h.snapshot();
    h.stoat.active_workspace_mut().layout(size);
    emit_smooth_scroll(&mut h.stoat);

    let arg_list = palette_arg_layout(&h).list;
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::PALETTE,
        top: arg_list.y,
        left: arg_list.x,
        width: arg_list.width,
        height: arg_list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "flipping filter to arg mode re-declares the pool at the arg-list rect"
    );
}

/// A grouped palette's pooled list prints each command by its subcommand
/// token, as the live list does. The root sits in a repository, because the
/// Active scope lists the git group only inside one.
#[test]
fn a_grouped_palette_pool_prints_subcommand_tokens() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    h.fake_git().add_repo("/repo");
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    h.type_text(":git ");
    h.snapshot();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    emit_smooth_scroll(&mut h.stoat);

    let raw: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    let text = String::from_utf8_lossy(&raw);
    let short = stoat_action::registry::lookup_alias("git log")
        .expect("git log is a command")
        .def
        .short_desc();
    assert_eq!(
        (text.contains(short), text.contains("git log")),
        (true, false)
    );
}

/// The pooled `action` list prints each action's PascalCase name and the keys
/// bound to it beside its description, as the live list does.
#[test]
fn the_action_list_pool_prints_pascal_case_names_and_keys() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    h.type_text(":action keep-selections");
    h.snapshot();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    emit_smooth_scroll(&mut h.stoat);

    let raw: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    let text = String::from_utf8_lossy(&raw);
    let short = stoat_action::registry::lookup("KeepSelections")
        .expect("KeepSelections is registered")
        .def
        .short_desc();
    assert_eq!(
        [short, "KeepSelections", "A-k \u{b7} v A-k"].map(|part| text.contains(part)),
        [true; 3],
    );
}

/// A walk of the palette history retires the palette's pool, because History
/// draws on the live grid with no pool.
#[test]
fn history_retires_the_palette_pool() {
    use stoatty_protocol::command::{Command, PoolDropCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.active_workspace_mut().palette_history =
        stoat::input_history::InputHistory::from_entries(vec!["pwd".to_string()]);
    let mut emitted = |h: &mut stoat::test_harness::TestHarness, keys: &str| {
        h.type_text(keys);
        h.snapshot();
        let size = h.stoat.size();
        h.stoat.active_workspace_mut().layout(size);
        emit_smooth_scroll(&mut h.stoat);
        drain_apc(&mut rx)
    };

    let opened = emitted(&mut h, ":");
    h.type_keys("up");
    let walked = emitted(&mut h, "");

    let palette = stoat::pool_state::non_pane_pool::PALETTE;
    let declares = |commands: &[Command]| {
        commands
            .iter()
            .any(|command| matches!(command, Command::PoolRegion(region) if region.pool == palette))
    };
    let drop = Command::PoolDrop(PoolDropCommand { pool: palette });
    assert_eq!(
        (declares(&opened), declares(&walked), walked.contains(&drop)),
        (true, false, true),
    );
}

/// Pixel History passes the palette's pool to a region with no page over
/// History's list. The region drops the list's pages, then asks for the pixel
/// pointer, and the next frame sends nothing for it. A terminal before
/// protocol 41 and a session with no window socket to carry the report get no
/// region, so the walk retires the pool.
#[test]
fn a_pixel_history_declares_a_pointer_region_with_no_page() {
    use stoatty_protocol::command::{
        Command, PoolDropCommand, PoolKind, PoolPointerCommand, PoolRegionCommand,
    };

    let pool = stoat::pool_state::non_pane_pool::PALETTE;
    let walked = |protocol: u32, socket: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.stoatty_protocol = protocol;
        h.stoat.surface.cell_pixels = Some((9, 18));
        h.stoat.surface.display_scale = Some(1.0);
        h.stoat.window_ipc_connected = socket;
        h.stoat.active_workspace_mut().palette_history =
            stoat::input_history::InputHistory::from_entries(vec!["pwd".to_string()]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.type_text(":");
        h.snapshot();
        emit_raw(&mut h, &mut rx);
        h.type_keys("up");
        h.snapshot();

        let palette_commands = |bytes: &[u8]| {
            command::decode_stream(bytes)
                .into_iter()
                .filter(|command| match command {
                    Command::PoolRegion(region) => region.pool == pool,
                    Command::PoolDrop(drop) => drop.pool == pool,
                    Command::PoolPointer(pointer) => pointer.pool == pool,
                    Command::Fill(fill) | Command::FillDecorations(fill) => fill.pool == pool,
                    _ => false,
                })
                .collect::<Vec<_>>()
        };
        let body = h
            .stoat
            .command_palette
            .as_ref()
            .and_then(|p| p.history_body);
        let first = palette_commands(&emit_raw(&mut h, &mut rx));
        let second = palette_commands(&emit_raw(&mut h, &mut rx));
        (body, first, second)
    };

    let pointer = walked(stoatty_protocol::PROTOCOL_VERSION, true);
    let body = pointer.0.expect("History lays its rows out by pixels");
    let region = PoolRegionCommand {
        pool,
        top: body.y,
        left: body.x,
        width: body.width,
        height: body.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    let drop = Command::PoolDrop(PoolDropCommand { pool });
    assert_eq!(
        [
            pointer,
            walked(stoatty_protocol::DISPLAY_SCALE_PROTOCOL, true),
            walked(stoatty_protocol::PROTOCOL_VERSION, false),
        ],
        [
            (
                Some(body),
                vec![
                    drop.clone(),
                    Command::PoolRegion(region),
                    Command::PoolPointer(PoolPointerCommand { pool, pixels: true }),
                ],
                Vec::new(),
            ),
            (Some(body), vec![drop.clone()], Vec::new()),
            (Some(body), vec![drop], Vec::new()),
        ],
    );
}

/// A Run pane at the board's pixels declares a region with no page in its own
/// pool over the rect of its paint, then asks for the pixel pointer, and the
/// next frame sends nothing for the pool. A Run pane on its cells, under a
/// terminal before the ink protocol, declares none, and so does a session
/// with no window socket to carry the report.
#[test]
fn a_pixel_run_pane_declares_its_pointer_region() {
    let emits = |protocol: u32, socket: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.stoatty_protocol = protocol;
        h.stoat.surface.cell_pixels = Some((9, 18));
        h.stoat.surface.display_scale = Some(1.0);
        h.stoat.window_ipc_connected = socket;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.open_run();
        h.snapshot();
        focused_pool_frames(&mut h, &mut rx)
    };

    let (pool, area, pixels) = emits(stoatty_protocol::PROTOCOL_VERSION, true);
    let (.., cells) = emits(stoatty_protocol::INK_PROTOCOL - 1, true);
    let (.., socketless) = emits(stoatty_protocol::PROTOCOL_VERSION, false);
    assert_eq!(
        [pixels, cells, socketless],
        [
            declared_pointer(pool, area),
            [Vec::new(), Vec::new()],
            [Vec::new(), Vec::new()],
        ],
    );
}

/// A table at the boards' pixels declares a region with no page in its pane's
/// pool over the pane's whole area, then asks for the pixel pointer, and the
/// next frame sends nothing for the pool. A database's table takes in its
/// catalog panel beside it the same way. A table in cells, under a terminal
/// before the ink protocol, declares none, and so does a session with no
/// window socket to carry the report.
#[test]
fn a_pixel_table_pane_declares_its_pointer_region() {
    let (config, _) = stoat_config::parse(app::DEFAULT_KEYMAP);
    let theme = Arc::new(
        stoat::theme::Theme::from_config(&config.expect("the config parses"), "ermine_night")
            .expect("the theme loads"),
    );
    let emits = |protocol: u32, socket: bool, catalog: bool| {
        let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
        h.stoat.theme = theme.clone();
        h.stoat.stoatty_protocol = protocol;
        h.stoat.surface.cell_pixels = Some((9, 18));
        h.stoat.surface.display_scale = Some(1.0);
        h.stoat.window_ipc_connected = socket;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        let path = match catalog {
            true => {
                let path = h.write_file("stoat.duckdb", "");
                h.fake_duck
                    .seed(&path, &catalog_sql())
                    .expect("the database seeds");
                path
            },
            false => h.write_file("sales.csv", SALES_CSV),
        };
        h.open_file(&path);
        h.settle();
        h.snapshot();
        focused_pool_frames(&mut h, &mut rx)
    };

    let (pool, area, pixels) = emits(stoatty_protocol::PROTOCOL_VERSION, true, false);
    let (.., cells) = emits(stoatty_protocol::INK_PROTOCOL - 1, true, false);
    let (.., socketless) = emits(stoatty_protocol::PROTOCOL_VERSION, false, false);
    let (catalog_pool, catalog_area, beside) =
        emits(stoatty_protocol::PROTOCOL_VERSION, true, true);
    assert_eq!(
        [pixels, cells, socketless, beside],
        [
            declared_pointer(pool, area),
            [Vec::new(), Vec::new()],
            [Vec::new(), Vec::new()],
            declared_pointer(catalog_pool, catalog_area),
        ],
    );
}

/// The pool and the area of `h`'s focused pane, and the commands for the pool
/// in each of the next two frames that `h` emits.
fn focused_pool_frames(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) -> (u32, Rect, [Vec<command::Command>; 2]) {
    use stoatty_protocol::command::Command;

    let (pool, area) = {
        let ws = h.stoat.active_workspace();
        let pane = ws.panes.pane(ws.panes.focus());
        (pane.index, pane.area)
    };
    let pane_commands = |bytes: &[u8]| {
        command::decode_stream(bytes)
            .into_iter()
            .filter(|command| match command {
                Command::PoolRegion(region) => region.pool == pool,
                Command::PoolPointer(pointer) => pointer.pool == pool,
                Command::Fill(fill) | Command::FillDecorations(fill) => fill.pool == pool,
                _ => false,
            })
            .collect::<Vec<_>>()
    };

    let first = pane_commands(&emit_raw(h, rx));
    let second = pane_commands(&emit_raw(h, rx));
    (pool, area, [first, second])
}

/// The two frames of a pane whose paint declares a region with no page in pool
/// `pool` over `area` and asks for the pixel pointer, and then sends nothing
/// for the pool.
fn declared_pointer(pool: u32, area: Rect) -> [Vec<command::Command>; 2] {
    use stoatty_protocol::command::{Command, PoolPointerCommand};

    let region = PoolRegionCommand {
        pool,
        top: area.y,
        left: area.x,
        width: area.width,
        height: area.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    [
        vec![
            Command::PoolRegion(region),
            Command::PoolPointer(PoolPointerCommand { pool, pixels: true }),
        ],
        Vec::new(),
    ]
}

/// A tray at the board's pixels declares a region with no page in the tray's
/// pool, over the band's two rows from the first cell of its first chip to the
/// last cell of its last, then asks for the pixel pointer, and the next frame
/// sends nothing for the pool. A tray in cells declares none, and so do a
/// terminal before the pool pointer and a session with no window socket.
#[test]
fn the_tray_declares_its_pointer_region() {
    use stoatty_protocol::command::{Command, PoolKind, PoolPointerCommand, PoolRegionCommand};

    let pool = stoat::pool_state::non_pane_pool::JOB_TRAY;
    let emits = |protocol: u32, cell: Option<(u16, u16)>, socket: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.stoatty_protocol = protocol;
        h.stoat.surface.cell_pixels = cell;
        h.stoat.surface.display_scale = Some(1.0);
        h.stoat.window_ipc_connected = socket;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.push_job("sleep 30");
        h.push_job("sleep 31");
        h.snapshot();

        let tray_commands = |bytes: &[u8]| {
            command::decode_stream(bytes)
                .into_iter()
                .filter(|command| match command {
                    Command::PoolRegion(region) => region.pool == pool,
                    Command::PoolPointer(pointer) => pointer.pool == pool,
                    _ => false,
                })
                .collect::<Vec<_>>()
        };
        let first = tray_commands(&emit_raw(&mut h, &mut rx));
        let second = tray_commands(&emit_raw(&mut h, &mut rx));
        [first, second]
    };

    let version = stoatty_protocol::PROTOCOL_VERSION;
    let before_pointer = POOL_POINTER_PROTOCOL - 1;
    let region = PoolRegionCommand {
        pool,
        top: 0,
        left: 47,
        width: 33,
        height: 2,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert_eq!(
        [
            emits(version, Some((9, 18)), true),
            emits(version, None, true),
            emits(before_pointer, Some((9, 18)), true),
            emits(version, Some((9, 18)), false),
        ],
        [
            [
                vec![
                    Command::PoolRegion(region),
                    Command::PoolPointer(PoolPointerCommand { pool, pixels: true }),
                ],
                Vec::new(),
            ],
            [Vec::new(), Vec::new()],
            [Vec::new(), Vec::new()],
            [Vec::new(), Vec::new()],
        ],
    );
}

/// A Job List at the board's pixels declares a region with no page in the
/// list's pool over the rows under its column header, then asks for the pixel
/// pointer, and the next frame sends nothing for the pool. One row's Island
/// takes 2 rows, so the box is 7 rows from row 5 and the row under the header
/// is row 9. A list on its cells declares none, and so do a terminal before
/// the pool pointer and a session with no window socket.
#[test]
fn the_job_list_declares_its_pointer_region() {
    use stoatty_protocol::command::{Command, PoolKind, PoolPointerCommand, PoolRegionCommand};

    let pool = stoat::pool_state::non_pane_pool::JOB_LIST;
    let emits = |protocol: u32, cell: Option<(u16, u16)>, socket: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.stoatty_protocol = protocol;
        h.stoat.surface.cell_pixels = cell;
        h.stoat.surface.display_scale = Some(1.0);
        h.stoat.window_ipc_connected = socket;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.push_job("sleep 30");
        h.type_keys("escape space J j");
        h.snapshot();

        let list_commands = |bytes: &[u8]| {
            command::decode_stream(bytes)
                .into_iter()
                .filter(|command| match command {
                    Command::PoolRegion(region) => region.pool == pool,
                    Command::PoolPointer(pointer) => pointer.pool == pool,
                    _ => false,
                })
                .collect::<Vec<_>>()
        };
        let first = list_commands(&emit_raw(&mut h, &mut rx));
        let second = list_commands(&emit_raw(&mut h, &mut rx));
        [first, second]
    };

    let version = stoatty_protocol::PROTOCOL_VERSION;
    let region = PoolRegionCommand {
        pool,
        top: 9,
        left: 3,
        width: 74,
        height: 1,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert_eq!(
        [
            emits(version, Some((9, 18)), true),
            emits(version, None, true),
            emits(POOL_POINTER_PROTOCOL - 1, Some((9, 18)), true),
            emits(version, Some((9, 18)), false),
        ],
        [
            [
                vec![
                    Command::PoolRegion(region),
                    Command::PoolPointer(PoolPointerCommand { pool, pixels: true }),
                ],
                Vec::new(),
            ],
            [Vec::new(), Vec::new()],
            [Vec::new(), Vec::new()],
            [Vec::new(), Vec::new()],
        ],
    );
}

/// A pixel pick list draws on the live grid with no page, so the palette's
/// pool declares a region with no page over the list and asks for the pixel
/// pointer, which a press on the list reads.
#[test]
fn a_pixel_pick_list_declares_its_pointer_region() {
    let (commands, expected) = arg_list_pointer(
        r#"command peek { arg f = pick("ls"); run = shell("cat {f}"); }"#,
        ("ls", b"a\nb\nc\n"),
        ":peek ",
    );
    assert_eq!(commands, expected);
}

/// A pixel `cli` list declares the palette's pointer region over its list, as
/// a pick list does.
#[test]
fn a_pixel_cli_list_declares_its_pointer_region() {
    let (commands, expected) = arg_list_pointer(
        r#"command rg = cli("rg", output: notify);"#,
        ("rg --help", stoat::cli_spec::RG_HELP.as_bytes()),
        ":rg -",
    );
    assert_eq!(commands, expected);
}

/// The commands of the palette's pool that one emit sends once a pixel palette
/// with the config `source` shows the argument list that `typed` opens, where
/// the fake shell answers `line` with `stdout`, and the commands that declare
/// a pointer region over that list.
fn arg_list_pointer(
    source: &str,
    (line, stdout): (&str, &[u8]),
    typed: &str,
) -> (Vec<command::Command>, [command::Command; 2]) {
    use stoatty_protocol::command::{Command, PoolKind, PoolPointerCommand, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::with_size(120, 30);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h.stoat.window_ipc_connected = true;
    h.stoat.reload_user_config(source);
    h.fake_shell.set_response(
        line,
        stoat::host::ShellOutput {
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.type_text(typed);
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let pool = stoat::pool_state::non_pane_pool::PALETTE;
    let list = stoat::render::modal_surfaces::boxed_modal_surfaces(&h.stoat)
        .expect("the palette is open")
        .list;
    let commands: Vec<Command> = command::decode_stream(&emit_raw(&mut h, &mut rx))
        .into_iter()
        .filter(|command| match command {
            Command::PoolRegion(region) => region.pool == pool,
            Command::PoolPointer(pointer) => pointer.pool == pool,
            Command::PoolDrop(drop) => drop.pool == pool,
            Command::Fill(fill) | Command::FillDecorations(fill) => fill.pool == pool,
            _ => false,
        })
        .collect();
    let region = PoolRegionCommand {
        pool,
        top: list.y,
        left: list.x,
        width: list.width,
        height: list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    let expected = [
        Command::PoolRegion(region),
        Command::PoolPointer(PoolPointerCommand { pool, pixels: true }),
    ];
    (commands, expected)
}

#[test]
fn completion_popup_is_pooled_and_retired() {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    let item = |label: &str| CompletionItem {
        label: label.into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: stoat::completion::unused_replace_range(),
        insert_text: label.into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    };
    h.stoat.pending_completion = Some(CompletionPopup::showing(vec![
        item("alpha"),
        item("beta"),
        item("gamma"),
    ]));

    emit_smooth_scroll(&mut h.stoat);
    let (_, layout) = stoat::render::completion::completion_popup_layout(&mut h.stoat)
        .expect("the popup anchors in the test terminal");
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::COMPLETION,
        top: layout.inner.y,
        left: layout.inner.x,
        width: layout.inner.width,
        height: layout.inner.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the completion popup declares a pool at its inner rect"
    );

    h.stoat.pending_completion = None;
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::COMPLETION,
        })),
        "closing the popup retires its pool"
    );
}

#[test]
fn help_list_and_detail_are_pooled_and_retired() {
    use stoat_action::OpenHelp;
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    action_handlers::dispatch(&mut h.stoat, &OpenHelp);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);
    let layout = help_layout(&h);
    let list = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::HELP_LIST,
        top: layout.list.y,
        left: layout.list.x,
        width: layout.list.width,
        height: layout.list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    let detail = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::HELP_DETAIL,
        top: layout.detail.y,
        left: layout.detail.x,
        width: layout.detail.width,
        height: layout.detail.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.contains(&Command::PoolRegion(list)),
        "the help list declares a pool at its rect"
    );
    assert!(
        cmds.contains(&Command::PoolRegion(detail)),
        "the help detail declares a pool at its rect"
    );

    h.stoat.help = None;
    emit_smooth_scroll(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::HELP_LIST,
        })),
        "closing help retires the list pool"
    );
    assert!(
        cmds.contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::HELP_DETAIL,
        })),
        "closing help retires the detail pool"
    );
}

/// The fake `/work` repo, added on first use.
fn work_repo(h: &mut stoat::test_harness::TestHarness) -> Arc<dyn stoat::host::GitRepo> {
    let path = std::path::Path::new("/work");
    h.stoat.git_host.discover(path).unwrap_or_else(|| {
        h.fake_git.add_repo("/work");
        h.stoat
            .git_host
            .discover(path)
            .expect("the repo was just added")
    })
}

/// Show a commits list over the `/work` repo in the focused pane.
fn open_commits_list(h: &mut stoat::test_harness::TestHarness) {
    use stoat::commit_list::CommitListState;

    let repo = work_repo(h);
    let ws = h.stoat.active_workspace_mut();
    let focus = ws.panes.focus();
    let mut state = CommitListState::new(PathBuf::from("/work"), repo, 0);
    state.covered = Some(ws.panes.pane(focus).view.clone());
    let list = ws.commit_lists.insert(state);
    ws.panes.pane_mut(focus).view = View::Commits(list);
}

/// `count` commits of one linear history, newest first.
fn numbered_commits(count: usize) -> Vec<stoat::host::CommitInfo> {
    let sha = |i: usize| format!("{i:040x}");
    (0..count)
        .map(|i| stoat::host::CommitInfo {
            sha: sha(i),
            short_sha: sha(i)[33..].to_string(),
            summary: format!("commit {i}"),
            author_name: "test".into(),
            author_email: "t@t".into(),
            time: 0,
            parents: (i + 1 < count).then(|| sha(i + 1)).into_iter().collect(),
        })
        .collect()
}

#[test]
fn commits_list_is_pooled_and_retired() {
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    open_commits_list(&mut h);

    emit_smooth_scroll(&mut h.stoat);
    let focused = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let list = stoat::render::commits::commits_list_rect(focused, h.stoat.commits_split)
        .expect("the commits list fits the test terminal");
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::COMMITS,
        top: list.y,
        left: list.x,
        width: list.width,
        height: list.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    let bytes = rx
        .try_recv()
        .expect("the commits overlay emits an APC batch");
    assert!(
        command::decode_stream(&bytes).contains(&Command::PoolRegion(expected)),
        "the commits list declares a pool at its list rect"
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseCommits);
    emit_smooth_scroll(&mut h.stoat);
    let bytes = rx.try_recv().expect("leaving commits emits a drop");
    assert!(
        command::decode_stream(&bytes).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::COMMITS,
        })),
        "leaving commits mode retires its pool"
    );
}

/// The list pages paint the selection highlight, so a step that scrolls the
/// finder refills the page the selection leaves and the page it enters.
#[test]
fn a_one_row_scroll_of_the_finder_refills_its_pool() {
    use stoat_action::OpenFileFinder;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let root = PathBuf::from("/stepfinder");
    for i in 0..200 {
        h.fake_fs()
            .insert_file(root.join(format!("a{i}.rs")), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    emit_raw(&mut h, &mut rx);

    let list_height = finder_layout(&h).list.height as usize;
    h.stoat
        .file_finder
        .as_mut()
        .expect("the finder is open")
        .active_core()
        .picklist
        .selected = list_height;
    assert_eq!(
        pool_fills(
            &emit_raw(&mut h, &mut rx),
            stoat::pool_state::non_pane_pool::FINDER
        ),
        [0, 1],
        "the step refills the page the selection leaves and the page it enters"
    );
}

/// The help list holds nothing at rest, so a selection step refills the page
/// that holds the highlight, and only that page.
#[test]
fn a_help_selection_step_refills_the_list_pool() {
    use stoat_action::OpenHelp;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    action_handlers::dispatch(&mut h.stoat, &OpenHelp);
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    emit_raw(&mut h, &mut rx);

    h.stoat
        .help
        .as_mut()
        .expect("help is open")
        .move_selection(1);
    assert_eq!(
        pool_fills(
            &emit_raw(&mut h, &mut rx),
            stoat::pool_state::non_pane_pool::HELP_LIST
        ),
        [0],
        "a step inside the first page refills that page alone"
    );
}

/// A selection step inside the first page of the commits list refills that
/// page alone, not the whole buffered window.
#[test]
fn a_commits_selection_step_refills_one_page() {
    fn list(h: &mut stoat::test_harness::TestHarness) -> &mut stoat::commit_list::CommitListState {
        h.stoat
            .active_workspace_mut()
            .focused_commits_mut()
            .expect("the list is open")
    }

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    open_commits_list(&mut h);
    list(&mut h).commits = numbered_commits(200);
    list(&mut h).reached_end = true;
    emit_raw(&mut h, &mut rx);

    list(&mut h).selected = 1;
    assert_eq!(
        pool_fills(
            &emit_raw(&mut h, &mut rx),
            stoat::pool_state::non_pane_pool::COMMITS
        ),
        [0],
        "a step inside the first page refills that page alone"
    );
}

/// A selection step inside the first page of the commit picker refills that
/// page alone, not the whole buffered window.
#[test]
fn a_commit_picker_step_refills_one_page() {
    use stoat::commit_picker::{CommitPicker, CommitPickerRole};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let repo = work_repo(&mut h);
    let executor = h.stoat.executor.clone();
    let mut picker = CommitPicker::new(
        h.stoat.active_workspace_mut(),
        executor,
        CommitPickerRole::Browse,
        PathBuf::from("/work"),
        repo,
        String::new(),
        0,
    );
    picker.set_commits(numbered_commits(200), Default::default(), "");
    h.stoat.commit_picker = Some(picker);
    h.settle();
    emit_raw(&mut h, &mut rx);

    h.stoat
        .commit_picker
        .as_mut()
        .expect("the picker is open")
        .selected = 1;
    assert_eq!(
        pool_fills(
            &emit_raw(&mut h, &mut rx),
            stoat::pool_state::non_pane_pool::COMMIT_PICKER_LIST
        ),
        [0],
        "a step inside the first page refills that page alone"
    );
}

/// A conflict pane is a `View::Editor`, so without its own fill arm it
/// routes to the plain-editor page and its pooled fills paint the bare
/// center scratch buffer, dropping the flanking columns wherever a pool page
/// covers the region. Pins the routing rather than the page renderer.
#[test]
fn a_conflict_pane_fills_with_the_three_column_body() {
    use ratatui::layout::Rect;
    use stoat::render::conflict_view::{GridPaint, render_conflict_rows};

    let (mut h, mut rx) = conflict_pane();
    emit_smooth_scroll(&mut h.stoat);
    // The fills render on blocking workers, so settle before draining.
    h.settle();

    let (_, _, region) = editor_pool_panes(&h.stoat)
        .into_iter()
        .next()
        .expect("the conflict pane declares a pool region");
    let theme = Arc::new(h.stoat.theme.clone());
    let fallback = theme.get(stoat::theme::scope::UI_TEXT);
    let (snapshot, mut state) = {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("center editor");
        (
            editor.display_map.snapshot(),
            editor.conflict_view.clone().expect("conflict view state"),
        )
    };

    let area = Rect::new(0, 0, region.width, region.height);
    let mut cells = stoat::smooth_scroll::page_buffer(area, &theme);
    let mut scene = ApcScene::new();
    let (doc, derived) = Arc::make_mut(&mut state).derived(&snapshot);
    render_conflict_rows(
        &snapshot,
        doc,
        derived,
        0,
        area,
        fallback,
        &theme,
        &mut cells,
        None,
        None,
        Some(GridPaint {
            scene: &mut scene,
            cursor_row: None,
            chip_menu: None,
            layout: None,
            hover: None,
        }),
    );
    let mut expected = stoat::render::serialize_buffer(&cells);
    expected.extend_from_slice(scene.buffer());

    let mut fills = Vec::new();
    while let Ok(bytes) = rx.try_recv() {
        fills.push(bytes);
    }
    assert!(
        fills
            .iter()
            .any(|batch| batch.windows(expected.len()).any(|w| w == expected)),
        "a pooled fill carries the live three-column body, not the bare center buffer",
    );
}

/// The chip menu's pick buttons change no buffer or paint version, so the
/// conflict pages fold the open menu into their version. A rest leaves the
/// change to the live grid, and the next move refills the page that holds the
/// chunk with the buttons in the chip's place.
///
/// The chunk sits at line 30, on the second page of the region.
#[test]
fn a_move_after_a_chip_menu_opens_refills_its_page() {
    use ratatui::layout::Rect;
    use stoat::render::conflict_view::{GridPaint, render_conflict_rows};

    let stage = |middle: &str| -> String {
        (0..60)
            .map(|i| match i {
                30 => format!("{middle}\n"),
                _ => format!("line {i}\n"),
            })
            .collect()
    };
    let (mut h, mut rx) = conflict_pane_of([&stage("base"), &stage("OURS"), &stage("THEIRS")]);
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    while rx.try_recv().is_ok() {}

    action_handlers::conflict_view::set_chip_menu(&mut h.stoat, Some(0));
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("center editor");
        editor.scroll_row = 1;
        editor.scroll_glide = ScrollGlide::None;
    }
    emit_smooth_scroll(&mut h.stoat);
    h.settle();

    let (_, _, region) = editor_pool_panes(&h.stoat)
        .into_iter()
        .next()
        .expect("the conflict pane declares a pool region");
    let theme = h.stoat.theme.clone();
    let (snapshot, mut state) = {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("center editor");
        (
            editor.display_map.snapshot(),
            editor.conflict_view.clone().expect("conflict view state"),
        )
    };
    let area = Rect::new(0, 0, region.width, region.height);
    let mut cells = stoat::smooth_scroll::page_buffer(area, &theme);
    let mut scene = ApcScene::new();
    let (doc, derived) = Arc::make_mut(&mut state).derived(&snapshot);
    render_conflict_rows(
        &snapshot,
        doc,
        derived,
        u32::from(region.height),
        area,
        theme.get(stoat::theme::scope::UI_TEXT),
        &theme,
        &mut cells,
        None,
        None,
        Some(GridPaint {
            scene: &mut scene,
            cursor_row: None,
            chip_menu: Some(0),
            layout: None,
            hover: None,
        }),
    );
    let mut page = stoat::render::serialize_buffer(&cells);
    page.extend_from_slice(scene.buffer());

    let mut sent = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        sent.extend(batch);
    }
    assert!(
        sent.windows(page.len()).any(|w| w == page),
        "the move refills the chunk's page with its buttons",
    );
}

/// The MergeGrid's column header and File Header stay fixed above the rows a
/// glide moves, so the conflict pane's pool region starts two rows into its
/// content.
#[test]
fn a_conflict_pane_pools_the_rows_below_its_header() {
    let (mut h, _rx) = conflict_pane();
    // The region starts at the body the paint records, as a frame's emit
    // follows its paint.
    h.stoat.render();
    let (_, _, region) = editor_pool_panes(&h.stoat)
        .into_iter()
        .next()
        .expect("the conflict pane declares a pool region");
    let content = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };

    assert_eq!(
        (region.top, region.height),
        (content.y + 2, content.height - 2),
    );
}

/// A detached conflict pane's row runs whole and reads the merge after the
/// file's name, as the cell layout's row does.
///
/// The main window painted the MergeGrid before the detach, so the editor
/// holds the columns in the main window's cells. The aux window streams the
/// view's rows alone, and its row counts cells from its own edge.
#[test]
fn a_detached_conflict_pane_s_row_runs_whole() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.window_ipc_connected = true;
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .conflicted_file(
            "f.txt",
            Some("a\nbase\n"),
            Some("a\nours\n"),
            Some("a\ntheirs\n"),
        );
    h.type_action("SplitRight()");
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &Conflict);
    h.settle();
    h.stoat.render();
    let painted = app::focused_editor_mut(&mut h.stoat)
        .is_some_and(|editor| editor.conflict_layout.is_some());
    action_handlers::dispatch(&mut h.stoat, &DetachPane);

    let (window, pool) = {
        let panes = &h.stoat.active_workspace().panes;
        let pane = panes.pane(panes.focus());
        let window = match &pane.placement {
            Placement::Window(window) => *window,
            other => panic!("the pane detaches into a window, got {other:?}"),
        };
        (
            window,
            stoat::pool_state::non_pane_pool::WINDOW_STATUS + pane.index,
        )
    };
    event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Resized {
            window,
            cols: 120,
            rows: 10,
            cell: (9, 18),
            scale: 1000,
        },
    );
    let bytes = emit_raw(&mut h, &mut rx);
    let row: String = page_cells(fill_payload(&bytes, pool, 0), 120, 1)
        .remove(0)
        .into_iter()
        .map(|cell| cell.0)
        .collect();

    let lead = " NOR  repo f.txt  theirs \u{2192} HEAD \u{b7} chunk 1 / 1";
    assert_eq!((painted, row), (true, format!("{lead:<116}2:1 ")));
}

/// A 150x24 harness with a conflicted file in the conflict view, before its
/// first emit, and the receiver of that emit's batches.
fn conflict_pane() -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    conflict_pane_of(["a\nbase\nz\n", "a\nOURS\nz\n", "a\nTHEIRS\nz\n"])
}

/// [`conflict_pane`] over a file whose ancestor, ours, and theirs stages are
/// `stages`.
fn conflict_pane_of(
    stages: [&str; 3],
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let [ancestor, ours, theirs] = stages;
    let mut h = stoat::test_harness::TestHarness::with_size(150, 24);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .conflicted_file("f.txt", Some(ancestor), Some(ours), Some(theirs));
    action_handlers::dispatch(&mut h.stoat, &Conflict);
    h.settle();

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    (h, rx)
}

/// A pool job that a frame's emits start holds the frame's batches until the
/// job ends, after the run loop's own hold is gone. This is true for the job
/// that redraws an editor page's gutter and for the jobs that fill a conflict
/// page.
#[test]
fn a_frame_waits_for_the_pool_jobs_its_emits_start() {
    let (mut editor, mut editor_rx) = buffered_relative_pool(
        stoatty_protocol::PROTOCOL_VERSION,
        false,
        rgb_diagnostic_theme(),
    );
    let redecorated = frame_through_held_jobs(&mut editor, &mut editor_rx, move_one_line_down);
    let (mut conflict, mut conflict_rx) = conflict_pane();
    let filled = frame_through_held_jobs(&mut conflict, &mut conflict_rx, |h| {
        emit_smooth_scroll(&mut h.stoat)
    });

    assert_eq!(
        (redecorated, filled),
        ([(false, 0), (true, 5)], [(false, 0), (true, 2)]),
        "the frame waits while its jobs are held, then their batches are queued",
    );
}

/// Run `emit` as the emits of a frame whose hold the run loop then drops, with
/// the blocking pool held.
///
/// Reports whether the frame's batches count as sent and how many page fills
/// are on the channel, once while the jobs wait and once after they run.
fn frame_through_held_jobs(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    emit: impl FnOnce(&mut stoat::test_harness::TestHarness),
) -> [(bool, usize); 2] {
    use stoatty_protocol::command::Command;

    h.hold_blocking();
    let (hold, batches) = FrameBatches::start();
    h.stoat.frame_batches = Some(hold);
    emit(h);
    h.stoat.frame_batches = None;

    let mut observe = || {
        let fills = drain_apc(rx)
            .iter()
            .filter(|cmd| matches!(cmd, Command::Fill(_) | Command::FillDecorations(_)))
            .count();
        (batches.clone().sent().now_or_never().is_some(), fills)
    };
    let held = observe();
    h.run_held_blocking();
    [held, observe()]
}

#[test]
fn emit_smooth_scroll_pushes_pool_region_then_scroll() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    // Lay the panes out so the focused editor has a non-zero rect.
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_smooth_scroll(&mut h.stoat);

    let bytes = rx.try_recv().expect("an APC batch was pushed");
    let cmds = command::decode_stream(&bytes);
    assert!(
        matches!(cmds.first(), Some(Command::PoolRegion(_))),
        "first frame should declare the pool region, got {cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(c, Command::Scroll(_))),
        "the scroll target eases into the region behind it, got {cmds:?}"
    );

    // A resize hands the pool a rectangle its next event replaces, so a
    // page rendered into this one is never composited. Changing the height
    // alone leaves what the pane paints untouched, so nothing but the
    // geometry moved.
    while rx.try_recv().is_ok() {}
    let size = h.stoat.size();
    h.resize(size.width, size.height - 2);
    emit_smooth_scroll(&mut h.stoat);

    let mut resized = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        resized.extend(command::decode_stream(&batch));
    }
    assert!(
        resized.iter().any(|c| matches!(c, Command::PoolRegion(_))),
        "the resize re-declares the region, got {resized:?}"
    );
    assert!(
        !resized.iter().any(|c| matches!(c, Command::Fill(_))),
        "and ships no page into a rectangle still moving, got {resized:?}"
    );
    assert!(
        h.stoat.pool_settle.is_some(),
        "with a settle frame armed to fill once it stops"
    );
}

/// The pooled pages hold rendered text, so anything that recolors every row
/// has to reach their content hash or the pool glides the old colors.
///
/// `change` is the recolor under test, applied between two scrolls: the
/// first proves an untouched surface re-enters nothing, and the second
/// proves the change reaches the hash.
fn pool_reenters_after(change: impl FnOnce(&mut Stoat)) {
    use stoatty_protocol::command::{Command, FillCommand};
    use tokio::sync::mpsc::UnboundedReceiver;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/diff-syntax-pool");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .set_diff_view(true);

    fn drain_fills(rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<u64> {
        let mut filled = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            for cmd in command::decode_stream(&batch) {
                if let Command::Fill(FillCommand { index, .. }) = cmd {
                    filled.push(index);
                }
            }
        }
        filled
    }

    let scroll = |stoat: &mut Stoat, offset: f32| {
        let editor = app::focused_editor_mut(stoat).expect("focused editor");
        editor.scroll_offset = offset;
        editor.scroll_glide = ScrollGlide::Page;
    };

    emit_smooth_scroll(&mut h.stoat);
    let _ = drain_fills(&mut rx);

    scroll(&mut h.stoat, 0.5);
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_fills(&mut rx).is_empty(),
        "a same-window scroll with nothing changed re-enters nothing"
    );

    change(&mut h.stoat);
    scroll(&mut h.stoat, 0.9);
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !drain_fills(&mut rx).is_empty(),
        "the change recolors the page, so the pool re-enters it"
    );
}

#[test]
fn a_diff_syntax_toggle_reenters_the_pool_pages() {
    pool_reenters_after(|stoat| stoat.diff_syntax = false);
}

/// The bold dial reweights every change span, so a toggle has to re-enter the
/// buffered pages rather than let them glide the weight from before it.
#[test]
fn a_diff_bold_toggle_reenters_the_pool_pages() {
    pool_reenters_after(|stoat| stoat.diff_bold = true);
}

/// The underline dial marks every change span, so a toggle has to re-enter the
/// buffered pages rather than let them glide the marks from before it.
#[test]
fn a_diff_underline_toggle_reenters_the_pool_pages() {
    pool_reenters_after(|stoat| stoat.diff_underline = true);
}

#[test]
fn emit_after_edit_reenters_pool_pages() {
    use stoatty_protocol::command::{Command, FillCommand};
    use tokio::sync::mpsc::UnboundedReceiver;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    // A file outside any git root keeps diff_version at 0, so only the
    // display snapshot version can carry an edit into the page content hash.
    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    fn drain_fills(rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<u64> {
        let mut filled = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            for cmd in command::decode_stream(&batch) {
                if let Command::Fill(FillCommand { index, .. }) = cmd {
                    filled.push(index);
                }
            }
        }
        filled
    }

    emit_smooth_scroll(&mut h.stoat);
    assert!(
        !drain_fills(&mut rx).is_empty(),
        "the first emit prefills the pool window"
    );

    // The editor pool refills only while its scroll target moves. A sub-page
    // glide keeps the same page window, so a bare scroll re-enters nothing.
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_offset = 0.5;
        editor.scroll_glide = ScrollGlide::Page;
    }
    emit_smooth_scroll(&mut h.stoat);
    assert!(
        drain_fills(&mut rx).is_empty(),
        "a same-window scroll with no content change re-enters no pages"
    );

    h.edit_focused(0..0, "x");
    let _ = drain_fills(&mut rx);

    // The edit bumps the snapshot version, so the next moving emit re-enters
    // the pages its composite reads, page 0 and the straddle page 1, rather
    // than compositing stale pre-edit text.
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_offset = 0.9;
        editor.scroll_glide = ScrollGlide::Page;
    }
    emit_smooth_scroll(&mut h.stoat);
    assert_eq!(
        drain_fills(&mut rx),
        vec![0, 1],
        "a scroll after an edit re-enters the composited pages with fresh text"
    );
}

/// A change held while an editor pool rests goes out on the next move, and
/// the scroll of that move goes out in the same batch. The pages the first
/// composite reads fill ahead of that scroll, or the glide starts on the
/// pre-edit text, and no page fills twice.
#[test]
fn a_released_edit_fills_the_composited_page_before_the_scroll() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let root = PathBuf::from("/released");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    emit_raw(&mut h, &mut rx);

    h.type_keys("i x escape");
    emit_raw(&mut h, &mut rx);
    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_offset = 1.0;
        editor.scroll_glide = ScrollGlide::Wheel;
    }

    let bytes = emit_raw(&mut h, &mut rx);
    let cmds = command::decode_stream(&bytes);
    let scroll = cmds
        .iter()
        .position(|cmd| matches!(cmd, Command::Scroll(scroll) if scroll.pool == pool))
        .expect("the move sends a scroll");
    let filled_before_scroll: Vec<u64> = cmds[..scroll]
        .iter()
        .filter_map(|cmd| match cmd {
            Command::Fill(fill) if fill.pool == pool => Some(fill.index),
            _ => None,
        })
        .collect();
    assert_eq!(
        (filled_before_scroll, pool_fills(&bytes, pool)),
        (vec![0, 1], vec![0, 1]),
        "the composited pages fill ahead of the scroll, once each, and no other \
         page refills"
    );
}

#[test]
fn emit_smooth_scroll_glide_uses_the_eased_offset() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    // Simulate a page glide. scroll_row jumped to a distant row while
    // scroll_offset still lags near the top. The emit must carry the lagging
    // offset (its page is 0), not the target row's page, so the pool eases
    // up to it.
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 50;
        editor.scroll_offset = 1.0;
        editor.scroll_glide = ScrollGlide::Page;
    }

    emit_smooth_scroll(&mut h.stoat);

    let bytes = rx.try_recv().expect("an APC batch was pushed");
    let cmds = command::decode_stream(&bytes);
    let scroll = cmds
        .iter()
        .find_map(|c| match c {
            Command::Scroll(s) => Some(*s),
            _ => None,
        })
        .expect("a scroll command");
    assert_eq!(
        scroll.page, 0,
        "a glide emits the eased offset's page (1.0 -> page 0), not scroll_row 50's page"
    );
}

#[test]
fn emit_smooth_scroll_anchors_the_cursor_during_a_wheel_glide() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    // Move the cursor off the first line so the anchored row is non-trivial,
    // then drop the batches those moves pushed.
    for _ in 0..15 {
        action_handlers::dispatch(&mut h.stoat, &stoat_action::MoveDown);
    }
    while rx.try_recv().is_ok() {}

    // Collect every batch the emit and its async page fills push. An idle
    // pane (no glide) ships no cursor anchor.
    emit_smooth_scroll(&mut h.stoat);
    let mut idle = Vec::new();
    while let Ok(bytes) = rx.try_recv() {
        idle.extend(command::decode_stream(&bytes));
    }
    assert!(
        !idle.iter().any(|c| matches!(c, Command::PoolCursor(_))),
        "an idle emit carries no cursor anchor, got {idle:?}"
    );

    // Arm a wheel glide with a known on-screen cursor cell.
    let expected_row = {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_glide = ScrollGlide::Wheel;
        editor.cursor_screen_cell = Some((7, 3));
        editor_view::cursor_display_row(editor) as u64
    };
    assert_eq!(expected_row, 15, "the cursor sits on display row 15");

    emit_smooth_scroll(&mut h.stoat);
    let mut cmds = Vec::new();
    while let Ok(bytes) = rx.try_recv() {
        cmds.extend(command::decode_stream(&bytes));
    }
    let anchor = cmds
        .iter()
        .find_map(|c| match c {
            Command::PoolCursor(p) => Some(*p),
            _ => None,
        })
        .expect("a pool_cursor frame while gliding");
    assert_eq!(
        (anchor.row, anchor.col),
        (15, 7),
        "the anchor carries the cursor's display row and recorded column"
    );
}

/// A follow or a jump clears the wheel fraction and leaves the eased offset on
/// its old sub-row. At rest the pool scrolls to the row plus the fraction, so a
/// stale offset never holds the composite between rows.
#[test]
fn a_resting_pane_emits_its_row_and_fraction_not_a_stale_eased_offset() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    let rows = focused_content(&h).height as f32;
    let split = |offset: f32| {
        let page = (offset / rows).floor();
        let fraction = ((offset - page * rows) / rows * 65536.0).round() as u16;
        (page as u64, fraction)
    };

    let mut rest_scroll = |frac: f32| {
        {
            let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
            editor.scroll_row = 10;
            editor.scroll_frac = frac;
            editor.scroll_offset = 10.4;
            editor.scroll_glide = ScrollGlide::None;
        }
        command::decode_stream(&emit_raw(&mut h, &mut rx))
            .into_iter()
            .find_map(|cmd| match cmd {
                Command::Scroll(scroll) if scroll.pool == pool => {
                    Some((scroll.page, scroll.fraction))
                },
                _ => None,
            })
    };
    assert_eq!(
        (rest_scroll(0.0), rest_scroll(0.4)),
        (Some(split(10.0)), Some(split(10.4))),
        "a rest scrolls the pool to the row plus the wheel fraction, not to the eased offset"
    );
}

#[test]
fn a_pane_that_loses_focus_releases_its_cursor_anchor() {
    let (mut h, mut rx) = split_pool_harness();
    let id = h.stoat.focused_editor_ids().expect("focused editor").0;
    arm_focused_glide(&mut h);

    emit_smooth_scroll(&mut h.stoat);
    let frames = cursor_frames(&mut rx);
    let held = *frames.0.first().expect("the gliding pane takes the anchor");
    assert_eq!(
        frames,
        (vec![held], vec![]),
        "only the focused glide takes the anchor",
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    emit_smooth_scroll(&mut h.stoat);
    assert_eq!(
        cursor_frames(&mut rx),
        (vec![], vec![held]),
        "the pane that lost focus gives the cursor up",
    );

    emit_smooth_scroll(&mut h.stoat);
    assert_eq!(
        cursor_frames(&mut rx),
        (vec![], vec![]),
        "the release goes out once",
    );

    h.stoat
        .active_workspace_mut()
        .editors
        .get_mut(id)
        .expect("the first focused editor")
        .scroll_glide = ScrollGlide::Wheel;
    emit_smooth_scroll(&mut h.stoat);
    assert_eq!(
        cursor_frames(&mut rx),
        (vec![], vec![]),
        "a glide of the pane without focus takes no anchor",
    );
}

#[test]
fn a_focused_pane_keeps_its_anchor_when_its_glide_ends() {
    let (mut h, mut rx) = split_pool_harness();
    arm_focused_glide(&mut h);
    emit_smooth_scroll(&mut h.stoat);
    let held = *cursor_frames(&mut rx)
        .0
        .first()
        .expect("the gliding pane takes the anchor");

    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_glide = ScrollGlide::None;
    emit_smooth_scroll(&mut h.stoat);

    assert_eq!(
        cursor_frames(&mut rx).1,
        Vec::<u32>::new(),
        "the end of a focused glide releases nothing",
    );
    assert_eq!(
        h.stoat.surface.ledger.pool_cursor_holder,
        Some(held),
        "the focused pool still holds the cursor",
    );
}

/// A 200-line file in two side-by-side panes, with the APC channel drained.
fn split_pool_harness() -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    h.type_action("SplitRight()");
    h.settle();
    while rx.try_recv().is_ok() {}
    (h, rx)
}

/// Arm a wheel glide on the focused editor with its cursor on screen, the
/// state in which the emit ships a cursor anchor.
fn arm_focused_glide(h: &mut stoat::test_harness::TestHarness) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.scroll_glide = ScrollGlide::Wheel;
    editor.cursor_screen_cell = Some((7, 3));
}

/// The pools of the `pool_cursor` frames and of the `pool_cursor_release`
/// frames queued on `rx`, draining it.
fn cursor_frames(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) -> (Vec<u32>, Vec<u32>) {
    use stoatty_protocol::command::Command;

    let mut anchored = Vec::new();
    let mut released = Vec::new();
    for frame in drain_apc(rx) {
        match frame {
            Command::PoolCursor(cursor) => anchored.push(cursor.pool),
            Command::PoolCursorRelease(release) => released.push(release.pool),
            _ => {},
        }
    }
    (anchored, released)
}

#[test]
fn a_jump_ships_the_cursor_anchor_at_the_landed_row() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/pool");
    let path = root.join("a.txt");
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);
    while rx.try_recv().is_ok() {}

    // Record line 80 in the jumplist, then strand the view back at the top
    // so returning to that entry is a long jump down.
    let line_80 = body.find("line 80\n").expect("line 80 exists");
    cursor_motion::jump_to_offset(&mut h.stoat, line_80);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    cursor_motion::jump_to_offset(&mut h.stoat, 0);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        editor.cursor_screen_cell = Some((4, 2));
        editor_view::ensure_cursor_in_view(editor, 3);
        editor.scroll_glide = ScrollGlide::None;
    }

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        assert_eq!(
            editor.scroll_glide,
            ScrollGlide::Page,
            "the jump back arms the glide the anchor emit gates on"
        );
    }

    emit_smooth_scroll(&mut h.stoat);
    let mut cmds = Vec::new();
    while let Ok(bytes) = rx.try_recv() {
        cmds.extend(command::decode_stream(&bytes));
    }
    let anchor = cmds
        .iter()
        .find_map(|c| match c {
            Command::PoolCursor(p) => Some(*p),
            _ => None,
        })
        .expect("a jump arms a glide, so the emit carries a cursor anchor");
    assert_eq!(
        (anchor.row, anchor.col),
        (80, 4),
        "the anchor carries the landed display row, so the cursor rides the content to it"
    );
}

#[test]
fn wheel_glide_defers_the_relative_line_refill_to_settle() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/glide");
    let path = root.join("a.txt");
    let body: String = (0..400).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    // Relative numbering is the default. Bake the resting window so the pool
    // holds its pages and pool_current_line records the resting cursor line.
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
    }
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let _ = drain_apc(&mut rx);

    // Arm a wheel glide. wheel_scroll advances the target and drags the
    // cursor's buffer line into the scrolloff band, the drag that would churn
    // the relative-number content version every tick without the held line.
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor_view::wheel_scroll(editor, true);
    }
    app::tick_animation(&mut h.stoat, 0.016);
    assert!(app::animating(&h.stoat), "the wheel glide is still easing");

    // Mid-glide the held line keeps the content version stable, so the
    // buffered window does not refill. At most one edge page enters.
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let mid = drain_apc(&mut rx);
    let mid_fills = mid.iter().filter(|c| matches!(c, Command::Fill(_))).count();
    assert!(
        mid_fills <= 1,
        "a held-line glide refills at most one edge page, got {mid_fills}: {mid:?}"
    );

    // Settling the glide releases the held line. The fresh cursor line bumps
    // the content version once, refilling the whole window to match the grid.
    for _ in 0..1000 {
        if !app::animating(&h.stoat) {
            break;
        }
        app::tick_animation(&mut h.stoat, 0.016);
    }
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let settled = drain_apc(&mut rx);
    let settled_fills = settled
        .iter()
        .filter(|c| matches!(c, Command::Fill(_)))
        .count();
    assert!(
        settled_fills > 1,
        "the settle emit refills the whole window once, got {settled_fills}: {settled:?}"
    );
}

/// Buffer the pool window of a 400-line file for a terminal at `protocol`,
/// under `theme` and with the editor in the diff view when `diff_view` is set,
/// then move the cursor and the scroll row one line down and report the pages
/// each kind of fill in that move named.
fn relative_line_scroll_fills(
    protocol: u32,
    diff_view: bool,
    theme: stoat::theme::Theme,
) -> (Vec<u64>, Vec<u64>) {
    use stoatty_protocol::command::{Command, FillCommand};

    let (mut h, mut rx) = buffered_relative_pool(protocol, diff_view, theme);
    move_one_line_down(&mut h);

    let (mut fills, mut decorations) = (Vec::new(), Vec::new());
    for command in drain_apc(&mut rx) {
        match command {
            Command::Fill(FillCommand { index, .. }) => fills.push(index),
            Command::FillDecorations(FillCommand { index, .. }) => decorations.push(index),
            _ => {},
        }
    }
    (fills, decorations)
}

/// The harness of [`relative_line_scroll_fills`], with the pool window of its
/// 400-line file buffered and the receiver drained.
///
/// [`rgb_diagnostic_theme`] resolves the page gutter colors alone, so a diff
/// page under it numbers its rows in cells. [`rgb_relative_diff_theme`] adds
/// the diff colors, so a diff page under it numbers its rows with runs.
///
/// The window is 120 columns wide, so a diff page lays out its base column
/// beside the buffer column.
fn buffered_relative_pool(
    protocol: u32,
    diff_view: bool,
    theme: stoat::theme::Theme,
) -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(120, 24);
    h.stoat.theme = Arc::new(theme);
    h.stoat.stoatty_protocol = protocol;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/relative");
    let path = root.join("a.txt");
    let body: String = (0..400).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.layout_size();
    h.stoat.active_workspace_mut().layout(size);
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .set_diff_view(diff_view);
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let _ = drain_apc(&mut rx);
    (h, rx)
}

/// Move the cursor and the scroll row of [`buffered_relative_pool`]'s file one
/// line down, then emit.
fn move_one_line_down(h: &mut stoat::test_harness::TestHarness) {
    // Moved without a glide, since a glide holds the numbered line still.
    h.stoat.collapse_focused_cursor_to("line 0\n".len());
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 1;
        editor.scroll_glide = ScrollGlide::None;
    }
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
}

#[test]
fn a_relative_line_scroll_redecorates_the_window_instead_of_refilling_it() {
    assert_eq!(
        relative_line_scroll_fills(
            stoatty_protocol::PROTOCOL_VERSION,
            false,
            rgb_diagnostic_theme()
        ),
        (Vec::new(), vec![0, 1, 2, 3, 4]),
        "the buffered pages keep their cells and take the new gutter runs"
    );
}

/// A diff page whose diff colors resolve numbers its buffer column with runs,
/// so a move of the cursor's line redecorates the window as a plain page does.
#[test]
fn a_relative_line_scroll_in_a_rich_diff_view_redecorates_the_window() {
    assert_eq!(
        relative_line_scroll_fills(
            stoatty_protocol::PROTOCOL_VERSION,
            true,
            rgb_relative_diff_theme()
        ),
        (Vec::new(), vec![0, 1, 2, 3, 4]),
        "the diff pages keep their cells and take new gutter runs"
    );
}

/// A diff page whose diff colors do not resolve numbers its buffer column in
/// cells, so a move of the cursor's line refills the pages the move composites.
#[test]
fn a_relative_line_scroll_in_an_ascii_diff_view_refills_its_pages() {
    assert_eq!(
        relative_line_scroll_fills(
            stoatty_protocol::PROTOCOL_VERSION,
            true,
            rgb_diagnostic_theme()
        ),
        (vec![0, 1], Vec::new()),
        "the composited diff pages refill whole and take no decorations batch"
    );
}

/// The frame's own scene batches the gutter it paints, as the pages do, at the
/// batch protocol and not before it.
#[test]
fn the_frames_gutter_batches_at_the_batch_protocol() {
    use stoatty_protocol::command::Command;

    let batches_at = |protocol| {
        let (mut h, mut rx) = buffered_relative_pool(protocol, false, rgb_diagnostic_theme());
        h.stoat.render();
        emit_apc_scene(&mut h.stoat);
        drain_apc(&mut rx)
            .iter()
            .filter(|c| matches!(c, Command::TextRuns(_)))
            .count()
    };

    assert_eq!(
        (
            batches_at(BATCHED_DECORATIONS_PROTOCOL),
            batches_at(BATCHED_DECORATIONS_PROTOCOL - 1)
        ),
        (1, 0),
        "one batch of the editor's numbers at the batch protocol, none before it",
    );
}

/// At the batch protocol a rich stack page's redecoration sends the page's
/// numbers as one `text_runs` frame, in the row order the single runs take.
#[test]
fn a_rich_stack_page_batches_its_numbers_at_the_batch_protocol() {
    use stoatty_protocol::command::{Command, FillCommand};

    let (mut h, mut rx, pool) = relative_stack(30, rgb_diff_gutter_theme());
    h.stoat.stoatty_protocol = BATCHED_DECORATIONS_PROTOCOL;
    h.type_keys("j");
    h.stoat.render();
    let page: Vec<Command> = command::decode_stream(&emit_raw(&mut h, &mut rx))
        .into_iter()
        .skip_while(|c| {
            !matches!(c, Command::FillDecorations(FillCommand { pool: p, index: 0, .. }) if *p == pool)
        })
        .take_while(|c| !matches!(c, Command::FillEnd))
        .collect();
    let texts: Vec<&str> = page
        .iter()
        .flat_map(|c| match c {
            Command::TextRuns(batch) => batch
                .runs
                .iter()
                .map(|(_, _, text)| text.as_str())
                .collect(),
            _ => Vec::new(),
        })
        .collect();

    assert_eq!(
        (
            page.iter()
                .filter(|c| matches!(c, Command::TextRuns(_)))
                .count(),
            page.iter()
                .filter(|c| matches!(c, Command::TextRun(_)))
                .count(),
            texts.iter().take(6).copied().collect::<Vec<_>>(),
        ),
        (1, 0, vec!["1", "1", "2", "2", "1", "3"]),
        "one batch and no single run, (buffer, base) per row as (1, 1), (2, 2), (1, 3)",
    );
}

/// A step under relative numbering renumbers every gutter row of the window's
/// pages. A terminal at the batch protocol takes each page's numbers in one
/// `text_runs` frame, where an earlier one takes a `text_run` per number.
#[test]
fn a_relative_step_sends_each_pages_numbers_in_one_frame() {
    use stoatty_protocol::command::Command;

    let frames_at = |protocol| {
        let (mut h, mut rx) = buffered_relative_pool(protocol, false, rgb_diagnostic_theme());
        move_one_line_down(&mut h);
        let commands = drain_apc(&mut rx);
        let runs = |batch: bool| {
            commands
                .iter()
                .filter(|c| match batch {
                    true => matches!(c, Command::TextRuns(_)),
                    false => matches!(c, Command::TextRun(_)),
                })
                .count()
        };
        (runs(false), runs(true), commands.len())
    };

    let batched = frames_at(BATCHED_DECORATIONS_PROTOCOL);
    let single = frames_at(BATCHED_DECORATIONS_PROTOCOL - 1);
    assert_eq!(
        (batched.0, batched.1, single.0, single.1),
        (0, 5, 115, 0),
        "five redecorated pages, a text_runs frame each, against a text_run per number",
    );
    assert!(
        batched.2 * 10 < single.2,
        "the step sends {} frames against {}",
        batched.2,
        single.2,
    );
}

/// A rich diff page's decorations batch numbers the buffer column from the
/// cursor line, beside the base column's own numbers. Each row paints its
/// buffer number first and then its base number, in a `text_runs` batch that
/// keeps that order.
///
/// [`buffered_relative_pool`]'s window is wide enough for both columns. A
/// narrower page unifies them, and its unchanged rows paint the buffer number
/// alone.
#[test]
fn a_diff_page_decoration_carries_the_new_numbers() {
    use stoatty_protocol::command::{Command, FillCommand};

    let (mut h, mut rx) = buffered_relative_pool(
        stoatty_protocol::PROTOCOL_VERSION,
        true,
        rgb_relative_diff_theme(),
    );
    move_one_line_down(&mut h);

    let texts: Vec<String> = drain_apc(&mut rx)
        .into_iter()
        .skip_while(|c| !matches!(c, Command::FillDecorations(FillCommand { index: 0, .. })))
        .take_while(|c| !matches!(c, Command::FillEnd))
        .flat_map(|c| match c {
            Command::TextRuns(batch) => batch.runs.into_iter().map(|(_, _, text)| text).collect(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(
        (
            texts.iter().take(6).map(String::as_str).collect::<Vec<_>>(),
            texts.iter().any(|text| text == "0"),
        ),
        (vec!["1", "1", "2", "2", "1", "3"], false),
        "page 0 with the cursor on line 2: (buffer, base) per row is (1, 1), (2, 2), (1, 3)"
    );
}

/// A conflict page numbers each stage's lines absolutely, so the cursor's
/// line is in neither of its versions and a move refills none of its pages.
#[test]
fn a_relative_line_scroll_in_the_conflict_view_refills_no_page() {
    use stoatty_protocol::command::{Command, FillCommand};

    let stage = |middle: &str| -> String {
        (0..60)
            .map(|i| match i {
                30 => format!("{middle}\n"),
                _ => format!("line {i}\n"),
            })
            .collect()
    };
    let (mut h, mut rx) = conflict_pane_of([&stage("base"), &stage("OURS"), &stage("THEIRS")]);
    h.stoat.theme = Arc::new(rgb_diagnostic_theme());
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let _ = drain_apc(&mut rx);

    // Moved without a glide, since a glide holds the numbered line still.
    h.stoat.collapse_focused_cursor_to("line 0\n".len());
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("center editor");
        editor.scroll_row = 1;
        editor.scroll_glide = ScrollGlide::None;
    }
    emit_smooth_scroll(&mut h.stoat);
    h.settle();

    let refilled: Vec<(bool, u64)> = drain_apc(&mut rx)
        .into_iter()
        .filter_map(|command| match command {
            Command::Fill(FillCommand { index, .. }) => Some((false, index)),
            Command::FillDecorations(FillCommand { index, .. }) => Some((true, index)),
            _ => None,
        })
        .collect();
    assert_eq!(
        refilled,
        Vec::new(),
        "the conflict pages keep their cells and their decorations"
    );
}

/// Rest the focused editor of a 400-line file with its top row on `start`,
/// then jump the cursor to `landing` and run the page glide frame by frame.
///
/// Reports the page under the rest's top row, the pages the glide's frames
/// redecorated, and the pages its settle redecorated. The rich gutter is
/// on, so the jump's new relative-number line reaches the held pages as
/// decorations-only fills.
fn page_glide_redecorations(start: usize, landing: usize) -> (u64, Vec<u64>, Vec<u64>) {
    use stoatty_protocol::command::{Command, FillCommand, NON_PANE_POOL_BASE, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.theme = Arc::new(rgb_diagnostic_theme());
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/landed");
    let path = root.join("a.txt");
    let body: String = (0..400).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    let line = |n: usize| body.find(&format!("line {n}\n")).expect("the line exists");
    h.stoat.collapse_focused_cursor_to(line(start));
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_row = start as u32;
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let height = drain_apc(&mut rx)
        .into_iter()
        .find_map(|command| match command {
            Command::PoolRegion(PoolRegionCommand { pool, height, .. })
                if pool < NON_PANE_POOL_BASE =>
            {
                Some(u64::from(height))
            },
            _ => None,
        })
        .expect("the editor declares its pool");

    // Two 10-row viewports down, inside the three a glide eases across
    // rather than snaps.
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .viewport_rows = Some(10);
    h.stoat.collapse_focused_cursor_to(line(landing));
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        assert!(
            editor_view::follow_jump(editor, 3),
            "the jump moves the view"
        );
        assert_eq!(editor.scroll_glide, ScrollGlide::Page);
    }

    let redecorated = |commands: Vec<Command>| -> Vec<u64> {
        commands
            .into_iter()
            .filter_map(|command| match command {
                Command::FillDecorations(FillCommand { pool, index, .. })
                    if pool < NON_PANE_POOL_BASE =>
                {
                    Some(index)
                },
                _ => None,
            })
            .collect()
    };
    // Every frame of the glide emits, as the render loop does, so the window
    // follows the glide and the pages it passes fill on the way.
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let mut gliding = redecorated(drain_apc(&mut rx));
    for _ in 0..1000 {
        app::tick_animation(&mut h.stoat, 0.016);
        if !app::animating(&h.stoat) {
            break;
        }
        emit_smooth_scroll(&mut h.stoat);
        h.settle();
        gliding.extend(redecorated(drain_apc(&mut rx)));
    }
    assert!(!app::animating(&h.stoat), "the glide settles");

    // The first emit after the glide is the settle.
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    (
        start as u64 / height,
        gliding,
        redecorated(drain_apc(&mut rx)),
    )
}

/// A jump lands the cursor before it arms the page glide, so the pages the
/// glide fills already carry the landed line. The held pages take the new
/// gutter runs as the glide starts, and the settle has none to refresh.
#[test]
fn a_page_glide_fills_with_the_landed_line() {
    assert_eq!(
        page_glide_redecorations(0, 20),
        (0, vec![0, 1, 2, 3, 4], Vec::new()),
        "(page, glide redecorations, settle redecorations) from the top",
    );
}

/// A glide down never composites the held pages above its start, so they
/// keep their old gutter runs until a move heads back up to them.
#[test]
fn a_page_glide_redecorates_no_page_above_its_start() {
    let (page, gliding, settle) = page_glide_redecorations(200, 220);
    assert_eq!(
        (gliding, settle),
        ((page..page + 3).collect(), Vec::new()),
        "(glide redecorations, settle redecorations) from page {page}",
    );
}

#[test]
fn an_older_terminal_refills_the_composited_pages_whole() {
    assert_eq!(
        relative_line_scroll_fills(4, false, rgb_diagnostic_theme()),
        (vec![0, 1], Vec::new()),
        "a terminal without decorations-only fills repaints the pages the move \
         composites"
    );
}

/// Enter at the bottom scrolloff margin moves the view one row with no
/// glide. The edit it carries refills only the pages that move composites,
/// ahead of its scroll and with no reposition.
#[test]
fn a_margin_follow_refills_the_pages_its_move_composites() {
    use stoatty_protocol::command::{Command, FillCommand, NON_PANE_POOL_BASE, PoolRegionCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/margin");
    let path = root.join("a.txt");
    let body: String = (0..400).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    // The paints the keys trigger lay out in the island margins this protocol
    // turns on, so the first emit takes the same rect, and the pool region
    // stays put.
    let size = h.stoat.layout_size();
    h.stoat.active_workspace_mut().layout(size);

    let line = |n: usize| body.find(&format!("line {n}\n")).expect("the line exists");
    h.stoat.collapse_focused_cursor_to(line(100));
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_row = 100;
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let height = drain_apc(&mut rx)
        .into_iter()
        .find_map(|command| match command {
            Command::PoolRegion(PoolRegionCommand { pool, height, .. })
                if pool < NON_PANE_POOL_BASE =>
            {
                Some(u64::from(height))
            },
            _ => None,
        })
        .expect("the editor declares its pool");

    // The default scrolloff keeps three rows below the cursor.
    h.stoat
        .collapse_focused_cursor_to(line(100 + height as usize - 4));
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let _ = drain_apc(&mut rx);

    h.type_keys("i enter escape");
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert_eq!(
        (editor.scroll_row, editor.scroll_glide),
        (101, ScrollGlide::None),
        "the margin follow snaps the view one row",
    );
    emit_smooth_scroll(&mut h.stoat);
    h.settle();

    let sent = drain_apc(&mut rx);
    let fills: Vec<u64> = sent
        .iter()
        .filter_map(|command| match command {
            Command::Fill(FillCommand { index, .. }) => Some(*index),
            _ => None,
        })
        .collect();
    let repositioned = sent
        .iter()
        .any(|command| matches!(command, Command::Reposition(_)));
    assert_eq!(
        (fills, repositioned),
        (
            (100 / height..=(101 + height) / height).collect::<Vec<_>>(),
            false,
        ),
        "the move composites the pages from row 100 through the straddle row",
    );
}

#[test]
fn error_popout_emits_scaled_runs_under_stoatty() {
    use lsp_types::MessageType;
    use stoat::theme::TypeRole;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let msg = "rust-analyzer failed to load the workspace: Cargo.toml is malformed and could not be parsed, so diagnostics are unavailable";
    h.stoat.lsp_message = Some((MessageType::ERROR, msg.to_string()));

    let buf = h.stoat.render();
    emit_apc_scene(&mut h.stoat);

    let mut raw = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        raw.extend(batch);
    }
    let scene = String::from_utf8_lossy(&raw);
    let cmds = command::decode_stream(&raw);

    // A run's text streams between its open and close markers, so it reaches
    // the terminal through the APC scene rather than the cell grid.
    assert!(
        scene.contains("rust-analyzer"),
        "the error head streams into the APC scene"
    );
    assert!(
        scene.contains("diagnostics"),
        "the wrapped tail streams into the APC scene"
    );

    // The popout's bottom line paints directly above the bar at the bar's
    // Ui scale.
    let popout_bottom = (buf.area.height - 2) as i16 * 16;
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::TextRun(t) if t.scale == ui && t.row == popout_bottom
        )),
        "the popout paints as a Ui-scale run above the bar"
    );

    // The rich arm keeps the text off the cell grid, unlike the fallback.
    let in_cells = (0..buf.area.height).any(|y| {
        let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        row.contains("rust-analyzer")
    });
    assert!(!in_cells, "no grid cell carries the error text");
}

#[test]
fn diff_status_halves_emit_ui_scale_runs_under_stoatty() {
    use stoat::theme::TypeRole;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(120, 10);
    h.stoat.minimap_override = Some(false);
    h.stage_review_scenario("/repo", &[("a.rs", "a\nb\nc\nold\n", "a\nb\nc\nnew\n")]);
    h.stoat.set_diff_warm_auto(true);
    h.open_file(&PathBuf::from("/repo/a.rs"));
    h.settle_diff_jobs();
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .set_diff_view(true);
    h.type_keys("j");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let buf = h.stoat.render();
    emit_apc_scene(&mut h.stoat);

    let mut raw = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        raw.extend(batch);
    }
    let cmds = command::decode_stream(&raw);
    let status_y = buf.area.height - 1;
    let status_row: String = (0..buf.area.width)
        .map(|x| buf[(x, status_y)].symbol())
        .collect();
    let ui_run = |name: &str| {
        cmds.iter().any(|c| {
            matches!(
                c,
                Command::TextRun(t) if t.scale == h.stoat.theme.type_scale(TypeRole::Ui)
                    && t.row == status_y as i16 * 16
                    && t.text == format!(" {name} ")
            )
        })
    };

    assert_eq!(
        (
            ui_run("vs HEAD \u{b7} structural diff \u{b7} hunk - / 1"),
            ui_run("2:1"),
            status_row.contains("structural diff"),
        ),
        (true, true, false),
        "the metrics and the position stream as Ui-scale runs on the status row, with no grid \
         text",
    );
}

#[test]
fn transient_status_message_keeps_the_rich_status_bar() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.set_status("Current working directory is now /w");

    let buf = h.stoat.render();
    emit_apc_scene(&mut h.stoat);

    let mut raw = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        raw.extend(batch);
    }
    let scene = String::from_utf8_lossy(&raw);

    assert!(
        scene.contains("Current working directory"),
        "the status message streams into the APC scene"
    );
    let in_cells = (0..buf.area.height).any(|y| {
        let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        row.contains("Current working directory")
    });
    assert!(!in_cells, "no grid cell carries the status message");
}

#[test]
fn quitting_hands_the_terminal_its_own_defaults_back() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    emit_reset_default_colors(&h.stoat);

    let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    assert_eq!(
        sent,
        b"\x1b]110\x1b\\\x1b]111\x1b\\".to_vec(),
        "OSC 110 and 111 undo the defaults the session overrode",
    );
}

/// The theme's default colors go to the terminal of every window, since each
/// terminal resolves its own defaults.
#[test]
fn the_theme_colors_go_to_every_window() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (main_tx, mut main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    let w2 = h.stoat.windows.open("w2".to_owned());

    emit_theme_default_colors(&h.stoat);

    let colors = osc_default_colors(&h.stoat.theme);
    assert_eq!(
        (
            std::iter::from_fn(|| main_rx.try_recv().ok()).collect::<Vec<_>>(),
            std::iter::from_fn(|| window_rx.try_recv().ok()).collect::<Vec<_>>(),
        ),
        (
            vec![colors.clone()],
            vec![ApcBatch {
                window: w2,
                bytes: colors,
            }],
        ),
    );
}

/// A main channel installed again keeps the window channel installed before
/// it, so an Extended Window's batches still reach its terminal.
#[test]
fn a_main_channel_installed_again_keeps_the_window_channel() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (main_tx, _main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx.clone());
    h.stoat.set_window_apc_tx(window_tx);
    h.stoat.set_apc_tx(main_tx);
    let w2 = h.stoat.windows.open("w2".to_owned());

    emit_theme_default_colors(&h.stoat);

    assert_eq!(
        std::iter::from_fn(|| window_rx.try_recv().ok()).collect::<Vec<_>>(),
        vec![ApcBatch {
            window: w2,
            bytes: osc_default_colors(&h.stoat.theme),
        }],
    );
}

/// The commands addressed to the process rather than to one window reach the
/// main window's terminal, whatever window the sender carries.
#[test]
fn process_commands_go_to_the_main_window() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (main_tx, mut main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    let w2 = h.stoat.windows.open("w2".to_owned());
    h.stoat.apc_tx = h.stoat.apc_tx.take().map(|tx| tx.to(w2));
    h.stoat.aux_windows.insert(7, (10, 4));
    let pane = h.stoat.active_workspace().panes.focus();

    emit_reset_default_colors(&h.stoat);
    emit_config_reload(&h.stoat);
    emit_zoom_capture(&h.stoat, true);
    emit_font_step(&h.stoat, 1);
    emit_windows(&mut h.stoat);
    h.stoat
        .active_workspace_mut()
        .panes
        .pane_mut(pane)
        .placement = Placement::Window(5);
    raise_detached_window(&h.stoat, pane);

    let encoded = |encode: &dyn Fn(&mut Vec<u8>)| {
        let mut out = Vec::new();
        encode(&mut out);
        out
    };
    assert_eq!(
        (
            std::iter::from_fn(|| main_rx.try_recv().ok()).collect::<Vec<_>>(),
            std::iter::from_fn(|| window_rx.try_recv().ok()).collect::<Vec<_>>(),
        ),
        (
            vec![
                b"\x1b]110\x1b\\\x1b]111\x1b\\".to_vec(),
                encoded(&command::encode_config_reload_into),
                encoded(&|out| command::encode_zoom_capture_into(out, true, true)),
                encoded(&|out| command::encode_font_step_into(out, 1)),
                encoded(&|out| {
                    command::encode_window_close_into(
                        out,
                        &command::WindowCloseCommand { window: 7 },
                    )
                }),
                command::encode_window_focus(&command::WindowFocusCommand { window: 5 }),
            ],
            Vec::new(),
        ),
    );
}

/// A window without the focus pools no surface of the modal that the focused
/// window shows.
#[test]
fn a_window_without_the_focus_pools_no_modal_surface() {
    use stoat_action::OpenFileFinder;
    use stoatty_protocol::command::{Command, NON_PANE_POOL_BASE};

    let mut h = stoat::test_harness::TestHarness::default();
    let (main_tx, _main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    let root = PathBuf::from("/finder");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let size = h.stoat.size();
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = size;

    h.stoat.in_window(w, emit_smooth_scroll);

    let modal_pools: Vec<u32> = drain_apc_window(&mut window_rx, w)
        .into_iter()
        .filter_map(|command| match command {
            Command::PoolRegion(region) if region.pool >= NON_PANE_POOL_BASE => Some(region.pool),
            _ => None,
        })
        .collect();
    assert_eq!(modal_pools, Vec::<u32>::new());
}

/// Another window's emit leaves the records of the main window's detached
/// panes as they were, since only the main window's layout holds those panes.
#[test]
fn an_emit_in_another_window_keeps_the_detached_pane_records() {
    use stoat::pool_state::WindowPage;

    let mut h = stoat::test_harness::TestHarness::default();
    let (main_tx, _main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, _window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    let region = PoolRegionCommand {
        pool: 7,
        top: 0,
        left: 0,
        width: 10,
        height: 4,
        window: 3,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    h.stoat.window_pages.insert(
        7,
        WindowPage {
            view: View::Label("detached".into()),
            region,
            page: Buffer::empty(Rect::default()),
            spare: Buffer::empty(Rect::default()),
        },
    );
    h.stoat.aux_cursor = Some((7, 1, 2));
    let size = h.stoat.size();
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = size;

    h.stoat.in_window(w, emit_smooth_scroll);

    assert_eq!(
        (
            h.stoat.window_pages.keys().copied().collect::<Vec<_>>(),
            h.stoat.aux_cursor,
        ),
        (vec![7], Some((7, 1, 2)))
    );
}

/// A window without the focus pools neither the palette nor a hover that the
/// window holding the focus pools.
#[test]
fn a_window_without_the_focus_pools_no_palette_and_no_hover() {
    use ratatui::style::Style;
    use stoat::{
        lsp::hover::HoverPopup,
        pool_state::non_pane_pool::{HOVER, PALETTE},
    };
    use stoat_action::OpenCommandPalette;
    use stoatty_protocol::command::{Command, NON_PANE_POOL_BASE};

    let mut h = stoat::test_harness::TestHarness::default();
    let (main_tx, mut main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    let size = h.stoat.size();
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = size;
    let _ = h.stoat.render();
    let editor = h.stoat.focused_editor_ids().expect("a focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(
        vec![vec![("hover".to_owned(), Style::default())]],
        0,
        editor,
    ));
    action_handlers::dispatch(&mut h.stoat, &OpenCommandPalette);
    h.settle();

    emit_smooth_scroll(&mut h.stoat);
    h.stoat.in_window(w, |stoat| {
        let _ = stoat.render();
        emit_smooth_scroll(stoat);
    });

    let modal_pools = |cmds: Vec<Command>| -> Vec<u32> {
        cmds.into_iter()
            .filter_map(|cmd| match cmd {
                Command::PoolRegion(region) if region.pool >= NON_PANE_POOL_BASE => {
                    Some(region.pool)
                },
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        (
            modal_pools(drain_apc(&mut main_rx)),
            modal_pools(drain_apc_window(&mut window_rx, w)),
        ),
        (vec![PALETTE, HOVER], Vec::new())
    );
}

/// A dimming modal open in the window holding the focus fades no page of
/// another window, so that window's first emit is the one it sends with no
/// modal open.
#[test]
fn a_dimming_modal_fades_no_page_of_another_window() {
    use stoat_action::OpenFileFinder;

    let first_emit = |modal: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.settings.ui_modal_dim = Some(0.65);
        let (main_tx, _main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
        h.stoat.set_apc_tx(main_tx);
        h.stoat.set_window_apc_tx(window_tx);
        if modal {
            action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
            h.settle();
        }
        let size = h.stoat.size();
        let w = h.stoat.windows.open("w2".to_owned());
        h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = size;

        h.stoat.in_window(w, |stoat| {
            let _ = stoat.render();
            emit_smooth_scroll(stoat);
        });
        h.settle();
        (h.stoat.modal_dim(), drain_apc_window(&mut window_rx, w))
    };

    let (dim, with_modal) = first_emit(true);
    assert_eq!((dim, with_modal), (0.65, first_emit(false).1));
}

/// An Extended Window's emit pools its own pane through its own stream, and
/// the main window's stream carries none of it.
#[test]
fn a_window_emit_leaves_through_its_own_stream() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (main_tx, mut main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = Rect::new(0, 0, 40, 10);

    event_loop::paint_extended_windows(&mut h.stoat);
    h.stoat.in_window(w, emit_smooth_scroll);
    h.settle();

    let pane_index = h.stoat.in_window(w, |stoat| {
        let ws = stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    });
    let pools = |commands: Vec<Command>| -> Vec<u32> {
        commands
            .into_iter()
            .filter_map(|command| match command {
                Command::PoolRegion(region) => Some(region.pool),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        (
            pools(drain_apc_window(&mut window_rx, w)),
            pools(drain_apc(&mut main_rx))
        ),
        (vec![pane_index], Vec::new())
    );
}

/// A window without the focus keeps the stack pool of its changes view and
/// that pool's mask while a rebase screen is open, since only the window that
/// holds the focus paints that screen.
#[test]
fn a_window_without_the_focus_keeps_its_stack_pool_beside_a_rebase() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (main_tx, _main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    h.stoat.stoatty_protocol = RESIDENT_POOL_PROTOCOL;
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    let size = h.stoat.size();
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = size;
    h.stage_review_scenario("/repo", TWO_FILES);
    h.stoat.focus_window(w);
    h.open_file(&PathBuf::from("/repo/a.txt"));
    h.cover_with_diff_changes(false);
    h.settle();
    h.stoat.focus_window(MAIN_WINDOW);
    h.stoat.active_workspace_mut().rebase = Some(stoat::rebase::RebaseState::new(
        PathBuf::from("/repo"),
        "onto".into(),
        vec![],
    ));

    let (pool, rect, mask) = h.stoat.in_window(w, |stoat| {
        let _ = stoat.render();
        emit_smooth_scroll(stoat);
        let (pool, _, region) = diff_changes_pool_panes(stoat, None)[0];
        let rect = Rect::new(region.left, region.top, region.width, region.height);
        (pool, rect, resident_pool_rects(stoat))
    });

    let pools: Vec<u32> = drain_apc_window(&mut window_rx, w)
        .into_iter()
        .filter_map(|command| match command {
            Command::PoolRegion(region) => Some(region.pool),
            _ => None,
        })
        .collect();
    assert_eq!((pools, mask), (vec![pool], vec![rect]));
}

/// A 300-line file in a stoatty harness whose view rests on row 100 after one
/// settled emit, with the cursor above the view on row 0, and the file's
/// path.
fn rested_reload_view() -> (
    stoat::test_harness::TestHarness,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    PathBuf,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/reload-swap");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, reload_body(0, 0).as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    let _ = h.stoat.render();
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 100;
        editor.scroll_offset = 100.0;
    }
    let _ = h.stoat.render();
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    drain_apc(&mut rx);
    (h, rx, path)
}

/// The lines `line 0` to `line 299` with `count` new lines inserted before
/// line `at`.
fn reload_body(at: usize, count: usize) -> String {
    let line = |i: usize| format!("line {i}\n");
    let new: String = (0..count).map(|i| format!("new {i}\n")).collect();
    (0..at).map(line).collect::<String>() + &new + &(at..300).map(line).collect::<String>()
}

/// The drop, region, scroll, and reposition frames of the pane pools among
/// `commands`, in order, each scroll with the row it targets in the region
/// its pass declared.
fn pane_pool_moves(commands: Vec<command::Command>) -> Vec<(&'static str, Option<u64>)> {
    use stoatty_protocol::command::{Command, NON_PANE_POOL_BASE};

    let mut height = 0;
    commands
        .into_iter()
        .filter_map(|command| match command {
            Command::PoolDrop(drop) if drop.pool < NON_PANE_POOL_BASE => Some(("drop", None)),
            Command::PoolRegion(region) if region.pool < NON_PANE_POOL_BASE => {
                height = u64::from(region.height);
                Some(("region", None))
            },
            Command::Scroll(scroll) if scroll.pool < NON_PANE_POOL_BASE => {
                let within = (u64::from(scroll.fraction) * height + 32_768) / 65_536;
                Some(("scroll", Some(scroll.page * height + within)))
            },
            Command::Reposition(reposition) if reposition.pool < NON_PANE_POOL_BASE => {
                Some(("reposition", None))
            },
            _ => None,
        })
        .collect()
}

/// A reload that moves a rested view reaches the terminal as a swap. The pool
/// drops and declares again in one pass, and its one scroll targets row 180,
/// the view's top once 80 lines arrive above it, with no reposition.
#[test]
fn a_reload_that_moves_the_view_redeclares_the_pool() {
    let (mut h, mut rx, path) = rested_reload_view();
    h.fake_fs()
        .insert_file(&path, reload_body(10, 80).as_bytes());
    auto_reload::reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();
    emit_smooth_scroll(&mut h.stoat);

    assert_eq!(
        pane_pool_moves(drain_apc(&mut rx)),
        [("drop", None), ("region", None), ("scroll", Some(180))],
    );
}

/// A reload that moves a changes view's stack reaches the terminal as a swap
/// of the stack's pool, as an editor's reload does. Twenty lines arrive at the
/// end of the first file, and the view inside the second file's excerpt moves
/// down with its text in one scroll.
#[test]
fn a_reload_that_moves_the_stack_redeclares_its_pool() {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let lines = |edit: bool, appended: usize| {
        let line = |i: usize| match edit && i.is_multiple_of(4) {
            true => format!("line {i} edit\n"),
            false => format!("line {i}\n"),
        };
        let new: String = (0..appended).map(|i| format!("new {i}\n")).collect();
        (0..40).map(line).collect::<String>() + &new
    };
    let (base, work) = (lines(false, 0), lines(true, 0));
    h.stage_review_scenario("/repo", &[("a.txt", &base, &work), ("b.txt", &base, &work)]);
    h.cover_with_diff_changes(false);
    h.settle();
    let _ = h.stoat.render();
    {
        let state = h
            .stoat
            .active_workspace_mut()
            .focused_diff_changes_mut()
            .expect("a changes view");
        state.scroll = state.excerpts[1].top + 5;
    }
    let _ = h.stoat.render();
    emit_smooth_scroll(&mut h.stoat);
    h.settle();
    drain_apc(&mut rx);

    h.fake_fs()
        .insert_file(PathBuf::from("/repo/a.txt"), lines(true, 20).as_bytes());
    auto_reload::reload_all(&mut h.stoat, true);
    h.settle();
    let _ = h.stoat.render();
    emit_smooth_scroll(&mut h.stoat);
    let scroll = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .expect("a changes view")
        .scroll as u64;

    assert_eq!(
        pane_pool_moves(drain_apc(&mut rx)),
        [("drop", None), ("region", None), ("scroll", Some(scroll))],
    );
}

/// A reload below the view leaves the pool as it rests, with no drop, no
/// region, and no scroll.
#[test]
fn a_reload_below_the_view_keeps_the_pool() {
    let (mut h, mut rx, path) = rested_reload_view();
    h.fake_fs()
        .insert_file(&path, reload_body(250, 80).as_bytes());
    auto_reload::reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();
    emit_smooth_scroll(&mut h.stoat);

    assert_eq!(pane_pool_moves(drain_apc(&mut rx)), Vec::new());
}
