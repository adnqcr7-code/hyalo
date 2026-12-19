//! ext-session-lock-v1: the lock screen (`veltrix-lock`).
//!
//! **While the session is locked nothing of it is drawn or reachable**: an output shows its
//! lock surface over the wallpaper (the BACKGROUND layers) and nothing else, windows and the
//! shell's layers included — not covered, not drawn. The keyboard and the pointer reach the
//! lock surfaces only; of the bindings, only those marked `locked` run (volume, brightness),
//! plus the two built in (VT switch, Ctrl+Alt+Backspace).
//!
//! The lock surface is an ordinary surface to the rest of Hyalo, so it declares its glass
//! through `veltrix-material-v1` like the shell's panels: the card's glass is Hyalo's,
//! refracting the real wallpaper. (On Hyprland the lock surface is drawn over an opaque
//! sheet, so `veltrix-lock` painted its own copy of the wallpaper and imitated the glass on it.)
//!
//! **A new lock hides the session at once.** From the request on, every output draws its
//! lock surface over the wallpaper — or the wallpaper alone until the surface has a buffer —
//! and nothing of the session, on any output, however it arrived: plugged in during the
//! lock, woken from sleep, or left behind by a lock client that crashed. There used to be
//! a one-second hold that kept showing the session until each lock surface drew, to avoid a
//! flash of bare wallpaper; it also showed the desktop after sleep was supposedly locked,
//! on a monitor plugged in during that second, and again when the client crashed inside
//! it. Locked means hidden, so the hold is gone and the flash is the price.
//!
//! **"Locked" is said only when it is true.** The client is told the session is locked once
//! every output that shows frames has shown one of the locked ones — on the tty backend, at the
//! vblank that put it on screen — never when the request arrives.
//!
//! **A lock client that dies leaves the session locked.** Hyalo starts `veltrix-lock` again
//! (a new client may lock a session whose locker is gone, as the protocol allows), at most
//! RELAUNCH_LIMIT times in RELAUNCH_WINDOW; past that, a key press tries once more. Until a
//! lock surface comes back the outputs show the wallpaper alone.
//!
//! **A lock client that never asks still gets the session locked.** When Hyalo itself wants
//! the lock (sleep, idle, `loginctl lock-session`: `lock_session`) it starts the client and
//! waits for its request; a client that does not start, or starts and never asks, would leave
//! the session open — before sleep, open on the way back. So past GUARD_AFTER (before sleep,
//! at logind.rs's SLEEP_GRACE) Hyalo locks the session ITSELF, the GUARD: everything a lock
//! does but the lock surface — the wallpaper alone, input to nobody, the client started again
//! as when it dies — until a lock client takes the lock over, which is then an ordinary
//! relock. Only a client can unlock, so the guard ends only through one.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use smithay::{
    desktop::{PopupManager, WindowSurfaceType, utils::under_from_surface_tree},
    output::Output,
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
        wayland_server::{
            Resource,
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
    wayland::{
        compositor::{get_parent, get_role},
        session_lock::{LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker},
    },
};

use crate::state::Hyalo;

/// The lock client Hyalo starts again when the one holding the lock dies. `HYALO_LOCK_RELAUNCH`
/// replaces it (the lock check points it at its own probe client: scripts/ci/hyalo-lock-check.sh).
const RELAUNCH: &str = "veltrix-lock";

pub fn lock_command() -> String {
    std::env::var("HYALO_LOCK_RELAUNCH").ok().filter(|c| !c.trim().is_empty()).unwrap_or_else(|| RELAUNCH.into())
}
/// At most this many relaunches in RELAUNCH_WINDOW: a lock client that crashes on start must
/// not be restarted in a tight loop.
const RELAUNCH_LIMIT: usize = 3;
const RELAUNCH_WINDOW: Duration = Duration::from_secs(30);
/// How often a held lock checks that its client is still there.
const WATCH_EVERY: Duration = Duration::from_secs(1);
/// How long a lock client Hyalo started has to ask for the lock before Hyalo locks the session
/// itself (the guard). Generous: a client that asks after it is not refused, only treated
/// as a relock — so a slow start costs a frame of bare wallpaper, never an open session.
const GUARD_AFTER: Duration = Duration::from_secs(5);

/// The role Smithay gives a lock surface (not exported by it).
const LOCK_SURFACE_ROLE: &str = "ext_session_lock_surface_v1";

#[derive(Default)]
enum Mode {
    #[default]
    Unlocked,
    /// A client asked: nothing of the session can be reached or drawn, and the client hears
    /// `locked` once every output in `waiting` has shown a locked frame. `waiting` is
    /// reconciled with the outputs there are (`reconcile_lock_outputs`): an output unplugged
    /// while pending stops being waited for, and one plugged in starts being waited for, so
    /// confirmation neither wedges nor runs ahead of a new monitor's first locked frame.
    Pending { locker: SessionLocker, waiting: Vec<Output> },
    /// Confirmed. `lock` is the client's object: when it is gone the client is gone.
    Locked { lock: ExtSessionLockV1 },
    /// Locked by Hyalo itself: no client asked in time (`guard_session`). Drawn and reached
    /// like a lock whose client died; `waiting` is what must show a locked frame before sleep
    /// may go, and `announced` is whether sleep has already been told.
    Guard { waiting: Vec<Output>, announced: bool },
}

pub struct LockState {
    manager: SessionLockManagerState,
    /// Shared with global filters, which see no `Hyalo`: hidden while locked (`locked_flag`).
    flag: Arc<AtomicBool>,
    mode: Mode,
    /// One lock surface per output, from the client that holds the lock.
    surfaces: Vec<(Output, LockSurface)>,
    /// Bumped at every lock request: a frame rendered with this generation is a locked frame
    /// of THIS lock, and only its vblank counts towards `locked`.
    generation: u64,
    relaunches: Vec<Instant>,
    watch: Option<RegistrationToken>,
    /// Bumped each time Hyalo starts a lock client of its own accord (`lock_session`); `awaiting`
    /// holds it until a lock request arrives, so a late guard timer can tell its ask from a
    /// later one.
    asked: u64,
    awaiting: Option<u64>,
}

/// The lock generation queued for an output and the one actually on screen
/// there (in its user data). Two numbers, not one: a frame merely built (or
/// built and failed to queue/present) is not the desktop hidden, and sleep
/// and lock confirmation may only rely on `shown`.
#[derive(Default)]
struct RenderedGeneration {
    queued: std::sync::Mutex<u64>,
    shown: std::sync::Mutex<u64>,
}

impl LockState {
    pub fn new(dh: &smithay::reexports::wayland_server::DisplayHandle) -> Self {
        Self {
            // A sandboxed client cannot lock the session (sandbox.rs).
            manager: SessionLockManagerState::new::<Hyalo, _>(dh, crate::sandbox::unrestricted),
            flag: Arc::new(AtomicBool::new(false)),
            mode: Mode::Unlocked,
            surfaces: Vec::new(),
            generation: 0,
            relaunches: Vec::new(),
            watch: None,
            asked: 0,
            awaiting: None,
        }
    }

    /// For a global that a new client must not get while the session is locked: the virtual
    /// keyboard. Smithay's sends its keys straight to the keyboard focus, which is the lock
    /// screen's password field — and `wtype` connects anew for every run, so hiding the global
    /// is enough.
    pub fn locked_flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }

    /// Locked, or about to be: nothing of the session may be reached (nor captured).
    pub fn is_locked(&self) -> bool {
        !matches!(self.mode, Mode::Unlocked)
    }

    /// Locked by Hyalo itself, with no lock client (the guard).
    pub fn is_guarded(&self) -> bool {
        matches!(self.mode, Mode::Guard { .. })
    }

    /// Does `output` draw a locked frame (the lock surface over the wallpaper, or the
    /// wallpaper alone) rather than the session? From the lock request on, always, on every
    /// output — including one plugged in while the lock is pending, and after a wake or a
    /// lock-client crash. This is what the next frame will show; `shown_locked` is what is
    /// on screen already.
    pub fn draws_locked(&self, _output: &Output) -> bool {
        self.is_locked()
    }

    /// Is a locked frame of this lock on screen on `output` already (rendered, and by the
    /// backend's account shown)? What sleep may rely on, as opposed to `draws_locked`.
    pub fn shown_locked(&self, output: &Output) -> bool {
        self.is_locked()
            && output
                .user_data()
                .get::<RenderedGeneration>()
                .is_some_and(|g| *g.shown.lock().unwrap() == self.generation)
    }

    /// The lock surface on `output`, if its client made one.
    pub fn surface_for(&self, output: &Output) -> Option<&WlSurface> {
        self.surfaces.iter().find(|(o, s)| o == output && s.alive()).map(|(_, s)| s.wl_surface())
    }

    /// A locked frame was queued for presentation on `output` (the backend's
    /// queue/submit succeeded — not merely built). `lock_frame_shown` promotes
    /// it to shown at the vblank that presents it.
    pub fn note_queued(&self, output: &Output) {
        if !self.draws_locked(output) {
            return;
        }
        let data = output.user_data();
        data.insert_if_missing_threadsafe(RenderedGeneration::default);
        *data.get::<RenderedGeneration>().unwrap().queued.lock().unwrap() = self.generation;
    }
}

impl Hyalo {
    /// Is `surface` a lock surface, or part of one (a subsurface, a popup of it)?
    pub fn belongs_to_lock(&self, surface: &WlSurface) -> bool {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        if let Some(popup) = self.popups.find_popup(&root)
            && let Ok(top) = smithay::desktop::find_popup_root_surface(&popup)
        {
            root = top;
        }
        get_role(&root) == Some(LOCK_SURFACE_ROLE)
    }

    /// Every change of keyboard focus goes through here: while the session is locked, only a
    /// lock surface (or nothing) may have the keyboard, whatever asked for it — a click, a new
    /// window, xdg-activation, a focus grab, a popup.
    pub fn set_keyboard_focus(&mut self, surface: Option<WlSurface>, serial: Serial) {
        if self.lock.is_locked() && surface.as_ref().is_some_and(|s| !self.belongs_to_lock(s)) {
            tracing::debug!("keyboard focus refused: the session is locked");
            return;
        }
        let target = surface.map(|s| self.keyboard_target(s));
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.set_focus(self, target, serial);
    }

    /// While locked: the lock surface under `pos`, if any.
    pub fn lock_surface_under(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        let output = self.space.output_under(pos).next()?;
        let loc = self.space.output_geometry(output)?.loc;
        let surface = self.lock.surface_for(output)?;
        for (popup, offset) in PopupManager::popups_for_surface(surface) {
            let at = loc + offset - popup.geometry().loc;
            if let Some(hit) = under_from_surface_tree(popup.wl_surface(), pos, at, WindowSurfaceType::ALL) {
                return Some((hit.0, hit.1.to_f64()));
            }
        }
        under_from_surface_tree(surface, pos, loc, WindowSurfaceType::ALL).map(|(s, p)| (s, p.to_f64()))
    }

    /// While locked: the keyboard to the lock surface of the output the pointer is on (or the
    /// first one there is), unless a lock surface has it already.
    pub fn focus_lock_surface(&mut self) {
        let keyboard = self.seat.get_keyboard().unwrap();
        if keyboard.current_focus().and_then(|f| f.surface()).is_some_and(|f| f.is_alive() && self.belongs_to_lock(&f)) {
            return;
        }
        let pointer = self.seat.get_pointer().unwrap().current_location();
        let here = self.space.output_under(pointer).next().and_then(|o| self.lock.surface_for(o)).cloned();
        let any = || self.lock.surfaces.iter().find(|(_, s)| s.alive()).map(|(_, s)| s.wl_surface().clone());
        if let Some(surface) = here.or_else(any) {
            self.set_keyboard_focus(Some(surface), SERIAL_COUNTER.next_serial());
        }
    }

    /// A locked frame of this lock is on screen on `output` (the tty backend's vblank, the
    /// winit backend's submit). Once every output it waits for has one, the client is told.
    pub fn lock_frame_shown(&mut self, output: &Output) {
        // Promote the queued locked frame: the backend calls this only for a
        // frame it presented (vblank after a successful queue, winit submit,
        // or an empty render whose damage tracker says the screen already
        // shows this scene).
        if let Some(g) = output.user_data().get::<RenderedGeneration>()
            && *g.queued.lock().unwrap() == self.lock.generation
        {
            *g.shown.lock().unwrap() = self.lock.generation;
        }
        if self.lock.shown_locked(output) {
            match &mut self.lock.mode {
                Mode::Pending { waiting, .. } | Mode::Guard { waiting, .. } => {
                    waiting.retain(|o| o != output);
                }
                _ => {}
            }
        }
        self.reconcile_lock_outputs();
    }

    /// Outputs came, went, woke or stopped showing frames while locked (also called by the
    /// backend/window manager on hotplug and wake, and once a second by the watch): the
    /// set of outputs confirmation waits for is the set there is. An output unplugged
    /// during a pending lock no longer wedges confirmation; one plugged in during it is
    /// waited for, and draws locked from its first frame (`draws_locked`), never the
    /// session. Lock surfaces of outputs that are gone are forgotten.
    pub(crate) fn lock_outputs_changed(&mut self) {
        if !self.lock.is_locked() {
            return;
        }
        // A mode change while locked left the lock surface at the old size (S13):
        // tell every lock surface its output's size again. send_configure is a
        // no-op when the pending state matches what the client already has.
        for (output, surface) in &self.lock.surfaces {
            if let Some(geo) = self.space.output_geometry(output) {
                surface.with_pending_state(|st| st.size = Some((geo.size.w as u32, geo.size.h as u32).into()));
                surface.send_configure();
            }
        }
        self.reconcile_lock_outputs();
        self.refresh_pointer_focus();
        self.queue_redraw(None);
    }

    fn reconcile_lock_outputs(&mut self) {
        if !self.lock.is_locked() {
            return;
        }
        let present = crate::backend::physical_outputs(self);
        let showing: Vec<Output> = present
            .iter()
            .filter(|o| self.backend.output_shows_frames(o))
            .cloned()
            .collect();
        self.lock.surfaces.retain(|(o, s)| present.contains(o) && s.alive());
        let generation = self.lock.generation;
        let shown = |o: &Output| {
            o.user_data()
                .get::<RenderedGeneration>()
                .is_some_and(|g| *g.shown.lock().unwrap() == generation)
        };
        enum Done {
            Nothing,
            Confirm,
            GuardOnScreen,
        }
        let done = match &mut self.lock.mode {
            Mode::Pending { waiting, .. } => {
                waiting.retain(|o| showing.contains(o));
                for output in &showing {
                    if !waiting.contains(output) && !shown(output) {
                        waiting.push(output.clone());
                    }
                }
                if waiting.is_empty() { Done::Confirm } else { Done::Nothing }
            }
            Mode::Guard { waiting, announced } => {
                waiting.retain(|o| showing.contains(o));
                for output in &showing {
                    if !waiting.contains(output) && !shown(output) {
                        waiting.push(output.clone());
                    }
                }
                if waiting.is_empty() && !*announced {
                    *announced = true;
                    Done::GuardOnScreen
                } else {
                    Done::Nothing
                }
            }
            _ => Done::Nothing,
        };
        match done {
            Done::Nothing => {}
            Done::Confirm => self.confirm_lock(),
            Done::GuardOnScreen => {
                tracing::info!("the guard is on screen");
                self.lock_confirmed_for_sleep();
            }
        }
    }

    /// Hyalo wants the session locked (sleep, idle, `loginctl lock-session`): starts the lock
    /// client, and locks the session itself (the guard) if no lock request comes within
    /// GUARD_AFTER.
    pub fn lock_session(&mut self) {
        if self.lock.is_locked() {
            return;
        }
        self.lock.asked += 1;
        let ask = self.lock.asked;
        self.lock.awaiting = Some(ask);
        crate::spawn(&lock_command());
        let _ = self.loop_handle.insert_source(Timer::from_duration(GUARD_AFTER), move |_, _, state| {
            if state.lock.awaiting == Some(ask) {
                state.guard_session("the lock client did not ask for the lock in time");
            }
            TimeoutAction::Drop
        });
    }

    /// Locks the session without a lock client: everything is hidden and nothing reachable, as
    /// under a lock whose client died, and the client is started again until one takes over.
    pub fn guard_session(&mut self, why: &str) {
        self.lock.awaiting = None;
        if self.lock.is_locked() {
            return;
        }
        tracing::warn!(why, "Hyalo locks the session itself until a lock client takes it over");
        self.lock.surfaces.clear();
        self.lock.generation += 1;
        let waiting: Vec<Output> = crate::backend::physical_outputs(self)
            .into_iter()
            .filter(|o| self.backend.output_shows_frames(o))
            .collect();
        let nothing_to_show = waiting.is_empty();
        self.lock.mode = Mode::Guard { waiting, announced: nothing_to_show };
        self.lock.flag.store(true, Ordering::Release);
        self.let_go_of_input();
        self.ipc_broadcast_lock(true);
        if nothing_to_show {
            self.lock_confirmed_for_sleep();
        }
        // The client it waited for never came: start it again now, as for a lock whose client
        // died (and the watch goes on from there).
        self.relaunch_lock(false);
        self.queue_redraw(None);
    }

    /// The session has just become locked (a new lock, or the guard): whatever held the input
    /// lets go of it — a drag, a menu's grab, a panel's grab — held keys and buttons are
    /// forgotten (no repeat runs behind the lock screen, no release leaks either way), the
    /// pointer focus is retargeted at once (the first click or scroll after locking must
    /// not land on the app behind it), and the watch starts.
    fn let_go_of_input(&mut self) {
        self.reset_key_tracking();
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.seat.get_pointer().unwrap();
        pointer.unset_grab(self, serial, smithay::backend::input::InputTime::now());
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.unset_grab(self);
        self.end_focus_grab(true);
        self.set_keyboard_focus(None, serial);
        self.refresh_pointer_focus();
        let token = self.loop_handle.insert_source(Timer::from_duration(WATCH_EVERY), |_, _, state| {
            if !state.lock.is_locked() {
                state.lock.watch = None;
                return TimeoutAction::Drop;
            }
            state.watch_lock();
            TimeoutAction::ToDuration(WATCH_EVERY)
        });
        self.lock.watch = token.ok();
    }

    fn confirm_lock(&mut self) {
        let Mode::Pending { locker, .. } = std::mem::take(&mut self.lock.mode) else { return };
        let lock = locker.ext_session_lock().clone();
        locker.lock();
        tracing::info!("session locked");
        self.lock.mode = Mode::Locked { lock };
        self.ipc_broadcast_lock(true);
        self.lock_confirmed_for_sleep();
    }

    /// While locked, once a second: outputs are reconciled (an unplug that left no output
    /// to vblank on still unwedges a pending confirmation), and a lock whose client is
    /// gone gets a new one. The session stays hidden either way.
    fn watch_lock(&mut self) {
        self.reconcile_lock_outputs();
        let dead = match &self.lock.mode {
            Mode::Locked { lock } => !lock.is_alive(),
            Mode::Pending { locker, .. } => !locker.ext_session_lock().is_alive(),
            Mode::Guard { .. } => true,
            Mode::Unlocked => return,
        };
        if dead {
            self.relaunch_lock(false);
        }
    }

    /// Starts the lock client again. `asked`: from a key press after the automatic attempts
    /// ran out, which is always allowed one more.
    pub fn relaunch_lock(&mut self, asked: bool) {
        let now = Instant::now();
        self.lock.relaunches.retain(|t| now.duration_since(*t) < RELAUNCH_WINDOW);
        if !asked && self.lock.relaunches.len() >= RELAUNCH_LIMIT {
            return;
        }
        if self.lock.relaunches.last().is_some_and(|t| now.duration_since(*t) < Duration::from_secs(2)) {
            return; // the last one may still be starting
        }
        let cmd = lock_command();
        tracing::warn!(%cmd, "the lock client is gone; the session stays locked and it starts again");
        self.lock.relaunches.push(now);
        crate::spawn(&cmd);
    }

    /// Is the lock held by a client that is gone (so a key press may bring it back)?
    pub fn lock_client_gone(&self) -> bool {
        match &self.lock.mode {
            Mode::Locked { lock } => !lock.is_alive(),
            Mode::Guard { .. } => true,
            _ => false,
        }
    }
}

impl SessionLockHandler for Hyalo {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.lock.manager
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        // The client Hyalo was waiting for has asked (or another did): no guard for that ask.
        self.lock.awaiting = None;
        let held_by_live_client = match &self.lock.mode {
            Mode::Locked { lock } => lock.is_alive(),
            Mode::Pending { locker, .. } => locker.ext_session_lock().is_alive(),
            Mode::Unlocked | Mode::Guard { .. } => false,
        };
        if held_by_live_client {
            // Dropping the locker tells this client it failed: the session is locked already.
            tracing::info!("a second lock request refused: the session is locked by a live client");
            return;
        }
        let relock = self.lock.is_locked();
        self.lock.surfaces.clear();
        self.lock.generation += 1;
        let waiting: Vec<Output> = crate::backend::physical_outputs(self)
            .into_iter()
            .filter(|o| self.backend.output_shows_frames(o))
            .collect();
        tracing::info!(relock, outputs = waiting.len(), "locking the session");
        self.lock.mode = Mode::Pending { locker: confirmation, waiting };
        self.lock.flag.store(true, Ordering::Release);

        if relock {
            // Already locked, a new client taking over: the old lock surfaces are gone, so
            // the pointer focus they held is retargeted now, not on the next motion.
            self.refresh_pointer_focus();
        } else {
            self.let_go_of_input();
        }
        if matches!(&self.lock.mode, Mode::Pending { waiting, .. } if waiting.is_empty()) {
            // No output shows frames (all off, or another VT is active): nothing to wait for.
            self.confirm_lock();
        }
        self.queue_redraw(None);
    }

    fn unlock(&mut self) {
        tracing::info!("session unlocked");
        self.lock.mode = Mode::Unlocked;
        self.lock.flag.store(false, Ordering::Release);
        self.lock.surfaces.clear();
        self.lock.relaunches.clear();
        if let Some(token) = self.lock.watch.take() {
            self.loop_handle.remove(token);
        }
        // Held keys and buttons from the lock screen are forgotten, so their releases do
        // not leak into the session; the keyboard back to the window that had it, and the
        // pointer focus to what is under the pointer now, not the dead lock surface.
        self.reset_key_tracking();
        self.set_keyboard_focus(None, SERIAL_COUNTER.next_serial());
        self.restore_keyboard_focus();
        self.refresh_pointer_focus();
        self.ipc_broadcast_lock(false);
        self.queue_redraw(None);
    }

    fn new_surface(&mut self, surface: LockSurface, wl_output: WlOutput) {
        let Some(output) = Output::from_resource(&wl_output) else { return };
        // Only the client that holds (or is taking) the lock: a racing locker's surfaces are not
        // shown, and Smithay stops calling for them once its locker is dropped.
        let ours = match &self.lock.mode {
            Mode::Pending { locker, .. } => locker.ext_session_lock() == surface.ext_session_lock(),
            Mode::Locked { lock } => lock == surface.ext_session_lock(),
            Mode::Unlocked | Mode::Guard { .. } => false,
        };
        if !ours {
            return;
        }
        if let Some(geo) = self.space.output_geometry(&output) {
            surface.with_pending_state(|s| s.size = Some((geo.size.w as u32, geo.size.h as u32).into()));
            surface.send_configure();
        }
        self.lock.surfaces.retain(|(o, _)| o != &output);
        self.lock.surfaces.push((output.clone(), surface));
        self.focus_lock_surface();
        // The pointer may already be resting on this output: its focus is the lock
        // surface from now, so a click without motion reaches it (and only it). An output
        // that appeared during the lock is waited for from here too.
        self.reconcile_lock_outputs();
        self.refresh_pointer_focus();
        self.queue_redraw(Some(&output));
    }
}
