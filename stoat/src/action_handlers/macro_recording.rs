use crate::{
    app::{Stoat, UpdateEffect},
    keymap,
    register::Register,
};
use crossterm::event::{Event, KeyEvent};

/// State for an in-progress macro recording. The `keys` vector grows
/// every time `Stoat::handle_key` accepts a key while this is `Some`,
/// excluding the `Q` keypress that toggles recording itself.
pub struct MacroRecording {
    pub(crate) register: Register,
    pub keys: Vec<KeyEvent>,
}

/// Toggle recording. Off -> start recording into the most-recently
/// selected register (or `@` when none was set); on -> stop and write the
/// captured keys to that register as text.
///
/// The macro lands in an ordinary register rather than a store of its own, so
/// a user pastes one to read it, edits the text, and writes a macro by hand
/// without ever recording it.
pub(super) fn toggle_record(stoat: &mut Stoat) -> UpdateEffect {
    if let Some(rec) = stoat.macro_recording.take() {
        let text = keymap::macro_to_text(&rec.keys);
        let name = rec.register.name();
        if super::yank::write_fragments_to_register(stoat, rec.register, vec![text]) {
            stoat.set_status(format!("recorded to register {name}"));
            tracing::debug!(
                target: "stoat::edit",
                register = %name,
                keys = rec.keys.len(),
                "macro recorded"
            );
        }
    } else {
        let register = stoat.macro_register();
        stoat.set_status(format!("recording to register {}", register.name()));
        tracing::debug!(target: "stoat::edit", register = %register.name(), "macro recording");
        stoat.macro_recording = Some(MacroRecording {
            register,
            keys: Vec::new(),
        });
    }
    UpdateEffect::Redraw
}

/// Arm the replay chord. The next char keypress in normal/select
/// mode names a register and triggers [`execute_replay`].
///
/// The pending count is taken here rather than read at the register keypress,
/// because the dispatch running this clears it before that key arrives. Taking
/// it also keeps it off the macro's first key, which would otherwise consume a
/// count meant for the whole replay.
pub(super) fn arm_replay(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_macro_replay = Some(stoat.take_pending_count().unwrap_or(1).max(1));
    UpdateEffect::Redraw
}

/// Resolve the register from `ch` and replay its stored macro `count` times by
/// re-feeding each captured [`KeyEvent`] through [`Stoat::update`].
/// No-op when the register is empty or unnamed.
///
/// The count repeats the whole body rather than any one key, so a macro that
/// ends where it started repeats from there.
///
/// Replaying a register already partway through a replay is refused. The keys
/// are re-fed through the path that started this one, so a macro naming itself,
/// directly or through another, would otherwise never stop.
pub(crate) fn execute_replay(stoat: &mut Stoat, ch: char, count: u32) -> UpdateEffect {
    let register = super::yank::register_for_char(ch);
    if stoat.replaying_registers.contains(&register) {
        stoat.set_status(format!("register {} is already replaying", register.name()));
        return UpdateEffect::Redraw;
    }

    // One value, since a macro is one key sequence. A multi-fragment register
    // holds a multi-selection yank rather than something to replay.
    let text = super::yank::read_register_fragments(stoat, register)
        .filter(|fragments| fragments.len() == 1)
        .map(|mut fragments| fragments.remove(0));
    let Some(text) = text else {
        stoat.set_status(format!("register {} is empty", register.name()));
        return UpdateEffect::Redraw;
    };
    let Some(keys) = keymap::macro_from_text(&text) else {
        stoat.set_status(format!("register {} does not hold keys", register.name()));
        return UpdateEffect::Redraw;
    };

    tracing::debug!(
        target: "stoat::edit",
        register = %register.name(),
        keys = keys.len(),
        count,
        "macro replay"
    );
    stoat.replaying_registers.push(register);
    let mut effect = UpdateEffect::None;
    for _ in 0..count {
        for key in &keys {
            let outcome = stoat.update(Event::Key(*key));
            if matches!(outcome, UpdateEffect::Quit) {
                stoat.replaying_registers.pop();
                return UpdateEffect::Quit;
            }
            if matches!(outcome, UpdateEffect::Redraw) {
                effect = UpdateEffect::Redraw;
            }
        }
    }
    stoat.replaying_registers.pop();
    effect
}

/// Append `key` to the active recording's key buffer. No-op when no
/// recording is in progress. Called from [`Stoat::handle_key`]
/// before chord dispatch so every keypress between `Q` toggles is
/// captured.
///
/// Keys a replay re-feeds are skipped. They are the expansion of the one key
/// that named the register, which was itself captured, so recording them too
/// would store the inner macro's body inline where its name belongs.
pub(crate) fn capture(stoat: &mut Stoat, key: &KeyEvent) {
    if !stoat.replaying_registers.is_empty() {
        return;
    }
    if let Some(rec) = stoat.macro_recording.as_mut() {
        rec.keys.push(*key);
    }
}
