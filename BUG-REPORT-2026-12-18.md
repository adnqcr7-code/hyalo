# Hyalo compositor — bug audit report (2026-12-18)

Audit only. Nothing was fixed, edited, pushed, or installed. This file is new/untracked.
Six parallel read-only audits: window management, input/binds, render,
backend/outputs/session, IPC/config/protocols/security, static/tooling.
Findings below are deduplicated (several were found independently by two auditors)
and ranked: crash/security/data-loss > wrong behaviour > cosmetic/perf.
**Proven** = code path traced end to end. **Suspected** = needs a runtime/Dell test to confirm.

---

## PROVEN bugs

### Critical / high

**1. Kill-window can SIGKILL every process you own** — `compositor/src/wm/mod.rs:488`, `wm/actions.rs:343`
The pid for kill falls back to `x.pid()`, which is the client-set `_NET_WM_PID`
property (any X11 app can set it to anything), cast unchecked to `i32`, then
`libc::kill(pid, SIGKILL)`. An X11 app setting `_NET_WM_PID=0xFFFFFFFF` gives
pid −1 → `kill(-1)` = SIGKILL to **all** your processes. `0` kills the process
group; your own pid kills the compositor. Needs an authorized kill-window action
on that window and the authenticated pid lookup failing — but the comment at
actions.rs:339 claims the opposite guarantee. Fix direction: drop the fallback
or validate `pid > 1 && pid != own` (veltrix-access already does exactly this check).

**2. First click/scroll after locking goes to the app behind the lock screen**
`compositor/src/lock.rs:340-347`, `input.rs:98-178,462-516,538-546`
Locking clears keyboard focus and grabs but never clears/re-targets **pointer
focus**, which only changes on motion. Trigger: pointer rests over a browser,
session idle-locks, you click/scroll/pinch without moving the mouse first →
the event is delivered to the hidden browser page (could press send/delete/confirm).
Any motion first fixes it, which is why it's easy to miss. Same root cause as #12.

**3. Privileged Wayland globals bypass the whole consent model**
`compositor/src/state.rs:155,191-223`, `protocols/screencopy.rs:76-78`, `protocols/virtual_pointer.rs:61-63`
Screencopy, ext-image-copy-capture (screen + any window), virtual pointer,
virtual keyboard, data-control (clipboard read/write without focus), layer-shell,
focus-grab, foreign-toplevel-list are gated only by "not a Flatpak
security-context client". No identity check; the Settings consent toggles
(`allow-computer-control`/`allow-screenshot`) are never consulted on the Wayland
side. Any ordinary unsandboxed same-user process — including an AI agent the
consent toggles exist to restrain — can silently record the screen, read the
clipboard, and inject input. Caveat: veltrix-access documents itself as
"cooperative consent, not isolation from hostile same-user code", but against
the stated computer-control threat model this is a complete bypass and makes
the IPC-side consent largely decorative.

**4. IPC connection handling can freeze/OOM the compositor** — `compositor/src/ipc/server.rs:102-117,145,175-186`
(a) Read loop drains until WouldBlock into an **unbounded** buffer — a client
streaming bytes with no newline grows memory without limit and monopolises the
event loop while data arrives (auth only happens after a full line parses).
(b) Replies flip the socket **blocking** and `write_all` on the compositor
thread — a client that pipelines requests (or one big `windows`/`config` reply)
and stops reading freezes input/render indefinitely. (c) No cap on connections
or event-stream subscribers; per-line `buffer.drain` is quadratic on a burst.
Any local process that can reach the socket can hang the session.

**5. Unbounded pending capture frames, all executed in one repaint**
`compositor/src/capture.rs:185-192,259-267`, `protocols/screencopy.rs:138,288-300`
Every `frame`/`copy_with_damage` request is queued with no cap or per-session
dedup. One client queues 100k frame requests → next repaint synchronously
redraws + readbacks the screen 100k times inside `post_repaint`. Minutes-long
freeze. Fresh sessions also bypass the wait-for-damage path (first frame always immediate).

**6. `settings` IPC patch has no allowlist: persistence + code exec at next login**
`compositor/src/config.rs:1029-1070`, `ipc/server.rs:207`, `main.rs:176-178`
`apply_settings` merge-patches **any** config keys; validation only checks
known-field types + a few ranges. A caller with Configure permission (Settings/
Session/LegacyShell role, or any external process when `allow-computer-control`
+ `allow-config-write` are on) can patch `{"autostart":["…"]}` (run via `sh -c`
at next session start), rebind keys to `spawn …`, or set unvalidated numerics
(e.g. blur `passes` is a bare `u32` — protocol path clamps to 8, config doesn't).
"Config write" consent silently includes persistent code execution.

**7. Standalone repo doesn't build at all** — root `Cargo.toml`, `compositor/src/protocols/mod.rs:27,30,38…`, `protocols/window_controls.rs:392`, `scripts/install-preview.sh:17,59,62,65-72`
Three monorepo-layout leftovers, contradicting README's `cargo build --release`:
(a) both crates declare empty `[workspace]` but root has no `exclude` →
`cargo check` fails immediately with "multiple workspace roots";
(b) scanner macros read `../../protocols/*.xml` = **parent of repo root**
(16 compile errors standalone), while the `include_bytes!` guards correctly
point at the repo's own `protocols/`;
(c) a test `include_str!`s `../../../../toolkit/tokens/capsule.json`, which
doesn't exist standalone, so `cargo test` can't compile. `install-preview.sh`
likewise assumes `repo/hyalo`, `repo/toolkit`, `repo/bin` — all wrong standalone.
The code itself is clean (see "What was run"); the extraction is what's broken.

**8. Repeat timer + swallowed-key state never reset on VT switch / device removal / lock**
`compositor/src/input.rs:182,235-252,293-309`, `backend/tty.rs:467-475`, `lock.rs:340-347`
Hold a `repeat = true` key (shipped config has several: volume → `spawn wpctl`,
Super+Shift+Right → resize), switch VT with the other hand, release on the TTY →
the release never arrives, so the timer keeps firing every ~40 ms indefinitely
on another VT: endless `wpctl` spawns or a window resizing forever. Same if the
keyboard is unplugged mid-hold (`DeviceRemoved` is explicitly ignored), and a
resize-repeat keeps running behind the lock screen if idle-lock engages while
held. Stale `swallowed` entries also bite later: Super+Q, VT-switch before
releasing Q, come back, type plain `q` → app sees a stuck/repeating `q`.
(One hardware assumption: libinput/Smithay doesn't synthesize releases on
suspend/removal — verify on the Dell; everything else is traced.)

**9. Background window going fullscreen hides the focused window; keyboard stays on the invisible one**
`compositor/src/shell/mod.rs:140`, `wm/mod.rs:1050-1053,1239,1493-1501`
Any mapped window can request fullscreen with no focus check; `set_fullscreen`
neither focuses it nor demotes others; `sync_space` then shows *only* the
fullscreen window. You're typing in A, background B goes fullscreen → A vanishes
but keeps keyboard focus. Keystrokes — including passwords — go to a window you
can't see. (`focus_window` carefully demotes fullscreen windows to prevent
exactly this; `set_fullscreen` is the unguarded back door.)

**10. Pending-lock "hold" can show the session after lock is supposedly engaged**
`compositor/src/lock.rs:173-186,435-436`, `logind.rs:274-278`
During the 1s hold, an output without a lock-surface buffer still draws the full
session. Beyond the intended anti-flash window: (a) logind releases the sleep
delay inhibitor if `is_locked()` (which includes Pending) even while outputs
still show the session — and since `Instant` pauses during suspend, the hold may
still be live on wake, showing the desktop; (b) a monitor plugged in during that
second draws the session and lock can confirm while it's showing the desktop;
(c) lock client crash during hold → session visible again until hold expiry.
Visual leak only (input is already lock-only), but it breaks "locked means
hidden" exactly at sleep/wake.

**11. Monitor unplug/replug restores the wrong workspace; focus can stay on a hidden window**
`compositor/src/wm/mod.rs:1509-1561`
Unplugging output A forgets which workspace it was showing (`active.retain`,
line 1517). On replug, the first home-A workspace by ascending id claims the
output. On ws3 (ws1 also homed on A), unplug/replug → ws1 shown, not ws3 — and
nothing refocuses, so your focused window on ws3 keeps keyboard focus while hidden.

### Medium

**12. Pointer focus not refreshed when layout changes under a stationary pointer**
`compositor/src/input.rs:354,371,417,583-621`
Pointer focus is only recomputed on motion. Switch workspace by keyboard, click
without moving the mouse → keyboard focus correctly goes to the window under the
pointer, but the click itself is delivered to the window that was there on the
previous workspace (or a since-closed window). Also after keyboard-driven
close/move/resize, and after unlock (first click lost to the dead lock surface).

**13. IPC read/reload/event-stream free to any peer; `/tmp` fallback exposes them cross-user**
`compositor/src/ipc/server.rs:74-76,125,232-239`, `ipc/mod.rs:409-411`
`authorize` returns Ok for Read/OpenSurface/Reload **before** checking peer
credentials; EventStream skips authorization entirely. Any process that can
connect gets window titles/app-ids/pids, full merged config (incl. autostart
commands and binds), cursor position, live event stream, forced reloads.
Normally `$XDG_RUNTIME_DIR` (0700) limits this to same-user — but if unset, the
socket falls back to predictable `/tmp/veltrix-hyalo.<display>.sock` with default
umask and no chmod, so **other local users** get all of it. `start` also
unconditionally `remove_file`s the path before bind: pre-planting that path in
`/tmp` lets another user squat/spoof the socket the shell talks to.

**14. Minimizing a fullscreen/maximized tiled window permanently ejects it from the layout**
`compositor/src/wm/minimize.rs:216,242`, `wm/mod.rs:975-985`
Tiled window → fullscreen/maximize → minimize → restore → exit fullscreen.
Now `floating == false` but it's in no layout: stale `float_rect` or 0×0
configure, wrong size/place, neighbours don't reflow, until you manually toggle floating.

**15. Pointer grab never cancelled by minimize / workspace switch / window destruction**
`compositor/src/wm/mod.rs:865-891`, `wm/minimize.rs:204-232`, `wm/grabs.rs:178,203-212`, `state.rs:613-618`
Super+drag a window, minimize it or switch workspace by keyboard while holding →
the hidden window is mapped back and follows your pointer over the new
workspace; on release it gets focused/unminimized, undoing what you did. If the
window is destroyed mid-drag, `wm.grab` stays `Some` until button release,
refusing all new grabs and leaving the resize cursor stuck.

**16. IPC screenshot = arbitrary file truncation for capture-consented callers**
`compositor/src/ipc/server.rs:276-281`, `screenshot.rs:175-192`
The `path` is used verbatim: `File::create`/`fs::write` follow symlinks and
truncate any file you can write, filled with PNG/PPM bytes. For the trusted
shell that's a feature; for an external caller granted only `allow-screenshot`
it's arbitrary-file overwrite (shell rc, `~/.config/…`) — well beyond "take a screenshot".

**17. Screencopy region size client-declared, never clamped to output**
`compositor/src/protocols/screencopy.rs:94,145-175,240-263`
Declare a 32768×32768 region with a matching sparse shm buffer, `copy` →
compositor writes ~4 GiB pixel-by-pixel on the event-loop thread (disk fill via
the sparse file + long freeze). Repeatable; `copy` has no once-only state check.
(Stride math itself is Smithay-validated — see clean list; this is the region size.)

**18. Material/window-controls state unbounded and quadratic** (found by two auditors)
`compositor/src/protocols/material.rs:348-368,952,1084,1100,1130,1153`, `protocols/window_controls.rs:336-342`, `render/glass.rs:514-531`, `render/glass_gl.rs:507-526`
Unlike layers (capped 64), `add_shape`/`add_ink_box`/`add_veil_region`/etc. push
without limit; `veil_units()` is O(shapes × veil_regions) per frame, glass
`groups()` is pairwise union-find rebuilt per output per frame, each shape draw
does ~20 `GetUniformLocation` calls. 50k shapes × 50k veil regions = 2.5B
iterations/frame; even 2,000 shapes damaging per frame saturates the compositor
thread. One NaN-sized shape also poisons its group's bounds → whole group's
glass silently vanishes. `get_window_controls` likewise unbounded, scanned on every commit.

**19. Swallowed press, leaked release (three places, one family)** — `compositor/src/input.rs:558-561,576-598,623-680`, `state.rs:596-602`, `wm/grabs.rs:177-180`
Press on window controls / Super+button with no window (or grab refused) /
title-bar non-left or double-click press: press is swallowed, no grab starts,
release is forwarded to whatever app is under the pointer — a release with no
press. Most clients tolerate it; games/VMs/DnD targets may not. Dragging off a
control and back on also loses the click.

**20. Virtual pointer button can stick forever** — `compositor/src/protocols/virtual_pointer.rs:103`
No `destroyed` handler, no held-button tracking. Client disconnects/killed while
holding a button → nothing synthesizes the release; pressed state + implicit
grab stuck until a physical click of the same button. A release sent while
locked is dropped by the blanket locked check: press → lock → release leaves
the button logically down after unlock.

**21. Unplugging a monitor during pending lock wedges lock confirmation forever**
`compositor/src/lock.rs:262-288,430-436`, `backend/tty.rs:910-946`
`waiting` is snapshotted at lock request; connector disconnect never notifies
lock state. Unplug one of two monitors before its first locked frame → client
never receives `locked`, lock broadcast never fires, stuck in Pending until the
client dies/unlocks. Not a bypass (session stays hidden), but stuck.

**22. A11y key grabs run before VT-switch/quit builtins and before lock handling**
`compositor/src/input.rs:201-233`, `a11y.rs:31,132-150,172-185`
If the Orca-name owner has `grab_all`, keys are consumed before Ctrl+Alt+F-keys
and Ctrl+Alt+Backspace — despite the code's own rule that you must always be
able to leave. While locked, `grab_all` swallows password typing and VT escape:
effective lockout until the reader dies. Any unsandboxed process can claim
`org.gnome.Orca.KeyboardMonitor` if Orca isn't running (name ownership is the
only credential), and lock-screen password unichars are sent to the monitor
with no lock check.

**23. XWayland death is permanent** — `compositor/src/xwayland.rs:118,284-286,513-522`
On disconnect/startup error: log only, no restart, `DISPLAY` and state keep
pointing at the dead server → every later X11 app launch fails until compositor
restart. (Possible panic on late XWM events after disconnect — suspected, below.)

**24. DRM frame errors freeze an output with no recovery** — `compositor/src/backend/tty.rs:1077-1103,1305-1313,1345-1350`
Render/queue failure sets `redraw = Idle` and logs; nothing re-queues. A
transient DRM error leaves that output frozen/stale until unrelated damage
queues a redraw. `set_mode()` also doesn't reset redraw state (stuck-flip half
is suspected, needs hardware).

**25. Failed connector setup leaks a wl_output global and blocks retry** — `compositor/src/backend/tty.rs:766,783-828`
Output global created, then three `return` paths never remove it or record the
connector disabled. Clients see a phantom `wl_output`; no retry until a
mode-list change, which leaks a **second** global with the same name.

**26. Idle inhibitor state goes stale** — `compositor/src/idle.rs:258-301,333-345`, `logind.rs:217-220`
Idle-notify clients aren't told when an inhibiting surface is shown/hidden
(workspace switch, minimize), dies, or lock engages: idle fires while a video is
visibly playing; a crashed inhibitor delays screen-off/lock by up to ~2× timeout.
ScreenSaver `UnInhibit` has no sender check and cookies are sequential — any
app can cancel another app's inhibition.

**27. Late window rules act on minimized windows; pinned+minimized+tile-all corrupts layouts**
`compositor/src/wm/rules.rs:256-277`; `wm/mod.rs:1279-1286,1438-1450`, `wm/actions.rs:420-424`
(a) Minimized window changes title/app-id and newly matches a rule → inserted
into a layout while minimized, silently eating tile space and shrinking visible
neighbours until restored. (b) Pin floating window → minimize → tile-all →
restore = pinned *tiled* window; next workspace switch rewrites only
`m.workspace` with no layout remove/insert → ghost tile in old workspace,
floating box in new one. Two layouts wrong until toggled.

**28. Dropping a dragged window on the scratchpad lands it underneath** — `compositor/src/wm/grabs.rs:361,420`
Drop target ignores `special_shown`: drag onto empty scratchpad space → window
moves to the regular workspace underneath and gets focused *under* the still-shown
scratchpad. (`window_created` handles this correctly; drop doesn't.)

**29. Window opened while no output exists stays invisible** — `compositor/src/wm/mod.rs:673-680,792`, `shell/mod.rs:308`
All monitors off, app opens a static window, monitors return → window exists in
the model but is never shown/focused until the app happens to commit again.
`outputs_changed` never retries mapping.

**30. Config reload can half-apply and then not retry** — `compositor/src/config.rs:913-929,990,1003-1012`
Mtime stamps recorded *before* loading, so a failed load won't be retried until
mtime changes again (fix-and-save in the same tick = old config silently stays).
`display_overrides()?` runs *after* config/binds/rules already applied: if that
re-read fails, reload errors with a half-applied config and no broadcast/arrange.
Watcher is mtime-only (no size/hash).

### Low / cosmetic / perf (proven)

31. **Backdrop blur radius mixes physical into a logical test** — `render/window.rs:538-546,589-590,654,771`. Scale > 1 + translucent undeclared-background window → missing backdrop blur, sharp see-through corners on HiDPI.
32. **Single per-surface memos flip-flop for windows straddling two outputs** — `render/decor.rs:103`, `controls.rs:180,391-402`, `title_bar.rs:179-198,309`, `window.rs:534`, `scrim.rs:230`. Key includes output-relative coords, alternates A/B/A/B → decor/title/backdrop/scrim fully re-damaged both outputs every frame; title re-rasterised with Pango every frame at differing scales. No wrong pixels, just damage tracking defeated.
33. **Mirror follower repaints whole rect every queued frame** — `mirror.rs:173-185`, `render/snapshot.rs:115-118`. Commit incremented unconditionally after the damage check, making the check dead code. Wasted GPU, not idle burn.
34. **Opening-window snapshot allocates a full-window texture every frame** — `render/mod.rs:470`, `snapshot.rs:71`. 4K window ≈ 33 MB texture/frame for the animation. Reuse a retained texture like `mirror::Canvas`.
35. **Night-light gamma not reapplied after mode change** — `backend/tty.rs:1077-1103` vs `396,494,859`. Changing resolution/refresh silently drops night light until next toggle/VT/DPMS.
36. **Display preview lease can never activate if an enabled output is DPMS-off** — `display/mod.rs:625-637`. Always burns the 5s deadline and rolls back. Also: activation token / X11 unminimize while locked rearranges workspaces behind the lock screen (`activation.rs:131-135`, `xwayland.rs:448-452`) — keyboard correctly refused, you unlock into a rearranged desktop.
37. **`workspace N` for a workspace shown on another output** switches `focused_output` but not keyboard focus — `wm/mod.rs:1267-1270`. New windows open on monitor 2 while you type on monitor 1.
38. **Bind footguns, all silent** — `input.rs:233,245-268,469-479`, `binds.rs:129-169`. Wheel binds fire mid-drag/DnD; `locked = true` wheel/button binds can never run while locked (contradicts documented meaning); `repeat`/`dont_inhibit` on wrong trigger types accepted and ignored; release-bind press leaks to client (app sees Super_L press, no release); plain `"Super_L"` bind can never fire; shifted-symbol binds (`Super+Plus`) never match, no parse warning; duplicate binds resolve by alphabetical order silently.
39. **Glass texture stats keyed by GL name only** — `render/stats.rs:117,135-141`. Multi-GPU name collisions + deferred trash deletion → `msg stats` `glass_texture_bytes` wrong. Cosmetic.
40. **Scripts**: `measure-session.sh:51` Ctrl-C trap restores but doesn't exit — execution resumes measuring, EXIT trap toggles Control Center a second time; `secs` unvalidated. `headless-shot.sh:17-35` can report success with no screenshot (grim failure masked, `|| true`), unquoted interpolation into heredoc, `mktemp -u` predictable fifo race (dev harness, self-inflicted). `install-preview.sh:28,65-72` partial-install with no rollback; `owned()` uses `pacman -Qqo`, so on non-Arch uninstall deletes glass tokens even if a package owns them.

---

## SUSPECTED — needs runtime / Dell test

S1. **Virtual keyboard bound before lock may type into the lock screen** (all three relevant auditors flagged this) — `state.rs:194-198`, `lock.rs:116-119,156-159`. The locked flag only hides the global from *new* binds; no per-request `is_locked` check (virtual pointer has one). If Smithay's filter is bind-time only, a persistent client can inject password guesses while locked. Same pattern for data-control clipboard. **Test: bind wtype-style client, lock, send keys, see if lock client receives them.** Highest-priority suspected item.

S2. **Primary GPU removal crashes/wedges the session** — `backend/tty.rs:613,1028-1047,1262`. `device_removed()` never updates `primary_gpu` or elects a replacement: another GPU's next frame hits `.expect("a renderer for this output")` (panic), or displays never come back after re-add. Panic path proven; trigger (eGPU/dock GPU unplug, GPU reset) unlikely on the Dell's integrated graphics.

S3. **Built-in shader compile failure panics the compositor** — `render/glass_gl.rs:772`, `title_bar.rs:601-602`. A GPU/driver rejecting a glass shader (96 vec4 uniform arrays on low-end GLES, driver bug) → `panic!` on first glass draw → session dies instead of degrading. Rounded-corner shader already degrades correctly (`window.rs:190-205`); glass is the outlier. Whether any target GPU rejects these is untested.

S4. **Layer-shell margins/exclusive-zone overflow** — `shell/layer.rs:290-309,354-385`. Raw client i32 margins / u32 exclusive zone cast `as i32`: margin `i32::MAX` overflows (debug panic, release wrap-to-garbage; release profile has no `overflow-checks`). Unverified whether Smithay validates first; layer-shell is at least unsandboxed-only. Same shape, trusted-IPC only: `resize 2147483647 0` (`wm/actions.rs:514`).

S5. **XWayland late events after disconnect may panic** — `xwayland.rs:513-522`. `xwm_state()` is `.expect(...)` while `disconnected()` sets `wm = None`. Kill Xwayland at runtime to confirm event ordering. (Permanent-death half is proven, #23.)

S6. **Pointer constraints bypassed by absolute/virtual motion; no deactivation/warp** — `input.rs:313-375`, `handlers.rs:331-338`. Locked/confined only enforced on relative motion; `cursor_position_hint` is an empty stub; confined motion sticks at edges instead of sliding. Needs a game/3D-viewport test; depends on Smithay auto-deactivation semantics.

S7. **Focus grab whose surface dies doesn't restore keyboard focus** — `protocols/focus_grab.rs:114-153`. Panel dies mid-grab (shell crash) → keyboard dead until you click. Grab committed while locked leaves a stale grab surviving unlock.

S8. **Drawn region + ink coverage drops the ink** — `render/mod.rs:224,239`, `drawn.rs:165-175`. Surface declaring both gets raw painted colour instead of measured ink (potentially unreadable text over glass). No in-repo client combines them yet.

S9. **Rounded element may over-claim opaque regions by ~1px at fractional scale** — `render/window.rs:361-408`. Clip rounded outward vs shader cutting at exact fractional geometry → possible 1px stale/transparent edge strip at 1.25× etc. Needs fractional-scale visual test.

S10. **Ink-coverage commit can collide with pre-ink commit** — `render/window.rs:272-297,375-377`. Counter switch can make the tracker see "unchanged" → stale ink colour until other damage lands.

S11. **`unsafe env::set_var` "still single-threaded" claims** — `main.rs:152`, `ipc/server.rs:85`, `xwayland.rs:98`. Xwayland spawn/threads and backend init precede some set_vars; edition-2024 unsoundness needs a concurrent getenv reader (plausible via C libs, not demonstrated).

S12. **Dispatch/configure unwrap on disconnect race** — `state.rs:345`, `shell/mod.rs:318`. If either errors on a client-disconnect race, panic = session death (no `catch_unwind` around dispatch). Smithay semantics not verified enough to call proven.

S13. **D-Bus threads never reconnect** — `logind.rs:109-156,223-245`. If the bus connection dies, lock-before-sleep silently stops working while the delay fd stays held. Also: lock surfaces never reconfigured on output resize (`lock.rs:484` only size set) — mode change while locked can leave lock surface at old size.

*Killed as false positives during the audit (checked, not bugs):* screencopy/capture shm stride math (Smithay validates stride ≥ width·bpp etc. — an early suspected panic there was disproven), seat unwraps (keyboard/pointer added once, never removed), layers protocol validation, dwindle layout guards, popup constrain math, cursor cache, veltrix-access identity checks (SO_PEERCRED + pidfd + pinned /proc + exe revalidation — solid, no bypass found), IPC operation classification, capture/screencopy vs lock (both refuse while locked).

---

## Improvement ideas (not bugs)

- Cap material shapes/ink/veil regions like layers (64) and cache uniform locations — fixes #18 and most glass perf risk in one move.
- Per-output memo slots (or key without output-relative coords) for decor/title/backdrop — fixes #32.
- Reuse a retained texture for opening animation snapshots (#34).
- `overflow-checks = true` in release profile, or saturating arithmetic on client-influenced geometry — turns silent wrap (S4) into a visible, debuggable failure. Trade-off: panic vs garbage; saturating is better where feasible.
- Workspace lints / `forbid(unsafe_code)` outside GL modules: 75 unsafe occurrences, only 15 SAFETY comments; 236 prod unwraps (mostly internal invariants, but each is a session-killer if the invariant breaks). No CI files in the standalone repo despite README claiming CI clippy.
- XWayland auto-restart with backoff (#23); D-Bus reconnect (S13).
- Parse-time warnings for dead binds (#38) instead of silent no-ops.
- Dedupe/cap capture queue per session (#5) — e.g. one pending frame per session, replace instead of push.

## What was actually run

- **As-is in `~/workspace/hyalo-repo`: `cargo check` / `cargo metadata` FAIL immediately** (bug #7a). Toolchain present: cargo/rustc 1.99.1 at `~/.cargo/bin` (not on PATH); clippy only in the `1.99.1` toolchain, run via `rustup run 1.99.1`. No `-dev` pkg-config files for libseat/libinput/gbm/libdrm/libdisplay-info; nothing was apt-installed.
- In a **scratch copy** (repo untouched) with workspace `exclude` added, monorepo layout recreated, stub `.pc` files: `cargo check --all-targets --locked` **PASS, 0 warnings**; `cargo clippy --all-targets --locked` **PASS, 0 warnings**; `cargo test --locked` **150 passed, 0 failed** (capsule.json test only against a synthesized file). `veltrix-corner` 20/20 tests pass, clippy clean; `veltrix-access` check+clippy clean (resolved fresh deps — gio 0.22.11 needs Rust 1.92 despite `rust-version = "1.90"`, no lockfile of its own).
- `sh -n` clean on all 6 `scripts/*.sh` + 2 `session/*`; no shellcheck available.
- Grep census (78 .rs files, 33,999 lines): prod `.unwrap()` 236, `.expect(` 16, `panic!` 1 (the shader one, S3), `unreachable!` 7, `todo!`/`unimplemented!` 0, `.lock()` 88, `unsafe` 75 (55 GL FFI, grouped sound-looking; shm slices checked sound; veltrix-access unsafe sound).
- **Could not run here:** the compositor itself (no GPU/seat/session in this sandbox), so all runtime behaviour — lock, hotplug, VT switch, suspend, fractional scaling, shader compile on real drivers — is code-traced only. That's what the Suspected list is for; the Dell is the test.

## Suggested fix order (first 5)

1. **#1 kill-window pid** — one-line-class fix, worst blast radius (SIGKILL everything).
2. **#2 + #12 pointer focus on lock/layout change** — same root cause; recompute/synthesize motion at lock, unlock, workspace switch. Stops clicks leaking behind the lock screen and to wrong windows.
3. **#8 reset KeyTracking + cancel repeat timer** on PauseSession/DeviceRemoved/lock — stops runaway spawns/resizes on other VTs and behind the lock screen.
4. **#4 + #5 IPC/capture bounds** — cap read buffer, non-blocking replies, one pending frame per session. Kills the easiest local freeze/OOM paths.
5. **#7 standalone build** — `exclude` in root Cargo.toml + fix protocol XML paths + capsule.json test path, so the repo builds/tests standalone and CI can exist. Then #3/#6/#13 (consent surface) as the next block — that's a design decision, not just a patch.
