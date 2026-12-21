// SPDX-License-Identifier: GPL-3.0-or-later
//! Display1's wire model and geometry. No DRM, D-Bus connection or wall clock.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use zbus::zvariant::Type;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Mode {
    pub id: String,
    pub width: i32,
    pub height: i32,
    pub refresh_mhz: i32,
    pub preferred: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
pub struct Output {
    pub id: String,
    pub identity: String,
    pub connector: String,
    pub internal: bool,
    pub enabled: bool,
    pub powered: bool,
    pub make: String,
    pub model: String,
    pub serial: String,
    pub physical_width_mm: i32,
    pub physical_height_mm: i32,
    pub modes: Vec<Mode>,
    pub current_mode: String,
    pub scale: f64,
    pub transform: String,
    pub x: i32,
    pub y: i32,
    pub vrr_supported: bool,
    pub vrr: String,
    pub vrr_enabled: bool,
    pub number: u32,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    pub id: String,
    pub enabled: bool,
    pub mode: String,
    pub scale: f64,
    pub transform: String,
    pub x: i32,
    pub y: i32,
    pub vrr: String,
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, Type)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub primary: String,
    pub outputs: Vec<Setting>,
    /// Ordered groups: the first output supplies the logical scene; the rest follow it.
    pub mirror_groups: Vec<Vec<String>>,
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, Type)]
pub struct Pending {
    pub token: String,
    pub phase: String,
    /// CLOCK_MONOTONIC microseconds; zero until all required outputs have presented.
    pub deadline_us: u64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
pub struct Snapshot {
    pub epoch: u64,
    pub revision: u64,
    pub capabilities: Vec<String>,
    pub outputs: Vec<Output>,
    pub layout: Layout,
    pub pending: Pending,
    pub last_error: String,
}

pub fn internal(connector: &str) -> bool {
    ["eDP-", "LVDS-", "DSI-"].iter().any(|p| connector.starts_with(p))
}
pub fn observed(outputs: &[Output], primary: &str) -> Layout {
    Layout {
        primary: outputs
            .iter()
            .find(|o| o.id == primary && o.enabled)
            .or_else(|| outputs.iter().find(|o| o.enabled && o.internal))
            .or_else(|| outputs.iter().find(|o| o.enabled))
            .map(|o| o.id.clone())
            .unwrap_or_default(),
        outputs: outputs
            .iter()
            .map(|o| Setting {
                id: o.id.clone(),
                enabled: o.enabled,
                mode: o.current_mode.clone(),
                scale: o.scale,
                transform: o.transform.clone(),
                x: o.x,
                y: o.y,
                vrr: o.vrr.clone(),
            })
            .collect(),
        mirror_groups: Vec::new(),
    }
}
/// The profile key is a multiset (not a set): identical monitors must not collapse.
pub fn profile_key(outputs: &[Output]) -> String {
    let mut ids: Vec<_> = outputs.iter().map(|o| &o.identity).collect();
    ids.sort();
    serde_json::to_string(&ids).expect("strings serialize")
}

pub fn dimensions(s: &Setting, o: &Output) -> Result<(i32, i32), String> {
    if !s.scale.is_finite() || !(0.25..=4.0).contains(&s.scale) {
        return Err("scale outside 0.25..4".into());
    }
    let mode = o
        .modes
        .iter()
        .find(|m| m.id == s.mode)
        .ok_or("mode is not advertised")?;
    let swapped = match s.transform.as_str() {
        "normal" | "180" | "flipped" | "flipped-180" => false,
        "90" | "270" | "flipped-90" | "flipped-270" => true,
        _ => return Err("unknown transform".into()),
    };
    let (w, h) = if swapped {
        (mode.height, mode.width)
    } else {
        (mode.width, mode.height)
    };
    if w <= 0 || h <= 0 || mode.refresh_mhz <= 0 {
        return Err("invalid mode dimensions".into());
    }
    Ok((
        (f64::from(w) / s.scale).round() as i32,
        (f64::from(h) / s.scale).round() as i32,
    ))
}

pub fn validate(mut layout: Layout, outputs: &[Output]) -> Result<Layout, String> {
    let mut followers = BTreeMap::new();
    let mut members = BTreeSet::new();
    for group in &layout.mirror_groups {
        if group.len() < 2 {
            return Err("a mirror group needs a source and a follower".into());
        }
        for id in group {
            if !members.insert(id.clone()) {
                return Err("mirror groups must be disjoint".into());
            }
            let setting = layout
                .outputs
                .iter()
                .find(|s| &s.id == id && s.enabled)
                .ok_or("mirror member must be connected and enabled")?;
            if setting.vrr != "off" {
                return Err("VRR must be off within a mirror group".into());
            }
        }
        for id in group.iter().skip(1) {
            followers.insert(id.clone(), group[0].clone());
        }
    }
    if followers.contains_key(&layout.primary) {
        return Err("primary must be a logical source, not a mirror follower".into());
    }
    if outputs.len() > 64 || layout.outputs.len() != outputs.len() {
        return Err("layout must name every connected output once".into());
    }
    let mut seen = BTreeSet::new();
    let mut boxes = Vec::new();
    for s in &layout.outputs {
        if !seen.insert(&s.id) {
            return Err("duplicate output".into());
        }
        let o = outputs.iter().find(|o| o.id == s.id).ok_or("obsolete output")?;
        // Validate disabled settings too; they must remain safe to enable later.
        let (w, h) = if !s.enabled
            && s.mode.is_empty()
            && o.modes.is_empty()
            && s.scale.is_finite()
            && (0.25..=4.0).contains(&s.scale)
            && matches!(
                s.transform.as_str(),
                "normal" | "90" | "180" | "270" | "flipped" | "flipped-90" | "flipped-180" | "flipped-270"
            ) {
            (0, 0)
        } else {
            dimensions(s, o)?
        };
        if !matches!(s.vrr.as_str(), "off" | "on" | "fullscreen") || (s.enabled && s.vrr != "off" && !o.vrr_supported) {
            return Err("VRR is not supported".into());
        }
        if s.enabled && !followers.contains_key(&s.id) {
            // Leave headroom for renderer arithmetic and union rectangles, as well as i32.
            if s.x.abs_diff(0) > 1_000_000 || s.y.abs_diff(0) > 1_000_000 {
                return Err("position outside supported desktop".into());
            }
            boxes.push((s.x as i64, s.y as i64, s.x as i64 + w as i64, s.y as i64 + h as i64));
        }
    }
    if boxes.is_empty() {
        return Err("cannot disable the last output".into());
    }
    if !layout.outputs.iter().any(|s| s.id == layout.primary && s.enabled) {
        return Err("primary must be enabled".into());
    }
    let mut edges = vec![Vec::new(); boxes.len()];
    for (i, &(l, t, r, b)) in boxes.iter().enumerate() {
        for (j, &(ll, tt, rr, bb)) in boxes.iter().enumerate().take(i) {
            let x = r.min(rr) - l.max(ll);
            let y = b.min(bb) - t.max(tt);
            if x > 0 && y > 0 {
                return Err("outputs overlap".into());
            }
            if (x == 0 && y > 0) || (y == 0 && x > 0) {
                edges[i].push(j);
                edges[j].push(i);
            }
        }
    }
    let mut reached = BTreeSet::new();
    let mut stack = vec![0];
    while let Some(i) = stack.pop() {
        if reached.insert(i) {
            stack.extend(&edges[i]);
        }
    }
    if reached.len() != boxes.len() {
        return Err("outputs must touch along an edge".into());
    }
    let locations: BTreeMap<_, _> = layout
        .outputs
        .iter()
        .map(|s| (s.id.clone(), (s.x, s.y)))
        .collect();
    for setting in &mut layout.outputs {
        if let Some(source) = followers.get(&setting.id) {
            let (x, y) = locations[source];
            setting.x = x;
            setting.y = y;
        }
    }
    layout.outputs.sort_by(|a, b| a.id.cmp(&b.id));
    for group in &mut layout.mirror_groups {
        group[1..].sort();
    }
    layout.mirror_groups.sort_by(|a, b| a[0].cmp(&b[0]));
    Ok(layout)
}

/// Index of the best advertised mode: the native resolution (the EDID-preferred
/// mode's size; failing that, the largest advertised size) at the highest refresh
/// rate offered for that size. A monitor whose preferred mode is 2560x1440@60 but
/// which also advertises 2560x1440@165 comes up at 165, not 60. Interlaced modes
/// never beat a progressive mode of the same size (their field rate masquerades
/// as a high refresh); they are used only when no progressive mode of that size
/// exists. Pure over plain tuples so the DRM backend and this model share it:
/// `(width, height, refresh_mhz, preferred, interlaced)`.
pub fn best_mode_index(modes: &[(i32, i32, i32, bool, bool)]) -> Option<usize> {
    let valid = |m: &(i32, i32, i32, bool, bool)| m.0 > 0 && m.1 > 0 && m.2 > 0;
    let largest = modes
        .iter()
        .filter(|m| valid(m))
        .max_by_key(|m| (i64::from(m.0) * i64::from(m.1), m.0))
        .map(|m| (m.0, m.1))?;
    // A preferred mode far below the largest advertised size is a
    // compatibility mode (a 4K TV preferring 1080p), not the native panel.
    let native = modes
        .iter()
        .find(|m| m.3 && valid(m))
        .map(|m| (m.0, m.1))
        .filter(|&(w, h)| {
            i64::from(w) * i64::from(h) * 2 >= i64::from(largest.0) * i64::from(largest.1)
        })
        .unwrap_or(largest);
    let at_native: Vec<usize> = modes
        .iter()
        .enumerate()
        .filter(|(_, m)| valid(m) && (m.0, m.1) == native)
        .map(|(i, _)| i)
        .collect();
    let progressive: Vec<usize> = at_native.iter().copied().filter(|&i| !modes[i].4).collect();
    let pool = if progressive.is_empty() { &at_native } else { &progressive };
    pool.iter()
        .copied()
        .max_by_key(|&i| (modes[i].2, modes[i].3))
}

pub fn best_mode(modes: &[Mode]) -> Option<&Mode> {
    let tuples: Vec<_> = modes
        .iter()
        .map(|m| (m.width, m.height, m.refresh_mhz, m.preferred, false))
        .collect();
    best_mode_index(&tuples).map(|i| &modes[i])
}

/// What auto-detection chose for one output, and why. Logged and exposed over
/// IPC so "auto" is never a mystery value.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoChoice {
    pub mode: String,
    pub scale: f64,
    /// Real DPI from the EDID physical size, when that size was plausible.
    pub dpi: Option<f64>,
    pub reason: &'static str,
}

/// The auto scale for a mode on a panel of the given physical size.
///
/// With a plausible EDID size the scale follows real DPI: floor to the quarter
/// step of `dpi / reference` (down, never up — the density alone must ask for
/// the larger size), clamped to 1.0..=3.0. The reference is 96 DPI for
/// external panels but 140 for internal ones: a laptop panel is viewed closer
/// and its native logical size is the size its owner bought — at 96 a plain
/// 14" 1080p laptop (157 DPI) auto-scaled to 1.5, a 1280x720 desktop that
/// "doesn't fit" (2.3 regression, owner-reported). At 140 internal 13-15.6"
/// 1080p lands at 1.0, 14" 2880x1800 at 1.5, 15.6" 4K at 2.0; external
/// numbers are unchanged: 27" 4K at 1.5 (2560x1440 logical), 32" 4K at 1.25,
/// 24" 1080p and a 55" 4K TV at 1.0. Very large panels are
/// viewed from across the room, so the scale is capped by diagonal (a lying
/// EDID on a TV must not produce a 3.0 living-room desktop).
///
/// TVs and cheap panels lie about millimetres (0, a 16:9 assumption, a size
/// from another model). The size is distrusted when it is missing, out of
/// range, its aspect disagrees with the mode's, or the horizontal and
/// vertical DPI disagree; then a resolution heuristic is used instead
/// (internal panels are laptop-dense, external 4K of unknown size is most
/// often a desk monitor or a TV, so 1.25 splits the difference).
pub fn auto_scale(
    mode_width: i32,
    mode_height: i32,
    physical_width_mm: i32,
    physical_height_mm: i32,
    internal: bool,
) -> (f64, Option<f64>, &'static str) {
    let plausible = (100..=3000).contains(&physical_width_mm)
        && (50..=2000).contains(&physical_height_mm)
        && mode_width > 0
        && mode_height > 0;
    if plausible {
        // Some panels report millimetres in landscape orientation while the
        // native mode is portrait (or the reverse): if swapping the axes is
        // what makes the aspects agree, the size is still usable.
        let (physical_width_mm, physical_height_mm) = {
            let aspect_mm = f64::from(physical_width_mm) / f64::from(physical_height_mm);
            let aspect_px = f64::from(mode_width) / f64::from(mode_height);
            let agree = |a: f64, b: f64| (0.8..=1.25).contains(&(a / b));
            if !agree(aspect_mm, aspect_px) && agree(1.0 / aspect_mm, aspect_px) {
                (physical_height_mm, physical_width_mm)
            } else {
                (physical_width_mm, physical_height_mm)
            }
        };
        let dpi_x = f64::from(mode_width) * 25.4 / f64::from(physical_width_mm);
        let dpi_y = f64::from(mode_height) * 25.4 / f64::from(physical_height_mm);
        let aspect_mm = f64::from(physical_width_mm) / f64::from(physical_height_mm);
        let aspect_px = f64::from(mode_width) / f64::from(mode_height);
        let agree = |a: f64, b: f64| (0.8..=1.25).contains(&(a / b));
        if agree(dpi_x, dpi_y) && agree(aspect_mm, aspect_px) {
            let dpi = (dpi_x + dpi_y) / 2.0;
            if dpi.is_finite() && (40.0..=400.0).contains(&dpi) {
                let reference_dpi = if internal { 140.0 } else { 96.0 };
                // The epsilon keeps an exact step (192 dpi = 2.0) from flooring below.
                let mut scale = ((dpi / reference_dpi * 4.0 + 1e-9).floor() / 4.0).clamp(1.0, 3.0);
                let diagonal_mm = f64::from(physical_width_mm).hypot(f64::from(physical_height_mm));
                let cap = if diagonal_mm >= 1300.0 {
                    1.25
                } else if diagonal_mm >= 1000.0 {
                    1.5
                } else {
                    3.0
                };
                if scale > cap {
                    scale = cap;
                    return (scale, Some(dpi), "edid-dpi, capped for a large far-viewed panel");
                }
                return (scale, Some(dpi), "edid-dpi");
            }
        }
    }
    let longest = mode_width.max(mode_height);
    let scale = if internal {
        if longest >= 3840 {
            2.0
        } else if longest >= 2880 {
            1.75
        } else if longest >= 2560 {
            1.5
        } else {
            1.0
        }
    } else if longest >= 5120 && mode_height >= 2160 {
        2.0
    } else if longest >= 3840 {
        1.25
    } else {
        1.0
    };
    (scale, None, "resolution fallback (no plausible EDID size)")
}

/// The auto choice for one output: best mode, and the scale for that mode.
pub fn auto_choice(o: &Output) -> Option<AutoChoice> {
    let mode = best_mode(&o.modes)?;
    if o.connector == "winit" {
        // Nested dev window: no physical panel, no auto scale surprises.
        return Some(AutoChoice {
            mode: mode.id.clone(),
            scale: 1.0,
            dpi: None,
            reason: "nested window",
        });
    }
    let (scale, dpi, reason) = auto_scale(
        mode.width,
        mode.height,
        o.physical_width_mm,
        o.physical_height_mm,
        o.internal,
    );
    Some(AutoChoice {
        mode: mode.id.clone(),
        scale,
        dpi,
        reason,
    })
}

pub fn default_layout(outputs: &[Output]) -> Layout {
    let mut sorted: Vec<_> = outputs.iter().collect();
    sorted.sort_by_key(|o| (!o.internal, &o.identity, &o.id));
    let mut layout = Layout::default();
    let mut x = 0;
    for o in sorted {
        let Some(auto) = auto_choice(o) else {
            layout.outputs.push(Setting {
                id: o.id.clone(),
                enabled: false,
                mode: String::new(),
                scale: 1.0,
                transform: "normal".into(),
                x: 0,
                y: 0,
                vrr: "off".into(),
            });
            continue;
        };
        let s = Setting {
            id: o.id.clone(),
            enabled: true,
            mode: auto.mode,
            scale: auto.scale,
            transform: "normal".into(),
            x,
            y: 0,
            vrr: "off".into(),
        };
        x += dimensions(&s, o).map(|d| d.0).unwrap_or(0);
        if layout.primary.is_empty() {
            layout.primary = o.id.clone();
        }
        layout.outputs.push(s);
    }
    layout
}

/// One output's explicit choices from one config layer. `None` is "not set
/// here" — the whole point: a layer that sets only `mode` must not reset the
/// auto scale to a default, and a shipped default must not block auto.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Choice {
    pub enabled: Option<bool>,
    /// (width, height, refresh mHz if given), already parsed.
    pub mode: Option<(i32, i32, Option<i32>)>,
    pub scale: Option<f64>,
    pub position: Option<(i32, i32)>,
    pub transform: Option<String>,
    pub vrr: Option<String>,
}

/// Per-field provenance of a resolved layout: output id -> field -> source
/// ("auto", "profile", "settings", "hyalo.toml", "remembered", "shipped").
pub type Sources = BTreeMap<String, BTreeMap<String, &'static str>>;

fn advertised_mode(o: &Output, want: (i32, i32, Option<i32>)) -> Option<&Mode> {
    let same_size: Vec<&Mode> = o
        .modes
        .iter()
        .filter(|m| m.width == want.0 && m.height == want.1 && m.refresh_mhz > 0)
        .collect();
    match want.2 {
        // An exact refresh the display does not advertise is not silently
        // rounded to another one; the field falls through to the next tier.
        Some(r) => same_size
            .into_iter()
            .filter(|m| (m.refresh_mhz - r).abs() <= 500)
            .min_by_key(|m| (m.refresh_mhz - r).abs()),
        None => same_size.into_iter().max_by_key(|m| m.refresh_mhz),
    }
}

/// Resolve the layout for the connected outputs, per field, highest tier wins:
///
///   Settings profile (locked fields) > per-display remembered Settings choice
///   > settings file > user hyalo.toml > auto-detected > shipped defaults.
///
/// Auto fills only fields no tier above it set. The auto scale is computed
/// for the finally-chosen mode, so a user who set only the mode still gets a
/// scale that fits it, and a user who set only the scale keeps it at any mode.
/// Positions without an explicit choice are repacked from the resolved logical
/// sizes; if explicit positions end up overlapping or detached (a scale/mode
/// change since they were chosen), the row is reflowed rather than refusing
/// the whole layout. Mirror groups and primary come from the profile only.
/// The layout as it was before a topology change, by stable identity.
/// Seeding from it means plugging in a second display does not rearrange
/// the first: its whole in-force setting (mode/scale/transform/vrr as well
/// as position/enabled/primary) stands, the new display is auto-placed
/// beside it. Explicit tiers above the seed still win per field. Only used
/// when no profile matches the new set.
#[derive(Debug, Default, Clone)]
pub struct Seed {
    pub settings: BTreeMap<String, Setting>,
    pub primary: Option<String>,
}

#[allow(clippy::too_many_arguments)]
/// A recalled profile: layout, locked fields per identity, primary locked.
pub type ProfileRecall = (Layout, BTreeMap<String, Vec<String>>, bool);

#[cfg(test)]
pub fn resolve(
    outputs: &[Output],
    profile: Option<&ProfileRecall>,
    remembered: &BTreeMap<String, Remembered>,
    settings: &BTreeMap<String, Choice>,
    user: &BTreeMap<String, Choice>,
    shipped: &BTreeMap<String, Choice>,
) -> (Layout, Sources) {
    resolve_seeded(outputs, profile, remembered, settings, user, shipped, &Seed::default())
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_seeded(
    outputs: &[Output],
    profile: Option<&ProfileRecall>,
    remembered: &BTreeMap<String, Remembered>,
    settings: &BTreeMap<String, Choice>,
    user: &BTreeMap<String, Choice>,
    shipped: &BTreeMap<String, Choice>,
    seed: &Seed,
) -> (Layout, Sources) {
    let auto = default_layout(outputs);
    let mut layout = auto.clone();
    let mut sources: Sources = BTreeMap::new();
    let mut explicit_position: BTreeSet<String> = BTreeSet::new();
    // Tiers below the profile, lowest first; each overwrites per field.
    let tiers: [(&BTreeMap<String, Choice>, &'static str); 3] =
        [(shipped, "shipped"), (user, "hyalo.toml"), (settings, "settings")];
    for s in &mut layout.outputs {
        let Some(o) = outputs.iter().find(|o| o.id == s.id) else {
            continue;
        };
        let src = sources.entry(s.id.clone()).or_default();
        for field in ["enabled", "mode", "scale", "position", "transform", "vrr"] {
            src.insert(field.into(), "auto");
        }
        let auto_mode = s.mode.clone();
        if profile.is_none()
            && let Some(prev) = seed.settings.get(&o.identity)
        {
            s.enabled = prev.enabled && !o.modes.is_empty();
            s.x = prev.x;
            s.y = prev.y;
            explicit_position.insert(s.id.clone());
            src.insert("enabled".into(), "previous");
            src.insert("position".into(), "previous");
            // The rest of the in-force setting stands too: seeding only
            // position let auto re-decide scale/mode on hotplug, so plugging
            // in a display could resize the existing one (and every position
            // computed from its logical size). This was invisible while the
            // auto scale happened to equal the in-force one; the internal
            // 140-DPI reference (2.3.2) exposed it. Tiers below still
            // overwrite per field, so an explicit choice always wins.
            if o.modes.iter().any(|m| m.id == prev.mode) {
                s.mode = prev.mode.clone();
                src.insert("mode".into(), "previous");
            }
            if prev.scale.is_finite() && (0.25..=4.0).contains(&prev.scale) {
                s.scale = prev.scale;
                src.insert("scale".into(), "previous");
            }
            if matches!(
                prev.transform.as_str(),
                "normal" | "90" | "180" | "270" | "flipped" | "flipped-90" | "flipped-180" | "flipped-270"
            ) {
                s.transform = prev.transform.clone();
                src.insert("transform".into(), "previous");
            }
            if matches!(prev.vrr.as_str(), "off" | "on" | "fullscreen") {
                s.vrr = prev.vrr.clone();
                src.insert("vrr".into(), "previous");
            }
        }
        // Shipped values are defaults, not user choices: they may fill fields
        // auto does not decide (enabled/transform/vrr/position), but auto mode
        // and scale win over them — except Virtual-* connectors, where the
        // shipped mode is a deliberate VM cap, not a preference.
        for (choices, name) in tiers {
            let Some(c) = choices.get(&o.connector) else {
                continue;
            };
            if let Some(v) = c.enabled {
                s.enabled = v;
                src.insert("enabled".into(), name);
            }
            if let Some(want) = c.mode
                && (name != "shipped" || o.connector.starts_with("Virtual-"))
                && let Some(m) = advertised_mode(o, want)
            {
                s.mode = m.id.clone();
                src.insert("mode".into(), name);
            }
            if let Some(v) = c.scale
                && name != "shipped"
                && v.is_finite()
                && (0.25..=4.0).contains(&v)
            {
                s.scale = v;
                src.insert("scale".into(), name);
            }
            if let Some(v) = c.position {
                s.x = v.0;
                s.y = v.1;
                explicit_position.insert(s.id.clone());
                src.insert("position".into(), name);
            }
            if let Some(v) = &c.transform {
                s.transform = v.clone();
                src.insert("transform".into(), name);
            }
            if let Some(v) = &c.vrr {
                s.vrr = v.clone();
                src.insert("vrr".into(), name);
            }
        }
        // The per-display Settings choice, keyed by stable identity so the
        // same TV keeps its settings on another port.
        let remembered_entry = remembered.get(&o.identity).or_else(|| {
            // Identical monitors gain a :port suffix only while paired; a
            // choice made while one was alone is stored under the bare
            // identity and still applies.
            let bare = o.identity.rsplit_once(':').map(|(b, _)| b)?;
            remembered.get(bare)
        });
        if let Some(r) = remembered_entry {
            if let Some(mode_id) = &r.mode
                && o.modes.iter().any(|m| &m.id == mode_id)
            {
                s.mode = mode_id.clone();
                src.insert("mode".into(), "remembered");
            }
            if let Some(v) = r.scale
                && v.is_finite()
                && (0.25..=4.0).contains(&v)
            {
                s.scale = v;
                src.insert("scale".into(), "remembered");
            }
            if let Some(v) = &r.transform {
                s.transform = v.clone();
                src.insert("transform".into(), "remembered");
            }
            if let Some(v) = &r.vrr {
                s.vrr = v.clone();
                src.insert("vrr".into(), "remembered");
            }
        }
        if s.mode != auto_mode && src["scale"] == "auto" {
            // The mode is the user's; the scale is still auto's to fit to it.
            if let Some(m) = o.modes.iter().find(|m| m.id == s.mode) {
                s.scale = auto_scale(
                    m.width,
                    m.height,
                    o.physical_width_mm,
                    o.physical_height_mm,
                    o.internal,
                )
                .0;
            }
        }
    }
    if let Some((profile_layout, locked, primary_locked)) = profile {
        if *primary_locked {
            layout.primary = profile_layout.primary.clone();
        }
        layout.mirror_groups = profile_layout.mirror_groups.clone();
        for s in &mut layout.outputs {
            let Some(p) = profile_layout.outputs.iter().find(|p| p.id == s.id) else {
                continue;
            };
            let Some(o) = outputs.iter().find(|o| o.id == s.id) else {
                continue;
            };
            let fields = locked.get(&o.identity);
            // A profile saved before provenance existed has no locked list:
            // every field was explicitly confirmed then, so all stay locked.
            let is_locked = |field: &str| fields.is_none_or(|f| f.iter().any(|x| x == field));
            let src = sources.entry(s.id.clone()).or_default();
            // Every field is provenance-checked, not just mode/scale: a
            // field the user did not choose at confirm time stays with the
            // tiers below (or auto), so editing hyalo.toml later still works.
            if is_locked("enabled") {
                s.enabled = p.enabled && !o.modes.is_empty();
                src.insert("enabled".into(), "profile");
            }
            if is_locked("position") {
                s.x = p.x;
                s.y = p.y;
                explicit_position.insert(s.id.clone());
                src.insert("position".into(), "profile");
            }
            if is_locked("transform")
                && matches!(
                    p.transform.as_str(),
                    "normal" | "90" | "180" | "270" | "flipped" | "flipped-90" | "flipped-180" | "flipped-270"
                )
            {
                s.transform = p.transform.clone();
                src.insert("transform".into(), "profile");
            }
            if is_locked("vrr") && matches!(p.vrr.as_str(), "off" | "on" | "fullscreen") {
                s.vrr = p.vrr.clone();
                src.insert("vrr".into(), "profile");
            }
            if is_locked("mode") && o.modes.iter().any(|m| m.id == p.mode) {
                s.mode = p.mode.clone();
                src.insert("mode".into(), "profile");
            }
            if is_locked("scale") && p.scale.is_finite() && (0.25..=4.0).contains(&p.scale) {
                s.scale = p.scale;
                src.insert("scale".into(), "profile");
            } else if src["scale"] == "auto"
                && let Some(m) = o.modes.iter().find(|m| m.id == s.mode)
            {
                s.scale = auto_scale(
                    m.width,
                    m.height,
                    o.physical_width_mm,
                    o.physical_height_mm,
                    o.internal,
                )
                .0;
            }
        }
    }
    if profile.is_none()
        && let Some(primary_identity) = &seed.primary
        && let Some(o) = outputs.iter().find(|o| &o.identity == primary_identity)
        && layout.outputs.iter().any(|s| s.id == o.id && s.enabled)
    {
        layout.primary = o.id.clone();
    }
    // A mirror group whose members no longer all exist/enabled (a mode list
    // vanished) dissolves instead of refusing the whole layout; a group the
    // user can still use is never auto's to break.
    layout.mirror_groups.retain(|group| {
        group.len() >= 2
            && group.iter().all(|id| {
                layout.outputs.iter().any(|s| &s.id == id && s.enabled)
            })
    });
    // VRR asked for on a panel that does not support it turns off rather
    // than refusing the desktop.
    for s in &mut layout.outputs {
        if s.vrr != "off"
            && outputs
                .iter()
                .find(|o| o.id == s.id)
                .is_some_and(|o| !o.vrr_supported)
        {
            s.vrr = "off".into();
            if let Some(src) = sources.get_mut(&s.id) {
                src.insert("vrr".into(), "auto");
            }
        }
    }
    // Mirror members share the source's rectangle and cannot use VRR.
    let followers: BTreeSet<String> = layout
        .mirror_groups
        .iter()
        .flat_map(|g| g.iter().skip(1).cloned())
        .collect();
    for s in &mut layout.outputs {
        if layout.mirror_groups.iter().flatten().any(|id| id == &s.id) && s.vrr != "off" {
            s.vrr = "off".into();
            if let Some(src) = sources.get_mut(&s.id) {
                src.insert("vrr".into(), "auto");
            }
        }
    }
    // Never resolve to a desktop with nothing on it: if every tier disabled
    // everything (or the only enabled output has no modes), the auto primary
    // comes back. A user disabling one output of several is untouched.
    if !layout.outputs.iter().any(|s| s.enabled)
        && let Some(s) = layout
            .outputs
            .iter_mut()
            .find(|s| outputs.iter().any(|o| o.id == s.id && !o.modes.is_empty()))
    {
        s.enabled = true;
        if let Some(src) = sources.get_mut(&s.id) {
            src.insert("enabled".into(), "auto");
        }
    }
    if !layout.outputs.iter().any(|s| s.id == layout.primary && s.enabled) {
        layout.primary = layout
            .outputs
            .iter()
            .find(|s| s.enabled)
            .map(|s| s.id.clone())
            .unwrap_or_default();
    }
    repack_positions(outputs, &mut layout, &explicit_position, &followers);
    if validate(layout.clone(), outputs).is_err() {
        // Explicit positions no longer fit the resolved sizes (the scale or
        // mode changed since they were chosen): reflow the row in the order
        // the user arranged it instead of refusing the layout outright.
        reflow_positions(outputs, &mut layout, &followers);
        for s in &layout.outputs {
            if s.enabled
                && !followers.contains(&s.id)
                && let Some(src) = sources.get_mut(&s.id)
            {
                src.insert("position".into(), "auto");
            }
        }
    }
    (layout, sources)
}

/// Place outputs without an explicit position to the right of the placed
/// ones, in auto order, using resolved logical sizes.
fn repack_positions(
    outputs: &[Output],
    layout: &mut Layout,
    explicit: &BTreeSet<String>,
    followers: &BTreeSet<String>,
) {
    // Placed rectangles: explicit positions first, then each auto output as
    // it is placed. An auto output goes right of or below a placed one —
    // whichever touches without overlapping — so a stacked explicit
    // arrangement stays stacked instead of being flattened into a row.
    let mut placed: Vec<(i32, i32, i32, i32)> = layout
        .outputs
        .iter()
        .filter(|s| s.enabled && explicit.contains(&s.id) && !followers.contains(&s.id))
        .filter_map(|s| {
            let o = outputs.iter().find(|o| o.id == s.id)?;
            dimensions(s, o).ok().map(|d| (s.x, s.y, d.0, d.1))
        })
        .collect();
    for s in &mut layout.outputs {
        if !s.enabled || explicit.contains(&s.id) || followers.contains(&s.id) {
            continue;
        }
        let Some(o) = outputs.iter().find(|o| o.id == s.id) else {
            continue;
        };
        let Ok(d) = dimensions(s, o) else {
            continue;
        };
        let overlaps = |x: i32, y: i32, placed: &[(i32, i32, i32, i32)]| {
            placed.iter().any(|&(px, py, pw, ph)| {
                x < px + pw && px < x + d.0 && y < py + ph && py < y + d.1
            })
        };
        // Right-of first (the usual side-by-side), then below.
        let mut candidates: Vec<(u8, i32, i32)> = Vec::new();
        for &(px, py, pw, ph) in &placed {
            candidates.push((0, px + pw, py));
            candidates.push((1, px, py + ph));
        }
        candidates.sort();
        let (x, y) = candidates
            .into_iter()
            .map(|(_, x, y)| (x, y))
            .find(|&(x, y)| !overlaps(x, y, &placed))
            .unwrap_or_else(|| {
                (
                    placed.iter().map(|&(px, _, pw, _)| px + pw).max().unwrap_or(0),
                    0,
                )
            });
        s.x = x;
        s.y = y;
        placed.push((x, y, d.0, d.1));
    }
}

fn reflow_positions(outputs: &[Output], layout: &mut Layout, followers: &BTreeSet<String>) {
    // Preserve the user's row structure: outputs that shared a row stay in
    // it, rows stack in order. Only the spacing is recomputed.
    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut order: Vec<usize> = (0..layout.outputs.len())
        .filter(|&i| layout.outputs[i].enabled && !followers.contains(&layout.outputs[i].id))
        .collect();
    order.sort_by_key(|&i| (layout.outputs[i].y, layout.outputs[i].x));
    for i in order {
        let y = layout.outputs[i].y;
        match rows.last_mut() {
            Some(row)
                if row.iter().any(|&j| {
                    let s = &layout.outputs[j];
                    let h = outputs
                        .iter()
                        .find(|o| o.id == s.id)
                        .and_then(|o| dimensions(s, o).ok())
                        .map_or(0, |d| d.1);
                    y >= s.y && y < s.y + h
                }) =>
            {
                row.push(i)
            }
            _ => rows.push(vec![i]),
        }
    }
    let mut y = 0;
    for row in rows {
        let mut x = 0;
        let mut row_h = 0;
        for i in row {
            let s = &mut layout.outputs[i];
            s.x = x;
            s.y = y;
            if let Some(o) = outputs.iter().find(|o| o.id == s.id)
                && let Ok(d) = dimensions(s, o)
            {
                x += d.0;
                row_h = row_h.max(d.1);
            }
        }
        y += row_h;
    }
}

/// Reflow a layout's positions into rows (legacy IPC scale/mode changes that
/// would otherwise overlap neighbours).
pub fn reflow(outputs: &[Output], layout: &mut Layout, followers: &BTreeSet<String>) {
    reflow_positions(outputs, layout, followers);
}

/// The fields of one display the user actually chose in Settings, keyed by
/// stable identity. Only fields that differed from the resolved-without-this-
/// choice baseline are stored, so an auto value is never frozen into a user
/// choice: reset the choice and auto takes over again. Position, enabled,
/// primary and mirroring are topology, not per-display, and live only in the
/// whole-layout profile.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remembered {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vrr: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profiles {
    pub version: u32,
    pub sets: BTreeMap<String, Layout>,
    /// Per-display Settings choices by stable identity, applied across
    /// topologies (the same TV alone, then beside the laptop).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub displays: BTreeMap<String, Remembered>,
    /// Which mode/scale fields of each stored layout the user locked, by
    /// profile key then identity. Absent for a profile saved before
    /// provenance existed: those fields were all explicitly confirmed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub locked: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    /// Whether the stored primary was the user's choice, by profile key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub primary_locked: BTreeMap<String, bool>,
}
impl Profiles {
    /// Remember a confirmed layout, with provenance. `before` is the layout
    /// in force before the preview. A field the user changed in the preview is theirs:
    /// locked in the profile and remembered per-display (mode/scale/
    /// transform/VRR). A field they did not touch keeps whatever provenance
    /// it had — earlier remembered choice or previously locked profile
    /// field — and is never newly frozen from auto/config values, nor does
    /// confirming one topology delete another topology's remembered choice.
    pub fn remember(
        &mut self,
        outputs: &[Output],
        layout: &Layout,
        before: &Layout,
        prev_locked: Option<&BTreeMap<String, Vec<String>>>,
        prev_primary_locked: bool,
    ) {
        let mirrored: BTreeSet<&str> = layout
            .mirror_groups
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        let mut locked: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for s in &layout.outputs {
            let Some(o) = outputs.iter().find(|o| o.id == s.id) else {
                continue;
            };
            let prev = before.outputs.iter().find(|b| b.id == s.id);
            let earlier = self.displays.get(&o.identity).cloned().unwrap_or_default();
            let prev_fields = prev_locked.and_then(|m| m.get(&o.identity));
            // A v1 profile has no locked entries at all: all fields locked.
            let was_locked = |field: &str| {
                prev_locked.is_some_and(|m| {
                    m.is_empty()
                        || prev_fields.is_some_and(|f| f.iter().any(|x| x == field))
                })
            };
            let mut fields = Vec::new();
            let mut remembered = earlier.clone();
            // mode
            if prev.is_none_or(|b| b.mode != s.mode) {
                fields.push("mode".to_string());
                remembered.mode = Some(s.mode.clone());
            } else if was_locked("mode")
                || earlier.mode.as_deref() == Some(s.mode.as_str())
            {
                fields.push("mode".to_string());
            }
            // scale
            if prev.is_none_or(|b| (b.scale - s.scale).abs() > f64::EPSILON) {
                fields.push("scale".to_string());
                remembered.scale = Some(s.scale);
            } else if was_locked("scale")
                || earlier.scale.is_some_and(|v| (v - s.scale).abs() <= f64::EPSILON)
            {
                fields.push("scale".to_string());
            }
            // transform (explicit "normal" is a choice too)
            if prev.is_none_or(|b| b.transform != s.transform) {
                fields.push("transform".to_string());
                remembered.transform = Some(s.transform.clone());
            } else if was_locked("transform")
                || earlier.transform.as_deref() == Some(s.transform.as_str())
            {
                fields.push("transform".to_string());
            }
            // VRR, unless mirroring forced it off in this layout: that is
            // not the user un-choosing VRR, so the remembered choice stands.
            if !mirrored.contains(s.id.as_str()) {
                if prev.is_none_or(|b| b.vrr != s.vrr) {
                    fields.push("vrr".to_string());
                    remembered.vrr = Some(s.vrr.clone());
                } else if was_locked("vrr")
                    || earlier.vrr.as_deref() == Some(s.vrr.as_str())
                {
                    fields.push("vrr".to_string());
                }
            } else if was_locked("vrr") {
                fields.push("vrr".to_string());
            }
            // enabled / position: topology fields, profile-only.
            if prev.is_none_or(|b| b.enabled != s.enabled) || was_locked("enabled") {
                fields.push("enabled".to_string());
            }
            if prev.is_none_or(|b| (b.x, b.y) != (s.x, s.y)) || was_locked("position") {
                fields.push("position".to_string());
            }
            locked.insert(o.identity.clone(), fields);
            if remembered == Remembered::default() {
                self.displays.remove(&o.identity);
            } else {
                self.displays.insert(o.identity.clone(), remembered);
            }
        }
        let primary_locked = layout.primary != before.primary || prev_primary_locked;
        // Persist stable identities; the bus ids are scoped to a connection epoch.
        let mut layout = layout.clone();
        for id in layout.mirror_groups.iter_mut().flatten() {
            if let Some(o) = outputs.iter().find(|o| o.id == *id) {
                *id = o.identity.clone();
            }
        }
        for s in &mut layout.outputs {
            if let Some(o) = outputs.iter().find(|o| o.id == s.id) {
                if layout.primary == s.id {
                    layout.primary = o.identity.clone();
                }
                s.id = o.identity.clone();
            }
        }
        self.version = 2;
        let key = profile_key(outputs);
        self.locked.insert(key.clone(), locked);
        self.primary_locked.insert(key.clone(), primary_locked);
        self.sets.insert(key, layout);
    }
    pub fn recall(&self, outputs: &[Output]) -> Option<Layout> {
        self.recall_locked(outputs).map(|(l, _, _)| l)
    }
    /// The stored layout for this exact set of displays, with the locked
    /// mode/scale fields per identity. Unlike the old recall this does not
    /// validate the whole layout against today's modes: `resolve` re-checks
    /// per field, so one vanished mode no longer discards every choice.
    pub fn recall_locked(
        &self,
        outputs: &[Output],
    ) -> Option<ProfileRecall> {
        let key = profile_key(outputs);
        let mut l = self.sets.get(&key)?.clone();
        // Identical monitors share an identity base and are disambiguated by
        // port in inventory; match each stored entry to a distinct output.
        let mut used: BTreeSet<String> = BTreeSet::new();
        let map_id = |identity: &str, used: &mut BTreeSet<String>| -> Option<String> {
            let o = outputs
                .iter()
                .find(|o| o.identity == identity && !used.contains(&o.id))?;
            used.insert(o.id.clone());
            Some(o.id.clone())
        };
        for s in &mut l.outputs {
            let identity = s.id.clone();
            s.id = map_id(&identity, &mut used)?;
            if l.primary == identity {
                l.primary = s.id.clone();
            }
        }
        let mut group_used: BTreeSet<String> = BTreeSet::new();
        for id in l.mirror_groups.iter_mut().flatten() {
            *id = map_id(id, &mut group_used)?;
        }
        let locked = self.locked.get(&key).cloned().unwrap_or_default();
        // No provenance entry at all is a v1 profile: primary was confirmed.
        let primary_locked = self.primary_locked.get(&key).copied().unwrap_or(true);
        Some((l, locked, primary_locked))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub fn output(id: &str, internal: bool, w: i32, h: i32) -> Output {
        Output {
            id: id.into(),
            identity: format!("identity-{id}"),
            connector: id.into(),
            internal,
            enabled: true,
            powered: true,
            make: "Test".into(),
            model: "Panel".into(),
            serial: id.into(),
            physical_width_mm: 0,
            physical_height_mm: 0,
            modes: vec![Mode {
                id: format!("{w}x{h}@60000"),
                width: w,
                height: h,
                refresh_mhz: 60000,
                preferred: true,
            }],
            current_mode: format!("{w}x{h}@60000"),
            scale: 1.0,
            transform: "normal".into(),
            x: 0,
            y: 0,
            vrr_supported: false,
            vrr: "off".into(),
            vrr_enabled: false,
            number: 1,
        }
    }
    #[test]
    fn defaults_are_internal_first_top_aligned_and_order_independent() {
        let outputs = vec![output("z", false, 1920, 1080), output("a", true, 1600, 900)];
        let l = default_layout(&outputs);
        assert_eq!(l.primary, "a");
        assert_eq!(l.outputs[0].x, 0);
        assert_eq!(l.outputs[1].x, 1600);
        assert!(l.outputs.iter().all(|s| s.y == 0));
        assert!(validate(l.clone(), &outputs).is_ok());
        assert_eq!(l, default_layout(&[outputs[1].clone(), outputs[0].clone()]));
    }
    #[test]
    fn overlap_gap_and_corner_only_contact_are_rejected() {
        let outputs = vec![output("a", true, 100, 100), output("b", false, 100, 100)];
        for (x, y) in [(99, 0), (101, 0), (100, 100)] {
            let mut l = default_layout(&outputs);
            l.outputs[1].x = x;
            l.outputs[1].y = y;
            assert!(validate(l, &outputs).is_err(), "accepted ({x},{y})");
        }
    }
    #[test]
    fn different_heights_and_negative_origins_need_no_filled_bounding_box() {
        let outputs = vec![output("a", true, 100, 100), output("b", false, 100, 200)];
        let mut l = default_layout(&outputs);
        l.outputs[0].x = -100;
        l.outputs[1].x = 0;
        assert!(validate(l, &outputs).is_ok());
    }
    #[test]
    fn scaling_and_rotation_use_logical_extents() {
        let outputs = vec![output("a", true, 200, 100), output("b", false, 100, 100)];
        let mut l = default_layout(&outputs);
        l.outputs[0].scale = 2.0;
        l.outputs[0].transform = "90".into();
        l.outputs[1].x = 50;
        assert!(validate(l.clone(), &outputs).is_ok());
        l.outputs[1].x = 51;
        assert!(validate(l, &outputs).is_err());
    }
    #[test]
    fn last_output_and_disabled_primary_are_rejected() {
        let outputs = vec![output("a", true, 100, 100), output("b", false, 100, 100)];
        let mut l = default_layout(&outputs);
        l.outputs[0].enabled = false;
        assert!(validate(l.clone(), &outputs).is_err());
        l.primary = "b".into();
        assert!(validate(l.clone(), &outputs).is_ok());
        l.outputs[1].enabled = false;
        assert!(validate(l, &outputs).is_err());
    }
    #[test]
    fn complete_current_inventory_is_required() {
        let outputs = vec![output("a", true, 100, 100), output("b", false, 100, 100)];
        let l = default_layout(&outputs);
        let mut missing = l.clone();
        missing.outputs.pop();
        assert!(validate(missing, &outputs).is_err());
        let mut duplicate = l.clone();
        duplicate.outputs[1] = duplicate.outputs[0].clone();
        assert!(validate(duplicate, &outputs).is_err());
        let mut stale = l;
        stale.outputs[0].id = "old-epoch".into();
        assert!(validate(stale, &outputs).is_err());
    }
    #[test]
    fn invalid_numeric_values_modes_vrr_and_mirror_fail_before_application() {
        let outputs = vec![output("a", true, 100, 100)];
        let base = default_layout(&outputs);
        for scale in [f64::NAN, f64::INFINITY, 0.0, 4.1] {
            let mut l = base.clone();
            l.outputs[0].scale = scale;
            assert!(validate(l, &outputs).is_err());
        }
        let mut l = base.clone();
        l.outputs[0].x = i32::MIN;
        assert!(validate(l, &outputs).is_err());
        let mut l = base.clone();
        l.outputs[0].mode = "not-advertised".into();
        assert!(validate(l, &outputs).is_err());
        let mut l = base.clone();
        l.outputs[0].vrr = "on".into();
        assert!(validate(l, &outputs).is_err());
        let mut l = base;
        l.mirror_groups = vec![vec!["a".into()]];
        assert!(validate(l, &outputs).is_err());
    }
    #[test]
    fn mirror_uses_one_logical_rectangle_and_keeps_native_modes() {
        let outputs = vec![
            output("a", true, 1920, 1080),
            output("b", false, 1024, 768),
            output("c", false, 800, 600),
        ];
        let mut layout = default_layout(&outputs);
        layout.mirror_groups = vec![vec!["a".into(), "b".into()]];
        layout.outputs[1].scale = 1.25;
        layout.outputs[1].transform = "90".into();
        // a is internal 1080p with no EDID size: auto scale 1.0, so its
        // logical width is 1920 and c touches it there.
        layout.outputs[2].x = 1920;
        let l = validate(layout.clone(), &outputs).unwrap();
        assert_eq!(l.outputs[1].mode, "1024x768@60000");
        assert_eq!((l.outputs[1].x, l.outputs[1].y), (0, 0));
        assert_eq!(l.outputs[1].scale, 1.25);
        layout.primary = "b".into();
        assert!(validate(layout.clone(), &outputs).is_err());
        layout.primary = "a".into();
        layout.outputs[1].enabled = false;
        assert!(validate(layout.clone(), &outputs).is_err());
        layout.outputs[1].enabled = true;
        layout.outputs[1].vrr = "on".into();
        assert!(validate(layout.clone(), &outputs).is_err());
        layout.outputs[1].vrr = "off".into();
        layout.mirror_groups.push(vec!["c".into(), "b".into()]);
        assert!(validate(layout, &outputs).is_err());
    }
    #[test]
    fn mirror_profile_preserves_source_and_follows_stable_identities() {
        let outputs = vec![
            output("a", true, 1920, 1080),
            output("b", false, 1024, 768),
            output("c", false, 800, 600),
        ];
        let mut layout = default_layout(&outputs);
        layout.primary = "b".into();
        layout.mirror_groups = vec![vec!["b".into(), "c".into(), "a".into()]];
        let layout = validate(layout, &outputs).unwrap();
        let mut profiles = Profiles::default();
        profiles.remember(&outputs, &layout, &default_layout(&outputs), None, false);
        let mut reconnected = outputs.clone();
        for o in &mut reconnected {
            o.id = format!("epoch2-{}", o.id);
        }
        reconnected.reverse();
        let restored = profiles.recall(&reconnected).unwrap();
        assert_eq!(restored.primary, "epoch2-b");
        assert_eq!(
            restored.mirror_groups,
            vec![vec!["epoch2-b", "epoch2-a", "epoch2-c"]]
        );
        assert_eq!(restored.outputs.len(), 3);
        assert!(!serde_json::to_string(&profiles).unwrap().contains("epoch2"));
    }
    #[test]
    fn profile_roundtrip_survives_epoch_and_connector_order_changes() {
        let outputs = vec![output("a", true, 100, 100), output("b", false, 100, 100)];
        let mut l = default_layout(&outputs);
        l.primary = "b".into();
        l.outputs[0].enabled = false;
        let mut p = Profiles::default();
        p.remember(&outputs, &l, &default_layout(&outputs), None, false);
        let mut reconnected = outputs.clone();
        reconnected[0].id = "epoch2-a".into();
        reconnected[1].id = "epoch2-b".into();
        reconnected.reverse();
        let restored = p.recall(&reconnected).unwrap();
        assert_eq!(restored.primary, "epoch2-b");
        assert!(!restored.outputs.iter().find(|s| s.id == "epoch2-a").unwrap().enabled);
        assert_eq!(p.sets.len(), 1);
        assert!(!serde_json::to_string(&p).unwrap().contains("epoch2"));
    }
    #[test]
    fn disabled_connected_outputs_belong_to_profile_key() {
        let mut outputs = vec![output("a", true, 100, 100), output("b", false, 100, 100)];
        let key = profile_key(&outputs);
        outputs[1].enabled = false;
        assert_eq!(key, profile_key(&outputs));
        assert_ne!(key, profile_key(&outputs[..1]));
        outputs[1].identity = outputs[0].identity.clone();
        assert_ne!(profile_key(&outputs), profile_key(&outputs[..1]));
    }
    #[test]
    fn obsolete_mode_profile_falls_back_per_field_not_wholesale() {
        // The stored mode vanished from the advertised list: resolve keeps
        // the profile's topology but auto re-picks mode/scale, instead of
        // discarding every choice the user made.
        let mut outputs = vec![output("a", true, 1920, 1080)];
        outputs[0].physical_width_mm = 531;
        outputs[0].physical_height_mm = 299;
        let mut p = Profiles::default();
        let mut chosen = default_layout(&outputs);
        chosen.outputs[0].scale = 1.25;
        p.remember(&outputs, &chosen, &default_layout(&outputs), None, false);
        outputs[0].modes = vec![Mode {
            id: "1280x720@60000".into(),
            width: 1280,
            height: 720,
            refresh_mhz: 60000,
            preferred: true,
        }];
        let profile = p.recall_locked(&outputs).unwrap();
        let (layout, _) = resolve(
            &outputs,
            Some(&profile),
            &p.displays,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert_eq!(layout.outputs[0].mode, "1280x720@60000");
        // The locked scale was the user's and survives the mode change.
        assert_eq!(layout.outputs[0].scale, 1.25);
        assert!(validate(layout, &outputs).is_ok());
    }
    #[test]
    fn connected_output_without_modes_stays_in_inventory_but_cannot_be_enabled() {
        let mut outputs = vec![output("a", true, 100, 100), output("b", false, 100, 100)];
        outputs[1].modes.clear();
        outputs[1].enabled = false;
        outputs[1].current_mode.clear();
        let l = default_layout(&outputs);
        assert_eq!(l.outputs.len(), 2);
        assert!(validate(l.clone(), &outputs).is_ok());
        let mut bad = l;
        bad.outputs[1].enabled = true;
        assert!(validate(bad, &outputs).is_err());
    }
    #[test]
    fn dpi_unknown_or_implausible_uses_the_resolution_fallback() {
        // No EDID size at all: external 4K of unknown size splits the
        // desk-monitor/TV difference at 1.25; an internal 4K panel is dense.
        let mut outputs = vec![output("a", false, 3840, 2160)];
        assert_eq!(default_layout(&outputs).outputs[0].scale, 1.25);
        outputs[0].internal = true;
        assert_eq!(default_layout(&outputs).outputs[0].scale, 2.0);
        // A size whose aspect disagrees with the mode is a lying EDID.
        outputs[0].internal = false;
        outputs[0].physical_width_mm = 200;
        outputs[0].physical_height_mm = 200;
        assert_eq!(default_layout(&outputs).outputs[0].scale, 1.25);
        // A plausible small dense panel still scales by real DPI.
        outputs[0].physical_width_mm = 330;
        outputs[0].physical_height_mm = 186;
        assert_eq!(default_layout(&outputs).outputs[0].scale, 3.0);
    }
    #[test]
    fn dpi_scale_rounds_down_to_the_quarter_step() {
        // (panel, width px, height px, width mm, height mm, internal, scale)
        for (name, w, h, mm_w, mm_h, internal, want) in [
            ("24in 1080p", 1920, 1080, 531, 299, false, 1.0),
            ("27in 1440p", 2560, 1440, 600, 338, false, 1.0),
            ("32in 4K", 3840, 2160, 708, 398, false, 1.25),
            ("27in 4K", 3840, 2160, 597, 336, false, 1.5),
            ("27in 5K", 5120, 2880, 597, 336, false, 2.25),
            // Internal panels use the 140 DPI reference: plain laptop 1080p
            // is 1.0 (the 2.3 auto scale of 1.5 was owner-reported too big).
            ("13.3in 1080p laptop", 1920, 1080, 294, 165, true, 1.0),
            ("14in 1080p laptop", 1920, 1080, 310, 174, true, 1.0),
            ("15.6in 1080p laptop", 1920, 1080, 345, 194, true, 1.0),
            ("14in 2880x1800 laptop", 2880, 1800, 302, 189, true, 1.5),
            ("15.6in 4K laptop", 3840, 2160, 345, 194, true, 2.0),
            ("34in ultrawide", 3440, 1440, 797, 334, false, 1.0),
            ("55in 4K TV", 3840, 2160, 1218, 685, false, 1.0),
            ("65in 4K TV", 3840, 2160, 1439, 809, false, 1.0),
            ("43in 1080p TV", 1920, 1080, 952, 535, false, 1.0),
            ("192 dpi class", 2880, 1800, 381, 238, false, 2.0),
        ] {
            let mut outputs = vec![output("a", internal, w, h)];
            outputs[0].physical_width_mm = mm_w;
            outputs[0].physical_height_mm = mm_h;
            assert_eq!(default_layout(&outputs).outputs[0].scale, want, "{name}");
        }
    }
    fn panel(id: &str, connector: &str, w: i32, h: i32, mm_w: i32, mm_h: i32) -> Output {
        let mut o = output(id, internal(connector), w, h);
        o.connector = connector.into();
        o.physical_width_mm = mm_w;
        o.physical_height_mm = mm_h;
        o
    }
    fn choice() -> Choice {
        Choice::default()
    }
    #[test]
    fn best_mode_is_native_size_at_highest_refresh_never_interlaced() {
        let modes = [
            (2560, 1440, 60000, true, false),
            (2560, 1440, 165000, false, false),
            (1920, 1080, 240000, false, false),
            (2560, 1440, 120000, false, true),
        ];
        assert_eq!(best_mode_index(&modes), Some(1));
        // No preferred flag: largest size wins, then refresh.
        let modes = [(1920, 1080, 60000, false, false), (3840, 2160, 30000, false, false), (3840, 2160, 60000, false, false)];
        assert_eq!(best_mode_index(&modes), Some(2));
        // Interlaced only when nothing progressive exists at that size.
        let modes = [(1920, 1080, 60000, true, true)];
        assert_eq!(best_mode_index(&modes), Some(0));
        assert_eq!(best_mode_index(&[]), None);
    }
    #[test]
    fn mode_only_user_choice_keeps_auto_scale_for_that_mode() {
        // 27in 4K panel; user sets only a 1080p mode in hyalo.toml.
        let mut outputs = vec![panel("a", "DP-1", 3840, 2160, 597, 336)];
        outputs[0].modes.push(Mode { id: "1920x1080@60000".into(), width: 1920, height: 1080, refresh_mhz: 60000, preferred: false });
        let mut user = BTreeMap::new();
        user.insert("DP-1".into(), Choice { mode: Some((1920, 1080, None)), ..choice() });
        let (layout, sources) = resolve(&outputs, None, &BTreeMap::new(), &BTreeMap::new(), &user, &BTreeMap::new());
        assert_eq!(layout.outputs[0].mode, "1920x1080@60000");
        // Auto scale fits the chosen mode (82 dpi at 1080p on this panel).
        assert_eq!(layout.outputs[0].scale, 1.0);
        assert_eq!(sources["a"]["mode"], "hyalo.toml");
        assert_eq!(sources["a"]["scale"], "auto");
    }
    #[test]
    fn scale_only_settings_choice_survives_and_beats_toml_and_auto() {
        let outputs = vec![panel("a", "DP-1", 3840, 2160, 597, 336)];
        let mut settings = BTreeMap::new();
        settings.insert("DP-1".into(), Choice { scale: Some(1.25), ..choice() });
        let mut user = BTreeMap::new();
        user.insert("DP-1".into(), Choice { scale: Some(2.0), ..choice() });
        let (layout, sources) = resolve(&outputs, None, &BTreeMap::new(), &settings, &user, &BTreeMap::new());
        assert_eq!(layout.outputs[0].scale, 1.25);
        assert_eq!(layout.outputs[0].mode, "3840x2160@60000");
        assert_eq!(sources["a"]["scale"], "settings");
        // Deleting the settings choice re-enables auto cleanly (toml next).
        let (layout, _) = resolve(&outputs, None, &BTreeMap::new(), &BTreeMap::new(), &user, &BTreeMap::new());
        assert_eq!(layout.outputs[0].scale, 2.0);
        let (layout, _) = resolve(&outputs, None, &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(layout.outputs[0].scale, 1.5);
    }
    #[test]
    fn explicit_scale_of_one_is_a_choice_not_an_unset_default() {
        let outputs = vec![panel("a", "DP-1", 3840, 2160, 597, 336)];
        let mut user = BTreeMap::new();
        user.insert("DP-1".into(), Choice { scale: Some(1.0), ..choice() });
        let (layout, _) = resolve(&outputs, None, &BTreeMap::new(), &BTreeMap::new(), &user, &BTreeMap::new());
        assert_eq!(layout.outputs[0].scale, 1.0);
    }
    #[test]
    fn saved_laptop_scale_beats_auto_and_untouched_laptop_is_one() {
        // 14in 1080p internal panel: untouched auto is 1.0 (2.3.2 fix; the
        // 96-DPI reference gave 1.5 and the desktop did not fit).
        let outputs = vec![panel("a", "eDP-1", 1920, 1080, 310, 174)];
        let (layout, sources) = resolve(&outputs, None, &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(layout.outputs[0].scale, 1.0);
        assert_eq!(sources["a"]["scale"], "auto");
        // A saved Settings scale always wins over auto, either direction.
        for want in [1.25, 1.5] {
            let mut settings = BTreeMap::new();
            settings.insert("eDP-1".into(), Choice { scale: Some(want), ..choice() });
            let (layout, sources) = resolve(&outputs, None, &BTreeMap::new(), &settings, &BTreeMap::new(), &BTreeMap::new());
            assert_eq!(layout.outputs[0].scale, want);
            assert_eq!(sources["a"]["scale"], "settings");
        }
        // No-EDID internal fallback follows the same reference.
        assert_eq!(auto_scale(1920, 1080, 0, 0, true).0, 1.0);
        assert_eq!(auto_scale(2560, 1600, 0, 0, true).0, 1.5);
        assert_eq!(auto_scale(2880, 1800, 0, 0, true).0, 1.75);
        assert_eq!(auto_scale(3840, 2160, 0, 0, true).0, 2.0);
    }
    #[test]
    fn shipped_defaults_do_not_block_auto_except_the_virtual_cap() {
        let outputs = vec![
            panel("a", "DP-1", 3840, 2160, 597, 336),
            panel("b", "Virtual-1", 3840, 2160, 0, 0),
        ];
        let mut shipped = BTreeMap::new();
        shipped.insert("DP-1".into(), Choice { mode: Some((1920, 1080, Some(60000))), scale: Some(1.0), ..choice() });
        shipped.insert("Virtual-1".into(), Choice { mode: Some((1920, 1080, Some(60000))), ..choice() });
        let mut outputs = outputs;
        for o in &mut outputs {
            o.modes.push(Mode { id: "1920x1080@60000".into(), width: 1920, height: 1080, refresh_mhz: 60000, preferred: false });
        }
        let (layout, sources) = resolve(&outputs, None, &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new(), &shipped);
        let dp = layout.outputs.iter().find(|s| s.id == "a").unwrap();
        assert_eq!((dp.mode.as_str(), dp.scale), ("3840x2160@60000", 1.5));
        let virt = layout.outputs.iter().find(|s| s.id == "b").unwrap();
        assert_eq!(virt.mode, "1920x1080@60000");
        assert_eq!(sources["b"]["mode"], "shipped");
    }
    #[test]
    fn confirming_a_position_change_does_not_freeze_auto_mode_or_scale() {
        let outputs = vec![
            panel("a", "eDP-1", 1920, 1080, 310, 174),
            panel("b", "HDMI-A-1", 3840, 2160, 1218, 685),
        ];
        let baseline = resolve(&outputs, None, &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new()).0;
        let mut chosen = baseline.clone();
        // The user only swaps the arrangement in Settings.
        chosen.outputs[0].x = 3840;
        chosen.outputs[1].x = 0;
        let mut profiles = Profiles::default();
        profiles.remember(&outputs, &chosen, &baseline, None, false);
        assert!(profiles.displays.is_empty(), "auto values were frozen per-display");
        let profile = profiles.recall_locked(&outputs).unwrap();
        assert!(profile.1.values().all(|f| !f.iter().any(|x| x == "mode" || x == "scale")));
        // Same topology, but the TV now also advertises 120 Hz: auto mode
        // upgrades, the user's arrangement stands.
        let mut outputs2 = outputs.clone();
        outputs2[1].modes.push(Mode { id: "3840x2160@120000".into(), width: 3840, height: 2160, refresh_mhz: 120000, preferred: false });
        let (layout, sources) = resolve(&outputs2, Some(&profile), &profiles.displays, &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new());
        let tv = layout.outputs.iter().find(|s| s.id == "b").unwrap();
        assert_eq!(tv.mode, "3840x2160@120000");
        assert_eq!(tv.x, 0);
        assert_eq!(sources["b"]["mode"], "auto");
        assert_eq!(sources["b"]["position"], "profile");
    }
    #[test]
    fn remembered_tv_choice_follows_identity_across_ports_and_topologies() {
        // Alone on HDMI-A-1 the user sets the TV to scale 2 in Settings.
        let alone = vec![panel("tv", "HDMI-A-1", 3840, 2160, 1218, 685)];
        let baseline = resolve(&alone, None, &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new()).0;
        let mut chosen = baseline.clone();
        chosen.outputs[0].scale = 2.0;
        let mut profiles = Profiles::default();
        profiles.remember(&alone, &chosen, &baseline, None, false);
        // Later: laptop + the same TV on another port. No topology profile
        // matches, but the per-display choice does.
        let mut tv = panel("b", "DP-2", 3840, 2160, 1218, 685);
        tv.identity = alone[0].identity.clone();
        let outputs = vec![panel("a", "eDP-1", 1920, 1080, 310, 174), tv];
        assert!(profiles.recall(&outputs).is_none());
        let (layout, sources) = resolve(&outputs, None, &profiles.displays, &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new());
        let tv = layout.outputs.iter().find(|s| s.id == "b").unwrap();
        assert_eq!(tv.scale, 2.0);
        assert_eq!(sources["b"]["scale"], "remembered");
        assert!(validate(layout, &outputs).is_ok());
    }
    #[test]
    fn bogus_edid_and_portrait_panels_get_sane_scales() {
        // TV reporting 0 mm, and one reporting a size from another model.
        assert_eq!(auto_scale(3840, 2160, 0, 0, false).0, 1.25);
        assert_eq!(auto_scale(3840, 2160, 1600, 900, false).0, 1.0);
        // Portrait 27in 1440p panel (native portrait mode + mm).
        assert_eq!(auto_scale(1440, 2560, 338, 600, false).0, 1.0);
        // Lying small size on a huge panel is capped, not 3.0.
        assert_eq!(auto_scale(3840, 2160, 1218, 685, false).0, 1.0);
        let (scale, _, reason) = auto_scale(7680, 4320, 1218, 685, false);
        assert_eq!(scale, 1.25);
        assert!(reason.contains("capped"));
    }
    #[test]
    fn scale_override_repacks_neighbours_without_overlap() {
        let outputs = vec![
            panel("a", "DP-1", 3840, 2160, 597, 336),
            panel("b", "DP-2", 1920, 1080, 531, 299),
        ];
        let mut settings = BTreeMap::new();
        settings.insert("DP-1".into(), Choice { scale: Some(1.0), ..choice() });
        let (layout, _) = resolve(&outputs, None, &BTreeMap::new(), &settings, &BTreeMap::new(), &BTreeMap::new());
        let b = layout.outputs.iter().find(|s| s.id == "b").unwrap();
        assert_eq!(b.x, 3840);
        assert!(validate(layout, &outputs).is_ok());
    }
    #[test]
    fn disabling_everything_resolves_to_a_usable_desktop() {
        let outputs = vec![panel("a", "DP-1", 1920, 1080, 531, 299)];
        let mut user = BTreeMap::new();
        user.insert("DP-1".into(), Choice { enabled: Some(false), ..choice() });
        let (layout, _) = resolve(&outputs, None, &BTreeMap::new(), &BTreeMap::new(), &user, &BTreeMap::new());
        assert!(layout.outputs[0].enabled);
        assert!(validate(layout, &outputs).is_ok());
    }

    #[test]
    fn bogus_preferred_and_swapped_portrait_mm_are_sane() {
        // A 4K TV preferring 1080p for compatibility still comes up at 4K.
        let modes = [
            (1920, 1080, 60000, true, false),
            (3840, 2160, 60000, false, false),
            (3840, 2160, 120000, false, false),
        ];
        assert_eq!(best_mode_index(&modes), Some(2));
        // Portrait mode, landscape-reported millimetres: axes swap, DPI stands.
        assert_eq!(auto_scale(1440, 2560, 600, 338, false).0, 1.0);
        assert_eq!(auto_scale(2160, 3840, 597, 336, false).0, 1.5);
    }
    #[test]
    fn confirming_a_position_does_not_freeze_transform_or_delete_remembered() {
        let outputs = vec![output("a", true, 1920, 1080), output("b", false, 3840, 2160)];
        // TV alone: user chose scale 2.
        let alone = vec![outputs[1].clone()];
        let mut profiles = Profiles::default();
        let mut chosen = default_layout(&alone);
        let before = chosen.clone();
        chosen.outputs[0].scale = 2.0;
        profiles.remember(&alone, &chosen, &before, None, false);
        // Laptop+TV: confirm only a position swap; the TV's transform in
        // force came from hyalo.toml (90), not from this confirmation.
        let mut before = default_layout(&outputs);
        before.outputs[1].transform = "90".into();
        let mut chosen = before.clone();
        chosen.outputs[0].x = 3840;
        chosen.outputs[1].x = 0;
        profiles.remember(&outputs, &chosen, &before, None, false);
        // Remembered scale from the alone topology survives.
        assert_eq!(profiles.displays["identity-b"].scale, Some(2.0));
        // Deleting the toml transform re-enables auto/normal: the confirm
        // did not freeze 90 into the profile.
        let profile = profiles.recall_locked(&outputs).unwrap();
        let (layout, _) = resolve(
            &outputs,
            Some(&profile),
            &profiles.displays,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert_eq!(layout.outputs[1].transform, "normal");
        assert_eq!(layout.outputs[1].x, 0);
    }

    #[test]
    fn explicit_normal_transform_in_settings_beats_toml_across_topologies() {
        let outputs = vec![output("b", false, 3840, 2160)];
        let mut before = default_layout(&outputs);
        before.outputs[0].transform = "90".into();
        let mut chosen = before.clone();
        chosen.outputs[0].transform = "normal".into();
        let mut profiles = Profiles::default();
        profiles.remember(&outputs, &chosen, &before, None, false);
        let toml = BTreeMap::from([(
            "b".to_string(),
            Choice { transform: Some("90".into()), ..Default::default() },
        )]);
        let (layout, sources) = resolve(
            &outputs,
            None,
            &profiles.displays,
            &BTreeMap::new(),
            &toml,
            &BTreeMap::new(),
        );
        assert_eq!(layout.outputs[0].transform, "normal");
        assert_eq!(sources["b"]["transform"], "remembered");
    }

    #[test]
    fn identical_monitor_choice_made_alone_applies_when_paired() {
        let mut a = output("a", false, 2560, 1440);
        a.connector = "DP-1".into();
        a.identity = "[\"Dell\",\"U27\",\"\"]:DP-1".into();
        let mut b = output("b", false, 2560, 1440);
        b.connector = "DP-2".into();
        b.identity = "[\"Dell\",\"U27\",\"\"]:DP-2".into();
        let remembered = BTreeMap::from([(
            "[\"Dell\",\"U27\",\"\"]".to_string(),
            Remembered { scale: Some(1.5), ..Default::default() },
        )]);
        let (layout, _) = resolve(
            &[a, b],
            None,
            &remembered,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert!(layout.outputs.iter().all(|s| s.scale == 1.5));
    }

    #[test]
    fn plugging_in_a_display_does_not_rearrange_the_existing_one() {
        let laptop = panel("a", "eDP-1", 1920, 1080, 310, 174);
        let mut seed = Seed::default();
        seed.settings.insert(
            laptop.identity.clone(),
            Setting {
                id: "old".into(),
                enabled: true,
                mode: "1920x1080@60000".into(),
                scale: 1.5,
                transform: "normal".into(),
                x: 3840,
                y: 0,
                vrr: "off".into(),
            },
        );
        seed.primary = Some(laptop.identity.clone());
        let outputs = vec![laptop, panel("b", "HDMI-A-1", 3840, 2160, 1218, 685)];
        let (layout, _) = resolve_seeded(
            &outputs,
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &seed,
        );
        let a = layout.outputs.iter().find(|s| s.id == "a").unwrap();
        let b = layout.outputs.iter().find(|s| s.id == "b").unwrap();
        assert_eq!(a.x, 3840, "existing display kept its place");
        // Auto would now pick scale 1.0 for this panel (140-DPI internal
        // reference); the in-force 1.5 must stand or hotplug resizes it.
        assert_eq!(a.scale, 1.5, "existing display kept its scale");
        assert_eq!(a.mode, "1920x1080@60000", "existing display kept its mode");
        assert_eq!(b.x, 3840 + 1280, "new display placed beside it");
        assert_eq!(layout.primary, "a");
        assert!(validate(layout, &outputs).is_ok());
    }

}
