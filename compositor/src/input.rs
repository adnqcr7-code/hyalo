//! Input, the same for every backend: the backend hands its events here.
//!
//! The configuration's bindings (binds.rs) run before a key or button reaches a client. Two
//! are built in and cannot be bound over: Ctrl+Alt+F1…F12 switch virtual terminals (a
//! session must always let you leave), and Ctrl+Alt+Backspace ends the session.
//!
//! Focus: a CLICK gives a window the keyboard; the pointer passing over one does not
//! (Hyprland's `follow_mouse = 2` on the other session, for the same reason — the way to the
//! bar's window menu crosses other windows).
//!
//! Pointer focus is recomputed whenever what is under a stationary pointer may have changed
//! (`refresh_pointer_focus`: lock, unlock, a lock surface arriving, and by the window manager
//! after a workspace switch), and checked before a press, a scroll or a gesture is delivered,
//! so the first click after locking or switching never lands on the window that was there
//! before. Presses and releases are paired (`KeyTracking`): a press Hyalo swallowed (a
//! binding, a title bar, the lock screen's wallpaper) never leaks its release to a client,
//! and a release whose press was never forwarded is dropped.

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputTime, GestureBeginEvent, GestureEndEvent,
        GesturePinchUpdateEvent as _, GestureSwipeUpdateEvent as _, InputBackend, InputEvent, KeyState,
        KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
    },
    input::{
        keyboard::{FilterResult, Keysym, ModifiersState, keysyms},
        pointer::{
            AxisFrame, ButtonEvent, GrabStartData as PointerGrabStartData, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, MotionEvent, RelativeMotionEvent,
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, SERIAL_COUNTER},
    wayland::{
        compositor::RegionAttributes,
        pointer_constraints::{PointerConstraint, with_pointer_constraint},
        shell::wlr_layer::Layer,
    },
};

use crate::{
    binds::{self, Mods, Trigger},
    state::Hyalo,
    wm::{actions::Action, grabs::Kind},
};

/// What a key press does before (or instead of) reaching a client.
enum KeyAction {
    SwitchVt(i32),
    Quit,
    Run { action: Action, repeat: bool, locked: bool },
    /// Swallowed: the release of a key whose press ran a binding.
    Swallow,
}

/// Keys and buttons between their press and their release, as far as bindings care.
///
/// Pairing is the point: a release reaches a client only when its press did. A press Hyalo
/// took for itself (a binding, a title bar, window controls, the lock screen's wallpaper)
/// is `swallowed` and its release is dropped; a release with no forwarded press behind it
/// (the press happened on another VT, before a lock, on a device since unplugged) is dropped
/// too, instead of landing on whatever happens to be under the pointer or the keyboard.
#[derive(Default)]
pub struct KeyTracking {
    /// Keys whose press Hyalo took: their release does not reach the client either.
    swallowed: Vec<u32>,
    /// Keys whose press reached the client: their release may.
    forwarded: Vec<u32>,
    /// Buttons, the same pair of lists.
    swallowed_buttons: Vec<u32>,
    forwarded_buttons: Vec<u32>,
    absolute_band: bool,
    band_origin: Option<Point<f64, Logical>>,
    band_buttons: Vec<u32>,
    /// A key with a release binding, held alone so far, and whether its press was swallowed
    /// (a modifier's press is forwarded, so the client still learns the modifier state;
    /// its release is forwarded too and the binding runs beside it — see `on_key`).
    release_candidate: Option<(u32, bool)>,
    /// The binding repeating while its key is held, and whether it may run while locked.
    repeating: Option<(u32, smithay::reexports::calloop::RegistrationToken, bool)>,
    /// Where a locked pointer's client last said it draws its cursor (handlers.rs), for
    /// when the constraint goes away.
    pub cursor_hint: Option<(WlSurface, Point<f64, Logical>)>,
}

fn note(list: &mut Vec<u32>, code: u32) {
    if !list.contains(&code) {
        list.push(code);
    }
}

fn take(list: &mut Vec<u32>, code: u32) -> bool {
    match list.iter().position(|c| *c == code) {
        Some(i) => {
            list.swap_remove(i);
            true
        }
        None => false,
    }
}

impl KeyTracking {
    fn key_press_forwarded(&mut self, raw: u32) {
        take(&mut self.swallowed, raw);
        note(&mut self.forwarded, raw);
    }

    fn key_press_swallowed(&mut self, raw: u32) {
        take(&mut self.forwarded, raw);
        note(&mut self.swallowed, raw);
    }

    /// A key release: may it reach the client? Only paired with a forwarded press.
    fn key_release_forwarded(&mut self, raw: u32) -> bool {
        let forwarded = take(&mut self.forwarded, raw);
        take(&mut self.swallowed, raw);
        forwarded
    }

    fn button_press_forwarded(&mut self, button: u32) {
        take(&mut self.swallowed_buttons, button);
        note(&mut self.forwarded_buttons, button);
    }

    fn button_press_swallowed(&mut self, button: u32) {
        take(&mut self.forwarded_buttons, button);
        note(&mut self.swallowed_buttons, button);
    }

    /// A button release: was its press forwarded, swallowed, or neither (never seen)?
    fn button_release(&mut self, button: u32) -> (bool, bool) {
        (take(&mut self.forwarded_buttons, button), take(&mut self.swallowed_buttons, button))
    }

    fn any_button_held(&self) -> bool {
        !self.forwarded_buttons.is_empty() || !self.swallowed_buttons.is_empty()
    }

    /// Forget every press: releases that arrive later are unpaired and dropped. The repeat
    /// timer is the caller's to cancel (it needs the loop handle).
    fn clear_presses(&mut self) {
        self.swallowed.clear();
        self.forwarded.clear();
        self.swallowed_buttons.clear();
        self.forwarded_buttons.clear();
        self.release_candidate = None;
    }
}

impl Hyalo {
    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>)
    where
        I::Device: 'static,
    {
        if !matches!(
            event,
            InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
        ) {
            self.note_activity();
        }
        match event {
            InputEvent::Keyboard { event } => self.on_key(event.key_code(), event.state(), Event::time(&event)),
            InputEvent::PointerMotion { event } => self.on_relative_motion::<I>(&event),
            InputEvent::PointerMotionAbsolute { event } => {
                let device = event.device();
                let named = (&device as &dyn std::any::Any)
                    .downcast_ref::<smithay::reexports::input::Device>()
                    .and_then(|d| d.output_name().map(|n| n.into_owned()));
                let output = named
                    .as_deref()
                    .and_then(|n| crate::backend::physical_output(self, n))
                    .or_else(|| self.space.outputs().next().cloned());
                let Some(output) = output else { return };
                let Some(geo) = crate::mirror::physical_geometry(&output) else {
                    return;
                };
                self.pointer_moved_on_output(
                    &output,
                    event.position_transformed(geo.size),
                    Event::time(&event),
                );
            }
            InputEvent::PointerButton { event } => {
                self.pointer_button(event.button_code(), event.state(), Event::time(&event))
            }
            InputEvent::PointerAxis { event } => self.on_axis::<I>(&event),
            InputEvent::GestureSwipeBegin { event } => {
                // A gesture goes to the pointer focus: make sure it is what is under the
                // pointer now, not what was there before a lock or a layout change.
                self.refresh_pointer_focus_if_stale();
                let pointer = self.seat.get_pointer().unwrap();
                pointer.gesture_swipe_begin(
                    self,
                    &GestureSwipeBeginEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time: Event::time(&event),
                        fingers: event.fingers(),
                    },
                );
            }
            InputEvent::GestureSwipeUpdate { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                pointer.gesture_swipe_update(
                    self,
                    &GestureSwipeUpdateEvent { time: Event::time(&event), delta: event.delta() },
                );
            }
            InputEvent::GestureSwipeEnd { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                pointer.gesture_swipe_end(
                    self,
                    &GestureSwipeEndEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time: Event::time(&event),
                        cancelled: event.cancelled(),
                    },
                );
            }
            InputEvent::GesturePinchBegin { event } => {
                // A gesture goes to the pointer focus: make sure it is what is under the
                // pointer now, not what was there before a lock or a layout change.
                self.refresh_pointer_focus_if_stale();
                let pointer = self.seat.get_pointer().unwrap();
                pointer.gesture_pinch_begin(
                    self,
                    &GesturePinchBeginEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time: Event::time(&event),
                        fingers: event.fingers(),
                    },
                );
            }
            InputEvent::GesturePinchUpdate { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                pointer.gesture_pinch_update(
                    self,
                    &GesturePinchUpdateEvent {
                        time: Event::time(&event),
                        delta: event.delta(),
                        scale: event.scale(),
                        rotation: event.rotation(),
                    },
                );
            }
            InputEvent::GesturePinchEnd { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                pointer.gesture_pinch_end(
                    self,
                    &GesturePinchEndEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time: Event::time(&event),
                        cancelled: event.cancelled(),
                    },
                );
            }
            InputEvent::GestureHoldBegin { event } => {
                // A gesture goes to the pointer focus: make sure it is what is under the
                // pointer now, not what was there before a lock or a layout change.
                self.refresh_pointer_focus_if_stale();
                let pointer = self.seat.get_pointer().unwrap();
                pointer.gesture_hold_begin(
                    self,
                    &GestureHoldBeginEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time: Event::time(&event),
                        fingers: event.fingers(),
                    },
                );
            }
            InputEvent::GestureHoldEnd { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                pointer.gesture_hold_end(
                    self,
                    &GestureHoldEndEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time: Event::time(&event),
                        cancelled: event.cancelled(),
                    },
                );
            }
            InputEvent::DeviceAdded { .. } => {}
            // A device gone mid-hold takes its releases with it: no repeat timer or
            // swallowed press may outlive it (the backend also resets on VT pause).
            InputEvent::DeviceRemoved { .. } => {
                self.reset_key_tracking();
                self.cancel_grab();
                self.release_input_grabs();
            }
            _ => {}
        }
    }

    /// Pointer focus recomputed from where the pointer already is: a synthesized motion to
    /// whatever is under it now (the lock surface while locked, nothing over Hyalo's own
    /// chrome). For every change of what is under a stationary pointer — lock, unlock, a
    /// lock surface arriving, and the window manager after a workspace switch, a close, a
    /// move — so the next click or scroll lands where the pointer visibly is, never on the
    /// window that was there before. A grab in progress keeps its focus (Smithay's grab
    /// decides what the motion means; a drag is not retargeted).
    pub(crate) fn refresh_pointer_focus(&mut self) {
        if self.keys.absolute_band {
            // The pointer is in a mirror's black band: focus is deliberately nothing, and
            // the scene coordinate it will resume from is not where it is.
            return;
        }
        let pointer = self.seat.get_pointer().unwrap();
        let pos = pointer.current_location();
        let under = self.surface_under(pos);
        let serial = SERIAL_COUNTER.next_serial();
        pointer.motion(self, under, &MotionEvent { location: pos, serial, time: InputTime::now() });
        pointer.frame(self);
        self.update_controls_hover(pos, serial);
        self.activate_constraint_under_pointer();
    }

    /// The same, only when the focus is actually stale: before a press, a scroll or a
    /// gesture is delivered, so a layout change nobody announced cannot leak the event to
    /// the previous window — without a synthesized motion before every scroll notch.
    pub(crate) fn refresh_pointer_focus_if_stale(&mut self) {
        if self.keys.absolute_band {
            return;
        }
        let pointer = self.seat.get_pointer().unwrap();
        if pointer.is_grabbed() {
            // A drag, a popup, a client holding a button: the grab owns the focus until
            // the button comes up, wherever the layout moved meanwhile.
            return;
        }
        let pos = pointer.current_location();
        let under = self.surface_under(pos).map(|(surface, _)| surface);
        if under != pointer.current_focus() {
            self.refresh_pointer_focus();
        }
    }

    /// Every held key and button forgotten, and the repeat timer cancelled: VT pause,
    /// device removal, lock, unlock. A release that arrives afterwards is unpaired and
    /// dropped (see `KeyTracking`), so nothing repeats on another VT or behind the lock
    /// screen, and no stale swallowed press eats a later release.
    /// Let go of the seat's grabs without touching focus: a press forwarded to
    /// a client whose release happened on another VT (or on a device since
    /// unplugged) otherwise leaves Smithay's implicit grab and the client's
    /// pressed state stuck until the next press/release cycle.
    pub(crate) fn release_input_grabs(&mut self) {
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let pointer = self.seat.get_pointer().unwrap();
        pointer.unset_grab(self, serial, smithay::backend::input::InputTime::now());
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.unset_grab(self);
    }

    pub(crate) fn reset_key_tracking(&mut self) {
        if let Some((_, token, _)) = self.keys.repeating.take() {
            self.loop_handle.remove(token);
        }
        self.keys.clear_presses();
        if let Some(hover) = &mut self.wm.controls_hover {
            hover.pressed = false;
        }
        if let Some(a11y) = &self.a11y {
            a11y.monitor.lock().unwrap().reset();
        }
    }

    pub fn on_key(&mut self, code: smithay::backend::input::Keycode, state: KeyState, time: InputTime) {
        // Also reached without a device (the control FIFO): activity either way (idle.rs).
        self.note_activity();
        let serial = SERIAL_COUNTER.next_serial();
        let keyboard = self.seat.get_keyboard().unwrap();
        let raw = code.raw();
        let inhibited = self.shortcuts_inhibited();
        // Locked: only the bindings marked `locked` run (volume, brightness: lock.rs).
        let locked = self.lock.is_locked();
        if locked && state == KeyState::Pressed && self.lock_client_gone() {
            // The automatic relaunches ran out: a key press brings the lock screen back.
            self.relaunch_lock(true);
        }
        // A release binding whose press was forwarded (a modifier's: Super alone opens the
        // app grid) runs beside the forwarded release, so the client sees the whole pair
        // and the modifier state stays true. Decided here, before the filter, because the
        // filter can only forward or intercept, not both. The keysym is read from the
        // state before this release, which for a modifier is itself.
        let mut run_after_forward: Option<Action> = None;
        if state == KeyState::Released && self.keys.release_candidate == Some((raw, false)) {
            let sym = self.keysym_before(code);
            if let Some(b) = binds::release_binding(&self.binds, sym)
                .filter(|b| (!inhibited || b.dont_inhibit) && (!locked || b.locked))
            {
                run_after_forward = Some(b.action.clone());
            }
        }
        // The screen reader hears the key first, and may keep it (a11y.rs) — except while
        // locked, when it hears and takes nothing (the password is not its to hear, and a
        // grab must never swallow the typing that unlocks), and except the built-in keys,
        // which are never anybody's to take: you must always be able to leave.
        if !locked
            && let Some(monitor) = self.a11y.as_ref().map(|a| a.monitor.clone())
            && monitor.lock().unwrap().active()
        {
            let keysym = self.keysym_before(code);
            let mods_now = keyboard.modifier_state();
            // Ctrl+Alt+F-key is the VT switch whatever symbol the keymap gives it before
            // the press lands: never the reader's to consume.
            let vt_chord = mods_now.ctrl
                && mods_now.alt
                && (keysyms::KEY_F1..=keysyms::KEY_F12).contains(&keysym.raw());
            if !vt_chord && builtin(&mods_now, keysym).is_none() {
                let m = keyboard.modifier_state().serialized;
                let key = crate::a11y::Key {
                    keycode: raw,
                    keysym: keysym.raw(),
                    unichar: smithay::input::keyboard::xkb::keysym_to_utf32(keysym),
                    mask: m.depressed | m.latched | m.locked,
                    pressed: state == KeyState::Pressed,
                    time_ms: time.millis(),
                };
                let delay = self.config.input.keyboard.repeat_delay.max(0) as u32;
                let (to, outcome) = monitor.lock().unwrap().key(&key, delay);
                if let Some(a) = &self.a11y {
                    a.send(to, key);
                }
                if outcome.skip_xkb {
                    // Not even the keymap state: paired as swallowed, so a later release
                    // (the reader gone meanwhile) is dropped, not leaked.
                    if state == KeyState::Pressed {
                        self.keys.key_press_swallowed(raw);
                    } else {
                        self.keys.key_release_forwarded(raw);
                    }
                    return;
                }
                if outcome.consume {
                    if state == KeyState::Pressed {
                        self.keys.key_press_swallowed(raw);
                    } else {
                        self.keys.key_release_forwarded(raw);
                    }
                    keyboard.input::<(), _>(self, code, state, serial, time, |_, _, _| FilterResult::Intercept(()));
                    return;
                }
            }
        }
        let action = keyboard.input::<KeyAction, _>(self, code, state, serial, time, |data, mods, handle| {
            let sym = handle.raw_latin_sym_or_raw_current_sym().unwrap_or_else(|| handle.modified_sym());
            if state == KeyState::Released {
                if let Some(repeating) = data.keys.repeating.take() {
                    if repeating.0 == raw {
                        data.loop_handle.remove(repeating.1);
                    } else {
                        data.keys.repeating = Some(repeating);
                    }
                }
                let candidate = data.keys.release_candidate.take();
                if candidate == Some((raw, true))
                    && let Some(b) = binds::release_binding(&data.binds, sym).filter(|b| (!inhibited || b.dont_inhibit) && (!locked || b.locked))
                {
                    data.keys.key_release_forwarded(raw);
                    return FilterResult::Intercept(KeyAction::Run { action: b.action.clone(), repeat: false, locked: b.locked });
                }
                // Paired with a forwarded press, or dropped: a release whose press Hyalo
                // swallowed (or never saw) does not land on the focused client.
                if data.keys.key_release_forwarded(raw) {
                    return FilterResult::Forward;
                }
                return FilterResult::Intercept(KeyAction::Swallow);
            }
            // Any other key pressed while a release key is held cancels it: Super+T is not Super.
            data.keys.release_candidate = None;
            if let Some(a) = builtin(mods, handle.modified_sym()) {
                data.keys.key_press_swallowed(raw);
                return FilterResult::Intercept(a);
            }
            // The focused app holds the shortcuts (shortcuts.rs): only `dont_inhibit` bindings run.
            if let Some(b) = binds::find_key(&data.binds, Mods::from(mods), sym).filter(|b| (!inhibited || b.dont_inhibit) && (!locked || b.locked)) {
                data.keys.key_press_swallowed(raw);
                return FilterResult::Intercept(KeyAction::Run { action: b.action.clone(), repeat: b.repeat, locked: b.locked });
            }
            if binds::release_binding(&data.binds, sym).is_some_and(|b| (!inhibited || b.dont_inhibit) && (!locked || b.locked)) {
                // A modifier's press is forwarded (the client must learn the modifier
                // state, and its release is forwarded with the binding beside it); any
                // other key's press is swallowed with its release, so the client sees
                // neither half of a key that was Hyalo's.
                let swallowed = !is_modifier_sym(sym);
                data.keys.release_candidate = Some((raw, swallowed));
                if swallowed {
                    data.keys.key_press_swallowed(raw);
                    return FilterResult::Intercept(KeyAction::Swallow);
                }
            }
            data.keys.key_press_forwarded(raw);
            FilterResult::Forward
        });
        match action {
            Some(KeyAction::SwitchVt(vt)) => self.backend.change_vt(vt),
            Some(KeyAction::Quit) => {
                tracing::info!("Ctrl+Alt+Backspace: ending the session");
                self.loop_signal.stop();
            }
            Some(KeyAction::Run { action, repeat, locked: may_run_locked }) => {
                if repeat {
                    self.start_repeat(raw, action.clone(), may_run_locked);
                }
                self.run_bound(action);
            }
            Some(KeyAction::Swallow) | None => {}
        }
        if let Some(action) = run_after_forward {
            self.run_bound(action);
        }
    }

    /// The keysym `code` has in the state before it is fed to the keyboard: what the
    /// screen reader is told, and what a release binding is matched by.
    fn keysym_before(&mut self, code: smithay::backend::input::Keycode) -> Keysym {
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.with_xkb_state(self, |ctx| {
            // SAFETY: read only; the state is not changed behind Smithay's back.
            let xkb = ctx.xkb().lock().unwrap();
            unsafe { xkb.state() }.key_get_one_sym(code)
        })
    }

    fn run_bound(&mut self, action: Action) {
        let shown = format!("{action:?}");
        if let Err(err) = self.run_action(action) {
            tracing::debug!(action = %shown, %err, "binding did nothing");
        }
    }

    /// Runs `action` again while key `raw` stays down, at the keyboard's repeat delay and rate.
    fn start_repeat(&mut self, raw: u32, action: Action, may_run_locked: bool) {
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
        let kb = &self.config.input.keyboard;
        let delay = std::time::Duration::from_millis(kb.repeat_delay.max(1) as u64);
        let every = std::time::Duration::from_millis((1000 / kb.repeat_rate.max(1)) as u64);
        if let Some((_, token, _)) = self.keys.repeating.take() {
            self.loop_handle.remove(token);
        }
        let token = self.loop_handle.insert_source(Timer::from_duration(delay), move |_, _, state| {
            // Locking cancels the timer (reset_key_tracking); this is the second line: a
            // binding that may not run locked never repeats behind the lock screen.
            if state.lock.is_locked() && !may_run_locked {
                state.keys.repeating = None;
                return TimeoutAction::Drop;
            }
            state.run_bound(action.clone());
            TimeoutAction::ToDuration(every)
        });
        if let Ok(token) = token {
            self.keys.repeating = Some((raw, token, may_run_locked));
        }
    }

    fn on_relative_motion<I: InputBackend>(&mut self, event: &I::PointerMotionEvent) {
        let mut pos = self.pointer_motion_origin();
        self.keys.absolute_band = false;
        self.keys.band_origin = None;
        // Relative motion is delivered to the pointer focus: if the layout changed under
        // a stationary pointer, that focus is stale until a motion says otherwise.
        self.refresh_pointer_focus_if_stale();
        let pointer = self.seat.get_pointer().unwrap();
        let serial = SERIAL_COUNTER.next_serial();
        let under = self.surface_under(pos);

        // A locked pointer stays put, a confined one slides along its region's edge;
        // either way the client gets the relative motion (games, 3D viewports).
        let constraint = self.active_constraint(pos);
        pointer.relative_motion(
            self,
            under.clone(),
            &RelativeMotionEvent {
                delta: event.delta(),
                delta_unaccel: event.delta_unaccel(),
                time: Event::time(event),
            },
        );
        let Some(target) = constrained_target(&constraint, pos, pos + event.delta()) else {
            pointer.frame(self);
            return;
        };
        pos = self.clamp_to_outputs(target);
        self.pointer_on_output(pos);
        let under = self.surface_under(pos);
        pointer.motion(self, under, &MotionEvent { location: pos, serial, time: Event::time(event) });
        pointer.frame(self);
        self.update_controls_hover(pos, serial);
        self.activate_constraint_under_pointer();
        self.queue_redraw(None);
    }

    /// The pointer goes to `pos` (absolute devices, the control channel, a virtual
    /// pointer). A locked pointer does not go anywhere, whoever asks: absolute motion is
    /// not a way around a game's pointer lock. A confined one slides into its region.
    pub fn pointer_moved_to(&mut self, pos: Point<f64, Logical>, time: InputTime) {
        self.note_activity();
        let from = self.pointer_motion_origin();
        let constraint = self.active_constraint(from);
        let Some(target) = constrained_target(&constraint, from, pos) else { return };
        self.keys.absolute_band = false;
        self.keys.band_origin = None;
        let pos = self.clamp_to_outputs(target);
        self.pointer_on_output(pos);
        let under = self.surface_under(pos);
        let pointer = self.seat.get_pointer().unwrap();
        let serial = SERIAL_COUNTER.next_serial();
        pointer.motion(self, under, &MotionEvent { location: pos, serial, time });
        pointer.frame(self);
        self.update_controls_hover(pos, serial);
        self.activate_constraint_under_pointer();
        self.queue_redraw(None);
    }

    /// The active pointer constraint on the focused surface, with that surface's origin.
    fn active_constraint(&self, pos: Point<f64, Logical>) -> Constraint {
        let pointer = self.seat.get_pointer().unwrap();
        let Some(focus) = pointer.current_focus() else { return Constraint::Free };
        let Some((surface, origin)) = self.surface_under(pos) else { return Constraint::Free };
        if surface != focus {
            return Constraint::Free;
        }
        let mut out = Constraint::Free;
        with_pointer_constraint(&surface, &pointer, |constraint| {
            if let Some(c) = constraint.filter(|c| c.is_active()) {
                out = match &*c {
                    PointerConstraint::Locked(_) => Constraint::Locked,
                    PointerConstraint::Confined(confine) => {
                        Constraint::Confined { origin, region: confine.region().cloned() }
                    }
                };
            }
        });
        out
    }

    pub fn pointer_in_mirror_band(&self) -> bool {
        self.keys.absolute_band
    }

    /// Relative input resumes from the last scene coordinate after leaving a black band.
    pub fn pointer_motion_origin(&self) -> Point<f64, Logical> {
        self.keys
            .band_origin
            .unwrap_or_else(|| self.seat.get_pointer().unwrap().current_location())
    }

    /// Output-targeted absolute input shares the projection used to paint/capture a mirror.
    pub fn pointer_moved_on_output(&mut self, output: &smithay::output::Output, at: Point<f64, Logical>, time: InputTime) {
        if let Some(pos) = crate::mirror::input(self, output, at) {
            self.pointer_moved_to(pos, time);
            return;
        }
        self.note_activity();
        let pointer = self.seat.get_pointer().unwrap();
        if !self.keys.absolute_band {
            self.keys.band_origin = Some(pointer.current_location());
        }
        self.keys.absolute_band = true;
        // An implicit grab must see an out-of-scene motion before its release, otherwise
        // releasing in a band could click the widget at the previous scene coordinate.
        let origins: Vec<_> = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o).map(|g| g.loc))
            .collect();
        let pos = Point::from((
            origins.iter().map(|p| p.x).min().unwrap_or(0) as f64 - 1.0,
            origins.iter().map(|p| p.y).min().unwrap_or(0) as f64 - 1.0,
        ));
        if self.wm.controls_hover.is_some_and(|h| h.pressed) && !self.keys.band_buttons.contains(&crate::binds::BTN_LEFT) {
            self.keys.band_buttons.push(crate::binds::BTN_LEFT);
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.update_controls_hover(pos, serial);
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location: pos,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.queue_redraw(None);
    }

    pub(crate) fn activate_constraint_under_pointer(&mut self) {
        let pointer = self.seat.get_pointer().unwrap();
        let Some(surface) = pointer.current_focus() else { return };
        // Only inside the region the client named: a lock for one corner of a window does
        // not engage while the pointer is over another.
        let pos = pointer.current_location();
        let Some((under, origin)) = self.surface_under(pos) else { return };
        if under != surface {
            return;
        }
        with_pointer_constraint(&surface, &pointer, |constraint| {
            if let Some(c) = constraint
                && !c.is_active()
                && c.region().is_none_or(|r| r.contains((pos - origin).to_i32_round()))
            {
                c.activate();
            }
        });
    }

    /// Inside the union of the outputs: the nearest point of the nearest output.
    fn clamp_to_outputs(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let geos: Vec<_> = self.space.outputs().filter_map(|o| self.space.output_geometry(o)).collect();
        if geos.iter().any(|g| g.to_f64().contains(pos)) || geos.is_empty() {
            return pos;
        }
        geos.iter()
            .map(|g| {
                let g = g.to_f64();
                let x = pos.x.clamp(g.loc.x, g.loc.x + g.size.w - 1.0);
                let y = pos.y.clamp(g.loc.y, g.loc.y + g.size.h - 1.0);
                Point::from((x, y))
            })
            .min_by(|a, b| {
                let da = (a.x - pos.x).powi(2) + (a.y - pos.y).powi(2);
                let db = (b.x - pos.x).powi(2) + (b.y - pos.y).powi(2);
                da.total_cmp(&db)
            })
            .unwrap_or(pos)
    }

    fn on_axis<I: InputBackend>(&mut self, event: &I::PointerAxisEvent) {
        if self.keys.absolute_band {
            return;
        }
        let source = event.source();
        // Scrolling while a release key is held is not that key alone (Super+scroll must
        // not open the app grid when Super comes up).
        if [Axis::Horizontal, Axis::Vertical]
            .iter()
            .any(|a| event.amount(*a).is_some_and(|v| v != 0.0) || event.amount_v120(*a).is_some_and(|v| v != 0.0))
        {
            self.keys.release_candidate = None;
        }
        // A wheel binding (Super+wheel switches workspace) takes the notch; a touchpad's
        // continuous scroll is never a binding. Not mid-drag: a wheel turned while a
        // button is held belongs to the drag (or the client), never to a workspace switch
        // under it. While locked, only a binding marked `locked` runs, as with keys.
        let pointer = self.seat.get_pointer().unwrap();
        if source == AxisSource::Wheel && !pointer.is_grabbed() && !self.keys.any_button_held() {
            let v = event.amount_v120(Axis::Vertical).or_else(|| event.amount(Axis::Vertical)).unwrap_or(0.0);
            if v != 0.0 {
                let mods = Mods::from(&self.seat.get_keyboard().unwrap().modifier_state());
                let trigger = if v > 0.0 { Trigger::WheelDown } else { Trigger::WheelUp };
                let locked = self.lock.is_locked();
                if let Some(b) = binds::find_pointer(&self.binds, mods, trigger).filter(|b| !locked || b.locked) {
                    let action = b.action.clone();
                    self.run_bound(action);
                    return;
                }
            }
        }
        let natural = match source {
            AxisSource::Finger => self.config.input.touchpad.natural_scroll,
            _ => self.config.input.pointer.natural_scroll,
        };
        // Natural scrolling is done here for devices libinput does not configure (winit).
        let sign = if natural && !self.backend.configures_devices() { -1.0 } else { 1.0 };
        let amount = |axis| {
            event
                .amount(axis)
                .unwrap_or_else(|| event.amount_v120(axis).unwrap_or(0.0) * 15.0 / 120.0)
                * sign
        };
        let (h, v) = (amount(Axis::Horizontal), amount(Axis::Vertical));
        let mut frame = AxisFrame::new(Event::time(event)).source(source);
        if h != 0.0 {
            frame = frame.value(Axis::Horizontal, h);
            if let Some(d) = event.amount_v120(Axis::Horizontal) {
                frame = frame.v120(Axis::Horizontal, (d * sign) as i32);
            }
        }
        if v != 0.0 {
            frame = frame.value(Axis::Vertical, v);
            if let Some(d) = event.amount_v120(Axis::Vertical) {
                frame = frame.v120(Axis::Vertical, (d * sign) as i32);
            }
        }
        if source == AxisSource::Finger {
            if event.amount(Axis::Horizontal) == Some(0.0) {
                frame = frame.stop(Axis::Horizontal);
            }
            if event.amount(Axis::Vertical) == Some(0.0) {
                frame = frame.stop(Axis::Vertical);
            }
        }
        // The scroll goes to the pointer focus: the window under the pointer now, not
        // the one that was there before a lock or a layout change.
        self.refresh_pointer_focus_if_stale();
        let pointer = self.seat.get_pointer().unwrap();
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    pub fn pointer_button(&mut self, button: u32, button_state: ButtonState, time: InputTime) {
        if button_state == ButtonState::Released && self.keys.band_buttons.contains(&button) {
            self.keys.band_buttons.retain(|b| *b != button);
            self.keys.button_release(button);
            return;
        }
        if self.keys.absolute_band && button_state == ButtonState::Pressed {
            if !self.keys.band_buttons.contains(&button) {
                self.keys.band_buttons.push(button);
            }
            self.keys.button_press_swallowed(button);
            return;
        }

        self.note_activity();
        let pointer = self.seat.get_pointer().unwrap();
        let keyboard = self.seat.get_keyboard().unwrap();
        let serial = SERIAL_COUNTER.next_serial();

        if button_state == ButtonState::Pressed {
            // A click while Super is held is not "Super alone".
            self.keys.release_candidate = None;
            // The press lands where the pointer visibly is: refresh a focus left stale
            // by a lock, an unlock, or a layout change under a stationary pointer.
            self.refresh_pointer_focus_if_stale();
            if !self.lock.is_locked() {
                let pos = pointer.current_location();
                let under = self.surface_under(pos).map(|(s, _)| s);
                self.focus_grab_press(under.as_ref());
            }
        } else {
            // A release is paired with its press. Forwarded press: the release goes to
            // the client (through its grab, to the surface that took the press).
            // Swallowed or unseen press: the release is Hyalo's — a window control still
            // carries out, a grab still ends, and no client sees a release alone.
            let (forwarded, _swallowed) = self.keys.button_release(button);
            if forwarded {
                pointer.button(self, &ButtonEvent { button, state: button_state, serial, time });
                pointer.frame(self);
                return;
            }
            if button == crate::binds::BTN_LEFT
                && !pointer.is_grabbed()
                && self.controls_button(button_state, pointer.current_location())
            {
                pointer.frame(self);
                return;
            }
            if pointer.is_grabbed() {
                pointer.button(self, &ButtonEvent { button, state: button_state, serial, time });
                pointer.frame(self);
            }
            return;
        }

        // Locked: a press focuses the lock screen it lands on, and goes to it; a press on
        // the wallpaper goes nowhere, and its release will not leak to a lock surface
        // that arrives meanwhile. Nothing reaches the session either way.
        if self.lock.is_locked() {
            if let Some((surface, _)) = self.lock_surface_under(pointer.current_location()) {
                self.set_keyboard_focus(Some(surface), serial);
                self.keys.button_press_forwarded(button);
                pointer.button(self, &ButtonEvent { button, state: button_state, serial, time });
            } else {
                self.keys.button_press_swallowed(button);
            }
            pointer.frame(self);
            return;
        }
        // A window's controls (protocols/window_controls.rs): the press holds the button and
        // focuses its window; the release over the same button carries it out. The app under
        // them sees neither.
        if button == crate::binds::BTN_LEFT && !pointer.is_grabbed() && self.controls_button(button_state, pointer.current_location()) {
            self.keys.button_press_swallowed(button);
            pointer.frame(self);
            return;
        }
        if button == crate::binds::BTN_LEFT
            && Mods::from(&keyboard.modifier_state()) == Mods::default()
            && !pointer.is_grabbed()
            && let Some((id, crate::state::Chrome::Resize(edges, _))) = self.chrome_under(pointer.current_location())
        {
            let start = PointerGrabStartData { focus: None, button, location: pointer.current_location() };
            self.keys.button_press_swallowed(button);
            self.focus_window(Some(id));
            self.start_window_grab(id, Kind::Resize(edges), start, button);
            return;
        }
        // Hyalo's title bar (render/title_bar.rs): a press focuses its window; the left button
        // drags it, and a double click maximizes it or gives it back its size. The app sees
        // none of it.
        if !pointer.is_grabbed()
            && let Some((id, crate::state::Chrome::Bar)) = self.chrome_under(pointer.current_location())
        {
            self.keys.button_press_swallowed(button);
            self.title_bar_press(id, button, time);
            pointer.frame(self);
            return;
        }
        if !pointer.is_grabbed() {
            let pos = pointer.current_location();
            // Super+drag: carry or resize the window under the pointer. With no window
            // there, or the grab refused, the press is still Hyalo's and its release
            // does not leak to the app underneath.
            let mods = Mods::from(&keyboard.modifier_state());
            if let Some(b) = binds::find_pointer(&self.binds, mods, Trigger::Button(button)) {
                let action = b.action.clone();
                self.keys.button_press_swallowed(button);
                if let Some(id) = self.window_under(pos) {
                    let kind = match action {
                        Action::ResizeWithPointer => Kind::Resize(self.edges_nearest(id, pos)),
                        _ => Kind::Move,
                    };
                    let start = PointerGrabStartData { focus: None, button, location: pos };
                    self.focus_window(Some(id));
                    self.start_window_grab(id, kind, start, button);
                }
                return;
            }
            if let Some((layer, _, _)) = self.layer_under(&[Layer::Overlay], pos) {
                if Self::layer_wants_keyboard(&layer) {
                    self.set_keyboard_focus(Some(layer.wl_surface().clone()), serial);
                }
            } else if let Some(id) = self.window_under(pos).filter(|_| self.window_hit_before_top_layer(pos)) {
                self.focus_window(Some(id));
            } else if let Some((layer, _, _)) = self.layer_under(&[Layer::Top], pos) {
                if Self::layer_wants_keyboard(&layer) {
                    self.set_keyboard_focus(Some(layer.wl_surface().clone()), serial);
                }
            } else if let Some(id) = self.window_under(pos) {
                self.focus_window(Some(id));
            } else if let Some((layer, _, _)) = self.layer_under(&[Layer::Bottom, Layer::Background], pos) {
                if Self::layer_wants_keyboard(&layer) {
                    self.set_keyboard_focus(Some(layer.wl_surface().clone()), serial);
                }
            } else {
                self.focus_window(None);
            }
        }

        self.keys.button_press_forwarded(button);
        pointer.button(self, &ButtonEvent { button, state: button_state, serial, time });
        pointer.frame(self);
    }

    /// A left press or release at `pos` that belongs to a window's controls; `true` when it did.
    fn controls_button(&mut self, button_state: ButtonState, pos: Point<f64, Logical>) -> bool {
        use crate::protocols::window_controls::Button;
        let under = self.controls_under(pos);
        match button_state {
            ButtonState::Pressed => {
                let Some((window, button)) = under else { return false };
                self.focus_window(Some(window));
                self.wm.controls_hover = Some(crate::wm::ControlsHover { window, button, pressed: true });
                self.queue_redraw(None);
                true
            }
            ButtonState::Released => {
                let Some(held) = self.wm.controls_hover.filter(|h| h.pressed) else { return false };
                self.wm.controls_hover = under.map(|(window, button)| crate::wm::ControlsHover { window, button, pressed: false });
                self.queue_redraw(None);
                // Only buttons that do something are shown (window_controls.rs `shown`).
                if under == Some((held.window, held.button)) {
                    let action = match held.button {
                        Button::Close => Some(Action::CloseWindow(Some(held.window))),
                        Button::Maximize => Some(Action::Maximize(Some(held.window))),
                        Button::Minimize => Some(Action::Minimize(Some(held.window))),
                    };
                    if let Some(action) = action
                        && let Err(err) = self.run_action(action)
                    {
                        tracing::warn!(%err, "window control");
                    }
                }
                true
            }
        }
    }

    /// A press on window `id`'s title bar.
    fn title_bar_press(&mut self, id: crate::wm::WindowId, button: u32, time: InputTime) {
        let ms = time.millis();
        let double = button == crate::binds::BTN_LEFT
            && self.wm.last_bar_press.is_some_and(|(w, t)| w == id && ms.wrapping_sub(t) <= DOUBLE_CLICK_MS);
        self.wm.last_bar_press = (button == crate::binds::BTN_LEFT && !double).then_some((id, ms));
        self.focus_window(Some(id));
        if button != crate::binds::BTN_LEFT {
            return;
        }
        if double {
            if let Err(err) = self.run_action(Action::Maximize(Some(id))) {
                tracing::warn!(%err, "title bar double click");
            }
            return;
        }
        let location = self.seat.get_pointer().unwrap().current_location();
        let start = PointerGrabStartData { focus: None, button, location };
        self.start_window_grab(id, Kind::Move, start, button);
    }

    /// Is the window under `pos` one drawn over the top layers (a fullscreen window)?
    fn window_hit_before_top_layer(&self, pos: Point<f64, Logical>) -> bool {
        let Some(output) = self.space.output_under(pos).next() else { return false };
        let (above, _) = crate::render::windows_front_to_back(&self.space, &self.wm, output);
        above.iter().any(|w| self.space.element_geometry(w).is_some_and(|g| g.to_f64().contains(pos)))
    }
}

/// What the focused surface's pointer constraint allows motion to do.
enum Constraint {
    Free,
    Locked,
    Confined { origin: Point<f64, Logical>, region: Option<RegionAttributes> },
}

/// Where motion from `from` to `to` may actually go: nowhere under a lock, sliding along
/// the region's edge under a confinement (one axis at a time, so a diagonal push into a
/// wall still moves along it instead of sticking).
fn constrained_target(constraint: &Constraint, from: Point<f64, Logical>, to: Point<f64, Logical>) -> Option<Point<f64, Logical>> {
    match constraint {
        Constraint::Free => Some(to),
        Constraint::Locked => None,
        Constraint::Confined { origin, region } => {
            let inside = |p: Point<f64, Logical>| {
                region.as_ref().is_none_or(|r| r.contains((p - *origin).to_i32_round()))
            };
            if inside(to) || !inside(from) {
                // Already outside (the region moved, the window did): let it move, or it
                // could never come back in.
                Some(to)
            } else if inside(Point::from((to.x, from.y))) {
                Some(Point::from((to.x, from.y)))
            } else if inside(Point::from((from.x, to.y))) {
                Some(Point::from((from.x, to.y)))
            } else {
                Some(from)
            }
        }
    }
}

/// Two presses on the same title bar within this many milliseconds are a double click — GTK's
/// default `gtk-double-click-time`.
const DOUBLE_CLICK_MS: u32 = 400;

/// A modifier key itself: its press is forwarded even when a release binding waits on it,
/// because the client must learn the modifier state (see `on_key`).
fn is_modifier_sym(sym: Keysym) -> bool {
    matches!(
        sym.raw(),
        keysyms::KEY_Super_L
            | keysyms::KEY_Super_R
            | keysyms::KEY_Shift_L
            | keysyms::KEY_Shift_R
            | keysyms::KEY_Control_L
            | keysyms::KEY_Control_R
            | keysyms::KEY_Alt_L
            | keysyms::KEY_Alt_R
            | keysyms::KEY_Meta_L
            | keysyms::KEY_Meta_R
            | keysyms::KEY_Caps_Lock
    )
}

/// The two bindings no configuration can take away.
fn builtin(mods: &ModifiersState, sym: Keysym) -> Option<KeyAction> {
    let raw = sym.raw();
    if (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&raw) {
        return Some(KeyAction::SwitchVt((raw - keysyms::KEY_XF86Switch_VT_1 + 1) as i32));
    }
    if mods.ctrl && mods.alt && raw == keysyms::KEY_BackSpace {
        return Some(KeyAction::Quit);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{utils::Rectangle, wayland::compositor::RectangleKind};

    #[test]
    fn releases_are_paired_with_their_press() {
        let mut keys = KeyTracking::default();
        // A swallowed press (a binding) leaks no release; a forwarded one pairs.
        keys.key_press_swallowed(24);
        assert!(!keys.key_release_forwarded(24));
        keys.key_press_forwarded(24);
        assert!(keys.key_release_forwarded(24));
        // A release never pressed here (another VT, a lock, an unplug) is dropped.
        assert!(!keys.key_release_forwarded(24));
        // Buttons the same.
        keys.button_press_swallowed(0x110);
        assert_eq!(keys.button_release(0x110), (false, true));
        keys.button_press_forwarded(0x110);
        assert_eq!(keys.button_release(0x110), (true, false));
        assert_eq!(keys.button_release(0x110), (false, false));
    }

    #[test]
    fn a_reset_makes_every_later_release_unpaired() {
        let mut keys = KeyTracking::default();
        keys.key_press_swallowed(24);
        keys.key_press_forwarded(25);
        keys.button_press_forwarded(0x110);
        keys.release_candidate = Some((133, false));
        keys.clear_presses();
        // The stale swallowed Q no longer eats the release of a plain q typed after
        // coming back — its press is a fresh one, and pairs normally.
        keys.key_press_forwarded(24);
        assert!(keys.key_release_forwarded(24));
        assert!(!keys.key_release_forwarded(25));
        assert_eq!(keys.button_release(0x110), (false, false));
        assert_eq!(keys.release_candidate, None);
        assert!(!keys.any_button_held());
    }

    #[test]
    fn a_confined_pointer_slides_and_a_locked_one_stays() {
        let region = RegionAttributes {
            rects: vec![(RectangleKind::Add, Rectangle::new((0, 0).into(), (100, 100).into()))],
        };
        let confined = Constraint::Confined { origin: (0.0, 0.0).into(), region: Some(region) };
        let from: Point<f64, Logical> = (50.0, 50.0).into();
        // Inside: as asked. Diagonal into the corner: slides along one edge.
        assert_eq!(constrained_target(&confined, from, (60.0, 60.0).into()), Some((60.0, 60.0).into()));
        assert_eq!(constrained_target(&confined, from, (150.0, 60.0).into()), Some((50.0, 60.0).into()));
        assert_eq!(constrained_target(&confined, from, (60.0, 150.0).into()), Some((60.0, 50.0).into()));
        assert_eq!(constrained_target(&confined, from, (150.0, 150.0).into()), Some(from));
        // Already outside: free to move back in.
        assert_eq!(constrained_target(&confined, (150.0, 50.0).into(), (60.0, 50.0).into()), Some((60.0, 50.0).into()));
        assert_eq!(constrained_target(&Constraint::Locked, from, (60.0, 60.0).into()), None);
        assert_eq!(constrained_target(&Constraint::Free, from, (60.0, 60.0).into()), Some((60.0, 60.0).into()));
    }
}
