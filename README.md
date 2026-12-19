# Hyalo

> Standalone home of Hyalo, copied from [veltrix](https://github.com/adnqcr7-code/veltrix) (`hyalo/`, plus its `crates/`, `protocols/` and shipped config) so it can grow on its own.

Veltrix's own Wayland compositor, on [Smithay](https://github.com/Smithay/smithay) — the plan
and the decisions are in issue #680, the measurements that led there in #679. Until it reaches
parity with what the desktop does on Hyprland it is a **preview session**: Hyprland stays the
default, and nothing switches until the whole desktop works here (#685).

Smithay does the plumbing (DRM/KMS, libinput, the Wayland protocols); Hyalo does the rest —
what is drawn and how, the glass, the layers, the rules.

## Layout

| Path | What |
|---|---|
| `compositor/` | the compositor; its binary `veltrix-hyalo` is also the CLI (`veltrix-hyalo msg …`) |
| `crates/` | `veltrix-access` (who may talk to the compositor) and `veltrix-corner` (rounded-corner shader), path dependencies that also build standalone |
| `protocols/` | our Wayland protocols (XML), shared with the client side in the veltrix repo's `lib/veltrix-wl` |
| `config/hyalo/` | the shipped `hyalo.toml` (installed to `/usr/share/veltrix/hyalo/`) |
| `session/` | session helpers the autostart runs (`start-shell`, `restore-wallpaper`) |
| `tokens/` | vendored design tokens the tests check the code against (`capsule.json`) |
| `scripts/` | development harnesses (below) |

## Build

    cargo build --release

Needs `rust`, `seatd` (libseat), `libinput`, `libdisplay-info`, `mesa`, `libxkbcommon`, and `pango` +
`cairo` (the title bar's text), as development packages (their `pkg-config` files).
`cargo test` runs the unit tests. There is no CI in this repo yet; the gate to run by hand
is `cargo clippy --all-targets --locked -- -D warnings`.

## Run

    ./target/release/veltrix-hyalo --winit -c gtk4-widget-factory   # in a window of your current session
    ./target/release/veltrix-hyalo                                  # on a VT, as a real session (DRM/KMS)
    veltrix-hyalo msg outputs                       # ask the running one (installed binary, or the path above)
    veltrix-hyalo msg windows                       # every window, its workspace and state
    veltrix-hyalo msg do workspace 3                # a window-manager command, as in a binding
    veltrix-hyalo msg config                        # the configuration in force
    veltrix-hyalo msg settings '{"input":{"keyboard":{"numlock":true}}}'   # what Settings does

The session entry the greeter lists is "Veltrix — Hyalo preview". That entry, the session
launcher and the Rust shell live in the [veltrix](https://github.com/adnqcr7-code/veltrix)
repo, not this one — this repo alone builds and runs the compositor, it does not install a
login session (see "On your own machine" below).
`Ctrl+Alt+Backspace` ends a Hyalo session — the way out while nothing else is.

Configuration: `/usr/share/veltrix/hyalo/hyalo.toml` (shipped), then
`~/.config/veltrix/hyalo-settings.toml` (what Settings chose — Hyalo writes it when the shell
sends a `settings` patch), then `~/.config/veltrix/hyalo.toml` on top, key by key; the files are
watched. Runtime changes go through IPC, never by rewriting a file. The shipped file has the layout (gaps, the tiling
layout), the per-workspace floating/tiling default, and the key bindings — the same set as the
Hyprland session; `[binds]` syntax in `compositor/src/binds.rs`, the commands in
`compositor/src/wm/actions.rs`.

Displays need no configuration: on boot and on hotplug Hyalo reads each monitor/TV's
physical size and advertised modes and applies the native resolution at its best refresh
rate with a scale from its real DPI (`display/model.rs` `resolve`/`auto_scale`). Auto only
fills fields the user has not set — per field, what was changed in Settings wins first, then
the settings file, then `hyalo.toml`, then auto, then shipped defaults; auto values are
never written into the user's files. `veltrix-hyalo msg outputs` shows the auto choice and
where each setting in force came from. Full behaviour: `AUTO-DISPLAY-2026-12-19.md`.

A crash leaves a report in `~/.local/state/veltrix/hyalo/`, which `veltrix-doctor` lists.

## Development harnesses

Never against the live session: these run Hyalo in a window of a **headless** `cage`, on the
real GPU, and screenshot it.

    scripts/headless-shot.sh out.png 5 gtk4-widget-factory
    scripts/headless-shell.sh out.png 25          # the real shell, sealed off (sandboxed-shell.sh)

`headless-shot.sh` works from this repo alone (needs `cage` and `grim`), but
grim now needs the `allow-screenshot` consent toggle (Settings → AI) inside
the nested session, as any external capture client does; with it off the
script fails honestly instead of reporting a screenshot it never took.
`headless-shell.sh`/`sandboxed-shell.sh` run the real Veltrix shell, so they need a
veltrix checkout (`VELTRIX_REPO=…` or an argument); `scripts/check-observe-headless.sh`
likewise needs the toolkit's probe examples. Both refuse up front, naming what is
missing, when those pieces are not there.

`HYALO_CONTROL` (a FIFO) feeds pointer and key events straight to the seat — synthetic motion
through a headless host never reaches a nested window. Verbs in `compositor/src/control.rs`.

## On your own machine (a dev install)

    scripts/install-preview.sh              # build, then install the session (sudo)
    scripts/install-preview.sh --uninstall

Installing the preview *session* needs the veltrix monorepo around Hyalo: the Rust shell
(`toolkit/`), the session launcher and its unit (`bin/`), the greeter entry (`config/`)
and the glass-token export (`scripts/`) are not in this standalone repo. Run from here,
the script says exactly that and installs nothing; run it as `hyalo/scripts/install-preview.sh`
inside a veltrix checkout for the real install. `--uninstall` works from either layout.

The `veltrix-hyalo` package needs the `veltrix` package, which a dev install removes, so
this script puts the same files where the package would and touches nothing else. The greeter
lists "Veltrix — Hyalo preview" from its next start. Hyalo starts the Rust shell (bar, dock
and panels in one process) exclusively from the next login. It needs veltrix-sessiond from
the same checkout, which veltrix's `install.sh` installs.

    scripts/measure-session.sh [seconds]    # run once on Hyprland, once on Hyalo

The same scene in either session — the shell with the Control Center open, blur off, your
wallpaper still and then an animated one — with mean `gpu_busy_percent` and the compositor's
CPU; everything it touches is restored. Results land in `~/.local/state/veltrix/hyalo/`.

## Bumping Smithay

Smithay is pinned by revision in `Cargo.toml` (`[workspace.dependencies]`) and **never
patched** — its `AI.md` discourages LLM-written contributions, so something we would need
changed there is a no-go, not a PR (#679). To move the pin:

1. Change `rev` in both `smithay` and `smithay-drm-extras` (same revision).
2. `cargo update -p smithay -p smithay-drm-extras` and build; fix what its API changed.
3. Read Smithay's `CHANGELOG.md` between the two revisions for behaviour changes, especially
   around `OutputDamageTracker`, `DrmCompositor` and framebuffer effects (the glass,
   `compositor/src/render/glass.rs`, rides on that mechanism).
4. Run the harnesses above plus `cargo test` and clippy; on hardware, a session in the VM.

## Licence

GPL-3.0-or-later. Parts started from Smithay's `smallvil` and `anvil` (MIT, see
`LICENSE-smithay-MIT.txt`); `protocols/hyprland-focus-grab-v1.xml` is Hyprland's (BSD-3-Clause,
in the file).
