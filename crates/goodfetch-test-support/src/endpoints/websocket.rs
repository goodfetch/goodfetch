//! One attempt on a WebSocket listener (ADR 0049), the protocol's or a
//! Live view channel's: the runner opens a WebSocket with the handshake a
//! rule sets, such as a foreign `Host` or no `Origin`, sends a first
//! message, and records whether the listener refused the handshake with a
//! status, replied, closed the connection, or stayed silent.

use std::net::SocketAddr;

use serde_json::Value;
use tungstenite::handshake::client::generate_key;
use tungstenite::{Error, HandshakeError, Message};

use super::connection::{Connection, ListenerAddress, ListenerTls, is_closed, is_silent};
use super::runner::Observed;

/// A WebSocket handshake.
pub(super) struct Handshake<'a> {
    /// The path, with its query string if any.
    pub(super) target: String,
    /// The `Host` header.
    pub(super) host: &'a str,
    /// The `Origin` header, if any.
    pub(super) origin: Option<&'a str>,
    /// The `Authorization: Bearer <token>` header, if any.
    pub(super) bearer: Option<&'a str>,
}

/// Opens a WebSocket to `address` with `handshake`, over `tls` if any,
/// sends `message` as its first message, and reads until the listener
/// replies with an answer `replied` tells, such as a JSON-RPC `result`,
/// closes, or stays silent past the deadline. Other messages, such as
/// errors sent before closing, are no reply.
pub(super) fn attempt(
    address: SocketAddr,
    tls: Option<&ListenerTls>,
    handshake: &Handshake<'_>,
    message: &Value,
    replied: fn(&Value) -> bool,
) -> Observed {
    let connection = match Connection::open(&ListenerAddress::Tcp(address), tls) {
        Ok(connection) => connection,
        Err(error) => {
            return Observed::Unreachable {
                error: error.kind(),
            };
        }
    };
    let scheme = if tls.is_some() { "wss" } else { "ws" };
    let mut request = tungstenite::http::Request::builder()
        .uri(format!("{scheme}://{address}{}", handshake.target))
        .header("Host", handshake.host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key());
    if let Some(origin) = handshake.origin {
        request = request.header("Origin", origin);
    }
    if let Some(bearer) = handshake.bearer {
        request = request.header("Authorization", format!("Bearer {bearer}"));
    }
    let Ok(request) = request.body(()) else {
        return Observed::Malformed;
    };
    let mut socket = match tungstenite::client(request, connection) {
        Ok((socket, _)) => socket,
        Err(HandshakeError::Failure(Error::Http(response))) => {
            return Observed::Answered {
                status: response.status().as_u16(),
                body_length: response.body().as_ref().map_or(0, Vec::len),
            };
        }
        Err(HandshakeError::Failure(error)) => return observed(&error),
        Err(HandshakeError::Interrupted(_)) => return Observed::StayedOpen,
    };
    if let Err(error) = socket.send(Message::text(message.to_string())) {
        return observed(&error);
    }
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => {
                if serde_json::from_str::<Value>(&text).is_ok_and(|answer| replied(&answer)) {
                    return Observed::Replied;
                }
            }
            Ok(Message::Close(_)) => return Observed::Closed,
            Ok(_) => {}
            Err(error) => return observed(&error),
        }
    }
}

/// Opens a WebSocket to `address` with `handshake`, over `tls` if any,
/// sends `hello` and waits for `replied`, then sends `follow_up` and observes
/// whether the listener refuses it with `setup_required`, replies with a
/// `result`, closes, or stays silent.
pub(super) fn attempt_after_hello(
    address: SocketAddr,
    tls: Option<&ListenerTls>,
    handshake: &Handshake<'_>,
    hello: &Value,
    follow_up: &Value,
    replied: fn(&Value) -> bool,
) -> Observed {
    let connection = match Connection::open(&ListenerAddress::Tcp(address), tls) {
        Ok(connection) => connection,
        Err(error) => {
            return Observed::Unreachable {
                error: error.kind(),
            };
        }
    };
    let scheme = if tls.is_some() { "wss" } else { "ws" };
    let mut request = tungstenite::http::Request::builder()
        .uri(format!("{scheme}://{address}{}", handshake.target))
        .header("Host", handshake.host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key());
    if let Some(origin) = handshake.origin {
        request = request.header("Origin", origin);
    }
    if let Some(bearer) = handshake.bearer {
        request = request.header("Authorization", format!("Bearer {bearer}"));
    }
    let Ok(request) = request.body(()) else {
        return Observed::Malformed;
    };
    let mut socket = match tungstenite::client(request, connection) {
        Ok((socket, _)) => socket,
        Err(HandshakeError::Failure(Error::Http(response))) => {
            return Observed::Answered {
                status: response.status().as_u16(),
                body_length: response.body().as_ref().map_or(0, Vec::len),
            };
        }
        Err(HandshakeError::Failure(error)) => return observed(&error),
        Err(HandshakeError::Interrupted(_)) => return Observed::StayedOpen,
    };
    if let Err(error) = socket.send(Message::text(hello.to_string())) {
        return observed(&error);
    }
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => {
                if serde_json::from_str::<Value>(&text).is_ok_and(|answer| replied(&answer)) {
                    break;
                }
            }
            Ok(Message::Close(_)) => return Observed::Closed,
            Ok(_) => {}
            Err(error) => return observed(&error),
        }
    }
    if let Err(error) = socket.send(Message::text(follow_up.to_string())) {
        return observed(&error);
    }
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if value.get("id").is_none() {
                    continue;
                }
                if value["error"]["data"]["code"].as_str() == Some("setup_required") {
                    return Observed::SetupRequired;
                }
                if value.get("result").is_some() {
                    return Observed::Replied;
                }
                return Observed::Malformed;
            }
            Ok(Message::Close(_)) => return Observed::Closed,
            Ok(_) => {}
            Err(error) => return observed(&error),
        }
    }
}

/// What a WebSocket's failure shows.
fn observed(error: &Error) -> Observed {
    match error {
        Error::ConnectionClosed
        | Error::AlreadyClosed
        | Error::Protocol(
            tungstenite::error::ProtocolError::ResetWithoutClosingHandshake
            | tungstenite::error::ProtocolError::HandshakeIncomplete,
        ) => Observed::Closed,
        Error::Io(error) if is_silent(error) => Observed::StayedOpen,
        Error::Io(error) if is_closed(error) => Observed::Closed,
        Error::Io(error) => Observed::Unreachable {
            error: error.kind(),
        },
        _ => Observed::Malformed,
    }
}
