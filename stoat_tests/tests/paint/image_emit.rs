use ratatui::buffer::Buffer;
use std::{
    collections::HashSet,
    io::Cursor,
    path::{Path, PathBuf},
};
use stoat::{
    action_handlers, event_loop,
    host::FakeFsOp,
    image_emit::{GLOBAL_IMAGE_ID_BASE, emit_drop_all_images, emit_images},
    pane::View,
    pool_state::GLOBAL_PANE_INDEX_BASE,
    test_fixture::image_emit::{CELL, actions},
    test_harness::TestHarness,
    window::MAIN_WINDOW,
};
use stoat_action::OpenFile;
use stoatty_protocol::kitty::Action;
use tokio::sync::mpsc::UnboundedReceiver;

/// A file that fails to read resolves to no bytes, and the finished read
/// wakes the loop for the next frame. Read again there, a deleted or corrupt
/// file is read at the frame rate. The failure lasts while a pane shows the
/// file, and goes with the pane.
#[test]
fn a_file_that_fails_to_read_is_read_once_while_its_pane_shows_it() {
    let mut h = TestHarness::with_size(40, 12);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = 2;
    h.stoat.surface.cell_pixels = Some(CELL);

    // A header that sizes the pane, over image data cut short. The picture
    // is larger than the pane, so the read decodes it rather than passing
    // the file through.
    let cut = {
        let buffer = image::RgbaImage::from_pixel(400, 400, image::Rgba([1, 2, 3, 255]));
        let mut out = Cursor::new(Vec::new());
        buffer
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        let png = out.into_inner();
        let idat = png
            .windows(4)
            .position(|window| window == b"IDAT")
            .expect("an IDAT chunk");
        png[..idat + 8].to_vec()
    };
    h.fake_fs().insert_file("/repo/cut.png", cut);
    h.fake_fs().insert_file("/repo/a.txt", b"text");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");

    let open = |h: &mut TestHarness, name: &str| {
        action_handlers::dispatch(
            &mut h.stoat,
            &OpenFile {
                path: PathBuf::from(format!("/repo/{name}")),
            },
        );
        h.settle();
    };
    let showing_an_image = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        matches!(ws.panes.pane(ws.panes.focus()).view, View::Image { .. })
    };
    let reads = |h: &TestHarness| {
        let file = Path::new("/repo/cut.png");
        h.fake_fs()
            .ops()
            .into_iter()
            .filter(|op| matches!(op, FakeFsOp::Read { path } if path == file))
            .count()
    };

    open(&mut h, "cut.png");
    assert!(showing_an_image(&h), "the header opens an image pane");
    let opened = reads(&h);
    for _ in 0..3 {
        emit_images(&mut h.stoat);
        h.settle();
    }
    assert_eq!(
        reads(&h) - opened,
        1,
        "the file is read once, however many frames draw",
    );
    assert_eq!(
        h.stoat
            .surface
            .ledger
            .images
            .pending
            .keys()
            .collect::<Vec<_>>(),
        Vec::<&PathBuf>::new(),
        "no read is in flight once the first has landed",
    );
    assert_eq!(
        h.stoat.surface.ledger.images.failed,
        HashSet::from([PathBuf::from("/repo/cut.png")]),
    );

    open(&mut h, "a.txt");
    emit_images(&mut h.stoat);
    assert_eq!(
        h.stoat.surface.ledger.images.failed,
        HashSet::new(),
        "the failure goes with the pane"
    );
}

/// A split clones an image pane, so both panes show the one transmitted
/// image, each through a placement of its own.
#[test]
fn a_split_image_pane_places_the_image_in_both_panes() {
    let mut h = TestHarness::with_size(80, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = 2;
    h.stoat.surface.cell_pixels = Some(CELL);

    let png = {
        let buffer = image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]));
        let mut out = Cursor::new(Vec::new());
        buffer
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    };
    h.fake_fs().insert_file("/repo/a.png", png);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: PathBuf::from("/repo/a.png"),
        },
    );
    h.settle();
    h.type_action("SplitRight()");
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    emit_images(&mut h.stoat);
    h.settle();
    emit_images(&mut h.stoat);
    let mut puts = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        for (action, id, placement, _) in actions(&batch) {
            if action == Action::Put {
                puts.push((id, placement));
            }
        }
    }
    puts.sort_unstable();
    assert_eq!(
        puts,
        [(1, 1), (1, 2)],
        "each pane puts its own placement of image 1",
    );
}

/// An 80 by 24 harness under a stoatty that draws images, with the APC
/// channel installed and a 4 by 4 picture at `/repo/a.png`.
fn image_harness() -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let mut h = TestHarness::with_size(80, 24);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = 2;
    h.stoat.surface.cell_pixels = Some(CELL);

    let png = {
        let buffer = image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]));
        let mut out = Cursor::new(Vec::new());
        buffer
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    };
    h.fake_fs().insert_file("/repo/a.png", png);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    (h, rx)
}

/// Show `/repo/a.png` in a Global Pane of the main window, and paint one frame
/// of both passes so the pane has its area.
fn pin_the_picture(h: &mut TestHarness) {
    h.stoat
        .add_global_pane(
            MAIN_WINDOW,
            View::Image {
                path: PathBuf::from("/repo/a.png"),
                px: (4, 4),
            },
        )
        .expect("the main window is open");
    let mut buf = Buffer::empty(h.stoat.size());
    event_loop::paint_frame(&mut h.stoat, &mut buf);
}

/// The ids transmitted, the `(id, placement)` pairs put, and the ids deleted
/// with their pixels on `rx`, each sorted, draining it.
fn image_traffic(rx: &mut UnboundedReceiver<Vec<u8>>) -> (Vec<u32>, Vec<(u32, u32)>, Vec<u32>) {
    let (mut transmits, mut puts, mut freed) = (Vec::new(), Vec::new(), Vec::new());
    while let Ok(batch) = rx.try_recv() {
        for (action, id, placement, free_data) in actions(&batch) {
            match action {
                Action::Transmit => transmits.push(id),
                Action::Put => puts.push((id, placement)),
                Action::Delete if free_data => freed.push(id),
                _ => {},
            }
        }
    }
    transmits.sort_unstable();
    puts.sort_unstable();
    freed.sort_unstable();
    (transmits, puts, freed)
}

/// A Global Pane's image takes an id past the global base and a placement past
/// its pane's index, so the same file in a session pane keeps its own.
#[test]
fn a_global_image_takes_ids_clear_of_the_session_s() {
    let (mut h, mut rx) = image_harness();
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: PathBuf::from("/repo/a.png"),
        },
    );
    h.settle();
    pin_the_picture(&mut h);
    let session_pane = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };

    for _ in 0..2 {
        emit_images(&mut h.stoat);
        h.stoat.in_global(emit_images);
        h.settle();
    }
    assert_eq!(
        image_traffic(&mut rx),
        (
            vec![1, GLOBAL_IMAGE_ID_BASE + 1],
            vec![
                (1, session_pane + 1),
                (GLOBAL_IMAGE_ID_BASE + 1, GLOBAL_PANE_INDEX_BASE + 1),
            ],
            vec![],
        ),
        "the column's image should take ids clear of the session's",
    );
}

/// Quitting deletes a global column's images with their pixels, with no image
/// in the session.
#[test]
fn quitting_deletes_a_global_column_s_images() {
    let (mut h, mut rx) = image_harness();
    pin_the_picture(&mut h);
    for _ in 0..2 {
        h.stoat.in_global(emit_images);
        h.settle();
    }
    while rx.try_recv().is_ok() {}

    emit_drop_all_images(&h.stoat);
    assert_eq!(
        image_traffic(&mut rx),
        (vec![], vec![], vec![GLOBAL_IMAGE_ID_BASE + 1]),
        "quitting should delete the column's image",
    );
}
