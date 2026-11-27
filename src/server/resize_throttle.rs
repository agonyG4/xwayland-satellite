//! Paces interactive resizes of X11 windows to the rate the client actually draws.
//!
//! During an interactive resize the compositor sends a configure for every pointer step. Acking
//! each one at once and resizing the X window makes Xwayland commit a buffer of the new size
//! straight away, before the client has drawn into it. The compositor takes that commit as the
//! client keeping up and sends the next size, so a client such as Steam (CEF, no
//! `_NET_WM_SYNC_REQUEST`) is resized hundreds of times a second, redoes its layout for most of
//! them without ever finishing, and the window shows stale content that jumps between sizes.
//!
//! While a resize is in progress, satellite therefore applies a new X size only after the client
//! has drawn a whole frame at the previous one, seen as a damage report covering exactly the
//! window at that size. The X server's own damage for a resize never matches it: it covers the
//! old size plus the newly exposed strips. Steam also keeps presenting frames at the size it had
//! before (its renderer lags a step behind), which don't count either. Configures that arrive in
//! the meantime update the Wayland viewport immediately, stretching the current content to follow
//! the pointer. Only the newest size is applied to X11. After release, compositor ownership lasts
//! until the final frame is drawn, so a delayed client request cannot undo the user's resize.
//! A client that does not draw is waited on for at most [`RESIZE_PAINT_TIMEOUT`].

use super::event::SurfaceEvents;
use super::*;
use log::trace;
use std::time::{Duration, Instant};

/// Longest wait for a client to draw at the size it was given before the next one is applied.
pub(super) const RESIZE_PAINT_TIMEOUT: Duration = Duration::from_millis(40);
const MIN_RESIZE_PAINT_TIMEOUT: Duration = Duration::from_millis(16);

// A successful full paint is evidence for the next wait, not a promise.
// Leave headroom for client scheduling jitter and retain a bounded fallback.
fn paint_timeout(sample: Option<Duration>) -> Duration {
    sample.map_or(RESIZE_PAINT_TIMEOUT, |sample| {
        sample.saturating_mul(2).clamp(MIN_RESIZE_PAINT_TIMEOUT, RESIZE_PAINT_TIMEOUT)
    })
}

/// The outcome of applying an xdg toplevel configure, as seen by the resize throttle.
pub(super) struct ResizeStep {
    pub window: x::Window,
    /// The configure carried the `resizing` state.
    pub resizing: bool,
    /// The configure changed the size of the X window.
    pub size_changed: bool,
    pub width: u16,
    pub height: u16,
}

/// Throttle state of a toplevel that is being resized interactively.
#[derive(Debug, Default)]
pub(super) struct ResizeThrottle {
    /// The size last applied, while the client has not drawn at it yet.
    awaiting: Option<AwaitingPaint>,
    /// The newest configure, already previewed and acked, awaiting an X resize.
    held_serial: Option<u32>,
    /// The pointer was released; retain ownership until the final paint or timeout.
    finishing: bool,
    /// Smoothed full-paint duration, local to this resize interaction.
    paint_latency: Option<Duration>,
    /// Damage reports are enabled for the window.
    pub(super) tracking: bool,
}

#[derive(Debug)]
struct AwaitingPaint {
    width: u16,
    height: u16,
    // Until ConfigureWindow has actually been issued, there is no paint deadline.
    started: Option<Instant>,
    deadline: Option<Instant>,
}

impl<C: XConnection> ServerState<C> {
    /// Holds the X resize back if the client has not drawn at the last applied size.
    pub(super) fn hold_resize_configure(&mut self, target: Entity, serial: u32) -> bool {
        let resizing = self
            .world
            .get::<&SurfaceRole>(target)
            .is_ok_and(|role| matches!(&*role, SurfaceRole::Toplevel(Some(t)) if t.resizing));
        if !resizing {
            return false;
        }
        let Ok(mut throttle) = self.world.get::<&mut ResizeThrottle>(target) else {
            return false;
        };
        let Some(awaiting) = &throttle.awaiting else {
            return false;
        };
        if awaiting.deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            throttle.awaiting = None;
            throttle.paint_latency = None;
            return false;
        }
        trace!("holding resize configure {serial} until the client draws");
        throttle.held_serial = Some(serial);
        true
    }

    /// Updates the throttle after a toplevel configure was acked and applied.
    pub(super) fn note_resize_configure_applied(&mut self, target: Entity, step: ResizeStep) {
        let tracked = self.world.get::<&ResizeThrottle>(target).is_ok();
        if !step.resizing && !tracked {
            return;
        }

        if !tracked {
            self.world
                .insert_one(target, ResizeThrottle::default())
                .unwrap();
        }
        let mut throttle = self.inner.world.get::<&mut ResizeThrottle>(target).unwrap();
        throttle.held_serial = None;
        throttle.finishing = !step.resizing;
        if !throttle.tracking {
            throttle.tracking = self.connection.set_damage_tracking(step.window, true);
        }
        if throttle.tracking && step.size_changed {
            throttle.awaiting = Some(AwaitingPaint {
                width: step.width,
                height: step.height,
                started: None,
                deadline: None,
            });
        }
        let finished = throttle.finishing && throttle.awaiting.is_none();
        drop(throttle);
        if finished {
            self.finish_resize_tracking(target, step.window);
        }
    }

    /// Start the paint clock only after the X request has actually been sent.
    /// A failed configure must not leave a window stuck in compositor ownership.
    pub(super) fn note_resize_request_sent(&mut self, target: Entity, window: x::Window, dims: PendingSurfaceState, sent: bool) {
        let Ok(mut throttle) = self.world.get::<&mut ResizeThrottle>(target) else {
            return;
        };
        if !sent {
            drop(throttle);
            if let Ok(mut win) = self.world.get::<&mut WindowData>(target) {
                win.pending_configure_size = None;
                win.resize_visual_size = None;
            }
            self.finish_resize_tracking(target, window);
            return;
        }
        let timeout = paint_timeout(throttle.paint_latency);
        if let Some(awaiting) = throttle.awaiting.as_mut()
            && awaiting.started.is_none()
            && (i32::from(awaiting.width), i32::from(awaiting.height)) == (dims.width, dims.height)
        {
            let now = Instant::now();
            awaiting.started = Some(now);
            awaiting.deadline = Some(now + timeout);
        }
    }

    fn finish_resize_tracking(&mut self, target: Entity, window: x::Window) {
        if let Ok(throttle) = self.world.remove_one::<ResizeThrottle>(target)
            && throttle.tracking
        {
            self.connection.set_damage_tracking(window, false);
        }
    }

    /// Handles a damage report for `window`: `area` is the damaged rectangle and `size` the
    /// window's size at the time.
    pub fn window_damaged(&mut self, window: x::Window, area: x::Rectangle, size: (u16, u16)) {
        let Some(&entity) = self.windows.get(&window) else {
            return;
        };
        let (held, finishing) = {
            let Ok(mut throttle) = self.world.get::<&mut ResizeThrottle>(entity) else {
                return;
            };
            let Some(awaiting) = throttle.awaiting.as_mut() else {
                return;
            };
            let whole_frame = (area.x, area.y, area.width, area.height)
                == (0, 0, awaiting.width, awaiting.height);
            if !whole_frame || size != (awaiting.width, awaiting.height) {
                return;
            }
            let Some(started) = awaiting.started else {
                return;
            };
            let sample = started.elapsed();
            throttle.paint_latency = Some(throttle.paint_latency.map_or(sample, |previous| {
                previous.mul_f64(0.75) + sample.mul_f64(0.25)
            }));
            throttle.awaiting = None;
            (throttle.held_serial.take(), throttle.finishing)
        };
        if finishing {
            self.finish_resize_tracking(entity, window);
        } else if let Some(serial) = held {
            trace!(
                "{window:?} drew at {}x{}, applying held configure {serial}",
                size.0, size.1
            );
            SurfaceEvents::apply_xdg_configure(entity, None, self);
        }
    }

    /// The earliest time a held resize configure has to be applied without waiting further.
    pub fn resize_throttle_deadline(&self) -> Option<Instant> {
        self.world
            .query::<&ResizeThrottle>()
            .iter()
            .filter(|(_, throttle)| throttle.held_serial.is_some() || throttle.finishing)
            .filter_map(|(_, throttle)| throttle.awaiting.as_ref().and_then(|a| a.deadline))
            .min()
    }

    /// Applies the held resize configures whose client did not draw before `now`.
    pub fn expire_resize_throttles(&mut self, now: Instant) {
        let expired = self
            .world
            .query_mut::<(&x::Window, &mut ResizeThrottle)>()
            .into_iter()
            .filter(|(_, (_, throttle))| {
                (throttle.held_serial.is_some() || throttle.finishing)
                    && throttle
                        .awaiting
                        .as_ref()
                        .and_then(|a| a.deadline)
                        .is_some_and(|deadline| deadline <= now)
            })
            .map(|(entity, (window, throttle))| {
                throttle.awaiting = None;
                throttle.paint_latency = None;
                (
                    entity,
                    *window,
                    throttle.held_serial.take(),
                    throttle.finishing,
                )
            })
            .collect::<Vec<_>>();
        for (entity, window, serial, finishing) in expired {
            if finishing {
                self.finish_resize_tracking(entity, window);
            } else if let Some(serial) = serial {
                debug!("client did not draw in time, applying held resize configure {serial}");
                SurfaceEvents::apply_xdg_configure(entity, None, self);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_timeout_is_bounded_and_has_headroom() {
        assert_eq!(paint_timeout(None), Duration::from_millis(40));
        assert_eq!(paint_timeout(Some(Duration::from_millis(3))), Duration::from_millis(16));
        assert_eq!(paint_timeout(Some(Duration::from_millis(12))), Duration::from_millis(24));
        assert_eq!(paint_timeout(Some(Duration::from_millis(100))), Duration::from_millis(40));
    }
}
