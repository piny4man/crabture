//! Own the X11 CLIPBOARD and answer for several MIME types at once.
//!
//! arboard serves one type per copy, but a capture is offered both as a PNG
//! and as a file, so the clipboard daemon answers the selection requests
//! itself.  Data bigger than one request goes out in INCR chunks.

use anyhow::{Context, Result, bail};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent,
    Window, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

/// The size of one INCR chunk.
const CHUNK: usize = 256 * 1024;

/// A reply too big for one request, sent in chunks as the requestor reads.
struct Transfer {
    requestor: Window,
    property: Atom,
    target: Atom,
    offer: usize,
    sent: usize,
}

/// Put `offers` on the CLIPBOARD and answer requests for them until another
/// client takes the clipboard.
pub fn serve(offers: &[(&str, Vec<u8>)]) -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("failed to connect to the X server")?;
    let root = conn.setup().roots[screen].root;
    let window = conn.generate_id()?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )?;

    let intern = |name: &str| -> Result<Atom> {
        Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
    };
    let clipboard = intern("CLIPBOARD")?;
    let targets = intern("TARGETS")?;
    let incr = intern("INCR")?;
    let kinds: Vec<Atom> = offers
        .iter()
        .map(|(mime, _)| intern(mime))
        .collect::<Result<_>>()?;

    conn.set_selection_owner(window, clipboard, CURRENT_TIME)?;
    if conn.get_selection_owner(clipboard)?.reply()?.owner != window {
        bail!("another client kept the clipboard");
    }
    conn.flush()?;

    // Leave room for the request header.
    let one_request = conn.maximum_request_bytes().saturating_sub(64).max(CHUNK);
    let mut transfers: Vec<Transfer> = Vec::new();
    loop {
        match conn.wait_for_event()? {
            Event::SelectionRequest(request) => {
                let property = answer(
                    &conn,
                    &request,
                    targets,
                    incr,
                    &kinds,
                    offers,
                    one_request,
                    &mut transfers,
                )?;
                notify(&conn, &request, property)?;
            }
            Event::PropertyNotify(event) if event.state == Property::DELETE => {
                let Some(at) = transfers
                    .iter()
                    .position(|t| t.requestor == event.window && t.property == event.atom)
                else {
                    continue;
                };
                let transfer = &mut transfers[at];
                let data = &offers[transfer.offer].1;
                let chunk = &data[transfer.sent..(transfer.sent + CHUNK).min(data.len())];
                conn.change_property8(
                    PropMode::REPLACE,
                    transfer.requestor,
                    transfer.property,
                    transfer.target,
                    chunk,
                )?;
                transfer.sent += chunk.len();
                if chunk.is_empty() {
                    // The empty chunk ends the transfer.
                    transfers.swap_remove(at);
                }
                conn.flush()?;
            }
            Event::SelectionClear(event) if event.selection == clipboard => return Ok(()),
            _ => {}
        }
    }
}

/// Write the reply to `request` and return the property it is in, or `NONE`
/// when the target is not offered.
#[allow(clippy::too_many_arguments)]
fn answer(
    conn: &impl x11rb::connection::Connection,
    request: &SelectionRequestEvent,
    targets: Atom,
    incr: Atom,
    kinds: &[Atom],
    offers: &[(&str, Vec<u8>)],
    one_request: usize,
    transfers: &mut Vec<Transfer>,
) -> Result<Atom> {
    // Obsolete clients leave the property out and mean the target.
    let property = if request.property == NONE {
        request.target
    } else {
        request.property
    };
    if request.target == targets {
        let mut list = vec![targets];
        list.extend_from_slice(kinds);
        conn.change_property32(
            PropMode::REPLACE,
            request.requestor,
            property,
            AtomEnum::ATOM,
            &list,
        )?;
        return Ok(property);
    }
    let Some(offer) = kinds.iter().position(|kind| *kind == request.target) else {
        return Ok(NONE);
    };
    let data = &offers[offer].1;
    if data.len() <= one_request {
        conn.change_property8(
            PropMode::REPLACE,
            request.requestor,
            property,
            request.target,
            data,
        )?;
        return Ok(property);
    }
    conn.change_window_attributes(
        request.requestor,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        request.requestor,
        property,
        incr,
        &[u32::try_from(data.len()).unwrap_or(u32::MAX)],
    )?;
    transfers.retain(|t| !(t.requestor == request.requestor && t.property == property));
    transfers.push(Transfer {
        requestor: request.requestor,
        property,
        target: request.target,
        offer,
        sent: 0,
    });
    Ok(property)
}

fn notify(
    conn: &impl x11rb::connection::Connection,
    request: &SelectionRequestEvent,
    property: Atom,
) -> Result<()> {
    let event = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: request.time,
        requestor: request.requestor,
        selection: request.selection,
        target: request.target,
        property,
    };
    conn.send_event(false, request.requestor, EventMask::NO_EVENT, event)?;
    conn.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use x11rb::protocol::xproto::GetPropertyReply;
    use x11rb::rust_connection::RustConnection;

    /// Ask for `target` the way a pasting client does, following INCR: the
    /// data, and whether it came in INCR chunks.
    fn paste(
        conn: &RustConnection,
        window: Window,
        clipboard: Atom,
        target: Atom,
    ) -> (Vec<u8>, bool) {
        let property = conn
            .intern_atom(false, b"CRABTURE_TEST")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let incr = conn
            .intern_atom(false, b"INCR")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        conn.convert_selection(window, clipboard, target, property, CURRENT_TIME)
            .unwrap();
        conn.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let read = |conn: &RustConnection| -> GetPropertyReply {
            conn.get_property(true, window, property, AtomEnum::ANY, 0, u32::MAX)
                .unwrap()
                .reply()
                .unwrap()
        };
        loop {
            assert!(Instant::now() < deadline, "no SelectionNotify");
            if let Event::SelectionNotify(event) = conn.wait_for_event().unwrap() {
                assert_ne!(event.property, NONE, "target refused");
                break;
            }
        }
        let first = read(conn);
        conn.flush().unwrap();
        if first.type_ != incr {
            return (first.value, false);
        }
        let mut data = Vec::new();
        loop {
            assert!(Instant::now() < deadline, "INCR transfer stalled");
            if let Event::PropertyNotify(event) = conn.wait_for_event().unwrap()
                && event.atom == property
                && event.state == Property::NEW_VALUE
            {
                let chunk = read(conn);
                conn.flush().unwrap();
                if chunk.value.is_empty() {
                    return (data, true);
                }
                data.extend_from_slice(&chunk.value);
            }
        }
    }

    #[test]
    #[ignore = "needs an X display: DISPLAY=:0 cargo test -- --ignored x11::clipboard"]
    fn every_offer_is_pasted_whole_even_when_it_needs_incr() {
        let big: Vec<u8> = (0..20 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let offers = vec![
            ("image/png", big.clone()),
            ("text/uri-list", b"file:///tmp/shot.png\r\n".to_vec()),
        ];
        let server = std::thread::spawn(move || serve(&offers));
        std::thread::sleep(Duration::from_millis(300));

        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id().unwrap();
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .unwrap();
        let atom = |name: &str| {
            conn.intern_atom(false, name.as_bytes())
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let clipboard = atom("CLIPBOARD");

        let targets: Vec<Atom> = paste(&conn, window, clipboard, atom("TARGETS"))
            .0
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_ne_bytes(*bytes))
            .collect();
        assert!(targets.contains(&atom("image/png")));
        assert!(targets.contains(&atom("text/uri-list")));
        assert_eq!(
            paste(&conn, window, clipboard, atom("text/uri-list")),
            (b"file:///tmp/shot.png\r\n".to_vec(), false)
        );
        let (png, chunked) = paste(&conn, window, clipboard, atom("image/png"));
        assert!(chunked, "20 MiB must not fit one request");
        assert_eq!(png, big);

        // Taking the clipboard ends the server.
        conn.set_selection_owner(window, clipboard, CURRENT_TIME)
            .unwrap();
        conn.flush().unwrap();
        server.join().unwrap().unwrap();
    }
}
