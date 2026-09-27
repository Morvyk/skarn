//! The wire (02 §4): JSON Lines, one UTF-8 JSON object per `\n`-terminated line in both
//! directions.
//!
//! * A request is `{"id":…,"method":"…","params":…}`; `id` (a number or a string) is echoed in the
//!   reply, `params` absent means `{}`. Any other top-level key is `invalid-request`.
//! * A reply is `{"id":…,"ok":{…}}` or `{"id":…,"error":{"code":"…","message":"…"}}`.
//! * An event is `{"event":"…",…}`, and never has an `id`, `ok` or `error` key.

use std::fmt;

use serde::de::{self, DeserializeOwned, Deserializer};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{ErrorBody, ErrorCode};
use crate::event::Event;
use crate::request::{Method, Request};

/// What a client puts in `id`: echoed verbatim in the reply.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(u64),
    String(String),
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestId::Number(n) => write!(f, "{n}"),
            RequestId::String(s) => write!(f, "{s:?}"),
        }
    }
}

impl From<u64> for RequestId {
    fn from(n: u64) -> RequestId {
        RequestId::Number(n)
    }
}

/// A request line that could not be turned into a [`ClientMessage`]: the error reply to send,
/// with the request's `id` when it could be read.
#[derive(Clone, Debug, PartialEq)]
pub struct RequestError {
    pub id: Option<RequestId>,
    pub error: ErrorBody,
}

impl RequestError {
    /// The reply to send for it.
    pub fn reply(self) -> Reply {
        Reply::error(self.id, self.error)
    }
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for RequestError {}

/// What a client sends.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientMessage {
    pub id: Option<RequestId>,
    pub request: Request,
}

impl ClientMessage {
    /// A request with an id.
    pub fn new(id: impl Into<RequestId>, request: Request) -> ClientMessage {
        ClientMessage {
            id: Some(id.into()),
            request,
        }
    }

    /// A typed request, for clients.
    pub fn call<M: Method>(id: impl Into<RequestId>, params: &M) -> Result<ClientMessage, ErrorBody> {
        let params =
            serde_json::to_value(params).map_err(|err| ErrorBody::new(ErrorCode::InvalidParams, err.to_string()))?;
        Ok(ClientMessage::new(id, Request::from_parts(M::NAME, Some(params))?))
    }

    /// Parses one line (without its `\n`; a trailing `\r` is ignored), with the error code the
    /// server answers for each kind of failure: `parse-error` for invalid UTF-8 or anything but a
    /// JSON object, `invalid-request` for an unexpected top-level key or a bad `id` or `method`,
    /// then `unknown-method` or `invalid-params` from [`Request::from_parts`].
    pub fn parse(line: &[u8]) -> Result<ClientMessage, RequestError> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let parse_error = |message: String| RequestError {
            id: None,
            error: ErrorBody::new(ErrorCode::ParseError, message),
        };
        let text = std::str::from_utf8(line).map_err(|err| parse_error(format!("the line is not UTF-8: {err}")))?;
        let value: Value = serde_json::from_str(text).map_err(|err| parse_error(format!("not JSON: {err}")))?;
        let Value::Object(object) = value else {
            return Err(parse_error("a request is a JSON object".into()));
        };
        ClientMessage::from_object(object)
    }

    /// Checks the envelope of an already parsed request object.
    pub fn from_object(mut object: Map<String, Value>) -> Result<ClientMessage, RequestError> {
        let invalid = |id: Option<RequestId>, message: String| RequestError {
            id,
            error: ErrorBody::new(ErrorCode::InvalidRequest, message),
        };
        let id = match object.remove("id") {
            None | Some(Value::Null) => None,
            Some(id) => Some(RequestId::deserialize(&id).map_err(|_| {
                invalid(
                    None,
                    format!("`id` must be an unsigned integer or a string, found {id}"),
                )
            })?),
        };
        let method = match object.remove("method") {
            Some(Value::String(method)) => method,
            Some(other) => return Err(invalid(id, format!("`method` must be a string, found {other}"))),
            None => return Err(invalid(id, "`method` is missing".into())),
        };
        let params = object.remove("params");
        if let Some(key) = object.keys().next() {
            return Err(invalid(
                id,
                format!("unexpected key `{key}`: a request has only id, method and params"),
            ));
        }
        match Request::from_parts(&method, params) {
            Ok(request) => Ok(ClientMessage { id, request }),
            Err(error) => Err(RequestError { id, error }),
        }
    }
}

impl Serialize for ClientMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if let Some(id) = &self.id {
            map.serialize_entry("id", id)?;
        }
        map.serialize_entry("method", self.request.method())?;
        map.serialize_entry("params", &self.request.params())?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for ClientMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<ClientMessage, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::Object(object) => ClientMessage::from_object(object).map_err(de::Error::custom),
            other => Err(de::Error::custom(format!("a request is a JSON object, found {other}"))),
        }
    }
}

/// A reply: `{"id":…,"ok":{…}}` or `{"id":…,"error":{…}}`. `id` is `null` when the request had
/// none (or it could not be read).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub id: Option<RequestId>,
    #[serde(flatten)]
    pub result: ReplyResult,
}

/// The outcome in a reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplyResult {
    /// The method's reply struct, serialised as an object.
    Ok(Value),
    Error(ErrorBody),
}

impl Reply {
    /// A success carrying `reply` (a method's reply struct).
    pub fn ok<T: Serialize>(id: Option<RequestId>, reply: &T) -> Reply {
        let value = serde_json::to_value(reply).expect("reply structs are plain data and always serialise");
        Reply {
            id,
            result: ReplyResult::Ok(value),
        }
    }

    pub fn error(id: Option<RequestId>, error: ErrorBody) -> Reply {
        Reply {
            id,
            result: ReplyResult::Error(error),
        }
    }

    /// The typed `ok` object, or the error body (a malformed `ok` is reported as
    /// `internal-error`).
    pub fn into_result<T: DeserializeOwned>(self) -> Result<T, ErrorBody> {
        match self.result {
            ReplyResult::Ok(value) => serde_json::from_value(value)
                .map_err(|err| ErrorBody::new(ErrorCode::InternalError, format!("malformed reply: {err}"))),
            ReplyResult::Error(error) => Err(error),
        }
    }
}

/// What the server sends: a reply or an event, told apart by the `event` key. Short-lived wire
/// data, so the size of `Event` is not worth a box.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum ServerMessage {
    Reply(Reply),
    Event(Event),
}

impl Serialize for ServerMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ServerMessage::Reply(reply) => reply.serialize(serializer),
            ServerMessage::Event(event) => event.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ServerMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<ServerMessage, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if value.get("event").is_some() {
            Event::deserialize(value)
                .map(ServerMessage::Event)
                .map_err(de::Error::custom)
        } else {
            Reply::deserialize(value)
                .map(ServerMessage::Reply)
                .map_err(de::Error::custom)
        }
    }
}

/// Serialises one message as a line: compact JSON and a `\n`.
pub fn to_line<T: Serialize + ?Sized>(message: &T) -> Vec<u8> {
    let mut line = serde_json::to_vec(message).expect("wire messages always serialise");
    line.push(b'\n');
    line
}

/// A line longer than the buffer's limit arrived: framing is lost, and the reader closes the
/// connection after answering `request-too-large`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineTooLong {
    /// The limit, in bytes.
    pub max: usize,
}

impl fmt::Display for LineTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a line is longer than {} bytes", self.max)
    }
}

impl std::error::Error for LineTooLong {}

/// An incremental line splitter with a length cap, shared by the server, the client and async
/// readers: feed it whatever `read` returned and take whole lines out.
///
/// A line's `\n` is removed, a `\r` before it too, and empty lines are skipped. A line (without
/// its terminator) longer than `max` is an error as soon as it is known to be too long, even
/// before its `\n` arrives, so a peer cannot make the buffer grow without bound.
#[derive(Debug)]
pub struct LineBuffer {
    buf: Vec<u8>,
    /// Where the next line starts.
    start: usize,
    /// How far `buf[start..]` has been searched for a `\n`.
    scanned: usize,
    max: usize,
}

impl LineBuffer {
    pub fn new(max: usize) -> LineBuffer {
        LineBuffer {
            buf: Vec::new(),
            start: 0,
            scanned: 0,
            max,
        }
    }

    /// Appends what was read.
    pub fn extend(&mut self, data: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
            self.scanned = 0;
        } else if self.start > 4096 && self.start * 2 > self.buf.len() {
            // Move the partial line to the front once the consumed part dominates.
            self.buf.drain(..self.start);
            self.scanned -= self.start;
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// The next whole line, if one has arrived.
    pub fn next_line(&mut self) -> Option<Result<Vec<u8>, LineTooLong>> {
        loop {
            let pending = &self.buf[self.scanned..];
            let Some(newline) = pending.iter().position(|&b| b == b'\n') else {
                self.scanned = self.buf.len();
                // A `\r` may still be stripped from a line of `max + 1` bytes.
                let length = self.buf.len() - self.start;
                let limit = if self.buf.last() == Some(&b'\r') {
                    self.max + 1
                } else {
                    self.max
                };
                if length > limit {
                    return Some(Err(LineTooLong { max: self.max }));
                }
                return None;
            };
            let end = self.scanned + newline;
            let mut line = &self.buf[self.start..end];
            self.start = end + 1;
            self.scanned = self.start;
            if let Some(stripped) = line.strip_suffix(b"\r") {
                line = stripped;
            }
            if line.len() > self.max {
                return Some(Err(LineTooLong { max: self.max }));
            }
            if !line.is_empty() {
                return Some(Ok(line.to_vec()));
            }
        }
    }

    /// Bytes buffered but not yet returned as lines.
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.start
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::action::Action;

    #[test]
    fn requests_parse_with_the_right_error_codes() {
        let ok = ClientMessage::parse(br#"{"id":7,"method":"window","params":{"id":"abc"}}"#).unwrap();
        assert_eq!(ok.id, Some(RequestId::Number(7)));
        assert_eq!(ok.request.method(), "window");
        let no_params = ClientMessage::parse(b"{\"method\":\"windows\"}\r").unwrap();
        assert_eq!(no_params.id, None);
        let string_id = ClientMessage::parse(br#"{"id":"a","method":"action","params":"exit"}"#).unwrap();
        assert_eq!(string_id.request, Request::Action(Action::EXIT));

        let code = |line: &[u8]| ClientMessage::parse(line).unwrap_err();
        assert_eq!(code(b"\xff\xfe").error.code, ErrorCode::ParseError);
        assert_eq!(code(b"[1,2]").error.code, ErrorCode::ParseError);
        assert_eq!(code(b"{nope").error.code, ErrorCode::ParseError);
        let extra = code(br#"{"id":3,"method":"windows","extra":1}"#);
        assert_eq!(
            (extra.error.code, extra.id),
            (ErrorCode::InvalidRequest, Some(RequestId::Number(3)))
        );
        assert_eq!(code(br#"{"id":1}"#).error.code, ErrorCode::InvalidRequest);
        assert_eq!(code(br#"{"method":3}"#).error.code, ErrorCode::InvalidRequest);
        assert_eq!(
            code(br#"{"id":-1,"method":"windows"}"#).error.code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            code(br#"{"id":1.5,"method":"windows"}"#).error.code,
            ErrorCode::InvalidRequest
        );
        let unknown = code(br#"{"id":"x","method":"nope"}"#);
        assert_eq!(
            (unknown.error.code, unknown.id),
            (ErrorCode::UnknownMethod, Some(RequestId::String("x".into())))
        );
        assert_eq!(
            code(br#"{"method":"windows","params":{"a":1}}"#).error.code,
            ErrorCode::InvalidParams
        );
        assert_eq!(
            code(br#"{"method":"windows","params":[]}"#).error.code,
            ErrorCode::InvalidParams
        );

        let line = to_line(&ok);
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(ClientMessage::parse(&line[..line.len() - 1]).unwrap(), ok);
    }

    #[test]
    fn replies_and_events_are_told_apart() {
        let reply: ServerMessage = serde_json::from_str(r#"{"id":1,"ok":{}}"#).unwrap();
        assert!(matches!(
            reply,
            ServerMessage::Reply(Reply {
                result: ReplyResult::Ok(_),
                ..
            })
        ));
        let error: ServerMessage =
            serde_json::from_str(r#"{"id":null,"error":{"code":"busy","message":"m"}}"#).unwrap();
        let ServerMessage::Reply(Reply {
            id: None,
            result: ReplyResult::Error(body),
        }) = error
        else {
            panic!()
        };
        assert_eq!(body.code, ErrorCode::Busy);
        let event: ServerMessage = serde_json::from_str(r#"{"event":"shutdown","reason":"exit"}"#).unwrap();
        assert_eq!(event, ServerMessage::Event(Event::Shutdown { reason: "exit".into() }));
        let future: ServerMessage = serde_json::from_str(r#"{"event":"hologram","x":1}"#).unwrap();
        assert_eq!(future, ServerMessage::Event(Event::Unknown));
        assert!(serde_json::from_str::<ServerMessage>(r#"{"id":1}"#).is_err());
        assert_eq!(
            String::from_utf8(to_line(&Reply::ok(Some(2.into()), &json!({"a": 1})))).unwrap(),
            "{\"id\":2,\"ok\":{\"a\":1}}\n"
        );
        assert_eq!(
            serde_json::to_string(&Reply::error(None, ErrorBody::new(ErrorCode::Busy, "m"))).unwrap(),
            r#"{"id":null,"error":{"code":"busy","message":"m"}}"#
        );
    }

    #[test]
    fn line_buffer_splits_strips_and_caps() {
        let mut lines = LineBuffer::new(8);
        lines.extend(b"ab");
        assert_eq!(lines.next_line(), None);
        lines.extend(b"c\r\n\n\r\nde\nf");
        assert_eq!(lines.next_line(), Some(Ok(b"abc".to_vec())));
        assert_eq!(lines.next_line(), Some(Ok(b"de".to_vec())));
        assert_eq!(lines.next_line(), None);
        assert_eq!(lines.buffered(), 1);
        lines.extend(b"1234567\n");
        assert_eq!(lines.next_line(), Some(Ok(b"f1234567".to_vec())), "exactly the limit");
        lines.extend(b"12345678\r\n");
        assert_eq!(lines.next_line(), Some(Ok(b"12345678".to_vec())), "the limit plus a CR");
        lines.extend(b"123456789");
        assert_eq!(
            lines.next_line(),
            Some(Err(LineTooLong { max: 8 })),
            "known too long before its newline"
        );

        let mut big = LineBuffer::new(64);
        for i in 0..10_000 {
            big.extend(format!("line {i}\n").as_bytes());
            assert_eq!(big.next_line(), Some(Ok(format!("line {i}").into_bytes())));
        }
        assert_eq!(big.buffered(), 0);
    }
}
