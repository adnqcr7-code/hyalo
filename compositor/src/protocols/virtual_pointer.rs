//! zwlr_virtual_pointer_v1: synthetic pointer input from a client — the Assistant's
//! computer use (`bin/veltrix-input`, driven by `bin/veltrix-click`), as on Hyprland.
//!
//! Every event goes through the same calls as a real mouse (`pointer_moved_to`,
//! `pointer_button`, the seat's axis), so focus, hit-testing, bindings and grabs treat it as
//! one. Absolute motion maps onto the pointer's output when the client named one, and onto
//! the whole layout (every output's box together) when it did not — wlroots' rule, which is
//! what `veltrix-input` was written against.
//!
//! Gated on `allow-computer-control` like the virtual keyboard (sandbox.rs): not
//! advertised without the toggle, and requests stop being honoured if it is revoked
//! while bound. `veltrix-click`'s own check is then a courtesy, not the boundary.
//!
//! Buttons are paired per virtual pointer: one held when its client dies, destroys it, or
//! the session locks is released (or, while locked, forgotten) instead of sticking down
//! until a physical click of the same button. A press already held, and a release never
//! pressed, are ignored.

use std::sync::Mutex;

use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, InputTime},
    reexports::wayland_server::backend::ClientId,
    input::pointer::AxisFrame,
    output::Output,
    reexports::{
        wayland_protocols_wlr::virtual_pointer::v1::server::{
            zwlr_virtual_pointer_manager_v1::{self, ZwlrVirtualPointerManagerV1},
            zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, New, WEnum,
            protocol::wl_pointer,
        },
    },
    utils::{Logical, Point, Rectangle},
    wayland::{Dispatch2, GlobalDispatch2},
};

use crate::Hyalo;

pub struct VirtualPointerGlobal {
    consent: veltrix_access::ConsentWatch,
}

/// One virtual pointer: the output it maps onto, the scroll being put together until the
/// client's `frame`, and the buttons it holds down.
pub struct VirtualPointer {
    output: Option<Output>,
    axis: Mutex<Option<AxisFrame>>,
    buttons: Mutex<Vec<u32>>,
}

impl VirtualPointer {
    fn new(output: Option<Output>) -> Self {
        Self { output, axis: Mutex::new(None), buttons: Mutex::new(Vec::new()) }
    }

    /// Every held button let go, and any half-built scroll forgotten. While locked the
    /// releases are dropped by `pointer_button`'s pairing, which is the point: the button
    /// does not stay logically down across the lock, and nothing reaches the lock screen.
    fn release_all(&self, state: &mut Hyalo) {
        *self.axis.lock().unwrap() = None;
        let held: Vec<u32> = std::mem::take(&mut *self.buttons.lock().unwrap());
        for button in held {
            state.pointer_button(button, ButtonState::Released, InputTime::now());
        }
    }
}

pub fn init(dh: &DisplayHandle, consent: veltrix_access::ConsentWatch) {
    dh.create_global::<Hyalo, ZwlrVirtualPointerManagerV1, _>(2, VirtualPointerGlobal { consent });
}

impl GlobalDispatch2<ZwlrVirtualPointerManagerV1, Hyalo> for VirtualPointerGlobal {
    fn bind(
        &self,
        _state: &mut Hyalo,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrVirtualPointerManagerV1>,
        data_init: &mut DataInit<'_, Hyalo>,
    ) {
        data_init.init(resource, VirtualPointerGlobal { consent: self.consent.clone() });
    }

    /// Not for a sandboxed client, and only with computer-control consent (sandbox.rs).
    fn can_view(&self, client: &Client) -> bool {
        crate::sandbox::control_allowed(client, &self.consent)
    }
}

impl Dispatch2<ZwlrVirtualPointerManagerV1, Hyalo> for VirtualPointerGlobal {
    fn request(
        &self,
        _state: &mut Hyalo,
        _client: &Client,
        _resource: &ZwlrVirtualPointerManagerV1,
        request: zwlr_virtual_pointer_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Hyalo>,
    ) {
        use zwlr_virtual_pointer_manager_v1::Request;
        match request {
            Request::CreateVirtualPointer { id, .. } => {
                data_init.init(id, VirtualPointer::new(None));
            }
            Request::CreateVirtualPointerWithOutput { output, id, .. } => {
                let output = output.as_ref().and_then(Output::from_resource);
                data_init.init(id, VirtualPointer::new(output));
            }
            Request::Destroy => {},
            _ => {}
        }
    }

}

impl Dispatch2<ZwlrVirtualPointerV1, Hyalo> for VirtualPointer {
    fn request(
        &self,
        state: &mut Hyalo,
        _client: &Client,
        _resource: &ZwlrVirtualPointerV1,
        request: zwlr_virtual_pointer_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Hyalo>,
    ) {
        use zwlr_virtual_pointer_v1::Request;
        // The Assistant's pointer does not reach the lock screen (lock.rs). A button it
        // held when the session locked is let go, not left stuck down for after unlock;
        // a scroll half-built at the lock is forgotten, not delivered after it.
        if state.lock.is_locked() && !matches!(request, Request::Destroy) {
            match request {
                Request::Button { button, state: WEnum::Value(wl_pointer::ButtonState::Released), .. } => {
                    self.buttons.lock().unwrap().retain(|b| *b != button);
                    state.pointer_button(button, ButtonState::Released, InputTime::now());
                }
                _ => *self.axis.lock().unwrap() = None,
            }
            return;
        }
        // Consent revoked while bound: stop driving the pointer (a held button is let
        // go, not stuck). Destroy still runs so the object can die cleanly.
        if !state.consent.get().control && !matches!(request, Request::Destroy) {
            self.release_all(state);
            return;
        }
        let now = InputTime::now();
        match request {
            Request::Motion { dx, dy, .. } => {
                let at = state.pointer_motion_origin();
                state.pointer_moved_to(at + Point::from((dx, dy)), now);
            }
            Request::MotionAbsolute { x, y, x_extent, y_extent, .. } => {
                if x_extent == 0 || y_extent == 0 {
                    return;
                }
                let Some(area) = self.area(state) else { return };
                let local = Point::from((absolute(x, x_extent, area.size.w), absolute(y, y_extent, area.size.h)));
                if let Some(output) = &self.output {
                    state.pointer_moved_on_output(output, local, now);
                } else {
                    state.pointer_moved_to(area.loc.to_f64() + local, now);
                }
            }
            Request::Button { button, state: s, .. } => {
                let s = match s {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => ButtonState::Pressed,
                    _ => ButtonState::Released,
                };
                // Paired: a second press of a held button, or a release never pressed,
                // is this client's mistake, not an event for the session.
                let mut held = self.buttons.lock().unwrap();
                match s {
                    ButtonState::Pressed if held.contains(&button) => return,
                    ButtonState::Pressed => held.push(button),
                    ButtonState::Released if !held.contains(&button) => return,
                    ButtonState::Released => held.retain(|b| *b != button),
                }
                drop(held);
                state.pointer_button(button, s, now);
            }
            Request::Axis { axis, value, .. } => {
                let Some(axis) = axis_of(axis) else { return };
                self.with_frame(|f| f.value(axis, value));
            }
            Request::AxisSource { axis_source } => {
                let source = match axis_source {
                    WEnum::Value(wl_pointer::AxisSource::Finger) => AxisSource::Finger,
                    WEnum::Value(wl_pointer::AxisSource::Continuous) => AxisSource::Continuous,
                    WEnum::Value(wl_pointer::AxisSource::WheelTilt) => AxisSource::WheelTilt,
                    _ => AxisSource::Wheel,
                };
                self.with_frame(|f| f.source(source));
            }
            Request::AxisStop { axis, .. } => {
                let Some(axis) = axis_of(axis) else { return };
                self.with_frame(|f| f.stop(axis));
            }
            Request::AxisDiscrete { axis, value, discrete, .. } => {
                let Some(axis) = axis_of(axis) else { return };
                self.with_frame(|f| f.value(axis, value).v120(axis, discrete.saturating_mul(120)));
            }
            Request::Frame => {
                let frame = self.axis.lock().unwrap().take();
                // The scroll lands where the pointer is now, even if the layout changed
                // under it since the last motion.
                state.refresh_pointer_focus_if_stale();
                let pointer = state.seat.get_pointer().unwrap();
                if let Some(frame) = frame
                    && !state.pointer_in_mirror_band()
                {
                    pointer.axis(state, frame);
                }
                pointer.frame(state);
            }
            Request::Destroy => self.release_all(state),
            _ => {}
        }
    }

    /// The client is gone (killed, crashed, disconnected) holding a button: let it go, or
    /// the pressed state and its implicit grab stick until a physical click.
    fn destroyed(&self, state: &mut Hyalo, _client: ClientId, _resource: &ZwlrVirtualPointerV1) {
        self.release_all(state);
    }
}

impl VirtualPointer {
    /// What absolute coordinates span: the named output, or every output together.
    fn area(&self, state: &Hyalo) -> Option<Rectangle<i32, Logical>> {
        if let Some(o) = &self.output {
            return state
                .space
                .output_geometry(o)
                .or_else(|| crate::mirror::physical_geometry(o));
        }
        state
            .space
            .outputs()
            .filter_map(|o| state.space.output_geometry(o))
            .reduce(|a, b| a.merge(b))
    }

    fn with_frame(&self, f: impl FnOnce(AxisFrame) -> AxisFrame) {
        let mut pending = self.axis.lock().unwrap();
        let frame = pending.take().unwrap_or_else(|| AxisFrame::new(InputTime::now()));
        *pending = Some(f(frame));
    }
}

/// One axis of `motion_absolute`: `value` of `extent`, mapped onto `area` logical px.
/// Multiply first, then divide. The obvious `(value / extent) * area` rounds twice, and
/// when the client names the area's own size as the extent — `veltrix-input` passing the
/// logical size, the common case — the result must be `value` itself but sometimes lands
/// an ulp below it: 123 of 1920 came back 122.99999999999999, which every consumer that
/// floors to a pixel (`veltrix-wm cursorpos`) reads as the pixel before (CI #42). The
/// product of two such integers is exact in f64 and dividing it by the extent it was
/// scaled by returns `value` exactly; where extent and area differ it is also the more
/// accurate of the two orders, one rounding instead of two.
fn absolute(value: u32, extent: u32, area: i32) -> f64 {
    value as f64 * area as f64 / extent as f64
}

fn axis_of(axis: WEnum<wl_pointer::Axis>) -> Option<Axis> {
    match axis {
        WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(Axis::Vertical),
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(Axis::Horizontal),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::absolute;

    /// The CI #42 landing: 123,77 of a 1920x1080 extent onto a 1920x1080 area read back
    /// as 122,77 once floored, because (123.0 / 1920.0) * 1920.0 is 122.99999999999999.
    #[test]
    fn the_ci42_point_lands_exactly() {
        assert_eq!(absolute(123, 1920, 1920), 123.0);
        assert_eq!(absolute(77, 1080, 1080), 77.0);
    }

    /// A client naming the area's own size as the extent gets its coordinate back
    /// exactly, at every pixel of the sizes a session actually runs (1080p at scale 1,
    /// the same at 1.25, a nested 1280x720, 1440p, an ultrawide) — not an ulp under it.
    #[test]
    fn naming_the_area_as_the_extent_is_the_identity() {
        for size in [720, 864, 1080, 1280, 1440, 1536, 1920, 2560, 3440] {
            for value in 0..=size {
                assert_eq!(absolute(value, size, size as i32), value as f64, "{value} of {size}");
            }
        }
    }

    /// Extent and area apart: the ends meet, a half is a half, and an extent one pixel
    /// under the area (a client flooring physical/scale where the logical size ceils)
    /// overshoots by exactly its share, never undershoots the pixel asked for.
    #[test]
    fn a_different_extent_still_maps_the_ends_and_the_middle() {
        assert_eq!(absolute(0, 1920, 1080), 0.0);
        assert_eq!(absolute(1920, 1920, 1080), 1080.0);
        assert_eq!(absolute(960, 1920, 1080), 540.0);
        assert_eq!(absolute(500, 1000, 1920), 960.0);
        assert_eq!(absolute(123, 1920, 1921), 123.0640625);
    }
}
