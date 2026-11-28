use futures::channel::oneshot;
use stoat::lsp::{pending::StampedPending, stamp::DocumentStamp};

/// A stamp needs a buffer to name, so these go through the harness rather
/// than constructing one.
fn stamped_harness() -> (stoat::test_harness::TestHarness, DocumentStamp) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    stoat::test_fixture::open_scratch_file(&mut h, "fn a() {}\n");
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    let stamp = DocumentStamp::take(&h.stoat, buffer_id, stoat::host::OffsetEncoding::Utf16)
        .expect("the open buffer stamps");
    (h, stamp)
}

/// A stamped request still running asks for the pass that collects it when
/// it lands, as a plain request does.
#[test]
fn a_running_stamped_request_asks_for_the_pass_that_collects_it() {
    let (mut h, stamp) = stamped_harness();
    let notify = stoat::test_notify();
    let (tx, rx) = oneshot::channel();
    let mut slot = StampedPending::default();
    slot.arm(
        Some(stamp),
        h.stoat
            .executor
            .spawn(async move { rx.await.unwrap_or(0u8) }),
    );
    assert_eq!(
        slot.poll(&notify),
        None,
        "a request still running answers nothing"
    );

    assert_eq!(tx.send(7), Ok(()), "the request awaits its reply");
    assert!(
        h.wakes_when_parked(notify.clone()),
        "its landing asks for the next pass"
    );
    assert_eq!(
        slot.poll(&notify),
        Some((stamp, 7)),
        "the next pass collects it"
    );
}

#[test]
fn a_resolved_stamped_request_yields_its_stamp_with_the_value() {
    let (mut h, stamp) = stamped_harness();
    let mut slot = StampedPending::default();
    slot.arm(Some(stamp), h.stoat.executor.spawn(async { 7u8 }));
    h.settle();

    assert_eq!(
        slot.poll(&stoat::test_notify()),
        Some((stamp, 7)),
        "the stamp comes back with the value"
    );
    assert!(!slot.is_pending(), "and the slot empties");
}

#[test]
fn arming_without_a_stamp_empties_the_slot() {
    let (h, stamp) = stamped_harness();
    let mut slot = StampedPending::default();
    slot.arm(Some(stamp), h.stoat.executor.spawn(async { 7u8 }));

    slot.arm(None, h.stoat.executor.spawn(async { 9u8 }));
    assert!(
        !slot.is_pending(),
        "an unstampable request drops with the one it replaced"
    );
}
