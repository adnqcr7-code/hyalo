# Hyalo auto display settings (2026-12-19)

Plug in any monitor or TV, at boot or hotplug: Hyalo reads what it is and
applies the best settings for it. Anything the user changed in Settings is
never overridden. Local only, on top of the 2026-12-19 bug fixes; nothing
pushed.

## What auto picks

**Mode** — the native resolution (the EDID-preferred mode's size; failing
that, the largest advertised size) at the highest refresh rate advertised
for that size. A 2560x1440 monitor whose preferred mode is 60 Hz but which
advertises 165 Hz comes up at 165 Hz. Interlaced modes never beat a
progressive mode of the same size (their field rate masquerades as a high
refresh); they are used only when no progressive mode of that size exists.
Auto never picks a mode the display did not advertise.

**Scale** — from real DPI when the EDID physical size is plausible:
quarter-step floor of `dpi / 96`, clamped 1.0–3.0, with a diagonal cap for
large far-viewed panels (≥1300 mm diagonal caps at 1.25, ≥1000 mm at 1.5).
The size is distrusted when it is missing, out of range, its aspect
disagrees with the mode's, or horizontal/vertical DPI disagree — TVs lie
about millimetres — and then a resolution heuristic applies (internal
panels are laptop-dense; external 4K of unknown size gets 1.25, splitting
desk-monitor vs TV).

| Display | Auto mode | Auto scale | Logical size |
|---|---|---|---|
| 14" 1920x1080 laptop | native @ best Hz | 1.50 | 1280x720 |
| 14" 2880x1800 laptop | native @ best Hz | 2.50 | 1152x720 |
| 24" 1920x1080 | native @ best Hz | 1.00 | 1920x1080 |
| 27" 2560x1440 | native @ best Hz | 1.00 | 2560x1440 |
| 27" 3840x2160 | native @ best Hz | 1.50 | 2560x1440 |
| 32" 3840x2160 | native @ best Hz | 1.25 | 3072x1728 |
| 34" 3440x1440 ultrawide | native @ best Hz | 1.00 | 3440x1440 |
| 55" 3840x2160 TV | native @ best Hz | 1.00 | 3840x2160 |
| 65" 3840x2160 TV | native @ best Hz | 1.00 | 3840x2160 |
| 43" 1920x1080 TV | native @ best Hz | 1.00 | 1920x1080 |
| 4K, bogus/missing EDID size (external) | native @ best Hz | 1.25 | 3072x1728 |
| 4K, bogus/missing EDID size (internal) | native @ best Hz | 2.00 | 1920x1080 |
| Portrait 27" 1440x2560 | native @ best Hz | 1.00 | 1440x2560 |

Auto does not enable VRR, rotate, mirror, or disable anything. The nested
`winit` dev window keeps scale 1.0.

## The hard rule: user settings win, per field

Precedence, highest first, **per field** (mode, scale, position, transform,
VRR, enabled):

1. Settings profile (Display1 Preview/Confirm) — locked fields
2. Per-display remembered Settings choice (by stable identity)
3. Settings file (`hyalo-settings.toml` `[outputs]`)
4. User `hyalo.toml` `[outputs]`
5. Auto-detected
6. Shipped defaults (the one exception: the shipped `Virtual-1` mode is a
   deliberate VM cap and still applies)

So: user set only scale → auto still picks the mode. User set only mode →
auto scale is computed **for that mode**. Position, transform, VRR, enabled
and mirroring are never auto's to change. An explicitly written `scale = 1`
is a choice and beats auto 1.5; a config entry that names only `mode` no
longer resets scale to a default. Deleting a user setting (or patching it
`null`) re-enables auto for that field cleanly.

**No pollution.** Auto values are never written into the user's files.
Confirming a layout in Settings stores provenance for **every** field:
only fields the user actually changed in the preview (or had locked/
remembered before) are locked in the profile and remembered per-display;
untouched fields keep their previous provenance and are never newly frozen
from auto/config values — so confirming a position change does not freeze
today's auto mode/scale/transform/VRR, and confirming one topology never
deletes another topology's remembered choice. Choosing a value in Settings
locks that value even if it equals today's auto value (the wire layout has
no "auto" marker); deleting the profile/setting returns the field to auto. Profiles saved before provenance existed (v1) are
treated as fully user-confirmed and keep every field. The resolved layout
in force lives in runtime state only (`resolved_outputs`), separate from
the merged config, so reading config back cannot freeze auto values.

**Identity.** Per-display choices are keyed by stable identity
(make/model/serial, else EDID fingerprint, else port): the same TV on
another port, or alone vs beside the laptop, keeps its Settings choice.
Two identical monitors with different serials are distinct; truly identical
units with no serial are disambiguated by port. Whole-layout profiles
still key on the exact set of displays.

**Positions** without an explicit choice are repacked beside/below placed
outputs from resolved logical sizes (stacked arrangements stay stacked).
If explicit positions no longer fit (scale/mode changed since they were
chosen), rows reflow preserving the user's row structure instead of
refusing the layout. Plugging in a display seeds the existing arrangement
by identity for that one transition, so the current desktop is not
rearranged; a same-topology replug still re-resolves, so first-frame auto
values never stand over a user choice. A mirror group whose members vanished dissolves; VRR on an
unsupported panel turns off rather than refusing the desktop; resolving to
zero enabled outputs re-enables the auto primary.

## Observability

Every resolve logs per output (`display resolved`): connector, make/model,
physical mm, auto mode/scale, DPI, reason, final mode/scale, and the source
of each field. `veltrix-hyalo msg outputs` reports `auto_mode`,
`auto_scale`, `dpi`, `auto_reason`, `sources` (field → auto/settings/
profile/remembered/hyalo.toml/shipped) and per-mode `interlaced`.

## Gaps found in the old behaviour

- Mode was the EDID-preferred mode as-is: a 165 Hz monitor with a 60 Hz
  preferred mode stayed at 60 Hz.
- Any `[outputs.<connector>]` entry, even mode-only, replaced auto
  scale/enabled/transform/VRR with hard defaults (scale 1.0).
- Confirming any Settings change froze auto mode/scale for every output
  into the profile as if user-chosen.
- Per-display choices did not carry across topologies (laptop alone vs
  laptop + TV) or ports.
- First frame on hotplug used config-or-1.0 scale; auto corrected it later.
- `apply()` wrote resolved values into the in-memory config, so a shell
  reading config and patching it back would freeze auto values.
- Scale used width-mm only, no aspect/DPI agreement check, no TV cap, and
  unknown size always meant 1.0 (tiny UI on a size-less 4K panel).
- Interlaced modes could win on field rate; duplicate mode ids possible.
- Scale/mode overrides kept stale x-offsets, failing validation into the
  safe layout.

## Verification

- `cargo test --locked` — 194 passed, 1 failed of 195 (179 before, +16
  new). The one failure is environmental: a parallel task created a
  group-writable `/etc/veltrix` (mode 770, 2026-12-19 05:57 UTC) in this
  sandbox, which the access-list check correctly rejects
  (`ipc::server::policy_tests`); it passed before that directory appeared
  and is unrelated to this diff. Same cause: `crates/veltrix-access`
  5 passed / 3 failed / 1 ignored on rerun (was 8 passed / 1 ignored).
- `cargo clippy --all-targets --locked -- -D warnings` — clean.
- `crates/veltrix-corner` 20 passed. `cargo check --all-targets
  --locked` clean.
- Independent fresh-context review: 10 must-fixes raised; provenance for
  all fields, remembered-choice preservation, identical-monitor fallback,
  one-shot seed, same-topology replug, lid bypass paths, stacked reflow,
  and resolve-failure fallback were fixed with regression tests. Residuals:
  an explicitly interlaced mode choice is not expressible (progressive of
  the same size wins); a settings-file output patch can still be silently
  outranked by a remembered per-display choice (sources in `msg outputs`
  show this); truly identical no-serial monitors share the alone-state
  remembered choice.
- Sandbox build uses stub `.pc` files in `/tmp/hyalo-pc`,
  `CARGO_TARGET_DIR=~/workspace/.hyalo-target` (as in the fix report).
- The compositor cannot run in this sandbox: runtime is code-traced and
  unit-tested only.

## Needs the Dell / a TV

- Boot on the laptop panel alone: native mode, best Hz, scale sane.
- Plug a TV/monitor in live: best mode/Hz first frame, no wrong-scale flash.
- Set scale in Settings, reboot, replug on another port: scale unchanged.
- Set only mode in `hyalo.toml`: scale stays auto for that mode.
- Delete the setting: auto takes over again.
- Two monitors, one rotated / mirrored / VRR: arrangement untouched.
- A TV with lying EDID size: scale sane, `msg outputs` shows why.
