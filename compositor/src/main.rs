//! Hyalo — the Veltrix desktop's Wayland compositor, on Smithay (#680).
//!
//!     veltrix-hyalo                 a session: DRM/KMS on the current seat (from a VT / greetd)
//!     veltrix-hyalo --winit         a window inside the current compositor (development)
//!     veltrix-hyalo --session       the session entry's way: also runs the config's autostart
//!     veltrix-hyalo -c CMD          also run CMD once the socket is up
//!     veltrix-hyalo msg …           talk to the running compositor (see `msg --help`)

mod a11y;
mod activation;
mod backend;
mod binds;
mod capture;
mod config;
mod control;
mod crash;
mod cursor;
mod focus;
mod handlers;
mod input;
mod idle;
mod ipc;
mod lock;
mod logind;
mod night_light;
mod outputs;
mod mirror;
mod display;
mod protocols;
mod render;
mod sandbox;
mod screenshot;
mod shell;
mod shortcuts;
mod state;
mod wm;
mod xwayland;

use smithay::reexports::{calloop::EventLoop, wayland_server::Display};

pub use state::Hyalo;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--mirror-probe") {
        if !control::enabled() || std::env::var_os("MIRROR_EVIDENCE").is_none() {
            eprintln!("--mirror-probe requires scripts/dev/check-mirror-headless.sh");
            std::process::exit(2);
        }
        init_logging();
        mirror::probe::run();
        return;
    }
    if args.first().map(String::as_str) == Some("msg") {
        std::process::exit(ipc::client::main(&args[1..]));
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", USAGE.trim());
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("veltrix-hyalo {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let winit = match args.iter().find(|a| *a == "--winit" || *a == "--tty").map(String::as_str) {
        Some("--winit") => true,
        Some(_) => false,
        // Inside another compositor or X: a window. On a bare VT: the session.
        None => std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some(),
    };
    let command = args
        .iter()
        .position(|a| a == "-c" || a == "--command")
        .and_then(|i| args.get(i + 1).cloned());
    let session = args.iter().any(|a| a == "--session");

    // Safety: genuinely single-threaded here — logging, backends and every thread
    // this process spawns come after this, and the host environment has just been
    // read for the winit decision above. (WAYLAND_DISPLAY cannot join it: the socket
    // name does not exist until Hyalo::new binds it — see publish_session_env.)
    unsafe { std::env::set_var("XDG_SESSION_TYPE", "wayland") };

    init_logging();
    crash::install_panic_hook();

    if let Err(err) = run(winit, session, command) {
        tracing::error!("{err}");
        crash::write_report(&format!("startup failed: {err}"));
        std::process::exit(1);
    }
}

const USAGE: &str = r#"
veltrix-hyalo — the Veltrix desktop's compositor

  veltrix-hyalo [--tty | --winit] [--session] [-c COMMAND]
  veltrix-hyalo msg <request> [args]     (veltrix-hyalo msg --help)

  --tty      run on the hardware: DRM/KMS, libinput, libseat (what the session does)
  --winit    run in a window of the current compositor (development)
  --session  a real session: run the config's autostart (uwsm finalize, the shell…)
  -c CMD     run CMD once Hyalo is up

Configuration: /usr/share/veltrix/hyalo/hyalo.toml, then ~/.config/veltrix/hyalo.toml on top.
"#;

fn run(winit: bool, session: bool, command: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut event_loop: EventLoop<Hyalo> = EventLoop::try_new()?;
    let display: Display<Hyalo> = Display::new()?;
    let loop_handle = event_loop.handle();

    let config = match config::load() {
        Ok(c) => c,
        Err(err) => {
            // A broken file must not cost the session: run on the defaults, say so loudly.
            tracing::error!("configuration not loaded, using the defaults: {err}");
            config::Config::default()
        }
    };

    if winit {
        let (backend, source) = backend::winit::WinitBackend::new()?;
        let mut state = Hyalo::new(
            display,
            loop_handle.clone(),
            event_loop.get_signal(),
            backend::Backend::Winit(backend),
            config,
        );
        publish_session_env(&state);
        backend::winit::init(&mut state, &loop_handle, source)?;
        control::init(&mut event_loop);
        state.idle.nested = true;
        start(&mut state, session, command);
        event_loop.run(None, &mut state, |state| state.after_dispatch())?;
    } else {
        let backend = backend::tty::TtyBackend::new()?;
        let mut state = Hyalo::new(
            display,
            loop_handle.clone(),
            event_loop.get_signal(),
            backend::Backend::Tty(backend),
            config,
        );
        publish_session_env(&state);
        backend::tty::init(&mut state)?;
        control::init(&mut event_loop);
        start(&mut state, session, command);
        event_loop.run(None, &mut state, |state| state.after_dispatch())?;
    }
    tracing::info!("Hyalo stopped");
    Ok(())
}

/// The environment children inherit: our socket, and no DISPLAY until Xwayland
/// claims one (xwayland.rs sets it). Called the moment Hyalo::new has bound the
/// socket — before backend init, IPC, the config watcher, Xwayland and autostart
/// spawn anything of ours.
///
/// Safety, honestly: this is the earliest point the socket name exists, but it is
/// NOT provably single-threaded — backend construction (winit/EGL, or libseat/
/// libinput/DRM) has already run and C libraries may hold threads that could read
/// the environment concurrently, which edition 2024 makes unsound in principle
/// (bug report S11). Nothing we spawn reads it yet. Removing the residual risk
/// means not mutating the process environment at all: bind the socket before the
/// backend is constructed (state.rs) or pass these variables per child in spawn().
fn publish_session_env(state: &Hyalo) {
    unsafe {
        std::env::set_var("WAYLAND_DISPLAY", &state.socket_name);
        std::env::remove_var("DISPLAY");
    }
}

/// Once the backend is up: IPC, the config watcher, and the commands that start
/// the desktop. (The session environment was published earlier, in run().)
fn start(state: &mut Hyalo, session: bool, command: Option<String>) {
    // Before the autostart: `uwsm finalize` exports DISPLAY to the session's services.
    xwayland::start(state);
    tracing::info!(socket = ?state.socket_name, "listening");
    ipc::server::start(state);
    config::watch(state);
    // A real session listens to logind and serves org.freedesktop.ScreenSaver, and may suspend
    // when idle; a development Hyalo does none of that (logind.rs, idle.rs).
    state.a11y = a11y::start(session);
    // Not from a window, even with --session: the machine's sleep is the live session's to
    // answer, and a nested Hyalo locking for it starts a second lock client.
    if session && !state.idle.nested {
        state.idle.session = true;
        logind::start(state);
    }
    state.idle_rearm();
    display::start(state);
    // Only a session runs the autostart: `uwsm finalize` from a development window would
    // export this compositor's socket into the live session's services.
    if session {
        for cmd in state.config.autostart.clone() {
            spawn(&cmd);
        }
    } else if !state.config.autostart.is_empty() {
        tracing::info!("not a session (--session): autostart skipped");
    }
    if let Some(cmd) = command {
        spawn(&cmd);
    }
}

pub fn spawn(cmd: &str) {
    tracing::info!(%cmd, "spawn");
    match std::process::Command::new("sh").arg("-c").arg(cmd).spawn() {
        // Waited for, off the event loop: a child nobody waits for stays a zombie once it
        // exits. veltrix-lock refuses to start while a process of its name exists (`pgrep -x`),
        // and the first lock's zombie refused every lock after it (owner-caught 2026-10-02).
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => tracing::warn!(%cmd, ?err, "could not spawn"),
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,smithay=warn"));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
}

impl Hyalo {
    /// After each round of the event loop: tidy up and send what clients are owed.
    fn after_dispatch(&mut self) {
        self.restore_keyboard_focus();
        self.broadcast_wm_changes();
        self.space.refresh();
        self.popups.cleanup();
        let _ = self.display_handle.flush_clients();
    }
}
