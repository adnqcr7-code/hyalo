//! Key and pointer bindings, from the `[binds]` table of the configuration:
//!
//! ```toml
//! [binds]
//! "Super+Q" = "close-window"
//! "Super+Shift+Right" = { action = "resize 30 0", repeat = true }
//! "Super_L" = { action = "spawn veltrix-ipc toggleAppGrid", release = true }
//! "Super+MouseLeft" = "move-with-pointer"
//! "Super+WheelDown" = "workspace e+1"
//! ```
//!
//! Modifiers are `Super`, `Shift`, `Ctrl`, `Alt`; the key is an xkb keysym name (`Q`, `1`,
//! `Return`, `XF86AudioMute`…), or `MouseLeft`/`MouseRight`/`MouseMiddle`, `WheelUp`/
//! `WheelDown`. Keys match by their unshifted symbol in the first Latin layout, so `Super+1`
//! is the same key with Shift held and on a non-Latin layout. The command is any of
//! `wm/actions.rs`.
//!
//! - `repeat`: runs again while held, at the keyboard's repeat delay and rate;
//! - `release`: runs when the key is let go, and only if nothing else was pressed meanwhile
//!   (Super alone opens the app grid; Super+T does not);
//! - `locked`: also runs while the session is locked (volume, brightness);
//! - `dont_inhibit`: also runs while the focused app holds the shortcuts (a virtual machine, a
//!   remote desktop — keyboard-shortcuts-inhibit, shortcuts.rs). Hyprland's option of the same
//!   name. Keep it for the way back (`toggle-shortcuts-inhibit`) and the computer-control kill
//!   switch: nothing an app does may take those away.
//!
//! A binding that can never run as written (a plain `Super_L` press, a shifted symbol like
//! `Plus`, a duplicate, a flag on the wrong trigger) is warned about at parse time instead of
//! failing silently (`warnings`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use smithay::input::keyboard::{Keysym, ModifiersState, xkb};

use crate::wm::actions::Action;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BindConfig {
    Command(String),
    Full(BindSpec),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindSpec {
    pub action: String,
    #[serde(default)]
    pub repeat: bool,
    #[serde(default)]
    pub release: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub dont_inhibit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mods {
    pub logo: bool,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl From<&ModifiersState> for Mods {
    fn from(m: &ModifiersState) -> Self {
        Self { logo: m.logo, shift: m.shift, ctrl: m.ctrl, alt: m.alt }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Key(Keysym),
    Button(u32),
    WheelUp,
    WheelDown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    pub mods: Mods,
    pub trigger: Trigger,
    pub action: Action,
    pub repeat: bool,
    pub release: bool,
    pub locked: bool,
    pub dont_inhibit: bool,
}

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;

/// `"Super+Shift+Q"` → modifiers and trigger.
pub fn parse_keys(keys: &str) -> Result<(Mods, Trigger), String> {
    let parts: Vec<&str> = keys.split('+').map(str::trim).collect();
    let (key, mods) = parts.split_last().ok_or("empty binding")?;
    let mut m = Mods::default();
    for part in mods {
        match part.to_ascii_lowercase().as_str() {
            "super" | "mod4" | "logo" => m.logo = true,
            "shift" => m.shift = true,
            "ctrl" | "control" => m.ctrl = true,
            "alt" | "mod1" => m.alt = true,
            other => return Err(format!("{keys:?}: unknown modifier {other:?}")),
        }
    }
    let trigger = match key.to_ascii_lowercase().as_str() {
        "" => return Err(format!("{keys:?}: no key")),
        "mouseleft" => Trigger::Button(BTN_LEFT),
        "mouseright" => Trigger::Button(BTN_RIGHT),
        "mousemiddle" => Trigger::Button(BTN_MIDDLE),
        "wheelup" => Trigger::WheelUp,
        "wheeldown" => Trigger::WheelDown,
        _ => {
            let sym = xkb::keysym_from_name(key, xkb::KEYSYM_CASE_INSENSITIVE);
            if sym.raw() == xkb::keysyms::KEY_NoSymbol {
                return Err(format!("{keys:?}: no key called {key:?}"));
            }
            Trigger::Key(sym)
        }
    };
    Ok((m, trigger))
}

pub fn parse_binds(table: &BTreeMap<String, BindConfig>) -> Result<Vec<Binding>, String> {
    let (out, warnings) = parse_binds_warned(table)?;
    for warning in warnings {
        tracing::warn!("{warning}");
    }
    Ok(out)
}

/// Why some of these bindings will not do what they say, in words for the log. Empty when
/// every binding can run as written. (The bindings themselves still parse: a warning, not a
/// refusal, so one dead binding never takes the rest of the table down with it.)
/// `parse_binds` logs them; this is the testable face of the same list.
#[cfg(test)]
pub fn warnings(table: &BTreeMap<String, BindConfig>) -> Vec<String> {
    parse_binds_warned(table).map(|(_, w)| w).unwrap_or_default()
}

fn parse_binds_warned(table: &BTreeMap<String, BindConfig>) -> Result<(Vec<Binding>, Vec<String>), String> {
    let mut out: Vec<Binding> = Vec::new();
    let mut seen: Vec<(String, Mods, Trigger, bool)> = Vec::new();
    let mut warnings = Vec::new();
    for (keys, cfg) in table {
        let (mods, trigger) = parse_keys(keys)?;
        let (command, repeat, release, locked, dont_inhibit) = match cfg {
            BindConfig::Command(c) => (c.as_str(), false, false, false, false),
            BindConfig::Full(s) => (s.action.as_str(), s.repeat, s.release, s.locked, s.dont_inhibit),
        };
        let action: Action = command.parse().map_err(|e| format!("binds.{keys:?}: {e}"))?;
        let pointer_only = matches!(action, Action::MoveWithPointer | Action::ResizeWithPointer);
        if pointer_only != matches!(trigger, Trigger::Button(_)) {
            return Err(format!("binds.{keys:?}: move-/resize-with-pointer go on a mouse button, and only they do"));
        }
        if release && !matches!(trigger, Trigger::Key(_)) {
            return Err(format!("binds.{keys:?}: only a key can run on release"));
        }
        if dont_inhibit && !matches!(trigger, Trigger::Key(_)) {
            return Err(format!("binds.{keys:?}: dont_inhibit is for keys (an app holds the keyboard's shortcuts only)"));
        }
        warnings.extend(dead_bind_warnings(keys, mods, trigger, repeat, release, locked));
        // The first of two bindings on the same chord is the one that runs (`find_key` and
        // friends take the first match); the table is a BTreeMap, so "first" is alphabetical
        // by the written chord, not the order in the file. Say so instead of picking silently.
        let same = |t: Trigger| match (t, trigger) {
            (Trigger::Key(a), Trigger::Key(b)) => lower(a) == lower(b),
            (a, b) => a == b,
        };
        if let Some((first, ..)) = seen.iter().find(|(_, m, t, r)| *m == mods && *r == release && same(*t)) {
            warnings.push(format!(
                "binds.{keys:?}: same chord as binds.{first:?}, which wins; this one never runs"
            ));
        } else {
            seen.push((keys.clone(), mods, trigger, release));
        }
        out.push(Binding { mods, trigger, action, repeat, release, locked, dont_inhibit });
    }
    Ok((out, warnings))
}

/// The ways one binding can be dead or partly ignored as written.
fn dead_bind_warnings(keys: &str, mods: Mods, trigger: Trigger, repeat: bool, release: bool, locked: bool) -> Vec<String> {
    use xkb::keysyms as ks;
    let mut out = Vec::new();
    if repeat && release {
        out.push(format!("binds.{keys:?}: repeat does nothing on a release binding"));
    }
    if repeat && !matches!(trigger, Trigger::Key(_)) {
        out.push(format!("binds.{keys:?}: repeat is for keys; a wheel notch or a button does not repeat"));
    }
    if locked && matches!(trigger, Trigger::Button(_)) {
        // A button binding is move-/resize-with-pointer, and a session window is never
        // grabbed from behind the lock screen.
        out.push(format!("binds.{keys:?}: locked does nothing on a mouse button; move-/resize-with-pointer never run while locked"));
    }
    let Trigger::Key(sym) = trigger else { return out };
    // A modifier's own press changes the modifier state before matching, so a plain
    // "Super_L" press binding (no Super in its modifiers, not on release) can never match:
    // by the time it is looked up, Super is already down. On release it is the app-grid
    // binding and works, because release bindings match the key alone.
    let own_modifier = match sym.raw() {
        ks::KEY_Super_L | ks::KEY_Super_R => Some(("Super", mods.logo)),
        ks::KEY_Shift_L | ks::KEY_Shift_R => Some(("Shift", mods.shift)),
        ks::KEY_Control_L | ks::KEY_Control_R => Some(("Ctrl", mods.ctrl)),
        ks::KEY_Alt_L | ks::KEY_Alt_R | ks::KEY_Meta_L | ks::KEY_Meta_R => Some(("Alt", mods.alt)),
        _ => None,
    };
    if !release && let Some((name, held)) = own_modifier && !held {
        out.push(format!(
            "binds.{keys:?}: a plain {name} press can never match (pressing it puts {name} in the modifiers first); use release = true, or \"{name}+{keys}\""
        ));
    }
    // Keys match by their unshifted symbol, so the shifted name of a key never matches:
    // "Super+Plus" is Super+Shift+equal. (On a layout where the symbol is unshifted this
    // warning is wrong, which is why it is only a warning.)
    let unshifted = match sym.raw() {
        ks::KEY_plus => Some("equal"),
        ks::KEY_exclam => Some("1"),
        ks::KEY_at => Some("2"),
        ks::KEY_numbersign => Some("3"),
        ks::KEY_dollar => Some("4"),
        ks::KEY_percent => Some("5"),
        ks::KEY_asciicircum => Some("6"),
        ks::KEY_ampersand => Some("7"),
        ks::KEY_asterisk => Some("8"),
        ks::KEY_parenleft => Some("9"),
        ks::KEY_parenright => Some("0"),
        ks::KEY_underscore => Some("minus"),
        ks::KEY_braceleft => Some("bracketleft"),
        ks::KEY_braceright => Some("bracketright"),
        ks::KEY_bar => Some("backslash"),
        ks::KEY_colon => Some("semicolon"),
        ks::KEY_quotedbl => Some("apostrophe"),
        ks::KEY_less => Some("comma"),
        ks::KEY_greater => Some("period"),
        ks::KEY_question => Some("slash"),
        ks::KEY_asciitilde => Some("grave"),
        _ => None,
    };
    if let Some(base) = unshifted {
        out.push(format!(
            "binds.{keys:?}: keys match unshifted, so this never runs; write it with Shift and {base:?} instead"
        ));
    }
    out
}

/// Letters compared without case: a binding says `Q`, the key's first level is `q`. (Latin
/// letters only, which is what the first Latin layout gives for a letter key.)
fn lower(sym: Keysym) -> u32 {
    let r = sym.raw();
    match r {
        0x41..=0x5a => r + 0x20,
        0xc0..=0xde if r != 0xd7 => r + 0x20,
        _ => r,
    }
}

/// The binding a key press runs. Release bindings are found with `release_binding`.
pub fn find_key(binds: &[Binding], mods: Mods, sym: Keysym) -> Option<&Binding> {
    binds
        .iter()
        .find(|b| !b.release && b.mods == mods && matches!(b.trigger, Trigger::Key(k) if lower(k) == lower(sym)))
}

/// A binding that runs when `sym` is let go — matched by the key alone, since the key is
/// usually a modifier and changes the modifier state itself.
pub fn release_binding(binds: &[Binding], sym: Keysym) -> Option<&Binding> {
    binds.iter().find(|b| b.release && matches!(b.trigger, Trigger::Key(k) if lower(k) == lower(sym)))
}

pub fn find_pointer(binds: &[Binding], mods: Mods, trigger: Trigger) -> Option<&Binding> {
    binds.iter().find(|b| b.mods == mods && b.trigger == trigger)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind(keys: &str, cfg: BindConfig) -> Result<Vec<Binding>, String> {
        parse_binds(&BTreeMap::from([(keys.to_string(), cfg)]))
    }

    fn cmd(s: &str) -> BindConfig {
        BindConfig::Command(s.into())
    }

    #[test]
    fn keys_and_buttons_read() {
        let (m, t) = parse_keys("Super+Shift+Q").unwrap();
        assert_eq!(m, Mods { logo: true, shift: true, ..Default::default() });
        assert!(matches!(t, Trigger::Key(k) if lower(k) == xkb::keysyms::KEY_q));
        assert_eq!(parse_keys("Super+MouseLeft").unwrap().1, Trigger::Button(BTN_LEFT));
        assert_eq!(parse_keys("Super+WheelDown").unwrap().1, Trigger::WheelDown);
        assert!(parse_keys("XF86AudioRaiseVolume").is_ok());
        assert!(parse_keys("Super+1").is_ok());
        assert!(parse_keys("Hyper+Q").is_err());
        assert!(parse_keys("Super+NotAKey").is_err());
    }

    #[test]
    fn a_binding_matches_its_key_whatever_the_case() {
        let b = bind("Super+Q", cmd("close-window")).unwrap();
        let mods = Mods { logo: true, ..Default::default() };
        assert!(find_key(&b, mods, Keysym::from(xkb::keysyms::KEY_q)).is_some());
        assert!(find_key(&b, Mods::default(), Keysym::from(xkb::keysyms::KEY_q)).is_none());
    }

    #[test]
    fn bindings_that_cannot_work_are_refused() {
        assert!(bind("Super+Q", cmd("move-with-pointer")).is_err());
        assert!(bind("Super+MouseLeft", cmd("close-window")).is_err());
        assert!(bind("Super+WheelUp", BindConfig::Full(BindSpec { action: "workspace e+1".into(), repeat: false, release: true, locked: false, dont_inhibit: false })).is_err());
        assert!(bind("Super+MouseLeft", BindConfig::Full(BindSpec { action: "move-with-pointer".into(), repeat: false, release: false, locked: false, dont_inhibit: true })).is_err(), "dont_inhibit on a button");
        let b = bind("Super+Escape", BindConfig::Full(BindSpec { action: "toggle-shortcuts-inhibit".into(), repeat: false, release: false, locked: false, dont_inhibit: true })).unwrap();
        assert!(b[0].dont_inhibit);
        assert!(bind("Super+Q", cmd("close-everything")).is_err());
    }

    fn spec(action: &str, repeat: bool, release: bool, locked: bool) -> BindConfig {
        BindConfig::Full(BindSpec { action: action.into(), repeat, release, locked, dont_inhibit: false })
    }

    #[test]
    fn dead_bindings_are_warned_about_not_silent() {
        let warn = |table: &[(&str, BindConfig)]| {
            warnings(&table.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
        };
        // A plain modifier press can never match; on release (the shipped app-grid
        // binding) and with its own modifier named, it can.
        assert_eq!(warn(&[("Super_L", cmd("spawn true"))]).len(), 1);
        assert!(warn(&[("Super_L", spec("spawn true", false, true, false))]).is_empty());
        assert!(warn(&[("Super+Super_L", cmd("spawn true"))]).is_empty());
        assert_eq!(warn(&[("Shift_L", cmd("spawn true"))]).len(), 1);
        // Shifted symbols match unshifted, so Plus never runs; Shift+equal does.
        let w = warn(&[("Super+Plus", cmd("resize 30 0"))]);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("equal"), "{w:?}");
        assert!(warn(&[("Super+Shift+equal", cmd("resize 30 0"))]).is_empty());
        // Flags on the wrong trigger.
        assert_eq!(warn(&[("Super+WheelDown", spec("workspace e+1", true, false, false))]).len(), 1, "repeat on a wheel");
        assert_eq!(warn(&[("Super+MouseLeft", spec("move-with-pointer", false, false, true))]).len(), 1, "locked on a button");
        assert_eq!(warn(&[("Super_L", spec("spawn true", true, true, false))]).len(), 1, "repeat on release");
        // A locked wheel binding is fine: it runs on the lock screen (input.rs).
        assert!(warn(&[("Super+WheelDown", spec("spawn true", false, false, true))]).is_empty());
        // Duplicates: alphabetical first wins, the other is named. Case does not save it,
        // and a press and a release binding on one key are not duplicates.
        let w = warn(&[("Super+Q", cmd("close-window")), ("Super+q", cmd("minimize"))]);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("never runs"), "{w:?}");
        assert!(warn(&[("Super_L", spec("spawn true", false, true, false)), ("Super+Super_L", cmd("spawn true"))]).is_empty());
        // The shipped shapes stay quiet.
        assert!(warn(&[("Super+Shift+Right", spec("resize 30 0", true, false, false))]).is_empty());
        assert!(warn(&[("XF86AudioRaiseVolume", spec("spawn true", true, false, true))]).is_empty());
    }
}
