use std::{
    collections::HashSet,
    io::Cursor,
    path::{Path, PathBuf},
};
use stoat::{
    action_handlers,
    host::FakeFsOp,
    image_emit::emit_images,
    pane::View,
    test_fixture::image_emit::{CELL, actions},
    test_harness::TestHarness,
};
use stoat_action::OpenFile;
use stoatty_protocol::kitty::Action;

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
