//! A window drawn on its own into a texture of ours — its surfaces, popups, corners, controls or
//! title bar, line and shadow, as the screen shows them — so it can be drawn scaled and faded
//! as ONE picture (wm/motion.rs): a window opening, drawn again every frame of it, and one
//! closing, drawn once as it was when its app destroyed it (its surfaces go right after).
//!
//! What a picture leaves out: the blur behind a translucent window and the glass a client
//! declares (`veltrix-material-v1`), which sample what is behind them on the screen, and here
//! there is nothing behind them. An opening window's are drawn live under its picture, formed
//! as it fades in (render/mod.rs); a closing one's go with it.
//!
//! Drawn with the GL renderer underneath (`HyaloRenderer::gles`, the GPU that renders), like a
//! screenshot: on tty the surfaces are imported for it first (`import_surface_tree`), as for a
//! window capture (capture.rs).
//!
//! An opening window is pictured again every frame of the animation, into a
//! texture kept on its surface and reused while the size, scale and GL
//! context hold — a fresh full-window texture a frame was 33 MB of allocation
//! a frame on a 4K window (#34), as the mirror's canvas already avoided
//! (render/mirror.rs).

use std::{cell::RefCell, rc::Rc};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Color32F, ContextId, Offscreen, Renderer,
            damage::OutputDamageTracker,
            element::{Element, Id, Kind, RenderElement},
            gles::{GlesRenderer, GlesTexture},
            utils::{CommitCounter, import_surface_tree},
        },
    },
    desktop::{PopupManager, Window},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer as BufferCoords, Logical, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
    wayland::compositor::with_states,
};

use super::{HyaloRenderer, OutputElement, Scene};

/// How a picture was drawn: content generation, place, fade (alpha bits).
type DrawnKey = (u64, Rectangle<i32, Physical>, u32);

/// A picture of a window, shared: the texture kept for the next frame of an
/// opening and the picture drawn from it are the one allocation.
#[derive(Clone)]
pub struct Snapshot(Rc<Inner>);

struct Inner {
    texture: GlesTexture,
    /// The GL context the texture belongs to: another GPU cannot draw it.
    context: ContextId<GlesTexture>,
    /// The texture's size, physical px.
    size: Size<i32, Physical>,
    /// Where the window's whole box (its title bar included) is in it, physical px: around
    /// it, room for its shadow.
    frame: Rectangle<f64, Physical>,
    /// The scale it was drawn at (its output's).
    scale: f64,
    /// Which picture it is, for the damage tracker: stable while the texture
    /// is reused, so an opening window is one element fading in.
    id: Id,
    /// How many times its content has been drawn into it: part of what an
    /// element drawn from it is committed as, so new content repaints and
    /// the same content at the same place and fade does not (#33).
    generation: std::cell::Cell<u64>,
    /// The commits for the ways it has been drawn (render/memo.rs).
    drawn: RefCell<super::memo::Memo<DrawnKey>>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot").field("size", &self.0.size).field("scale", &self.0.scale).finish()
    }
}

impl Snapshot {
    pub fn new(
        texture: GlesTexture,
        context: ContextId<GlesTexture>,
        size: Size<i32, Physical>,
        frame: Rectangle<f64, Physical>,
        scale: f64,
    ) -> Self {
        Self(Rc::new(Inner {
            texture,
            context,
            size,
            frame,
            scale,
            id: Id::new(),
            generation: Default::default(),
            drawn: Default::default(),
        }))
    }

    pub fn texture(&self) -> GlesTexture {
        self.0.texture.clone()
    }

    pub fn size(&self) -> Size<i32, Physical> {
        self.0.size
    }

    /// Its content was drawn again: elements from it repaint.
    pub fn redrawn(&self) {
        self.0.generation.set(self.0.generation.get().wrapping_add(1));
    }

    /// The commit for drawing it at `geometry` faded to `alpha`, as its
    /// content now stands.
    fn commit(&self, geometry: Rectangle<i32, Physical>, alpha: f32) -> CommitCounter {
        self.0.drawn.borrow_mut().commit((self.0.generation.get(), geometry, alpha.to_bits()))
    }
}

/// Pictures kept on a window's surface for its opening, by size, scale and
/// context: two outputs straddled keep one each.
#[derive(Default)]
struct Retained(RefCell<Vec<Snapshot>>);

/// Pictures kept per window: one per output it straddles, and room to spare.
const KEEP_PICTURES: usize = 4;

/// Let go of `surface`'s kept pictures: its opening is over, and a
/// full-window texture is not held for the window's whole life. A picture
/// still being drawn (a closing window's) keeps its own texture alive.
pub(super) fn release(surface: &WlSurface) {
    with_states(surface, |states| {
        if let Some(memo) = states.data_map.get::<Retained>() {
            memo.0.borrow_mut().clear();
        }
    });
}

/// The kept picture of `surface` that fits, or a new one kept in its place.
fn retained(
    surface: &WlSurface,
    gles: &mut GlesRenderer,
    size: Size<i32, Physical>,
    frame: Rectangle<f64, Physical>,
    scale: f64,
) -> Result<Snapshot, String> {
    let context = gles.context_id();
    let kept = with_states(surface, |states| {
        let memo = states.data_map.get_or_insert(Retained::default);
        let mut memo = memo.0.borrow_mut();
        let i = memo.iter().position(|p| {
            p.0.context == context && p.0.size == size && p.0.frame == frame && p.0.scale == scale
        })?;
        let picture = memo.remove(i);
        memo.push(picture.clone());
        Some(picture)
    });
    if let Some(picture) = kept {
        return Ok(picture);
    }
    let texture: GlesTexture = gles.create_buffer(Fourcc::Abgr8888, (size.w, size.h).into()).map_err(|e| e.to_string())?;
    let picture = Snapshot::new(texture, context, size, frame, scale);
    with_states(surface, |states| {
        let memo = states.data_map.get_or_insert(Retained::default);
        let mut memo = memo.0.borrow_mut();
        memo.push(picture.clone());
        if memo.len() > KEEP_PICTURES {
            memo.remove(0);
        }
    });
    Ok(picture)
}

/// Room around the box for its line and its shadow, logical px.
fn margin(cfg: &crate::config::WindowsConfig) -> f64 {
    let s = &cfg.shadow;
    let reach = |l: &crate::config::ShadowLook| l.range + l.offset.abs();
    cfg.border.width + reach(&s.active).max(reach(&s.inactive)) + 2.0
}

/// `window` alone at `scale`, as it is now.
pub fn take(gles: &mut GlesRenderer, scene: &Scene<'_>, window: &Window, scale: f64) -> Result<Snapshot, String> {
    let m = scene.wm.by_window(window).ok_or("not a window of ours")?;
    let surface = crate::wm::surface_of(window).ok_or("no surface yet")?;
    import_surface_tree(gles, &surface).map_err(|e| format!("{e:?}"))?;
    for (popup, _) in PopupManager::popups_for_surface(&surface) {
        import_surface_tree(gles, popup.wl_surface()).map_err(|e| format!("{e:?}"))?;
    }
    let frame = m.frame().to_f64();
    let pad = margin(scene.windows);
    let logical: Size<f64, Logical> = (frame.size.w + 2.0 * pad, frame.size.h + 2.0 * pad).into();
    let size = logical.to_physical_precise_round(scale);
    if size.w <= 0 || size.h <= 0 {
        return Err("an empty window".into());
    }
    let frame = Rectangle::new(Point::<f64, Logical>::from((pad, pad)).to_physical(scale), frame.size.to_physical(scale));
    // The texture kept from the last frame of the opening, where it fits:
    // drawn into afresh below, whole, so nothing stale can show (#34).
    let picture = retained(&surface, gles, size, frame, scale)?;
    let mut texture = picture.texture();
    let mut elements: Vec<OutputElement<GlesRenderer>> = Vec::new();
    let place = crate::wm::minimize::Placement { origin: (pad, pad).into(), scale: 1.0 };
    super::push_window(&mut elements, gles, scene, window, Some(place), Point::from((0, 0)), Scale::from(scale), size);
    // What samples the screen behind it: nothing is behind it here.
    elements.retain(|e| !matches!(e, OutputElement::Glass(_) | OutputElement::Scrim(_)));
    let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
    {
        let mut fb = gles.bind(&mut texture).map_err(|e| e.to_string())?;
        tracker
            .render_output(gles, &mut fb, 0, &elements, Color32F::new(0.0, 0.0, 0.0, 0.0))
            .map_err(|e| format!("{e:?}"))?;
    }
    picture.redrawn();
    Ok(picture)
}

/// A picture drawn on screen: its window's box at `frame` (output physical px) scaled about
/// its middle by `k`, faded to `alpha`.
#[derive(Debug)]
pub struct SnapshotElement {
    id: Id,
    commit: CommitCounter,
    texture: GlesTexture,
    size: Size<i32, Physical>,
    geometry: Rectangle<i32, Physical>,
    alpha: f32,
}

impl SnapshotElement {
    pub fn new(
        snapshot: &Snapshot,
        frame: Rectangle<f64, Physical>,
        k: f64,
        alpha: f64,
    ) -> Self {
        // The picture's box lands on `frame` scaled about its middle: a point `q` of the
        // picture goes to `centre + (q − box centre) × k × (frame / box)`.
        let fx = frame.size.w / snapshot.0.frame.size.w.max(1.0) * k;
        let fy = frame.size.h / snapshot.0.frame.size.h.max(1.0) * k;
        let centre = frame.loc + frame.size.to_point().downscale(2.0);
        let box_centre = snapshot.0.frame.loc + snapshot.0.frame.size.to_point().downscale(2.0);
        let loc = Point::<f64, Physical>::from((centre.x - box_centre.x * fx, centre.y - box_centre.y * fy));
        let size = Size::<f64, Physical>::from((snapshot.0.size.w as f64 * fx, snapshot.0.size.h as f64 * fy));
        let geometry = Rectangle::new(loc.to_i32_round(), size.to_i32_round());
        let alpha = alpha.clamp(0.0, 1.0) as f32;
        // The commit moves when the content, the place or the fade does —
        // not merely because the element was built again (#33: the mirror's
        // follower repainted its whole rect every queued frame).
        let commit = snapshot.commit(geometry, alpha);
        Self {
            id: snapshot.0.id.clone(),
            commit,
            texture: snapshot.texture(),
            size: snapshot.0.size,
            geometry,
            alpha,
        }
    }
}

impl Element for SnapshotElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        Rectangle::from_size((self.size.w as f64, self.size.h as f64).into())
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl<R: HyaloRenderer> RenderElement<R> for SnapshotElement {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        R::gles_frame(frame)
            .render_texture_from_to(&self.texture, src, dst, damage, opaque_regions, Transform::Normal, self.alpha, None, &[])
            .map_err(R::from_gles_error)
    }
}

#[cfg(test)]
mod tests {
    use super::super::memo::Memo;
    use smithay::utils::{Physical, Rectangle};

    /// The commit key `Snapshot::commit` builds, without a GPU texture.
    fn commit(memo: &mut Memo<(u64, Rectangle<i32, Physical>, u32)>, generation: u64, x: i32, alpha: f32) -> smithay::backend::renderer::utils::CommitCounter {
        memo.commit((generation, Rectangle::new((x, 0).into(), (100, 50).into()), alpha.to_bits()))
    }

    #[test]
    fn an_unchanged_picture_keeps_its_commit_and_a_changed_one_moves() {
        let mut memo = Memo::default();
        let first = commit(&mut memo, 1, 0, 1.0);
        // Built again for the next queued frame, nothing changed: the
        // follower does not repaint (#33).
        assert_eq!(commit(&mut memo, 1, 0, 1.0), first);
        // New content, a new place, a new fade: each repaints.
        assert_ne!(commit(&mut memo, 2, 0, 1.0), first);
        assert_ne!(commit(&mut memo, 1, 4, 1.0), first);
        assert_ne!(commit(&mut memo, 1, 0, 0.5), first);
        // And back to the first drawing, its own commit again — unseen
        // since on that tracker, so it repaints, then holds.
        assert_eq!(commit(&mut memo, 1, 0, 1.0), first);
    }
}
