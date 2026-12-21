//! The IPC socket's server side, on the compositor's event loop.
//!
//! Bounds (#4): a request line, a connection's reply backlog, the connection and
//! subscriber counts and the work done per dispatch are all capped, and replies are
//! written non-blocking from a queue — a client that floods, pipelines or stops
//! reading is dropped, never allowed to freeze or OOM the compositor. Every request,
//! reads and the event stream included, is authorized against the peer's credentials
//! (#13): any live same-uid process may read, nobody else gets anything.

use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::{Arc, atomic::{AtomicUsize, Ordering}},
};

use smithay::reexports::calloop::{Interest, Mode, PostAction, generic::Generic};

use super::{Event, Reply, Request, Response};
use veltrix_access::{Consent, Operation, Peer};
use crate::{config, outputs, state::Hyalo};

#[derive(Default)]
pub struct IpcState {
    path: Option<PathBuf>,
    subscribers: Vec<Subscriber>,
    /// Retries the subscribers with a backlog while any has one (`flush_subscribers`).
    flush_timer: Option<smithay::reexports::calloop::RegistrationToken>,
    /// Live request connections, for the cap in `accept`.
    connections: Arc<AtomicUsize>,
    /// Epoch, serial, session boundaries and watched launches (observe.rs).
    pub observe: super::observe::Observation,
}

/// What a subscriber still has to read, and since when it has been behind. Never written to
/// blocking: a subscriber is either drained a little at a time from the event loop or dropped.
/// `sent` is how much of `out` already went: draining from the front per write is quadratic.
struct Subscriber {
    stream: UnixStream,
    out: Vec<u8>,
    sent: usize,
    behind_since: Option<std::time::Instant>,
}

impl Subscriber {
    fn backlog(&self) -> usize {
        self.out.len() - self.sent
    }
}

/// A subscriber more than this behind, in bytes or in time, is closed — never thinned: what it
/// got stays contiguous, and its end of the stream says it must resubscribe (observe.rs).
const MAX_BACKLOG: usize = 1 << 20;
const MAX_LAG: std::time::Duration = std::time::Duration::from_secs(2);
const FLUSH_EVERY: std::time::Duration = std::time::Duration::from_millis(20);

/// The bounds on a request connection (#4). A settings patch or a minimize-target map
/// is kilobytes; 256 KiB a line is generous. Replies (windows, config) are far under
/// 4 MiB. The shell, sessiond and a handful of scripts are the real clients.
const MAX_LINE: usize = 256 * 1024;
const MAX_OUT: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 128;
const MAX_SUBSCRIBERS: usize = 32;
/// Work per dispatch, so one flooding client cannot monopolise the event loop: the
/// sources are level-triggered and fire again while data remains.
const MAX_READ_PER_DISPATCH: usize = 256 * 1024;
const MAX_ACCEPT_PER_DISPATCH: usize = 32;
/// Requests handled per dispatch: byte caps alone let 256 KiB of tiny requests
/// (~10k, each with full identity revalidation) monopolise the loop. The rest
/// stay buffered and the source re-registers; the writable edge (or the next
/// readable one) runs the next batch.
const MAX_REQUESTS_PER_DISPATCH: usize = 64;

impl Subscriber {
    /// Writes what it can without blocking. False: close it.
    fn flush(&mut self, now: std::time::Instant) -> bool {
        let _ = self.stream.set_nonblocking(true);
        while self.backlog() > 0 {
            match self.stream.write(&self.out[self.sent..]) {
                Ok(0) => return false,
                Ok(n) => self.sent += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        if self.backlog() == 0 {
            self.out.clear();
            self.sent = 0;
            self.behind_since = None;
            return true;
        }
        if self.sent > MAX_BACKLOG {
            self.out.drain(..self.sent);
            self.sent = 0;
        }
        let since = *self.behind_since.get_or_insert(now);
        self.backlog() <= MAX_BACKLOG && now.duration_since(since) < MAX_LAG
    }
}

impl Drop for IpcState {
    fn drop(&mut self) {
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub fn start(state: &mut Hyalo) {
    let path = super::socket_path(&state.socket_name.to_string_lossy());
    // The /tmp fallback lives in a private per-uid directory (ipc/mod.rs); without a
    // runtime dir, make sure of it before binding. A directory that is not ours is
    // never removed or used: IPC does not start (#13).
    let fallback = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .is_none_or(|p| !p.is_absolute());
    if fallback
        && let Some(dir) = path.parent()
        && let Err(err) = super::private_socket_dir(dir)
    {
        tracing::error!(?path, ?err, "IPC socket not available");
        return;
    }
    // A stale socket of ours from a crashed session may be removed; anything else at
    // the path (another user's socket, a planted file or symlink) is left alone and
    // IPC does not start — blindly removing it let another user squat the path (#13).
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        // Safety: geteuid cannot fail.
        if meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() } {
            let _ = std::fs::remove_file(&path);
        } else {
            tracing::error!(?path, "IPC socket path is occupied by something that is not our socket");
            return;
        }
    }
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(?path, ?err, "IPC socket not available");
            return;
        }
    };
    // Owner-only, whatever the umask: the socket discloses the desktop (#13).
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = listener.set_nonblocking(true);
    // HYALO_SOCKET was published in Hyalo::new, before threads spawn (S11); the path
    // there and here are the same `socket_path` of the same display name.
    state.ipc.path = Some(path);
    let source = Generic::new(listener, Interest::READ, Mode::Level);
    let inserted = state.loop_handle.insert_source(source, |_, listener, state| {
        for _ in 0..MAX_ACCEPT_PER_DISPATCH {
            match listener.accept() {
                Ok((stream, _)) => accept(state, stream),
                Err(_) => break,
            }
        }
        Ok(PostAction::Continue)
    });
    if let Err(err) = inserted {
        tracing::error!(?err, "IPC socket not listened to");
    }
}

/// One connection's slot in the cap, freed when its source is dropped.
struct ConnectionSlot(Arc<AtomicUsize>);
impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Where the next complete line in `buffer` ends (exclusive of the newline), or why
/// there is none yet: `None` = wait for more, `Err` = over the cap, drop the client.
fn line_end(buffer: &[u8]) -> Option<Result<usize, ()>> {
    match buffer.iter().take(MAX_LINE + 1).position(|b| *b == b'\n') {
        Some(end) => Some(Ok(end)),
        None if buffer.len() > MAX_LINE => Some(Err(())),
        None => None,
    }
}

/// Queues a reply line; false when the backlog is over the cap (drop the client).
fn queue_reply(out: &mut Vec<u8>, sent: usize, reply: &Reply) -> bool {
    match serde_json::to_vec(reply) {
        Ok(mut text) => {
            text.push(b'\n');
            out.extend_from_slice(&text);
            out.len() - sent <= MAX_OUT
        }
        Err(_) => true,
    }
}

/// Writes what the socket takes without blocking. False: close the connection.
fn flush_out(s: &mut UnixStream, out: &mut Vec<u8>, sent: &mut usize) -> bool {
    while *sent < out.len() {
        match s.write(&out[*sent..]) {
            Ok(0) => return false,
            Ok(n) => *sent += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    if *sent == out.len() {
        out.clear();
        *sent = 0;
    } else if *sent > MAX_BACKLOG {
        out.drain(..*sent);
        *sent = 0;
    }
    true
}

fn accept(state: &mut Hyalo, stream: UnixStream) {
    if state.ipc.connections.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
        return; // Dropped: the cap is the answer to a connection flood (#4).
    }
    state.ipc.connections.fetch_add(1, Ordering::Relaxed);
    let slot = ConnectionSlot(state.ipc.connections.clone());
    let peer = Peer::from_socket(&stream).map_err(|e| format!("AccessDenied: {e}"));
    let _ = stream.set_nonblocking(true);
    let mut buffer: Vec<u8> = Vec::new();
    let mut out: Vec<u8> = Vec::new();
    let mut sent = 0usize;
    let mut warned = false;
    let mut eof = false;
    // Edge-triggered read+write: replies flush from the queue when the socket takes
    // them, without a writable level-trigger spinning the loop while it is idle, and
    // without ever flipping the socket blocking (#4).
    let source = Generic::new(stream, Interest { readable: true, writable: true }, Mode::Edge);
    let _ = state.loop_handle.insert_source(source, move |readiness, stream, state| {
        let _slot = &slot;
        // Safety: the stream is only ever read and written here, never closed under us.
        let s = unsafe { stream.get_mut() };
        if readiness.writable && !flush_out(s, &mut out, &mut sent) {
            return Ok(PostAction::Remove);
        }
        let mut read_capped = false;
        if readiness.readable && !eof {
            let mut chunk = [0u8; 4096];
            let mut read = 0;
            loop {
                match s.read(&mut chunk) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => {
                        buffer.extend_from_slice(&chunk[..n]);
                        read += n;
                        if read >= MAX_READ_PER_DISPATCH {
                            read_capped = true;
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return Ok(PostAction::Remove),
                }
            }
        }
        // Complete lines, in order, from a cursor: one drain at the end, not one per
        // line (the old per-line drain was quadratic on a pipelined burst, #4).
        let mut offset = 0;
        let mut handled = 0usize;
        let mut capped = false;
        while let Some(line) = line_end(&buffer[offset..]) {
            if handled >= MAX_REQUESTS_PER_DISPATCH {
                capped = true;
                break;
            }
            let Ok(end) = line else { return Ok(PostAction::Remove) }; // Over MAX_LINE.
            let text = String::from_utf8_lossy(&buffer[offset..offset + end]);
            let text = text.trim().to_owned();
            offset += end + 1;
            if text.is_empty() {
                continue;
            }
            handled += 1;
            match serde_json::from_str::<Request>(&text) {
                Ok(Request::EventStream { snapshot }) => {
                    // The stream discloses the desktop live: authorized like a read,
                    // which is to say peer-checked (#13) — it used to skip checks.
                    let denied = authorize(&Request::EventStream { snapshot }, peer.as_ref().map_err(String::as_str), state.consent.get());
                    if let Err(message) = denied {
                        if !queue_reply(&mut out, sent, &Reply::AccessDenied { error: message, code: "AccessDenied" }) {
                            return Ok(PostAction::Remove);
                        }
                        continue;
                    }
                    if state.ipc.subscribers.len() >= MAX_SUBSCRIBERS {
                        if !queue_reply(&mut out, sent, &Reply::Error("too many event subscribers".into())) {
                            return Ok(PostAction::Remove);
                        }
                        continue;
                    }
                    let Ok(clone) = s.try_clone() else { return Ok(PostAction::Remove) };
                    // Whatever replies are still queued go first, then Handled, then the
                    // snapshot — all in the subscriber's backlog, in this same dispatch:
                    // nothing can be broadcast in between (observe.rs, the barrier), and
                    // nothing is written blocking, however large.
                    let mut sub_out = std::mem::take(&mut out);
                    let sub_sent = sent;
                    sent = 0;
                    if !queue_reply(&mut sub_out, sub_sent, &Reply::Ok(Response::Handled)) {
                        return Ok(PostAction::Remove);
                    }
                    if snapshot {
                        let event = state.snapshot_event();
                        let serial = state.ipc.observe.serial();
                        if let Ok(mut text) = serde_json::to_vec(&state.stamped(&event, serial)) {
                            text.push(b'\n');
                            sub_out.extend_from_slice(&text);
                        }
                    }
                    let mut sub = Subscriber { stream: clone, out: sub_out, sent: sub_sent, behind_since: None };
                    if sub.flush(std::time::Instant::now()) {
                        let behind = sub.backlog() > 0;
                        state.ipc.subscribers.push(sub);
                        if behind {
                            arm_flush(state);
                        }
                    }
                    // The connection is a stream from now on; nothing more is read from it.
                    return Ok(PostAction::Remove);
                }
                Ok(req) => {
                    let reply = match authorize_request(state, &req, peer.as_ref().map_err(String::as_str), state.consent.get()) {
                        Ok(()) => handle(state, req, peer.as_ref().ok()),
                        Err(message) => {
                            if !warned {
                                tracing::warn!(%message, "IPC denied: development clients need an exact root-owned grant in /etc/veltrix/access.d; register this checkout with install.sh --dev");
                                warned = true;
                            }
                            Reply::AccessDenied { error: message, code: "AccessDenied" }
                        }
                    };
                    if !queue_reply(&mut out, sent, &reply) {
                        return Ok(PostAction::Remove);
                    }
                }
                Err(err) => {
                    if !queue_reply(&mut out, sent, &Reply::Error(format!("cannot read the request: {err}"))) {
                        return Ok(PostAction::Remove);
                    }
                }
            }
        }
        buffer.drain(..offset);
        if !flush_out(s, &mut out, &mut sent) {
            return Ok(PostAction::Remove);
        }
        if eof && out.is_empty() {
            return Ok(PostAction::Remove);
        }
        // Edge-triggered: hitting the read cap may leave data unread with no new
        // edge coming, so re-register to be told again. A reply backlog needs no
        // such help: the writable edge fires when the socket drains.
        if read_capped || capped {
            return Ok(PostAction::Reregister);
        }
        Ok(PostAction::Continue)
    });
}

/// Exhaustive classification: adding a Request requires an explicit policy decision.
fn operation(req: &Request) -> Operation {
    match req {
        Request::Version
        | Request::PowerInfo
        | Request::Outputs
        | Request::Windows
        | Request::Workspaces
        | Request::Layers
        | Request::CursorPosition
        | Request::Stats
        | Request::Frames { .. }
        | Request::Lock
        | Request::Idle
        | Request::Xwayland
        | Request::Config
        | Request::EventStream { .. } => Operation::Read,
        // The token is the authority: a secret Hyalo made, good once, for 10 s (observe.rs).
        Request::ObserveLaunch { .. } => Operation::Read,
        Request::Screenshot { .. } => Operation::Capture,
        Request::SetOutput { .. } => Operation::Outputs,
        Request::OutputPower { .. } | Request::PowerWake | Request::PowerLock => Operation::Power,
        Request::NightLight { .. } => Operation::NightLight,
        Request::Settings { .. } => Operation::Configure,
        Request::ReloadConfig => Operation::Reload,
        Request::MinimizeTargets { .. } => Operation::MinimizeTargets,
        Request::DebugOverlay { .. } => Operation::WindowControl,
        Request::Quit => Operation::EndSession,
        Request::Do { command } => {
            use crate::wm::actions::Action;
            match command.parse::<Action>() {
                Ok(Action::CloseWindow(_)) => Operation::CloseWindow,
                // A kill IS a close, without the save prompt — so it rides the same
                // gate (`allow-window-close`): the Shell may, anyone else needs the
                // close consent, and no caller gets a kill the close gate would refuse.
                // A separate kill-only gate would be a new Operation + GSettings key.
                Ok(Action::KillWindow(_)) => Operation::CloseWindow,
                Ok(Action::Quit) => Operation::EndSession,
                Ok(Action::Spawn(_)) => Operation::Spawn,
                Ok(Action::SetCursor { .. }) => Operation::Configure,
                Ok(Action::ReloadConfig) => Operation::Reload,
                Ok(Action::DisplaySelector) => Operation::OpenSurface,
                // Includes spawn, quit and all future action variants: never a free bypass.
                _ => Operation::WindowControl,
            }
        }
    }
}
fn authorize(req: &Request, peer: Result<&Peer, &str>, consent: Consent) -> Result<(), String> {
    // No free reads (#13): Read/OpenSurface/Reload disclose window titles, pids and
    // the merged config, so the peer's credentials are checked like any other op.
    // Any live same-uid role, External included, may still read (veltrix-access
    // `permitted`), so the shell and `msg` are unaffected.
    peer.map_err(str::to_owned)?.authorize(operation(req), consent)
}

/// Legacy Settings' existing focus-window call is limited to a window whose
/// authenticated native Wayland connection belongs to this exact IPC peer.
fn authorize_request(state: &Hyalo, req: &Request, peer: Result<&Peer, &str>, consent: Consent) -> Result<(), String> {
    let denied = match authorize(req, peer, consent) { Ok(()) => return Ok(()), Err(e) => e };
    if let (Request::Do { command }, Ok(peer)) = (req, peer)
        && let Ok(crate::wm::actions::Action::FocusWindow(id)) = command.parse()
        && let Some(m) = state.wm.get(id)
        && m.mapped && m.window.x11_surface().is_none()
    {
        let pid = crate::wm::window_pid(&m.window, &state.display_handle);
        return peer.authorize_own_window(pid);
    }
    Err(denied)
}

fn handle(state: &mut Hyalo, req: Request, peer: Option<&Peer>) -> Reply {
    match req {
        Request::Version => Reply::Ok(Response::Version { version: env!("CARGO_PKG_VERSION").into() }),
        Request::Outputs => Reply::Ok(Response::Outputs { outputs: outputs::info(state) }),
        Request::SetOutput { ref name, .. } => {
            let name = name.clone();
            // Merge onto what is actually in force (auto included), never
            // onto config defaults: setting only the mode must not reset
            // an auto scale to 1.0.
            let base = state
                .resolved_outputs
                .get(&name)
                .cloned()
                .or_else(|| {
                    outputs::info(state)
                        .into_iter()
                        .find(|o| o.name == name)
                        .map(|o| config::OutputConfig {
                            enabled: o.enabled,
                            mode: o
                                .current_mode
                                .map(|m| format!("{}x{}@{:.3}", m.width, m.height, m.refresh as f64 / 1000.0))
                                .unwrap_or_default(),
                            scale: o.scale,
                            position: o.position,
                            transform: o.transform,
                            vrr: o.vrr,
                        })
                })
                .unwrap_or_default();
            let cfg = super::merged_output_config(&base, &req);
            // Runtime only: the shell persists what the user chose in its own settings.
            match crate::display::legacy_apply(state, &name, &cfg) {
                Ok(()) => { outputs_changed(state); Reply::Ok(Response::Handled) }
                Err(e) => Reply::Error(e),
            }
        }
        Request::OutputPower { name, on } => match outputs::set_power(state, name.as_deref(), on) {
            Ok(()) => {
                outputs_changed(state);
                Reply::Ok(Response::Handled)
            }
            Err(e) => Reply::Error(e),
        },
        Request::Screenshot { path, output } => {
            // A shell-role caller writes where it likes; an external caller granted
            // only allow-screenshot may not truncate arbitrary files with PNG bytes
            // (#16): its path is validated (screenshot.rs).
            let trusted = peer.is_some_and(|p| p.authorize(Operation::Capture, Consent::default()).is_ok());
            let checked = if trusted {
                Ok(std::path::PathBuf::from(&path))
            } else {
                crate::screenshot::validate_external_path(std::path::Path::new(&path))
            };
            match checked.and_then(|p| crate::backend::screenshot(state, output.as_deref(), &p)) {
                Ok(()) => Reply::Ok(Response::Handled),
                Err(e) => Reply::Error(e),
            }
        }
        Request::Windows => Reply::Ok(Response::Windows { windows: state.window_infos() }),
        Request::Workspaces => Reply::Ok(Response::Workspaces { workspaces: state.workspace_infos() }),
        Request::Layers => Reply::Ok(Response::Layers { layers: state.layer_infos() }),
        Request::Stats => Reply::Ok(Response::Stats { stats: crate::render::stats::snapshot() }),
        Request::Frames { id } => match state.wm.get(id) {
            Some(m) => Reply::Ok(Response::Frames { id, times_ms: m.frames.iter().copied().collect() }),
            None => Reply::Error(format!("no window {id}")),
        },
        Request::DebugOverlay { on } => {
            crate::render::stats::set_overlay(on);
            state.queue_redraw(None);
            Reply::Ok(Response::Handled)
        }
        Request::NightLight { temperature } => match state.set_night_light(temperature) {
            Ok(()) => Reply::Ok(Response::Handled),
            Err(e) => Reply::Error(e),
        },
        Request::Xwayland => Reply::Ok(Response::Xwayland {
            display: state.x11.display.map(|d| format!(":{d}")),
            ready: state.x11.ready_at.is_some(),
            scale: state.x11.scale,
            overrides: state.wm.x11_overrides.len(),
        }),
        Request::PowerInfo => Reply::Ok(Response::PowerInfo { power: state.power_info() }),
        Request::PowerLock => {
            if !state.idle.nested { state.lock_session(); }
            Reply::Ok(Response::Handled)
        },
        Request::PowerWake => {
            state.note_activity();
            let _ = crate::outputs::set_power(state, None, true);
            Reply::Ok(Response::Handled)
        },
        Request::Idle => {
            let (idle_secs, inhibited) = state.idle_info();
            Reply::Ok(Response::Idle { idle_secs, inhibited, config: state.config.idle.clone() })
        }
        Request::Lock => Reply::Ok(Response::Lock {
            locked: state.lock.is_locked(),
            guard: state.lock.is_guarded(),
            surfaces: state.space.outputs().filter(|o| state.lock.surface_for(o).is_some()).map(|o| o.name()).collect(),
        }),
        Request::CursorPosition => {
            let p = state.seat.get_pointer().unwrap().current_location();
            Reply::Ok(Response::CursorPosition { x: p.x, y: p.y })
        }
        Request::MinimizeTargets { output, namespace, targets } => {
            let mut rects = std::collections::HashMap::new();
            for (id, [x, y, w, h]) in targets {
                let Ok(id) = id.parse::<crate::wm::WindowId>() else {
                    return Reply::Error(format!("{id:?} is not a window id"));
                };
                rects.insert(id, smithay::utils::Rectangle::new((x, y).into(), (w, h).into()));
            }
            state.set_minimize_targets(output, namespace, rects);
            Reply::Ok(Response::Handled)
        }
        Request::Do { command } => match command.parse::<crate::wm::actions::Action>() {
            Ok(action) => match state.run_action(action) {
                Ok(()) => Reply::Ok(Response::Handled),
                Err(e) => Reply::Error(e),
            },
            Err(e) => Reply::Error(e),
        },
        Request::ReloadConfig => match config::reload(state) {
            Ok(()) => Reply::Ok(Response::Handled),
            Err(e) => Reply::Error(e),
        },
        Request::Config => {
            // What is in force: an unset layout is the system's (localectl), as applied.
            let mut config = state.config.clone();
            config.input.keyboard = config.input.keyboard.with_system_defaults();
            Reply::Ok(Response::Config { config: Box::new(config) })
        }
        Request::Settings { patch } => match config::apply_settings(state, patch) {
            Ok(changed) => Reply::Ok(Response::Settings { changed }),
            Err(e) => Reply::Error(e),
        },
        Request::Quit => {
            state.loop_signal.stop();
            Reply::Ok(Response::Handled)
        }
        Request::ObserveLaunch { token } => state.observe_launch(&token),
        Request::EventStream { .. } => unreachable!("handled by the connection"),
    }
}

/// Sends an event to every subscriber. Never blocks: a subscriber that does not keep up
/// (its socket buffer full) is dropped rather than allowed to stall the compositor.
/// Every event carries the epoch, the next serial and the time (observe.rs).
pub fn broadcast(state: &mut Hyalo, event: &Event) {
    if state.ipc.subscribers.is_empty() {
        return;
    }
    let serial = state.ipc.observe.next_serial();
    let Ok(mut text) = serde_json::to_vec(&state.stamped(event, serial)) else { return };
    text.push(b'\n');
    let now = std::time::Instant::now();
    state.ipc.subscribers.retain_mut(|s| {
        if s.backlog() > MAX_BACKLOG {
            return false;
        }
        s.out.extend_from_slice(&text);
        s.flush(now)
    });
    if state.ipc.subscribers.iter().any(|s| s.backlog() > 0) {
        arm_flush(state);
    }
}

/// Keeps draining the subscribers that are behind, from the event loop, until none is.
fn arm_flush(state: &mut Hyalo) {
    use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
    if state.ipc.flush_timer.is_some() {
        return;
    }
    let token = state.loop_handle.insert_source(Timer::from_duration(FLUSH_EVERY), |_, _, state| {
        let now = std::time::Instant::now();
        state.ipc.subscribers.retain_mut(|s| s.flush(now));
        if state.ipc.subscribers.iter().any(|s| s.backlog() > 0) {
            TimeoutAction::ToDuration(FLUSH_EVERY)
        } else {
            state.ipc.flush_timer = None;
            TimeoutAction::Drop
        }
    });
    state.ipc.flush_timer = token.ok();
}

pub fn outputs_changed(state: &mut Hyalo) {
    if crate::display::applying(state) { return; }
    crate::display::changed(state);
    if state.ipc.subscribers.is_empty() {
        return;
    }
    let event = Event::OutputsChanged { outputs: outputs::info(state) };
    broadcast(state, &event);
}

impl Hyalo {
    pub fn window_infos(&self) -> Vec<super::WindowInfo> {
        use smithay::wayland::seat::WaylandFocus;
        let dh = &self.display_handle;
        self.wm
            .windows
            .iter()
            .filter(|m| m.mapped)
            .map(|m| {
                let pid = crate::wm::window_pid(&m.window, dh);
                let parent = self.wm.parent_of(&m.window).and_then(|p| self.wm.by_surface(&p)).map(|p| p.id);
                super::WindowInfo {
                    id: m.id,
                    app_id: crate::wm::app_id(&m.window),
                    title: crate::wm::title(&m.window),
                    initial_app_id: m.initial_app_id.clone(),
                    initial_title: m.initial_title.clone(),
                    pid,
                    steam_app: m.steam_app,
                    xwayland: m.window.x11_surface().is_some(),
                    parent,
                    workspace: m.workspace,
                    output: self.wm.workspaces.get(&m.workspace).map(|w| w.output.clone()).unwrap_or_default(),
                    floating: m.floating,
                    fullscreen: m.fullscreen,
                    pinned: m.pinned,
                    pseudo: m.pseudo,
                    focused: self.wm.focused == Some(m.id),
                    visible: self.wm.is_visible(m.workspace) && !self.wm.is_hidden(m),
                    minimized: self.wm.is_hidden(m),
                    minimized_order: m.minimized.unwrap_or(0),
                    minimize_target: self.minimize_target(m.id).map(|r| [r.loc.x, r.loc.y, r.size.w, r.size.h]),
                    drawn: self.wm.placement(m, std::time::Instant::now()).map(|p| {
                        let frame = m.frame().to_f64();
                        [p.origin.x, p.origin.y, frame.size.w * p.scale, frame.size.h * p.scale]
                    }),
                    focus_order: m.focus_serial,
                    demands_attention: m.demands_attention(),
                    x: m.rect.loc.x,
                    y: m.rect.loc.y,
                    width: m.rect.size.w,
                    height: m.rect.size.h,
                    look: crate::render::window::look(
                        &m.window,
                        m.fullscreen == crate::wm::Fullscreen::Fullscreen,
                        m.rounded,
                        m.backdrop,
                        m.follow_level,
                        &self.config.windows,
                    ),
                    glass: m.window.wl_surface().and_then(|s| crate::protocols::material::current(&s)).map(|m| super::WindowGlassInfo {
                        shapes: m.state.shapes.len(),
                        compositor_paints: m.state.glass.is_some(),
                    }),
                    background: m.window.wl_surface().and_then(|s| {
                        let (color, asked) = crate::protocols::material::window_background(&s)?;
                        let cfg = &self.config.windows;
                        let level = asked.unwrap_or(cfg.background.level);
                        let opacity = cfg.background.look(level).map_or(1.0, |l| l.opacity.clamp(0.0, 1.0));
                        Some(super::WindowBackgroundInfo { color, level, own_level: asked.is_some(), opacity })
                    }),
                    layers: m.window.wl_surface().map(|s| crate::protocols::layers::infos(&s, std::time::Instant::now())).unwrap_or_default(),
                    title_bar: m.bar(),
                    controls: crate::protocols::window_controls::managed_rect(m, &self.config.windows.controls).map(|(r, _)| {
                        let origin = m.rect.loc.to_f64() - m.window.geometry().loc.to_f64();
                        [origin.x + r.loc.x, origin.y + r.loc.y, r.size.w, r.size.h]
                    }),
                    controls_answers: crate::wm::surface_of(&m.window)
                        .and_then(|s| crate::render::controls::answers_info(&s, std::time::Instant::now())),
                }
            })
            .collect()
    }

    pub fn layer_infos(&self) -> Vec<super::LayerInfo> {
        use smithay::wayland::shell::wlr_layer::Layer;
        let mut out = Vec::new();
        for output in self.space.outputs() {
            let Some(og) = self.space.output_geometry(output) else { continue };
            let map = smithay::desktop::layer_map_for_output(output);
            for (level, name) in [(Layer::Background, "background"), (Layer::Bottom, "bottom"), (Layer::Top, "top"), (Layer::Overlay, "overlay")] {
                // `layers_on` is bottom first: the order they are drawn in.
                for l in map.layers_on(level) {
                    let g = crate::shell::layer::layer_geometry(&map, l).unwrap_or_default();
                    out.push(super::LayerInfo {
                        output: output.name(),
                        layer: name,
                        namespace: l.namespace().to_string(),
                        x: og.loc.x + g.loc.x,
                        y: og.loc.y + g.loc.y,
                        width: g.size.w,
                        height: g.size.h,
                        glass: crate::protocols::material::current(l.wl_surface()).map(|m| super::GlassInfo {
                            shapes: m.state.shapes.len(),
                            compositor_paints: m.state.glass.is_some(),
                            fusion: {
                                let mut groups: std::collections::BTreeMap<u32, usize> = Default::default();
                                for f in m.state.shapes.iter().filter_map(|s| s.fusion) {
                                    *groups.entry(f.group).or_default() += 1;
                                }
                                groups.into_values().collect()
                            },
                            refraction: if m.state.glass.is_some() {
                                m.state.shapes.iter().map(|s| (m.state.refraction_of(s) * 10.0).round() / 10.0).collect()
                            } else {
                                Vec::new()
                            },
                            shadows: if m.state.glass.is_some() {
                                m.state
                                    .shapes
                                    .iter()
                                    .filter_map(|s| s.shadow.map(|l| l.at(s.w.min(s.h))))
                                    .map(|(o, sg)| [(o * 1000.0).round() / 1000.0, (sg * 10.0).round() / 10.0])
                                    .collect()
                            } else {
                                Vec::new()
                            },
                            scrims: m
                                .state
                                .veil_units()
                                .into_iter()
                                .map(|u| super::ScrimInfo {
                                    kind: "veil",
                                    shapes: u.members.len(),
                                    strength: (u.veil.strength * 1000.0).round() / 1000.0,
                                })
                                .collect(),
                            toned: m.state.shapes.iter().filter(|s| s.tone.is_some()).count(),
                            blurs: m.state.shapes.iter().map(|s| {
                                if m.state.glass.is_some() {
                                    // The glass's own: its three blurs' weights by the shape's size.
                                    let w = crate::render::glass_gl::BlurMix::weights(s.w.min(s.h));
                                    return format!("mix {:.2}/{:.2}/{:.2}", w[0], w[1], w[2]);
                                }
                                let b = m.state.blur_of(s);
                                format!("{}:{}", b.size, b.passes)
                            }).collect(),
                        }),
                        drawn: crate::protocols::material::drawn(l.wl_surface())
                            .and_then(|d| d.rects)
                            .map(|rects| rects.iter().map(|r| [r.loc.x, r.loc.y, r.size.w, r.size.h]).collect()),
                    });
                }
            }
        }
        out
    }

    pub fn workspace_infos(&self) -> Vec<super::WorkspaceInfo> {
        let focused_output = self.focused_output().map(|o| o.name());
        self.wm
            .workspaces
            .values()
            .map(|w| super::WorkspaceInfo {
                id: w.id,
                name: w.name.clone(),
                output: w.output.clone(),
                special: w.is_special(),
                mode: self.workspace_mode(w.id),
                // Minimized windows count: they are still on it.
                windows: self.wm.windows.iter().filter(|m| m.workspace == w.id && m.mapped).count(),
                active: self.wm.is_visible(w.id),
                focused: focused_output.as_deref() == Some(&w.output) && self.wm.active.get(&w.output) == Some(&w.id),
                last_window: self.wm.last_focused_on(w.id),
            })
            .collect()
    }

    /// What changed in the window manager since the last round, to the event stream: once per
    /// round of the event loop, however many changes it made.
    pub fn broadcast_wm_changes(&mut self) {
        let focus = self.wm.focused;
        let focus_changed = self.wm.announced_focus != Some(focus);
        if !(self.wm.dirty_windows || self.wm.dirty_workspaces || focus_changed) {
            return;
        }
        if self.ipc.has_subscribers() {
            if self.wm.dirty_windows {
                let event = Event::WindowsChanged { windows: self.window_infos() };
                broadcast(self, &event);
            }
            if self.wm.dirty_workspaces || focus_changed {
                let event = Event::WorkspacesChanged { workspaces: self.workspace_infos() };
                broadcast(self, &event);
            }
            if focus_changed {
                broadcast(self, &Event::FocusChanged { id: focus });
            }
        }
        self.wm.dirty_windows = false;
        self.wm.dirty_workspaces = false;
        self.wm.announced_focus = Some(focus);
    }
}

impl IpcState {
    pub fn has_subscribers(&self) -> bool {
        !self.subscribers.is_empty()
    }
}

impl Hyalo {
    /// `lock_changed` to every subscriber.
    pub fn ipc_broadcast_lock(&mut self, locked: bool) {
        crate::display::changed(self);
        broadcast(self, &Event::LockChanged { locked });
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    #[test]
    fn untrusted_requests_are_checked_before_effects_and_denials_are_structured() {
        let req = Request::Do { command: "spawn touch /should-never-exist".into() };
        assert_eq!(operation(&req), Operation::Spawn);
        assert!(authorize(&req, Err("identity unavailable"), Consent::default()).is_err());
        assert!(authorize(&Request::Windows, Err("identity unavailable"), Consent::default()).is_err(),
            "reads disclose titles/pids/config: peer-checked like everything else");
        assert!(authorize(&Request::EventStream { snapshot: false }, Err("identity unavailable"), Consent::default()).is_err());
        assert_eq!(operation(&Request::Do { command: "close-window".into() }), Operation::CloseWindow);
        assert_eq!(operation(&Request::Do { command: "kill-window".into() }), Operation::CloseWindow);
        assert_eq!(operation(&Request::Do { command: "reload-config".into() }), Operation::Reload);
        assert_eq!(operation(&Request::Do { command: "display-selector".into() }), Operation::OpenSurface);
        let (socket, _other) = UnixStream::pair().unwrap();
        let peer = Peer::from_socket(&socket).unwrap();
        assert!(authorize(&Request::Windows, Ok(&peer), Consent::default()).is_ok(),
            "a live same-uid external peer still reads: shell and msg unaffected");
        assert!(authorize(&Request::ReloadConfig, Ok(&peer), Consent::default()).is_ok());
        let req = Request::Do { command: "pseudo".into() };
        assert!(authorize(&req, Ok(&peer), Consent::default()).is_err());
        assert!(authorize(&req, Ok(&peer), Consent { use_: true, control: true, ..Consent::default() }).is_ok());
        assert!(authorize(&req, Ok(&peer), Consent::default()).is_err(), "revocation is read per request");
        // The line cap: a complete line at the cap passes, one byte more with no
        // newline drops the client instead of buffering without limit.
        assert_eq!(line_end(b"{}"), None);
        assert_eq!(line_end(b"{}\n{}"), Some(Ok(2)));
        assert_eq!(line_end(&vec![b'x'; MAX_LINE]), None, "at the cap, still waiting");
        assert_eq!(line_end(&vec![b'x'; MAX_LINE + 1]), Some(Err(())));
        let mut capped = vec![b'x'; MAX_LINE];
        capped.push(b'\n');
        assert_eq!(line_end(&capped), Some(Ok(MAX_LINE)));
        // The reply backlog cap.
        let mut out = vec![0u8; MAX_OUT];
        assert!(!queue_reply(&mut out, 0, &Reply::Ok(Response::Handled)));
        let mut out = Vec::new();
        assert!(queue_reply(&mut out, 0, &Reply::Ok(Response::Handled)));
        assert!(out.ends_with(b"\n"));
        let json = serde_json::to_value(Reply::AccessDenied { error: "enable computer control".into(), code: "AccessDenied" }).unwrap();
        assert_eq!(json["code"], "AccessDenied");
        assert_eq!(json["error"], "enable computer control");
    }
}
