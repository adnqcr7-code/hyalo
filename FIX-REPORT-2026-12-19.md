# Hyalo compositor — fix report (2026-12-19)

Fixes for `BUG-REPORT-2026-12-18.md` (40 proven + 13 suspected), at Adnan's
"Fix all the bugs." Local edits only in this repo — **nothing pushed,
published, deployed, or installed.** The original report is unchanged.

## Verification (exact)

Sandbox has no `-dev` pkg-config files for libseat/libinput/gbm/libdrm/
libdisplay-info, so builds used stub `.pc` files in `/tmp/hyalo-pc` pointing
at the runtime libraries, `CARGO_TARGET_DIR=~/workspace/.hyalo-target`
(`/tmp` is 512M), cargo from `~/.cargo/bin`:

- `cargo check --all-targets --locked` — **pass, 0 warnings** (before the fix
  round this failed immediately, bug #7).
- `cargo test --locked` — **179 passed, 0 failed** (baseline before fixes:
  150 passed; +29 new regression tests).
- `rustup run 1.99.1 cargo clippy --all-targets --locked -- -D warnings` —
  **clean** (clippy exists only in the 1.99.1 toolchain here; 9 lints in new
  code were fixed, no `allow`s added).
- `crates/veltrix-corner` tests — **20 passed**. `crates/veltrix-access`
  tests — **8 passed, 1 ignored**.
- `sh -n` clean on all `scripts/*.sh` + `session/*`. Script fixes were also
  stub-tested (fake cage/grim/hyalo/sudo/cargo) by the scripts agent.
- rustfmt is not installed in either toolchain here, so `cargo fmt --check`
  could not run; formatting is hand-matched to the codebase.
- The compositor itself cannot run in this sandbox (no GPU/seat/session):
  runtime behaviour is code-traced + unit-tested only. The Dell list at the
  end is what still needs hardware.

## Proven bugs — status

| # | Bug | Status |
|---|-----|--------|
| 1 | Kill-window SIGKILL-everything | **Fixed** — `_NET_WM_PID` fallback dropped (authenticated pid only), `killable_pid` validation (`pid > 1 && pid != own`), lying comments rewritten, unit-tested. Side effect: `msg windows` pid is `None` for X11 windows where XRes fails. |
| 2 | First click after lock leaks behind lock screen | **Fixed** — pointer focus refreshed on lock/guard/relock/new lock surface + stale-focus check before press/scroll/gesture delivery. |
| 3 | Privileged globals bypass consent | **Fixed with documented residuals** — capture globals need `allow-screenshot` or a Capture role (shell thumbnails keep working; `Role::Shell` gained Capture in veltrix-access); virtual pointer/keyboard + data-control need `allow-computer-control`; per-request re-checks for screencopy, image-copy-capture and virtual pointer so revocation stops bound clients. **Not gated, deliberately:** layer-shell, material, layers, window-controls, drag-feedback, focus-grab (shell/app drawing; gating breaks the desktop) — state capped instead. **Behaviour change to know about:** with toggles off (default), grim, wf-recorder, portal screen-share, wl-paste/cliphist, wtype and waybar-style toplevel lists lose those globals until the matching toggle is on. |
| 4 | IPC freeze/OOM | **Fixed** — 256 KiB line cap, bounded read/accepts per dispatch, 128 connections / 32 subscribers caps, non-blocking reply queue with 4 MiB backlog cap, cursor-based line processing (no quadratic drain). |
| 5 | Unbounded capture frames | **Fixed** — one pending frame per session (replace, not push), 64 pending / 128 sessions caps; screencopy pending capped at 64. |
| 6 | Settings patch = code exec | **Fixed** — allowlist (input/outputs/cursor/layout/workspaces/idle/render/windows/animations); autostart/binds/rules/xwayland/unknown rejected; numerics clamped by leaf name (blur passes → 8, etc.). Unit-tested. |
| 7 | Standalone repo doesn't build | **Fixed** — workspace `exclude` for the two crates, protocol scanner paths `../protocols/`, `tokens/capsule.json` vendored + test path fixed, README corrected. `install-preview.sh` now preflights and **refuses standalone with a clear message** (shell/sessiond/greeter pieces genuinely aren't in this repo) instead of half-installing; works as before in the monorepo layout. |
| 8 | Repeat timer never reset | **Fixed** — `reset_key_tracking()` on lock/unlock, VT pause, keyboard removal; repeat self-cancels while locked for non-`locked` binds; grab cancelled on VT pause. |
| 9 | Background fullscreen hides focused window | **Fixed** — fullscreen/maximize request takes focus when it would hide the focused window (same workspace); no steal across outputs; minimized keeps state without unminimizing. |
| 10 | Pending-lock hold shows session | **Fixed** — hold removed: pending draws locked on every output from the request (hotplug/wake/crash included); logind releases the sleep inhibitor only on confirmation or when every frame-showing output has a locked frame actually on screen (`shown_locked`). Tradeoff: possible brief bare-wallpaper flash instead of the anti-flash hold — flagged for Adnan. |
| 11 | Monitor replug wrong workspace/focus | **Fixed** — outputs remember what they showed; returning output reclaims it; focus/`focused_output` repaired if left hidden. Needs Dell end-to-end. |
| 12 | Pointer focus stale on layout change | **Fixed** — `refresh_pointer_focus()` wired through wm (workspace switch, minimize, close, map, float/fullscreen, grab release, arrange) + unlock + stale check before delivery. |
| 13 | IPC read free to any peer; /tmp fallback | **Fixed** — Read/OpenSurface/Reload/EventStream peer-checked like other ops (same-uid External still reads, shell/CLI unaffected); fallback is per-uid `/tmp/veltrix-hyalo-<uid>/` verified 0700 (symlink/foreign-owned refused, never removed), socket chmod 0600, stale socket removed only if it's ours. |
| 14 | Minimize fullscreen ejects from layout | **Fixed** — unminimize always reinserts tiled windows into their layout. |
| 15 | Grab never cancelled | **Fixed** — `cancel_grab()` on minimize, workspace switch hiding it, destruction, move-to-hidden, tile/float/fullscreen of the grabbed window, output unplug, VT pause. |
| 16 | Screenshot arbitrary file truncation | **Fixed** — shell-role callers unrestricted; external consented callers validated (absolute .png/.ppm under home/tmp/runtime, canonical parent, no symlink/non-regular); writers use `O_NOFOLLOW` for everyone. Residual: replacing an existing image-named file under home is still possible — that's the feature. |
| 17 | Screencopy region unclamped | **Fixed** — region intersected with output (saturating), empty/off-output refused, 64 Mpx cap, once-only copy per frame object, negative client size can't reach `Rectangle::new`. |
| 18 | Material/window-controls unbounded, quadratic | **Fixed** — protocol caps (shapes 512 / veil 64 / ink-boxes 256 / state-regions 256 / coverage 512; window-controls one per surface + 1024 global), NaN/empty shapes refused at add and dropped alone in render grouping, glass `groups()` sweep instead of pairwise, uniform locations cached, draw plan single-pass. Worst case still pairwise if every shape's reach spans the output — bounded by the caps. |
| 19 | Swallowed press, leaked release | **Fixed** — press/release pairing for keys and buttons; unpaired releases dropped; grabs still get their release. |
| 20 | Virtual pointer button sticks | **Fixed** — per-pointer held-button tracking, release on destroy/disconnect, release-while-locked forgets, double-press/unpaired-release ignored. |
| 21 | Unplug during pending lock wedges | **Fixed** — waiting set reconciled to outputs actually showing frames (vblank, new surface, 1s watch, hotplug hook). |
| 22 | A11y grabs before VT/quit/lock | **Fixed** — monitor hears/takes nothing while locked (no password unichars); VT/quit builtins bypass a11y always. Tradeoff: Orca key echo silent at lock screen — security chosen, needs a11y judgement on the Dell. |
| 23 | XWayland death permanent | **Fixed** — restart with backoff 1s→30s, max 8 consecutive failures (healthy ≥60s resets), same display number re-requested, `DISPLAY` cleared while down. |
| 24 | DRM frame errors freeze output | **Fixed** — per-surface retry timer 16ms→2s cap, indefinite at cap, no spin; `set_mode` resets buffers/redraw. |
| 25 | Connector setup leaks wl_output | **Fixed** — global retired on every failure path, bounded retry with fresh scanner info, duplicate setup refused. |
| 26 | Idle inhibitor stale; ScreenSaver cookies | **Fixed** — inhibition transition-tracked + 1s poll while an inhibitor exists; cookies unguessable (urandom-seeded), `UnInhibit` honours only the holder. |
| 27 | Late rules on minimized; pinned+tile-all | **Fixed** — minimized windows stay out of layouts until restore; late rules apply silently while minimized; pinned cleared when tiling. |
| 28 | Scratchpad drop lands underneath | **Fixed** — drop target is the shown scratchpad, as in `window_created`. |
| 29 | Window opened with no output invisible | **Fixed** — waits on last-used workspace, rules not consumed until placeable, `outputs_changed` retries mapping. |
| 30 | Config reload half-apply, no retry | **Fixed** — stamps are (mtime, length), recorded only after full success; failed load retries with watcher backoff; display overrides + validation run before anything applies. Note: failed validation no longer rolls back a display preview first. |
| 31 | Blur radius physical/logical mix | **Fixed** — logical radius passed; pure helper + regression test. |
| 32 | Memos flip-flop across outputs | **Fixed** — new `render/memo.rs` LRU keyed by drawing (location-independent), applied to decor/controls/title/backdrop/scrim; title raster cache keeps 4 variants. |
| 33 | Mirror follower repaints every frame | **Fixed** — snapshot commit keyed by (generation, geometry, alpha); generation bumps only on real damage. |
| 34 | Opening snapshot texture per frame | **Fixed** — retained texture reused (≤4, keyed by context/size/frame/scale), released when opening ends. |
| 35 | Night-light gamma after mode change | **Fixed** — `set_mode` reapplies gamma + queues redraw. |
| 36 | Display preview DPMS-off; locked rearrangement | **Fixed** — lease doesn't wait for DPMS-off outputs; activation + X11 unminimize refuse while locked (token left unconsumed). |
| 37 | Workspace on other output, focus stays | **Fixed** — keyboard focus moves to that workspace's last-focused window. |
| 38 | Bind footguns | **Fixed/guarded** — wheel binds don't fire mid-drag; `locked` wheel binds run while locked; release-bind press leak fixed; parse warnings (logged, non-fatal) for plain-modifier binds, shifted symbols, duplicates (winner named), wrong-trigger flags. Locked *button* binds remain impossible by design (move/resize only) — warning instead. |
| 39 | Glass stats keyed by GL name only | **Fixed** — keyed by (context id, GL name). |
| 40 | Scripts | **Fixed** — measure-session trap exits + `secs` validated + restore idempotent; headless-shot can't report success without a screenshot, quoted/env-passed values, `mktemp -d`; install-preview rollback + non-Arch `owned()` guard; same classes fixed in headless-shell, check-observe-headless, sandboxed-shell, session/*. Stub-tested. |

No item was a false positive on re-read; every claim re-verified against the
code before fixing.

## Suspected — status

| # | Item | Status |
|---|------|--------|
| S1 | Virtual keyboard bound before lock types into lock screen | **Guarded, residual remains** — consent-gated at bind + locked filter, but Smithay dispatches virtual-keyboard/data-control requests with no per-request hook, so a client bound before lock/revoke keeps its object. Needs a Smithay fork or replacement dispatch to close fully; Dell test as in the report. Virtual pointer does have the hook and is fully re-checked. |
| S2 | Primary GPU removal panic | **Guarded + election** — replacement primary elected/adopted, renderer expect replaced with guarded retry. Residual: dmabuf global still names the old primary. Needs eGPU/Dell to verify. |
| S3 | Shader compile panic | **Fixed** — all built-in programs are `Option`, compiled once, one error log; missing program = that piece not drawn, session survives. |
| S4 | Layer-shell margin overflow | **Fixed** — clamped to output + saturating arithmetic; resize deltas bounded too. Unit-tested at i32 extremes. |
| S5 | XWayland late events panic | **Guarded** — dead WM kept until replacement starts so late events act on nothing; stale-instance disconnect ignored by id. |
| S6 | Pointer constraints bypass | **Safe parts fixed** — absolute/virtual motion respects lock, confined slides along edges, hint stored + warped on constraint destruction. Not done: warp on focus-loss deactivation (no Smithay callback). Needs game/Dell test. |
| S7 | Focus grab surface death | **Fixed** — grab pruned, focus restored; commit while locked refused with `cleared`. |
| S8 | Drawn region + ink drops ink | **Fixed** — inked element clipped to region instead of replaced. |
| S9 | Rounded opaque over-claim at fractional scale | **Guarded** — corners grow outward, clip claim shrinks inward (only ever under-claims). Fractional-scale visual check still worthwhile. |
| S10 | Ink commit collision | **Fixed** — inked elements carry their own stable id; seen (commit, ink) pairs reuse commits. |
| S11 | `unsafe set_var` single-threaded claims | **Guarded/documented, residual remains** — env writes moved to the earliest possible points and only when the value changes; honest comments replace the false claims. Full elimination needs per-child env in `spawn()` / socket-before-backend. |
| S12 | Dispatch/configure unwrap on disconnect | **Fixed** — `dispatch_clients` errors logged, session continues; popup initial configure failure logged instead of `expect`. |
| S13 | D-Bus threads never reconnect; lock surface resize | **Fixed** — both buses reconnect with backoff (inhibitor re-taken, inhibitions kept); lock surfaces reconfigured on output change (and now actually sent a configure on creation — none was sent before). |

Improvement ideas from the report were out of scope except where they were
the fix (caps, memo, texture reuse, bind warnings, XWayland restart, D-Bus
reconnect). Not done: `overflow-checks` in release profile, workspace
lints/`forbid(unsafe_code)`, CI files.

## Needs Adnan / the Dell

1. **Consent behaviour change (#3):** grim/wf-recorder/portal-share/
   wl-paste/cliphist/wtype need their toggle on now. Confirm that's the
   daily-driver behaviour you want, or which tools should get a role.
2. Lock screen: first click after lock/unlock, wallpaper flash now the hold
   is gone (#10), Orca silence at lock (#22), S1 wtype-before-lock test.
3. Hotplug: workspace/focus restore (#11), unplug during pending lock (#21),
   mode change while locked (S13), night light after resolution change (#35).
4. VT switch with a held repeat key / held drag (#8/#15); workspace switch
   then click without moving the mouse (#12).
5. XWayland kill → X11 apps recover (#23); `install-preview.sh` in the
   monorepo layout (#7/#40); `NK_WIDGETS_CHECK` absolute path in
   check-observe-headless.sh.
6. Fractional-scale corners (S9), confined-pointer feel in a game (S6),
   glass/memo visuals on two outputs at different scales (#32).

## Independent review round

A fresh-context reviewer (did not write the fixes) traced the diff against
the report. Verdict: bulk sound; 3 must-fixes, all fixed and re-verified
(test + clippy green again after):

- **M1 lock confirmation hole:** `shown_locked` was recorded at element-build
  time and `lock_frame_shown` ran on any vblank, so sleep/lock could confirm
  while the desktop was still displayed if render/queue/present failed. Now
  queued vs shown generations are separate: recorded only on successful
  queue/submit (or empty render, where the screen already shows the scene),
  promoted only on a presented vblank.
- **M2 queue_frame freeze:** the queue-error path had no retry (the other
  three failure paths did). Now arms the same backoff retry.
- **M3 clamp broke integer patches:** clamping wrote floats (`8.0`) into
  u32/i32 fields, refusing the whole Settings patch. Integer-ness is now
  preserved and the test feeds the clamped patch through `from_layers`.

Also fixed from its should-fix list: IPC requests-per-dispatch cap (64, on
top of byte caps), fullscreen-while-locked no longer rearranges behind the
lock screen (focus recorded for unlock only), seat grabs released on VT
pause/device removal, screencopy pending FIFO eviction (no starvation),
ScreenSaver inhibitions capped at 64, XWayland `ready` reports WM-ready not
spawned, virtual-pointer axis-discrete overflow, README headless-shot
consent note.

Left as documented residuals (reviewer agreed none block Dell testing):
capture consent revalidates identity per frame (perf, shell thumbnails);
immediate-copy churn rate; material caps per-surface not global; S1
pre-bound virtual-keyboard/data-control; S11 env race; kill pid-reuse
window; capsule.json test is now a consistency check, not a drift check.

## Files

58 files changed/added in the diff (9,426 diff lines), including new
`compositor/src/render/memo.rs` and `tokens/capsule.json`, plus this report.
Nothing pushed — Adnan decides push.
