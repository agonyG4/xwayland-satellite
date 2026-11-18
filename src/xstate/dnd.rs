//! Drag and drop from Wayland sources onto X11 windows (the XDND source side).
//!
//! When the compositor drags something over one of our surfaces, `server::dnd` hands us a
//! [`DndEvent`] naming the X11 window under the pointer. We then act as the XDND source for that
//! window:
//!
//! 1. take ownership of `XdndSelection` so the window can request the data,
//! 2. send `XdndEnter` / `XdndPosition` (waiting for each `XdndStatus` before the next position),
//! 3. mirror the window's `XdndStatus` back to the compositor with `wl_data_offer.accept` and
//!    `set_actions`, which decides the cursor and whether the drop is delivered at all,
//! 4. on a drop send `XdndDrop`, serve the `XdndSelection` requests from the Wayland offer, and
//!    call `wl_data_offer.finish` once the window answers with `XdndFinished`.
//!
//! Spec: <https://www.freedesktop.org/wiki/Specifications/XDND/>

use super::selection::{WaylandIncrInfo, advance_incr};
use super::{Atoms, XState, get_atom_name};
use crate::RealServerState;
use crate::server::dnd::DndEvent;
use log::{debug, trace, warn};
use smithay_client_toolkit::data_device_manager::data_offer::{DragOffer, receive};
use std::io::Read;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use xcb::{Xid, XidNew, x};

/// The highest XDND protocol version we speak.
const XDND_VERSION: u32 = 5;
/// `XdndEnter` carries at most this many types inline; more go in the `XdndTypeList` property.
const INLINE_TYPES: usize = 3;
/// The actions we can negotiate: XDND has more (link, private) but Wayland does not.
const SUPPORTED_ACTIONS: DndAction = DndAction::Copy.union(DndAction::Move).union(DndAction::Ask);

#[derive(Default)]
pub(super) struct DndState {
    session: Option<DndSession>,
}

/// A drag currently over one of our X11 windows.
struct DndSession {
    offer: DragOffer,
    mimes: Vec<DndMime>,
    /// The X11 window being dragged over, or `None` if it does not speak XDND.
    target: Option<DndTarget>,
    /// What the compositor currently has as the selected action.
    selected: DndAction,
    /// What we offer to the compositor and the window.
    allowed: DndAction,
    /// The last action we told the compositor to prefer, to avoid repeating the request.
    last_action: Option<DndAction>,
    owns_selection: bool,
    dropped: bool,
    incr: Option<WaylandIncrInfo>,
}

struct DndTarget {
    /// The window under the pointer (`window` in the XDND client messages).
    window: x::Window,
    /// Where the client messages are sent: the window itself or its `XdndProxy`.
    dest: x::Window,
    version: u32,
    accepted: bool,
    waiting_status: bool,
    pending_position: Option<(i16, i16)>,
}

struct DndMime {
    /// The X11 target name, which is also the Wayland MIME type unless `source` is set.
    name: String,
    atom: x::Atom,
    /// The Wayland MIME type to read when this target is an alias for another type.
    source: Option<String>,
}

impl DndMime {
    fn wayland_mime(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Clone, Copy)]
struct ActionAtoms {
    copy: x::Atom,
    r#move: x::Atom,
    ask: x::Atom,
}

impl From<&Atoms> for ActionAtoms {
    fn from(atoms: &Atoms) -> Self {
        Self {
            copy: atoms.xdnd_action_copy,
            r#move: atoms.xdnd_action_move,
            ask: atoms.xdnd_action_ask,
        }
    }
}

/// The action to prefer among `actions`: copy, then move, then ask.
fn pick_action(actions: DndAction) -> DndAction {
    [DndAction::Copy, DndAction::Move, DndAction::Ask]
        .into_iter()
        .find(|action| actions.contains(*action))
        .unwrap_or(DndAction::empty())
}

fn action_to_atom(atoms: ActionAtoms, action: DndAction) -> x::Atom {
    if action.contains(DndAction::Copy) {
        atoms.copy
    } else if action.contains(DndAction::Move) {
        atoms.r#move
    } else if action.contains(DndAction::Ask) {
        atoms.ask
    } else {
        atoms.copy
    }
}

/// XDND actions we do not know (link, private) are treated as a copy.
fn atom_to_action(atoms: ActionAtoms, atom: x::Atom) -> DndAction {
    match atom {
        a if a == atoms.r#move => DndAction::Move,
        a if a == atoms.ask => DndAction::Ask,
        _ => DndAction::Copy,
    }
}

/// `data.l[1]` of `XdndEnter`: the protocol version in the high byte, and bit 0 set when the types
/// do not fit in the message and are in `XdndTypeList`.
fn pack_enter_flags(version: u32, has_type_list: bool) -> u32 {
    (version << 24) | u32::from(has_type_list)
}

/// `data.l[2]` of `XdndPosition`: root-relative x in the high 16 bits, y in the low 16.
fn pack_coords(x: i16, y: i16) -> u32 {
    (u32::from(x as u16) << 16) | u32::from(y as u16)
}

/// Wayland has no common name for the X11 text target `UTF8_STRING`, so offer it for sources
/// that provide UTF-8 text, as the clipboard does.
fn utf8_alias(mimes: &[String]) -> Option<(&'static str, String)> {
    let has = |name: &str| mimes.iter().any(|m| m == name);
    (has("text/plain;charset=utf-8") && !has("UTF8_STRING"))
        .then(|| ("UTF8_STRING", "text/plain;charset=utf-8".to_string()))
}

impl XState {
    pub(crate) fn handle_dnd_event(&mut self, event: DndEvent, server_state: &mut RealServerState) {
        match event {
            DndEvent::Enter {
                window,
                offer,
                x,
                y,
            } => self.dnd_enter(window, offer, x, y),
            DndEvent::Motion { x, y } => self.dnd_motion(x, y),
            DndEvent::SelectedAction(action) => {
                if let Some(session) = &mut self.dnd.session {
                    if !action.is_empty() {
                        session.selected = action;
                    }
                }
            }
            DndEvent::Leave => {
                if self.dnd.session.as_ref().is_some_and(|s| !s.dropped) {
                    self.end_dnd_session(true);
                }
            }
            DndEvent::Drop => self.dnd_drop(),
        }
        server_state.flush_client_requests();
    }

    /// Handle the X11 half of a drag: replies from the target and requests for the dragged data.
    /// Returns whether the event was consumed.
    pub(super) fn handle_dnd_x_event(
        &mut self,
        event: &xcb::Event,
        server_state: &mut RealServerState,
    ) -> bool {
        match event {
            xcb::Event::X(x::Event::ClientMessage(e)) => {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    return false;
                };
                match e.r#type() {
                    t if t == self.atoms.xdnd_status => self.dnd_status(data),
                    t if t == self.atoms.xdnd_finished => self.dnd_finished(data),
                    _ => return false,
                }
                server_state.flush_client_requests();
                true
            }
            xcb::Event::X(x::Event::SelectionRequest(e))
                if e.selection() == self.atoms.xdnd_selection =>
            {
                self.dnd_selection_request(e, server_state);
                true
            }
            _ => false,
        }
    }

    /// Progress an INCR transfer of dragged data, if `event` is for one.
    pub(super) fn handle_dnd_property_change(&mut self, event: &x::PropertyNotifyEvent) -> bool {
        if event.state() != x::Property::Delete {
            return false;
        }
        match &mut self.dnd.session {
            Some(session) => advance_incr(&mut session.incr, event, &self.connection),
            None => false,
        }
    }

    fn dnd_enter(&mut self, window: x::Window, offer: DragOffer, pos_x: f64, pos_y: f64) {
        // A new drag replaces whatever came before it.
        self.end_dnd_session(true);

        let names = offer.with_mime_types(|mimes| mimes.to_vec());
        let mut mimes: Vec<DndMime> = names
            .iter()
            .map(|name| DndMime {
                name: name.clone(),
                atom: self.intern_atom(name),
                source: None,
            })
            .collect();
        if let Some((alias, source)) = utf8_alias(&names) {
            mimes.push(DndMime {
                name: alias.to_string(),
                atom: self.atoms.utf8_string,
                source: Some(source),
            });
        }

        // Sources that predate wl_data_device_manager v3 do not announce actions: a plain copy.
        let allowed = match offer.source_actions & SUPPORTED_ACTIONS {
            actions if actions.is_empty() => DndAction::Copy,
            actions => actions,
        };
        let preferred = pick_action(allowed);
        // Nothing is accepted until the window says so in its first XdndStatus.
        offer.accept_mime_type(offer.serial, None);
        offer.set_actions(allowed, preferred);

        let mut session = DndSession {
            offer,
            mimes,
            target: None,
            selected: preferred,
            allowed,
            last_action: Some(preferred),
            owns_selection: false,
            dropped: false,
            incr: None,
        };

        match self.find_dnd_target(window) {
            Some((dest, version)) => {
                debug!("dnd: {window:?} accepts XDND v{version} (via {dest:?})");
                self.claim_xdnd_selection(&mut session);
                let target = DndTarget {
                    window,
                    dest,
                    version,
                    accepted: false,
                    waiting_status: false,
                    pending_position: None,
                };
                self.send_dnd_enter(&session, &target);
                session.target = Some(target);
                self.dnd.session = Some(session);
                self.send_dnd_position(pos_x, pos_y);
            }
            None => {
                debug!("dnd: {window:?} does not support XDND");
                self.dnd.session = Some(session);
            }
        }
    }

    fn dnd_motion(&mut self, pos_x: f64, pos_y: f64) {
        let Some(DndSession {
            target: Some(target),
            dropped: false,
            ..
        }) = &mut self.dnd.session
        else {
            return;
        };
        let window = target.window;
        let Some(coords) = self.root_coords(window, pos_x, pos_y) else {
            return;
        };
        // The target gets one position at a time: the next one waits for its status.
        let target = self.dnd_target_mut().unwrap();
        if target.waiting_status {
            target.pending_position = Some(coords);
        } else {
            self.send_dnd_position_at(coords);
        }
    }

    fn dnd_drop(&mut self) {
        let Some(session) = &mut self.dnd.session else {
            return;
        };
        let Some(target) = &session.target else {
            // The window cannot take the drop: leave the drag cancelled.
            self.end_dnd_session(false);
            return;
        };
        if !target.accepted {
            debug!(
                "dnd: dropped on {:?} which did not accept it",
                target.window
            );
            self.end_dnd_session(true);
            return;
        }

        session.dropped = true;
        let (dest, window) = (target.dest, target.window);
        debug!("dnd: dropping on {window:?}");
        self.send_xdnd_message(
            dest,
            window,
            self.atoms.xdnd_drop,
            [self.wm_window.resource_id(), 0, x::CURRENT_TIME, 0, 0],
        );
    }

    fn dnd_status(&mut self, data: [u32; 5]) {
        let atoms = ActionAtoms::from(&self.atoms);
        let Some(session) = &mut self.dnd.session else {
            return;
        };
        let Some(target) = &mut session.target else {
            return;
        };
        let from = data[0];
        if from != target.window.resource_id() && from != target.dest.resource_id() {
            trace!("dnd: ignoring XdndStatus from unrelated window {from}");
            return;
        }

        let accepted = data[1] & 1 != 0;
        target.accepted = accepted;
        target.waiting_status = false;
        let serial = session.offer.serial;

        if accepted {
            let action = atom_to_action(atoms, x::Atom::new(data[4]));
            let mime = session
                .mimes
                .iter()
                .find_map(|m| m.source.is_none().then(|| m.name.clone()))
                .or_else(|| session.mimes.first().map(|m| m.wayland_mime().to_string()));
            session.offer.accept_mime_type(serial, mime);
            if session.last_action != Some(action) {
                session.offer.set_actions(session.allowed, action);
                session.last_action = Some(action);
            }
        } else {
            session.offer.accept_mime_type(serial, None);
        }

        if let Some(coords) = target.pending_position.take() {
            self.send_dnd_position_at(coords);
        }
    }

    fn dnd_finished(&mut self, data: [u32; 5]) {
        let Some(session) = &self.dnd.session else {
            return;
        };
        let Some(target) = &session.target else {
            return;
        };
        let from = data[0];
        if !session.dropped
            || (from != target.window.resource_id() && from != target.dest.resource_id())
        {
            return;
        }

        // Before v5 the window gave no result: assume the drop worked.
        let success = target.version < 5 || data[1] & 1 != 0;
        debug!("dnd: drop finished (success: {success})");
        if success && !session.selected.is_empty() {
            session.offer.finish();
        } else {
            session.offer.destroy();
        }
        self.end_dnd_session(false);
    }

    fn dnd_selection_request(
        &mut self,
        request: &x::SelectionRequestEvent,
        server_state: &mut RealServerState,
    ) {
        let property = if request.property() != x::ATOM_NONE
            && self.fill_dnd_selection(request, server_state)
        {
            request.property()
        } else {
            x::ATOM_NONE
        };

        if let Err(e) = self.connection.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(request.requestor()),
            event_mask: x::EventMask::empty(),
            event: &x::SelectionNotifyEvent::new(
                request.time(),
                request.requestor(),
                request.selection(),
                request.target(),
                property,
            ),
        }) {
            warn!("dnd: failed to answer a selection request: {e:?}");
        }
    }

    /// Write the data for `request` into the requestor's property. Returns whether it worked.
    fn fill_dnd_selection(
        &mut self,
        request: &x::SelectionRequestEvent,
        server_state: &mut RealServerState,
    ) -> bool {
        let max_req_bytes = self.max_req_bytes;
        let Some(session) = &mut self.dnd.session else {
            debug!("dnd: selection request without a drag");
            return false;
        };
        let target = request.target();

        if target == self.atoms.targets {
            let atoms: Box<[x::Atom]> = session.mimes.iter().map(|m| m.atom).collect();
            return self
                .connection
                .send_and_check_request(&x::ChangeProperty {
                    mode: x::PropMode::Replace,
                    window: request.requestor(),
                    property: request.property(),
                    r#type: x::ATOM_ATOM,
                    data: &atoms,
                })
                .inspect_err(|e| warn!("dnd: failed to set targets: {e:?}"))
                .is_ok();
        }

        let Some(mime) = session.mimes.iter().find(|m| m.atom == target) else {
            debug!(
                "dnd: refusing request for unknown target {}",
                get_atom_name(&self.connection, target)
            );
            return false;
        };

        let data = match receive(session.offer.inner(), mime.wayland_mime().to_string()) {
            Ok(mut pipe) => {
                server_state.flush_client_requests();
                let mut data = Vec::new();
                if let Err(e) = pipe.read_to_end(&mut data) {
                    warn!("dnd: failed to read dragged data: {e:?}");
                    return false;
                }
                data
            }
            Err(e) => {
                warn!("dnd: failed to request dragged data: {e:?}");
                return false;
            }
        };

        if data.len() <= max_req_bytes {
            return self
                .connection
                .send_and_check_request(&x::ChangeProperty {
                    mode: x::PropMode::Replace,
                    window: request.requestor(),
                    property: request.property(),
                    r#type: target,
                    data: &data,
                })
                .inspect_err(|e| warn!("dnd: failed to set dragged data: {e:?}"))
                .is_ok();
        }

        // Too large for one request: announce an INCR transfer and send it in chunks as the
        // requestor deletes the property.
        let started = self
            .connection
            .send_and_check_request(&x::ChangeWindowAttributes {
                window: request.requestor(),
                value_list: &[x::Cw::EventMask(x::EventMask::PROPERTY_CHANGE)],
            })
            .and_then(|_| {
                self.connection.send_and_check_request(&x::ChangeProperty {
                    mode: x::PropMode::Replace,
                    window: request.requestor(),
                    property: request.property(),
                    r#type: self.atoms.incr,
                    data: &[data.len() as u32],
                })
            });
        if let Err(e) = started {
            warn!("dnd: failed to start an INCR transfer: {e:?}");
            return false;
        }
        session.incr = Some(WaylandIncrInfo {
            data,
            start: 0,
            property: request.property(),
            target_window: request.requestor(),
            target_type: target,
            max_req_bytes,
        });
        true
    }

    fn end_dnd_session(&mut self, send_leave: bool) {
        let Some(session) = self.dnd.session.take() else {
            return;
        };
        if send_leave && !session.dropped {
            if let Some(target) = &session.target {
                self.send_xdnd_message(
                    target.dest,
                    target.window,
                    self.atoms.xdnd_leave,
                    [self.wm_window.resource_id(), 0, 0, 0, 0],
                );
            }
        }
        if session.owns_selection {
            if let Err(e) = self
                .connection
                .send_and_check_request(&x::SetSelectionOwner {
                    owner: x::WINDOW_NONE,
                    selection: self.atoms.xdnd_selection,
                    time: x::CURRENT_TIME,
                })
            {
                warn!("dnd: failed to release XdndSelection: {e:?}");
            }
        }
    }

    fn dnd_target_mut(&mut self) -> Option<&mut DndTarget> {
        self.dnd.session.as_mut()?.target.as_mut()
    }

    fn intern_atom(&self, name: &str) -> x::Atom {
        self.connection
            .wait_for_reply(self.connection.send_request(&x::InternAtom {
                only_if_exists: false,
                name: name.as_bytes(),
            }))
            .unwrap()
            .atom()
    }

    /// Find the window that receives XDND messages for `window` and the protocol version to use.
    fn find_dnd_target(&self, window: x::Window) -> Option<(x::Window, u32)> {
        let read = |window: x::Window, property: x::Atom, r#type: x::Atom| -> Option<u32> {
            let reply = self
                .connection
                .wait_for_reply(self.connection.send_request(&x::GetProperty {
                    delete: false,
                    window,
                    property,
                    r#type,
                    long_offset: 0,
                    long_length: 1,
                }))
                .ok()?;
            reply.value::<u32>().first().copied()
        };

        // A proxy only counts if it names itself as its own proxy.
        let dest = read(window, self.atoms.xdnd_proxy, x::ATOM_WINDOW)
            .map(x::Window::new)
            .filter(|proxy| {
                read(*proxy, self.atoms.xdnd_proxy, x::ATOM_WINDOW) == Some(proxy.resource_id())
            })
            .unwrap_or(window);
        let version = read(dest, self.atoms.xdnd_aware, x::ATOM_ATOM)
            .or_else(|| read(window, self.atoms.xdnd_aware, x::ATOM_ATOM))?;
        Some((dest, version.min(XDND_VERSION)))
    }

    fn claim_xdnd_selection(&self, session: &mut DndSession) {
        if let Err(e) = self
            .connection
            .send_and_check_request(&x::SetSelectionOwner {
                owner: self.wm_window,
                selection: self.atoms.xdnd_selection,
                time: x::CURRENT_TIME,
            })
        {
            warn!("dnd: could not take XdndSelection: {e:?}");
            return;
        }
        session.owns_selection = true;

        if session.mimes.len() > INLINE_TYPES {
            let atoms: Box<[x::Atom]> = session.mimes.iter().map(|m| m.atom).collect();
            if let Err(e) = self.connection.send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: self.wm_window,
                property: self.atoms.xdnd_type_list,
                r#type: x::ATOM_ATOM,
                data: &atoms,
            }) {
                warn!("dnd: failed to set XdndTypeList: {e:?}");
            }
        }
    }

    fn send_dnd_enter(&self, session: &DndSession, target: &DndTarget) {
        let mut data = [
            self.wm_window.resource_id(),
            pack_enter_flags(target.version, session.mimes.len() > INLINE_TYPES),
            0,
            0,
            0,
        ];
        for (slot, mime) in data[2..].iter_mut().zip(&session.mimes) {
            *slot = mime.atom.resource_id();
        }
        self.send_xdnd_message(target.dest, target.window, self.atoms.xdnd_enter, data);
    }

    /// Send `XdndPosition` for a pointer at (`pos_x`, `pos_y`) in the target window.
    fn send_dnd_position(&mut self, pos_x: f64, pos_y: f64) {
        let Some(window) = self.dnd_target_mut().map(|t| t.window) else {
            return;
        };
        if let Some(coords) = self.root_coords(window, pos_x, pos_y) {
            self.send_dnd_position_at(coords);
        }
    }

    fn send_dnd_position_at(&mut self, (root_x, root_y): (i16, i16)) {
        let atoms = ActionAtoms::from(&self.atoms);
        let wm_window = self.wm_window;
        let Some(session) = &mut self.dnd.session else {
            return;
        };
        let Some(target) = &mut session.target else {
            return;
        };
        target.waiting_status = true;
        let (dest, window) = (target.dest, target.window);
        let action = action_to_atom(atoms, session.selected);
        self.send_xdnd_message(
            dest,
            window,
            self.atoms.xdnd_position,
            [
                wm_window.resource_id(),
                0,
                pack_coords(root_x, root_y),
                x::CURRENT_TIME,
                action.resource_id(),
            ],
        );
    }

    /// The root-relative position of a point in `window`.
    fn root_coords(&self, window: x::Window, pos_x: f64, pos_y: f64) -> Option<(i16, i16)> {
        let reply = self
            .connection
            .wait_for_reply(self.connection.send_request(&x::TranslateCoordinates {
                src_window: window,
                dst_window: self.root,
                src_x: pos_x.round() as i16,
                src_y: pos_y.round() as i16,
            }))
            .inspect_err(|e| debug!("dnd: could not locate {window:?}: {e:?}"))
            .ok()?;
        Some((reply.dst_x(), reply.dst_y()))
    }

    fn send_xdnd_message(
        &self,
        dest: x::Window,
        window: x::Window,
        r#type: x::Atom,
        data: [u32; 5],
    ) {
        if let Err(e) = self.connection.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(dest),
            event_mask: x::EventMask::empty(),
            event: &x::ClientMessageEvent::new(window, r#type, x::ClientMessageData::Data32(data)),
        }) {
            // The window can disappear in the middle of a drag.
            debug!(
                "dnd: failed to send {} to {dest:?}: {e:?}",
                get_atom_name(&self.connection, r#type)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atoms() -> ActionAtoms {
        ActionAtoms {
            copy: x::Atom::new(10),
            r#move: x::Atom::new(11),
            ask: x::Atom::new(12),
        }
    }

    #[test]
    fn picks_copy_before_move_before_ask() {
        assert_eq!(
            pick_action(DndAction::Copy | DndAction::Move),
            DndAction::Copy
        );
        assert_eq!(
            pick_action(DndAction::Move | DndAction::Ask),
            DndAction::Move
        );
        assert_eq!(pick_action(DndAction::Ask), DndAction::Ask);
        assert_eq!(pick_action(DndAction::empty()), DndAction::empty());
    }

    #[test]
    fn actions_round_trip_through_atoms() {
        let atoms = atoms();
        for action in [DndAction::Copy, DndAction::Move, DndAction::Ask] {
            assert_eq!(atom_to_action(atoms, action_to_atom(atoms, action)), action);
        }
    }

    #[test]
    fn unknown_actions_are_a_copy() {
        // XdndActionLink and XdndActionPrivate have no Wayland counterpart.
        assert_eq!(atom_to_action(atoms(), x::Atom::new(99)), DndAction::Copy);
        assert_eq!(action_to_atom(atoms(), DndAction::empty()), atoms().copy);
    }

    #[test]
    fn enter_flags_carry_version_and_type_list_bit() {
        assert_eq!(pack_enter_flags(5, false), 5 << 24);
        assert_eq!(pack_enter_flags(5, true), (5 << 24) | 1);
    }

    #[test]
    fn coordinates_pack_into_one_word() {
        assert_eq!(pack_coords(1, 2), 0x0001_0002);
        // Negative positions (a window left of the root origin) use two's complement halves.
        assert_eq!(pack_coords(-1, -2), 0xFFFF_FFFE);
        assert_eq!(pack_coords(0, -1), 0x0000_FFFF);
    }

    #[test]
    fn utf8_text_gets_an_x11_alias() {
        let mimes = vec![
            "text/uri-list".to_string(),
            "text/plain;charset=utf-8".to_string(),
        ];
        assert_eq!(
            utf8_alias(&mimes),
            Some(("UTF8_STRING", "text/plain;charset=utf-8".to_string()))
        );
    }

    #[test]
    fn no_alias_when_the_source_already_offers_it_or_has_no_text() {
        let both = vec![
            "text/plain;charset=utf-8".to_string(),
            "UTF8_STRING".to_string(),
        ];
        assert_eq!(utf8_alias(&both), None);
        assert_eq!(utf8_alias(&["text/uri-list".to_string()]), None);
    }
}
