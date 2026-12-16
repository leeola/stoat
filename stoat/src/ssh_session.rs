//! The session half of the ssh and mosh handoff: handing the window to a
//! remote stoat, passing its output through, and taking the window back.
//!
//! The handoff retires everything this session declared to the terminal, so
//! it reaches the image and pool emitters and the zoom claim, which sit above
//! the state. The types and the argument lists stay with the state in
//! [`ssh`](crate::ssh).

use crate::{
    apc_emit,
    app::{Stoat, UpdateEffect},
    host::terminal::{SpawnArgs, TerminalSession},
    run,
    ssh::{Passthrough, PassthroughLink, RemoteTarget, Transport, UiControl, mosh_argv, ssh_argv},
    window::MAIN_WINDOW,
};
use futures::FutureExt;
use std::{collections::VecDeque, sync::Arc};
use stoatty_protocol::command::{MinimapDropCommand, encode_minimap_drop_into, encode_reset_into};

/// Drop everything this session declared to the terminal and forget it was
/// declared.
///
/// Every image, pool, minimap strip, and APC component goes, both emitters
/// forget what they last sent, and the zoom claim is released. The next frame
/// therefore re-declares from scratch.
///
/// Two things need that. A handoff gives the terminal to a remote that knows
/// nothing of what is on it, and an attach brings a terminal that holds nothing
/// this session sent. Every drop is a no-op against a terminal that was never
/// declared to, so an attach calls this without checking.
///
/// The main window is seated first, so the ledger and scene retired are the main
/// window's, whichever window was seated before. No other window is open when
/// either caller runs this. A handoff refuses while one is open, and an attach
/// forgets them all first.
pub fn retire_terminal_state(stoat: &mut Stoat) {
    stoat.seat_window(MAIN_WINDOW);
    crate::image_emit::emit_drop_all_images(stoat);
    stoat.surface.ledger.images.forget();

    let mut out = Vec::new();
    stoat.surface.ledger.smooth_scroll.drop_all(&mut out);
    // The terminal that drew these pools reported their grids. The next one
    // reports its own, or none, so every term goes back to its pane's cells.
    for (_, ws) in &mut stoat.workspaces {
        ws.term_pool_grids.clear();
    }
    // The next terminal holds none of the pages these pools sent.
    stoat.surface.ledger.terminal_pages.clear();
    stoat.window_pages.clear();
    stoat.surface.ledger.diff_changes_pages.clear();
    // Nor the cursor anchor that the changes view's pool took.
    stoat.surface.ledger.stack_cursor = None;
    for (_, content) in std::mem::take(&mut stoat.surface.ledger.minimap_content) {
        encode_minimap_drop_into(
            &mut out,
            &MinimapDropCommand {
                content_id: content.content_id(),
            },
        );
    }
    for (_, strip) in std::mem::take(&mut stoat.surface.ledger.diff_view_strips) {
        encode_minimap_drop_into(
            &mut out,
            &MinimapDropCommand {
                content_id: strip.content_id(),
            },
        );
    }
    encode_reset_into(&mut out);
    if let Some(apc_tx) = stoat.apc_tx.clone() {
        let _ = apc_tx.send(out);
    }

    stoat.surface.apc_scene.clear();
    stoat.surface.apc_scene.forget_flushed();

    stoat.zoom_claimed = false;
    apc_emit::emit_zoom_capture(stoat, false);
    apc_emit::emit_reset_default_colors(stoat);
}

/// Hand the window to a stoat on `host`, or refuse and say why.
///
/// A `None` host reconnects to the workspace's stored target, and refuses when
/// it has none. `transport` is the caller's regardless, so a reconnect reaches
/// the same remote over whichever link was asked for.
///
/// The terminal state goes first. Every image, pool, minimap strip, and APC
/// component is dropped, and both emitters forget what they last sent. The
/// remote drives the same terminal from here, and nothing tells it what is
/// already on screen.
pub fn connect(
    stoat: &mut Stoat,
    transport: Transport,
    host: Option<&str>,
    args: &[String],
) -> UpdateEffect {
    // No host reconnects to where this workspace last went. The typed command
    // still picks the link, so a `:mosh` after an `:ssh` reaches the same
    // remote over the other one.
    let (host, args) = match host {
        Some(host) => (host.to_owned(), args.to_vec()),
        None => match stoat.active_workspace().remote.clone() {
            Some(target) => (target.host, target.args),
            None => {
                stoat.set_status("no remote to reconnect to");
                return UpdateEffect::Redraw;
            },
        },
    };

    if stoat.passthrough.is_some() {
        stoat.set_status("a remote session is already active");
        return UpdateEffect::Redraw;
    }
    if stoat.passthrough_link.is_none() {
        stoat.set_status(format!("{} needs the terminal UI", transport.name()));
        return UpdateEffect::Redraw;
    }
    if stoat.active_workspace().panes.has_windowed_panes() || !stoat.aux_windows.is_empty() {
        stoat.set_status(format!(
            "reattach detached panes before :{}",
            transport.name()
        ));
        return UpdateEffect::Redraw;
    }
    if stoat.windows.len() > 1 {
        stoat.set_status(format!(
            "close extended windows before :{}",
            transport.name()
        ));
        return UpdateEffect::Redraw;
    }

    if stoat.stoatty {
        retire_terminal_state(stoat);
    }

    let program = stoat
        .settings
        .ssh_program
        .as_deref()
        .unwrap_or("stoat")
        .to_owned();
    let target = RemoteTarget {
        transport,
        host,
        args,
    };
    stoat.passthrough = Some(Passthrough::Pending {
        transport,
        host: target.host.clone(),
        program,
        args: target.args.clone(),
    });

    // Recorded and saved before the remote starts, so a crash while it owns the
    // screen still leaves the workspace something to reconnect to.
    stoat.active_workspace_mut().remote = Some(target);
    stoat.save_workspace(stoat.active_workspace);

    // The keyboard flags come off before the arm. From the arm on, the input
    // thread passes what is typed to the remote session.
    if let Some(link) = &stoat.passthrough_link {
        let _ = link.ui_tx.send(UiControl::HandOver);
        link.slot.arm();
    }
    UpdateEffect::None
}

/// Start over against a terminal that just attached.
///
/// A client that attaches brings a terminal holding nothing this session sent,
/// and it is a different stoatty, or none at all. So every Extended Window is
/// forgotten, everything declared is retired, the identity resets to what a
/// fresh session starts with, the UI thread re-enters the alternate screen, and
/// the input thread identifies the new terminal.
///
/// The window socket stays with the terminal that left, so Extended Windows,
/// pane detaching and the pixel reports of presses in pools all stay off after
/// an attach. A running process has no way to learn the socket of the terminal
/// that attached.
///
/// No effect while a remote owns the screen. That session's own client is what
/// was replaced, and this process is a byte pipe with nothing declared.
///
/// Returns [`UpdateEffect::None`] because the frame that repaints comes from the
/// input thread's size report after the handshake, against the new terminal's
/// grid rather than the old one's.
pub fn terminal_replaced(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.passthrough.is_some() {
        return UpdateEffect::None;
    }

    // Each Extended Window went with the terminal that left, so no close is sent
    // for it.
    for id in stoat.windows.extended_ids() {
        stoat.forget_window(id);
    }
    retire_terminal_state(stoat);
    stoat.stoatty = false;
    stoat.stoatty_protocol = 0;
    stoat.terminal_reported = false;
    // The window socket belongs to the terminal that left.
    // FIXME: A stoatty that attaches cannot hand this process its window socket,
    // so Extended Windows and everything else on the socket stay off after an
    // attach.
    stoat.window_ipc_connected = false;

    if let Some(link) = &stoat.passthrough_link {
        let _ = link.ui_tx.send(UiControl::Resume);
        link.slot.rehandshake();
    }
    UpdateEffect::None
}

/// Ask the input thread to read the ident of the terminal on fd 0 again.
///
/// A window that moves to a display of another scale changes the cell size of
/// the winsize, and only a fresh ident states the new scale. The ask waits on
/// an idle slot, as [`PassthroughSlot::reidentify`](crate::ssh::PassthroughSlot::reidentify)
/// holds it, and a run with no link asks nothing.
pub fn reidentify_terminal(stoat: &Stoat) {
    if let Some(link) = &stoat.passthrough_link {
        link.slot.reidentify();
    }
}

/// Hand the window back to the active workspace's stored target, once both the
/// workspace and the terminal are ready.
///
/// Three points complete that pair, and each one calls here: the restore and
/// the switch that arm a workspace, and the terminal's report of the startup
/// handshake. Whichever lands last is the one that connects, and the rest
/// return without doing anything.
///
/// The terminal report is the gate because a handoff before it races the
/// report's own zoom claim and theme colors onto the remote's screen.
pub fn reconnect_when_ready(stoat: &mut Stoat) -> UpdateEffect {
    if !stoat.terminal_reported || !stoat.remote_pending {
        return UpdateEffect::None;
    }
    stoat.remote_pending = false;

    let Some(target) = stoat.active_workspace().remote.clone() else {
        return UpdateEffect::None;
    };
    connect(stoat, target.transport, Some(&target.host), &target.args)
}

/// Await the input thread's ack, or park forever when no link is installed.
///
/// A `None` link has no receiver to wait on, and an arm that returns
/// immediately spins the run loop.
pub async fn ack_recv(link: &mut Option<PassthroughLink>) -> Option<()> {
    match link {
        Some(link) => link.ack_rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Spawn the armed session now that fd 0 is no longer parsed as input.
pub fn spawn_armed(stoat: &mut Stoat) -> UpdateEffect {
    let (transport, host, program, args) = match stoat.passthrough.take() {
        Some(Passthrough::Pending {
            transport,
            host,
            program,
            args,
        }) => (transport, host, program, args),
        other => {
            stoat.passthrough = other;
            return UpdateEffect::None;
        },
    };

    // The uid names the session because it is stable across local restarts, so
    // a reopen attaches to the remote that survived and starts a fresh one when
    // it is gone, with nothing else to keep in step.
    let mut remote_args = vec![
        "--attachable".to_owned(),
        stoat.active_workspace().uid.to_string(),
    ];
    remote_args.extend(args);

    // Nothing is unset, so the inherited TERM reaches the remote. An empty
    // MOSH_ESCAPE_KEY disables mosh's Ctrl-^ the way `-e none` disables ssh's
    // `~`, and the remote editor must see both bytes.
    let spawn_args = SpawnArgs {
        program: transport.name().to_owned(),
        args: match transport {
            Transport::Ssh => ssh_argv(&host, &program, &remote_args),
            Transport::Mosh => mosh_argv(
                &host,
                &program,
                &remote_args,
                stoat.settings.mosh_server.as_deref(),
            ),
        },
        env: match transport {
            Transport::Ssh => Vec::new(),
            Transport::Mosh => vec![("MOSH_ESCAPE_KEY".to_owned(), String::new())],
        },
        env_remove: Vec::new(),
        cwd: stoat.active_workspace().git_root.clone(),
        width: stoat.size().width,
        rows: stoat.size().height,
    };

    // The local terminal host opens the PTY synchronously, so the spawn future
    // is ready on first poll.
    let spawned = stoat.terminal_host.spawn(spawn_args).now_or_never();
    let session = match spawned {
        Some(Ok(session)) => session,
        Some(Err(err)) => {
            stoat.set_status(format!("{} failed to start: {err}", transport.name()));
            return abandon(stoat);
        },
        None => {
            stoat.set_status(format!("{} failed to start", transport.name()));
            return abandon(stoat);
        },
    };

    let session: Arc<dyn TerminalSession> = Arc::from(session);
    stoat.passthrough = Some(Passthrough::Active {
        transport,
        tail: VecDeque::new(),
    });
    if let Some(link) = &stoat.passthrough_link {
        link.slot.engage(session.clone());
    }
    run::spawn_ssh_reader(&stoat.executor, session, stoat.pty_tx.clone());
    UpdateEffect::None
}

/// Give up on a spawn that never produced a session.
///
/// The forgotten emitter caches make the next frame re-declare everything, so a
/// failed spawn needs no undo beyond releasing the slot and taking the screen
/// back, which puts the keyboard flags back on.
fn abandon(stoat: &mut Stoat) -> UpdateEffect {
    if let Some(link) = &stoat.passthrough_link {
        link.slot.release();
        let _ = link.ui_tx.send(UiControl::Resume);
    }
    stoat.passthrough = None;
    UpdateEffect::Redraw
}

/// Pass one chunk of remote output to the UI thread, keeping the tail.
pub fn forward_output(stoat: &mut Stoat, data: Vec<u8>) -> UpdateEffect {
    if let Some(passthrough) = &mut stoat.passthrough {
        passthrough.push_tail(&data);
    }
    if let Some(link) = &stoat.passthrough_link {
        let _ = link.ui_tx.send(UiControl::Raw(data));
    }
    UpdateEffect::None
}

/// Take the window back after the remote stoat exited.
pub fn finish(stoat: &mut Stoat, exit_status: Option<i32>) -> UpdateEffect {
    let ended = stoat.passthrough.take();
    if let Some(link) = &stoat.passthrough_link {
        link.slot.release();
        let _ = link.ui_tx.send(UiControl::Resume);
    }

    stoat.zoom_claimed = false;
    apc_emit::sync_zoom_claim(stoat);
    apc_emit::emit_theme_default_colors(stoat);

    // A clean exit is the user closing the remote on purpose. Every other
    // ending is a dropped link, and the target stays for the next reopen.
    if exit_status == Some(0) {
        stoat.active_workspace_mut().remote = None;
        stoat.save_workspace(stoat.active_workspace);
    } else {
        let code = match exit_status {
            Some(code) => code.to_string(),
            None => "no status".to_owned(),
        };
        let name = ended.as_ref().map_or("remote", |p| p.transport().name());
        let message = match ended.as_ref().and_then(Passthrough::last_line) {
            Some(line) => format!("{name} exited ({code}): {line}"),
            None => format!("{name} exited ({code})"),
        };
        stoat.set_status(message);
    }
    UpdateEffect::Redraw
}
