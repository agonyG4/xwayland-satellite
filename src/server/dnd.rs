//! Wayland drag-and-drop events addressed to X11 windows.
//!
//! The compositor tells us (as a Wayland client) when a drag enters, moves over, leaves or is
//! dropped on one of our surfaces. Each surface belongs to an X11 window, so the events are
//! resolved to that window here and queued for the X11 side (`xstate::dnd`), which speaks XDND to
//! the window.

use super::clientside::ClientDndEvent;
use super::event::SurfaceScaleFactor;
use super::{InnerServerState, X11Selection};
use hecs::Entity;
use log::{debug, trace};
use smithay_client_toolkit::data_device_manager::data_offer::DragOffer;
use wayland_client::Proxy;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use xcb::x;

/// A drag-and-drop event for an X11 window. Coordinates are in X11 pixels, relative to the window.
pub(crate) enum DndEvent {
    Enter {
        window: x::Window,
        offer: DragOffer,
        x: f64,
        y: f64,
    },
    Motion {
        x: f64,
        y: f64,
    },
    /// The action the compositor selected for the drag changed.
    SelectedAction(DndAction),
    Leave,
    Drop,
}

/// State of the drag currently over one of our surfaces.
#[derive(Default)]
pub(super) struct DndTracker {
    /// Scale to turn the compositor's surface coordinates into X11 pixels, or `None` when the
    /// drag is not over an X11 window (for example over a window decoration).
    scale: Option<f64>,
    pending: Vec<DndEvent>,
}

impl<S: X11Selection> InnerServerState<S> {
    pub(super) fn handle_dnd_events(&mut self) {
        for event in std::mem::take(&mut self.world.dnd_events) {
            match event {
                ClientDndEvent::Enter {
                    offer,
                    surface,
                    x,
                    y,
                } => {
                    self.dnd.scale = None;
                    let entity: Option<Entity> = surface.data().copied();
                    let target = entity.and_then(|entity| {
                        let mut query = self
                            .world
                            .query_one::<(&x::Window, &SurfaceScaleFactor)>(entity)
                            .ok()?;
                        let (window, scale) = query.get()?;
                        Some((*window, scale.0))
                    });
                    let Some((window, scale)) = target else {
                        debug!(
                            "drag entered {} which is not an X11 window; ignoring it",
                            surface.id()
                        );
                        // Tell the compositor nothing here accepts the drop.
                        offer.accept_mime_type(offer.serial, None);
                        continue;
                    };

                    debug!("drag entered {window:?} (scale {scale})");
                    self.dnd.scale = Some(scale);
                    self.dnd.pending.push(DndEvent::Enter {
                        window,
                        offer,
                        x: x * scale,
                        y: y * scale,
                    });
                }
                ClientDndEvent::Motion { x, y } => {
                    if let Some(scale) = self.dnd.scale {
                        self.dnd.pending.push(DndEvent::Motion {
                            x: x * scale,
                            y: y * scale,
                        });
                    }
                }
                ClientDndEvent::SelectedAction(action) => {
                    if self.dnd.scale.is_some() {
                        self.dnd.pending.push(DndEvent::SelectedAction(action));
                    }
                }
                ClientDndEvent::Leave => {
                    if self.dnd.scale.take().is_some() {
                        trace!("drag left");
                        self.dnd.pending.push(DndEvent::Leave);
                    }
                }
                ClientDndEvent::Drop => {
                    if self.dnd.scale.is_some() {
                        self.dnd.pending.push(DndEvent::Drop);
                    }
                }
            }
        }
    }

    /// Drag-and-drop events to deliver to X11 windows, oldest first.
    pub(crate) fn take_dnd_events(&mut self) -> Vec<DndEvent> {
        std::mem::take(&mut self.dnd.pending)
    }

    /// Send requests made on drag offers to the compositor now instead of at the next flush.
    pub(crate) fn flush_client_requests(&self) {
        if let Err(e) = self.queue.flush() {
            log::warn!("Failed to flush drag-and-drop requests: {e:?}");
        }
    }
}
