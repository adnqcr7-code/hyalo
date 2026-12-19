//! Sandboxed clients (wp-security-context-v1): what a Flatpak app may not see.
//!
//! A sandbox engine (Flatpak's bwrap) asks the compositor for a socket of its own and hands
//! only that one to the app. Every client that connects through it carries the context
//! (`ClientState::security_context`), and the globals that would let an app act as the user
//! or watch the desktop are not advertised to it at all — the app cannot bind what it never
//! sees:
//!
//! - synthetic input: the virtual pointer and keyboard (the Assistant's computer use);
//! - watching: the window list and window capture (the shell's thumbnails);
//! - the shell's own surfaces: layer-shell, the focus grab, the glass material;
//! - this protocol itself — a sandboxed client must not mint a less restricted context.
//!
//! Everything a normal application needs (a window, input, the clipboard, outputs, dmabuf…)
//! stays. The list is `restricted_globals_hidden` in the CI probe
//! (`scripts/ci/hyalo-sandbox-probe.c`), which compares what a client sees from inside a
//! context with what it sees from outside.
//!
//! On top of that, the globals that watch or drive the desktop are gated on the user's
//! consent toggles (Settings → AI, `org.veltrix.ai`), the same ones the IPC socket checks
//! (crates/veltrix-access): capture (screencopy, image-copy-capture and its sources,
//! foreign-toplevel-list) needs `allow-screenshot`, synthetic input and unfocused clipboard
//! access (virtual pointer, virtual keyboard, data-control) need `allow-computer-control`. A client whose
//! executable holds the matching role (the shells, for capture) passes without the toggle,
//! so the shell's thumbnails keep working; external tools (grim, wf-recorder, the portal,
//! wl-paste/cliphist, wtype) need the toggle on. The filter is bind-time: revoking consent
//! hides the global from new binds, and the capture paths re-check per frame/copy
//! (capture.rs, protocols/screencopy.rs) so an already-bound recorder stops too. The
//! virtual keyboard and data-control are Smithay-dispatched with no per-request hook, so a
//! client bound before revocation (or before locking) keeps that object until it
//! disconnects — a known residual, as is the whole model: cooperative consent within one
//! Unix user, not isolation from hostile same-uid code (veltrix-access says so itself).
//!
//! Deliberately NOT consent-gated: layer-shell, material, layers, window-controls,
//! drag-feedback and focus-grab. They are how the shell (bar, dock, panels) and ordinary
//! apps draw; the shell is not the only legitimate layer client (wallpaper, notifications),
//! and gating them on AI consent would break the desktop to restrain the Assistant. Their
//! state is capped instead (protocols/material.rs).

use std::sync::Arc;

use smithay::{
    reexports::wayland_server::Client,
    wayland::security_context::{SecurityContext, SecurityContextHandler, SecurityContextListenerSource},
};
use veltrix_access::{Consent, ConsentWatch, Operation, Peer};

use crate::state::{ClientState, Hyalo};

/// Whether `client` may see the privileged globals: it did not come through a security context.
pub fn unrestricted(client: &Client) -> bool {
    client.get_data::<ClientState>().is_none_or(|d| d.security_context.is_none())
}

/// Whether `client`'s executable holds `op` by role (the shells' Capture), revalidated
/// against the live process exactly as the IPC socket does. No credentials on record
/// (Xwayland's own client, a test client) is no role: consent decides.
fn role_allows(client: &Client, op: Operation) -> bool {
    let Some((pid, uid)) = client.get_data::<ClientState>().and_then(|d| *d.credentials.lock().unwrap()) else {
        return false;
    };
    Peer::from_credentials(pid, uid).is_ok_and(|peer| peer.authorize(op, Consent::default()).is_ok())
}

/// Capture globals: unrestricted, and (`allow-screenshot` or a Capture role).
pub fn capture_allowed(client: &Client, consent: &ConsentWatch) -> bool {
    unrestricted(client) && (consent.get().capture || role_allows(client, Operation::Capture))
}

/// Synthetic-input / data-control globals: unrestricted, and `allow-computer-control`.
/// No role holds these by itself: the shell does not type or read the clipboard unfocused.
pub fn control_allowed(client: &Client, consent: &ConsentWatch) -> bool {
    unrestricted(client) && consent.get().control
}

impl SecurityContextHandler for Hyalo {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        tracing::info!(
            engine = ?context.sandbox_engine, app = ?context.app_id, instance = ?context.instance_id,
            "a sandboxed client socket"
        );
        // The source ends by itself when the engine closes the context's close_fd.
        let res = self.loop_handle.insert_source(source, move |stream, _, state| {
            let data = ClientState { security_context: Some(context.clone()), ..Default::default() };
            match state.display_handle.insert_client(stream, Arc::new(data)) {
                Ok(client) => ClientState::identify(&client, &state.display_handle),
                Err(err) => tracing::warn!(?err, "could not accept a sandboxed client"),
            }
        });
        if let Err(err) = res {
            tracing::warn!(?err, "could not listen on a sandboxed client socket");
        }
    }
}
