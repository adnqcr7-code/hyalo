//! What a session hears over D-Bus — only in a real session (`--session`): a development Hyalo
//! must not take the live session's sleep inhibitor or its ScreenSaver name.
//!
//! - **The lock before sleep.** Hyalo holds a logind *delay* inhibitor on sleep. When logind
//!   announces sleep (`PrepareForSleep(true)`) the session locks, and the inhibitor is let go
//!   once the lock is CONFIRMED on screen (lock.rs). A lock client that has not asked for the
//!   lock by SLEEP_GRACE does not keep the machine awake, and does not leave it open either:
//!   Hyalo locks the session itself (lock.rs, the guard) and lets sleep go once that is on
//!   screen, or GUARD_SHOWN later. And nothing comes back unlocked: on the way back an output
//!   is powered only over a locked session. On the way back (`false`) the inhibitor
//!   is taken again and the screens come on. (On Hyprland this was hypridle's
//!   `before_sleep_cmd`.)
//! - **`loginctl lock-session`** (the session's `Lock` signal) locks.
//! - **`org.freedesktop.ScreenSaver`** on the session bus: apps that ask it not to blank the
//!   screen (`Inhibit`/`UnInhibit`, cookies dropped when the app leaves the bus) hold the idle
//!   steps off (idle.rs).
//!
//! The buses are blocking zbus connections on threads of their own; what they hear reaches the
//! event loop through a calloop channel.

use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    time::Duration,
};

use smithay::reexports::calloop::{
    channel::{self, Event as ChannelEvent, Sender},
    timer::{TimeoutAction, Timer},
};

use crate::state::Hyalo;

/// How long the lock may take before sleep goes ahead anyway (logind's own cap is 5 s).
const SLEEP_GRACE: Duration = Duration::from_secs(3);
/// After SLEEP_GRACE, how long the guard may take to reach the screen before sleep goes anyway
/// (the two together stay under logind's 5 s; the session is locked either way).
const GUARD_SHOWN: Duration = Duration::from_secs(1);
/// Already locked when sleep is announced: how long to wait before letting it go, so a lock
/// that is only PENDING (its frames not yet shown, lock.rs) gets to confirm first — the
/// confirmation releases sleep itself (`lock_confirmed_for_sleep`). A lock confirmed long ago
/// produces no such event, so this recheck is what lets sleep proceed then; a pending lock
/// whose outputs still show the session (the anti-flash hold) is NOT released here, only by
/// its confirmation or by SLEEP_GRACE expiring.
const LOCKED_RECHECK: Duration = Duration::from_millis(250);

/// How long a dead D-Bus connection waits before reconnecting, by consecutive failures:
/// doubling from 2 s to a 30 s cap, so a bus that is gone for good is not hammered and one
/// that comes back is picked up within half a minute.
fn reconnect_delay(failures: u32) -> Duration {
    Duration::from_secs((2u64 << failures.min(4)).min(30))
}

pub enum LoginEvent {
    PrepareForSleep(bool),
    LockSession,
    Inhibitors(Vec<serde_json::Value>),
    PowerSource(Option<bool>),
}

pub struct Login {
    pub inhibitors: Vec<serde_json::Value>,
    /// The sleep delay inhibitor; dropping the fd lets the machine sleep.
    delay: Arc<Mutex<Option<OwnedFd>>>,
    /// Sleep is waiting for the lock.
    sleep_pending: bool,
}

pub fn start(state: &mut Hyalo) {
    let (tx, rx) = channel::channel::<LoginEvent>();
    let delay = Arc::new(Mutex::new(None));
    let inserted = state.loop_handle.insert_source(rx, |event, _, state| {
        if let ChannelEvent::Msg(e) = event {
            state.on_login_event(e);
        }
    });
    if inserted.is_err() {
        tracing::warn!("logind: no channel into the event loop");
        return;
    }
    state.login = Some(Login {
        delay: delay.clone(),
        sleep_pending: false,
        inhibitors: Vec::new(),
    });

    let power_tx = tx.clone();
    std::thread::Builder::new()
        .name("hyalo-power-source".into())
        .spawn(move || power_source(power_tx))
        .ok();
    let system_tx = tx.clone();
    std::thread::Builder::new()
        .name("hyalo-logind".into())
        .spawn(move || system_bus(system_tx, delay))
        .ok();
    std::thread::Builder::new()
        .name("hyalo-screensaver".into())
        .spawn(move || screensaver(tx))
        .ok();
}

fn take_delay(manager: &zbus::blocking::Proxy<'_>, delay: &Mutex<Option<OwnedFd>>) {
    let fd: zbus::Result<zbus::zvariant::OwnedFd> = manager.call(
        "Inhibit",
        &("sleep", "Hyalo", "Locks the screen before the computer sleeps", "delay"),
    );
    match fd {
        Ok(fd) => *delay.lock().unwrap() = Some(fd.into()),
        Err(err) => tracing::warn!(%err, "logind: no sleep delay inhibitor; the lock may come after the sleep"),
    }
}

/// The system bus, for the life of the session: lock-before-sleep and `loginctl
/// lock-session`. A connection that dies (the bus or logind restarting) is made again with
/// backoff — without this, lock-before-sleep silently stopped working for the rest of the
/// session while the delay inhibitor stayed held. Both signals are read on this one thread
/// (match rules + message iterator, as `power_source` does) so a reconnect cannot leave a
/// second thread delivering duplicates.
fn system_bus(tx: Sender<LoginEvent>, delay: Arc<Mutex<Option<OwnedFd>>>) {
    let mut failures = 0u32;
    loop {
        let began = std::time::Instant::now();
        match system_bus_once(&tx, &delay) {
            // The event loop is gone: nothing left to reconnect for.
            Ok(()) => return,
            Err(err) => {
                tracing::warn!(%err, "logind: connection lost; reconnecting (no lock before sleep until then)");
            }
        }
        // A connection that lived a while was healthy; only instant failures back off.
        failures = if began.elapsed() > Duration::from_secs(60) { 0 } else { failures + 1 };
        std::thread::sleep(reconnect_delay(failures));
    }
}

/// One connection's worth of logind. `Ok` only when the event loop has gone away.
fn system_bus_once(tx: &Sender<LoginEvent>, delay: &Mutex<Option<OwnedFd>>) -> zbus::Result<()> {
    let conn = zbus::blocking::Connection::system()?;
    let manager = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    take_delay(&manager, delay);

    // `auto`: this process's session, or the user's display session when Hyalo runs in a unit
    // of the user's manager (uwsm), outside the session's scope.
    let session: zbus::zvariant::OwnedObjectPath = manager.call("GetSession", &("auto",))?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
    for rule in [
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.login1")?
            .path("/org/freedesktop/login1")?
            .interface("org.freedesktop.login1.Manager")?
            .member("PrepareForSleep")?
            .build(),
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.login1")?
            .path(session.as_str())?
            .interface("org.freedesktop.login1.Session")?
            .member("Lock")?
            .build(),
        // logind itself going away and coming back: the signals above would simply stop,
        // so its name changing hands ends this connection and the loop above reconnects.
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .add_arg("org.freedesktop.login1")?
            .build(),
    ] {
        dbus.add_match_rule(rule)?;
    }
    for message in zbus::blocking::MessageIterator::from(&conn) {
        let message = message?;
        if message.message_type() != zbus::message::Type::Signal {
            continue;
        }
        let header = message.header();
        match header.member().map(|m| m.as_str()) {
            Some("PrepareForSleep") => {
                let Ok(sleeping) = message.body().deserialize::<bool>() else {
                    continue;
                };
                if !sleeping {
                    take_delay(&manager, delay);
                }
                if tx.send(LoginEvent::PrepareForSleep(sleeping)).is_err() {
                    return Ok(());
                }
            }
            Some("Lock")
                if header.path().is_some_and(|p| p.as_str() == session.as_str()) =>
            {
                if tx.send(LoginEvent::LockSession).is_err() {
                    return Ok(());
                }
            }
            Some("NameOwnerChanged") => {
                if let Ok((name, _, _)) = message.body().deserialize::<(String, String, String)>()
                    && name == "org.freedesktop.login1"
                {
                    return Err(zbus::Error::Failure("logind changed hands".into()));
                }
            }
            _ => {}
        }
    }
    Err(zbus::Error::Failure("the system bus connection ended".into()))
}

struct Inhibitions {
    /// xorshift state for cookies: unguessable, so one app cannot cancel another's
    /// inhibition by naming its cookie (the sender check in `remove` is the real guard;
    /// this keeps cookies from being enumerable at all).
    rng: u64,
    /// Cookie -> the unique bus name that holds it.
    held: HashMap<u32, (String, String, String)>,
}

impl Default for Inhibitions {
    fn default() -> Self {
        // Seeded from the OS where possible; time+pid is only a fallback, never the plan.
        let mut seed = [0u8; 8];
        let rng = match std::fs::File::open("/dev/urandom")
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut seed))
        {
            Ok(()) => u64::from_le_bytes(seed),
            Err(_) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                now ^ (std::process::id() as u64).rotate_left(32) ^ 0x9e37_79b9_7f4a_7c15
            }
        };
        Self { rng: rng.max(1), held: HashMap::new() }
    }
}

impl Inhibitions {
    /// A fresh cookie: nonzero, not already held, and not the next in a sequence anyone
    /// could guess.
    fn next_cookie(&mut self) -> u32 {
        loop {
            // xorshift64*: enough to make cookies unguessable without a dependency.
            let mut x = self.rng;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.rng = x.max(1);
            let cookie = (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as u32;
            if cookie != 0 && !self.held.contains_key(&cookie) {
                return cookie;
            }
        }
    }

    /// Drops `cookie` only for the bus name that took it: another app naming it (guessed,
    /// leaked, or sequential from an older Hyalo) changes nothing.
    fn remove(&mut self, cookie: u32, sender: &str) -> bool {
        if self.held.get(&cookie).is_some_and(|(owner, _, _)| owner == sender) {
            self.held.remove(&cookie);
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
struct ScreenSaver {
    inner: Arc<Mutex<Inhibitions>>,
    tx: Sender<LoginEvent>,
}

impl ScreenSaver {
    fn report(&self) {
        let items = self
            .inner
            .lock()
            .unwrap()
            .held
            .iter()
            .map(|(cookie, (owner, app, reason))| {
                serde_json::json!({
                    "id": format!("screensaver:{owner}:{cookie}"), "source": "screensaver",
                    "who": app, "reason": reason, "app_id": app, "pid": 0, "uid": 0, "identity_known": false,
                })
            })
            .collect();
        if let Err(err) = self.tx.send(LoginEvent::Inhibitors(items)) {
            tracing::warn!(%err, "ScreenSaver: the event loop did not take the change");
        }
    }
}

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaver {
    fn inhibit(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        application_name: String,
        reason_for_inhibit: String,
    ) -> u32 {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let cookie = {
            let mut i = self.inner.lock().unwrap();
            if i.held.len() >= 64 {
                // Uncapped, one app grows the held list (and every report of
                // it) without bound. 0 is never a real cookie.
                tracing::warn!(app = %application_name, "ScreenSaver: too many inhibitions held");
                return 0;
            }
            let cookie = i.next_cookie();
            i.held
                .insert(cookie, (sender, application_name.clone(), reason_for_inhibit.clone()));
            cookie
        };
        tracing::info!(app = %application_name, reason = %reason_for_inhibit, "the screen is held on");
        self.report();
        cookie
    }

    fn un_inhibit(&self, #[zbus(header)] header: zbus::message::Header<'_>, cookie: u32) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        if self.inner.lock().unwrap().remove(cookie, &sender) {
            self.report();
        } else {
            tracing::debug!(%sender, "ScreenSaver: UnInhibit for a cookie this sender does not hold");
        }
    }
}

/// `org.freedesktop.ScreenSaver` for the life of the session, reconnecting like logind
/// above. Inhibitions are kept across a reconnect: the apps holding them still believe
/// they hold them, and their `UnInhibit` (same unique name, if the bus itself stayed up)
/// still matches. One whose owner died while we were away is the price — bounded by the
/// idle timeouts it delays, and cleared when that name is seen to leave.
fn screensaver(tx: Sender<LoginEvent>) {
    let service = ScreenSaver {
        inner: Arc::default(),
        tx,
    };
    let mut failures = 0u32;
    loop {
        let began = std::time::Instant::now();
        match screensaver_once(&service) {
            Ok(()) => return,
            Err(err) => {
                tracing::warn!(%err, "org.freedesktop.ScreenSaver not served; reconnecting (apps cannot hold the screen on over D-Bus until then)");
            }
        }
        failures = if began.elapsed() > Duration::from_secs(60) { 0 } else { failures + 1 };
        std::thread::sleep(reconnect_delay(failures));
    }
}

/// One connection's worth of ScreenSaver. `Ok` only when the event loop has gone away
/// (the report channel closed), which `report` cannot tell us — so this returns `Ok`
/// never in practice today; the loop above treats every end as a reconnect.
fn screensaver_once(service: &ScreenSaver) -> zbus::Result<()> {
    let conn = zbus::blocking::connection::Builder::session()?
        .name("org.freedesktop.ScreenSaver")?
        .serve_at("/org/freedesktop/ScreenSaver", service.clone())?
        .serve_at("/ScreenSaver", service.clone())?
        .build()?;
    service.report();
    // An app that leaves the bus without saying UnInhibit lets go of the screen too.
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
    for change in dbus.receive_name_owner_changed()? {
        let Ok(args) = change.args() else { continue };
        if args.new_owner().is_some() {
            continue;
        }
        let gone = args.name().to_string();
        let n = {
            let mut i = service.inner.lock().unwrap();
            let before = i.held.len();
            i.held.retain(|_, (s, _, _)| s != &gone);
            (i.held.len() != before).then_some(i.held.len())
        };
        if n.is_some() {
            service.report();
        }
    }
    Err(zbus::Error::Failure("the session bus connection ended".into()))
}

impl Hyalo {
    pub(crate) fn on_login_event(&mut self, event: LoginEvent) {
        match event {
            LoginEvent::PrepareForSleep(true) => {
                tracing::info!("the computer is going to sleep: locking first");
                self.sleep_changed(true);
                if let Some(l) = &mut self.login {
                    l.sleep_pending = true;
                }
                if !self.lock.is_locked() {
                    self.lock_session();
                } else if self.session_hidden() {
                    // Locked already — but `is_locked` includes a PENDING lock whose outputs
                    // may still show the session during its anti-flash hold (lock.rs), and
                    // releasing sleep then can wake to the desktop still on screen (the hold
                    // is measured in awake time). So: no immediate release. A pending lock
                    // releases sleep when it confirms (`lock_confirmed_for_sleep`); this
                    // recheck covers a lock confirmed long ago, which will never confirm
                    // again — and it re-tests that nothing shows the session before letting go.
                    let _ = self
                        .loop_handle
                        .insert_source(Timer::from_duration(LOCKED_RECHECK), |_, _, state| {
                            if state.login.as_ref().is_some_and(|l| l.sleep_pending)
                                && state.lock.is_locked()
                                && state.session_hidden()
                            {
                                state.release_sleep_delay();
                            }
                            TimeoutAction::Drop
                        });
                }
                // Locked but an output still shows the session (the hold): only the lock's
                // confirmation releases sleep, or this grace expiring — by then the hold is
                // long over and every output draws locked (lock.rs), and logind would force
                // sleep at its own cap regardless.
                let _ = self
                    .loop_handle
                    .insert_source(Timer::from_duration(SLEEP_GRACE), |_, _, state| {
                        if !state.login.as_ref().is_some_and(|l| l.sleep_pending) {
                            return TimeoutAction::Drop;
                        }
                        if state.lock.is_locked() {
                            tracing::warn!("the lock did not confirm in time; the computer sleeps locked");
                            state.release_sleep_delay();
                            return TimeoutAction::Drop;
                        }
                        // No client asked: the guard, and sleep once it is on screen (lock.rs).
                        state.guard_session("no lock client asked for the lock before sleep");
                        let _ = state
                            .loop_handle
                            .insert_source(Timer::from_duration(GUARD_SHOWN), |_, _, state| {
                                if state.login.as_ref().is_some_and(|l| l.sleep_pending) {
                                    tracing::warn!(
                                        "the guard did not reach the screen in time; the computer sleeps locked"
                                    );
                                    state.release_sleep_delay();
                                }
                                TimeoutAction::Drop
                            });
                        TimeoutAction::Drop
                    });
            }
            LoginEvent::PrepareForSleep(false) => {
                tracing::info!("back from sleep");
                self.sleep_changed(false);
                if let Some(l) = &mut self.login {
                    l.sleep_pending = false;
                }
                self.note_activity();
                if !self.lock.is_locked() {
                    // Every way to sleep above leaves it locked; this is the floor, should one
                    // not have (a sleep with no PrepareForSleep(true) heard before it).
                    self.guard_session("back from sleep with the session unlocked");
                }
                let _ = crate::outputs::set_power(self, None, true);
            }
            LoginEvent::LockSession => {
                if !self.lock.is_locked() {
                    tracing::info!("logind asked for the lock");
                    self.lock_session();
                }
            }
            LoginEvent::PowerSource(source) => self.idle_power_source(source),
            LoginEvent::Inhibitors(items) => {
                self.idle.dbus_inhibitors = items.len();
                if let Some(login) = &mut self.login {
                    login.inhibitors = items;
                }
                self.idle_inhibition_changed();
            }
        }
    }

    /// Does no output that shows frames still show the session? True when locked and every
    /// such output has a locked frame actually on screen (lock.rs `shown_locked`, stricter
    /// than `draws_locked`: the next frame drawing the lock is not the desktop hidden yet);
    /// vacuously true with no output showing frames.
    fn session_hidden(&self) -> bool {
        self.lock.is_locked()
            && crate::backend::physical_outputs(self)
                .iter()
                .filter(|o| self.backend.output_shows_frames(o))
                .all(|o| self.lock.shown_locked(o))
    }

    /// The session is locked: if sleep was waiting for it, it may go now.
    pub fn lock_confirmed_for_sleep(&mut self) {
        if self.login.as_ref().is_some_and(|l| l.sleep_pending) {
            self.release_sleep_delay();
        }
    }

    fn release_sleep_delay(&mut self) {
        if let Some(l) = &mut self.login {
            l.sleep_pending = false;
            l.delay.lock().unwrap().take();
        }
    }
}

fn power_source(tx: Sender<LoginEvent>) {
    loop {
        let run = || -> zbus::Result<()> {
            let conn = zbus::blocking::Connection::system()?;
            let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
            dbus.add_match_rule(
                zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender("org.freedesktop.UPower")?
                    .path("/org/freedesktop/UPower")?
                    .interface("org.freedesktop.DBus.Properties")?
                    .member("PropertiesChanged")?
                    .build(),
            )?;
            dbus.add_match_rule(
                zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender("org.freedesktop.DBus")?
                    .interface("org.freedesktop.DBus")?
                    .member("NameOwnerChanged")?
                    .add_arg("org.freedesktop.UPower")?
                    .build(),
            )?;
            let read = || {
                let value = zbus::blocking::Proxy::new(
                    &conn,
                    "org.freedesktop.UPower",
                    "/org/freedesktop/UPower",
                    "org.freedesktop.UPower",
                )
                .ok()
                .and_then(|p| p.get_property::<bool>("OnBattery").ok());
                tx.send(LoginEvent::PowerSource(value)).ok();
            };
            read();
            // Only the two explicit subscriptions above; method replies are ignored.
            for message in zbus::blocking::MessageIterator::from(&conn) {
                let message = message?;
                if message.message_type() != zbus::message::Type::Signal {
                    continue;
                }
                if message
                    .header()
                    .member()
                    .is_some_and(|m| m.as_str() == "NameOwnerChanged")
                {
                    if let Ok((name, _, owner)) = message.body().deserialize::<(String, String, String)>()
                        && name == "org.freedesktop.UPower"
                    {
                        if owner.is_empty() {
                            let _ = tx.send(LoginEvent::PowerSource(None));
                        } else {
                            read();
                        }
                    }
                } else if message
                    .header()
                    .path()
                    .is_some_and(|p| p.as_str() == "/org/freedesktop/UPower")
                {
                    read();
                }
            }
            Ok(())
        };
        let _ = run();
        if tx.send(LoginEvent::PowerSource(None)).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookies_are_unguessable_nonzero_and_unique() {
        let mut i = Inhibitions { rng: 0x1234_5678_9abc_def0, held: HashMap::new() };
        let mut seen = std::collections::HashSet::new();
        for n in 0..1000 {
            let cookie = i.next_cookie();
            assert_ne!(cookie, 0);
            assert!(seen.insert(cookie), "cookie repeated");
            // Not a sequence: consecutive cookies must not be guessable increments.
            assert_ne!(cookie, n + 1);
            i.held.insert(cookie, (":1.1".into(), "app".into(), "why".into()));
        }
    }

    #[test]
    fn only_the_holder_can_uninhibit() {
        let mut i = Inhibitions { rng: 42, held: HashMap::new() };
        let cookie = i.next_cookie();
        i.held.insert(cookie, (":1.7".into(), "video".into(), "playing".into()));
        assert!(!i.remove(cookie, ":1.8"), "another sender cannot cancel it");
        assert!(i.held.contains_key(&cookie));
        assert!(!i.remove(cookie.wrapping_add(1), ":1.7"), "a guessed cookie does nothing");
        assert!(i.remove(cookie, ":1.7"));
        assert!(i.held.is_empty());
    }

    #[test]
    fn reconnect_backoff_doubles_to_a_cap() {
        assert_eq!(reconnect_delay(0), Duration::from_secs(2));
        assert_eq!(reconnect_delay(1), Duration::from_secs(4));
        assert_eq!(reconnect_delay(2), Duration::from_secs(8));
        assert_eq!(reconnect_delay(3), Duration::from_secs(16));
        assert_eq!(reconnect_delay(4), Duration::from_secs(30));
        assert_eq!(reconnect_delay(100), Duration::from_secs(30));
    }
}
