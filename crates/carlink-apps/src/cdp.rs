//! A minimal Chrome DevTools Protocol client (JSON over WebSocket).
//!
//! Only what the YouTube player and the sign-in window need: the target list
//! on `127.0.0.1`, one page session, request/response matching by id,
//! `Runtime.evaluate`, and events for a caller that asks for them
//! ([`CdpSocket::next_event`]; [`CdpSocket::call`] skips them). The DevTools
//! port is loopback-only by construction: [`CdpSocket::connect`] refuses
//! other hosts.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Failures of the DevTools link.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CdpError {
    /// No DevTools endpoint answered on the loopback port.
    #[error("browser DevTools not reachable")]
    Unreachable,
    /// The browser answered with an error or an unexpected shape.
    #[error("browser protocol error: {0}")]
    Protocol(String),
    /// A command did not finish in time.
    #[error("browser command timed out")]
    Timeout,
    /// The socket broke.
    #[error("browser connection lost: {0}")]
    Io(String),
}

/// Encodes one request.
pub fn encode_request(id: u64, method: &str, params: &Value) -> String {
    json!({"id": id, "method": method, "params": params}).to_string()
}

/// A matched response.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The `result` member.
    Result(Value),
    /// The `error.message` member.
    Error(String),
}

/// Returns the reply to request `id` when `text` is that response.
/// Events and replies to other ids return `None`.
pub fn match_reply(text: &str, id: u64) -> Option<Reply> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("id")?.as_u64()? != id {
        return None;
    }
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_string();
        return Some(Reply::Error(msg));
    }
    Some(Reply::Result(
        v.get("result").cloned().unwrap_or(Value::Null),
    ))
}

/// An event the browser sent on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// `Fetch.requestPaused`, ...
    pub method: String,
    /// The `params` member.
    pub params: Value,
}

/// Parses an event; replies and other text give `None`.
pub fn parse_event(text: &str) -> Option<Event> {
    let mut v: Value = serde_json::from_str(text).ok()?;
    if v.get("id").is_some() {
        return None;
    }
    Some(Event {
        method: v.get("method")?.as_str()?.to_string(),
        params: v.get_mut("params").map(Value::take).unwrap_or(Value::Null),
    })
}

/// One entry of `/json/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// `page`, `service_worker`, ...
    pub kind: String,
    /// Current URL.
    pub url: String,
    /// WebSocket endpoint, when the target accepts commands.
    pub ws: Option<String>,
}

/// Parses the target list.
pub fn parse_targets(json_text: &str) -> Vec<Target> {
    let Ok(v) = serde_json::from_str::<Value>(json_text) else {
        return Vec::new();
    };
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some(Target {
                kind: t.get("type")?.as_str()?.to_string(),
                url: t
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                ws: t
                    .get("webSocketDebuggerUrl")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
        })
        .collect()
}

/// The WebSocket of the first page target.
pub fn pick_page(targets: &[Target]) -> Option<String> {
    targets
        .iter()
        .find(|t| t.kind == "page" && t.ws.is_some())
        .and_then(|t| t.ws.clone())
}

/// Decodes a `Transfer-Encoding: chunked` body.
pub fn decode_chunked(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let line_end = rest.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&rest[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        // A huge declared size must not overflow: it is simply past the data.
        let needed = size.checked_add(2)?;
        if rest.len() < needed {
            return None;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[needed..];
    }
}

/// Largest DevTools HTTP reply read, bytes. The target list is a few KiB.
pub const HTTP_REPLY_CAP: u64 = 1024 * 1024;

/// A plain HTTP/1.1 GET to `127.0.0.1:port` returning the body of a 200 reply.
pub async fn http_get(port: u16, path: &str, budget: Duration) -> Result<String, CdpError> {
    let exchange = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|_| CdpError::Unreachable)?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|e| CdpError::Io(e.to_string()))?;
        let mut raw = Vec::new();
        (&mut stream)
            .take(HTTP_REPLY_CAP)
            .read_to_end(&mut raw)
            .await
            .map_err(|e| CdpError::Io(e.to_string()))?;
        if raw.len() as u64 >= HTTP_REPLY_CAP {
            return Err(CdpError::Protocol("DevTools reply too large".into()));
        }
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| CdpError::Protocol("no HTTP header".into()))?;
        let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        if !head.starts_with("http/1.1 200") && !head.starts_with("http/1.0 200") {
            return Err(CdpError::Protocol("DevTools answered with an error".into()));
        }
        let body = &raw[split + 4..];
        let bytes = if head.contains("transfer-encoding: chunked") {
            decode_chunked(body).ok_or_else(|| CdpError::Protocol("bad chunked body".into()))?
        } else {
            body.to_vec()
        };
        String::from_utf8(bytes).map_err(|_| CdpError::Protocol("body is not UTF-8".into()))
    };
    tokio::time::timeout(budget, exchange)
        .await
        .unwrap_or(Err(CdpError::Timeout))
}

/// A WebSocket session with one page.
#[derive(Debug)]
pub struct CdpSocket {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl CdpSocket {
    /// Connects to a page WebSocket. Only loopback endpoints are accepted.
    pub async fn connect(ws_url: &str) -> Result<Self, CdpError> {
        let url = url::Url::parse(ws_url).map_err(|e| CdpError::Protocol(e.to_string()))?;
        let loopback = matches!(
            url.host_str(),
            Some("127.0.0.1") | Some("localhost") | Some("[::1]")
        );
        if url.scheme() != "ws" || !loopback {
            return Err(CdpError::Protocol(
                "DevTools endpoint must be loopback ws://".into(),
            ));
        }
        let (ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|_| CdpError::Unreachable)?;
        Ok(Self { ws, next_id: 1 })
    }

    /// Sends one command and waits for its reply.
    pub async fn call(
        &mut self,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, CdpError> {
        let id = self.next_id;
        self.next_id += 1;
        let text = encode_request(id, method, &params);
        let exchange = async {
            self.ws
                .send(Message::Text(text.into()))
                .await
                .map_err(|e| CdpError::Io(e.to_string()))?;
            loop {
                let frame = self
                    .ws
                    .next()
                    .await
                    .ok_or_else(|| CdpError::Io("socket closed".into()))?
                    .map_err(|e| CdpError::Io(e.to_string()))?;
                if let Message::Text(body) = frame {
                    match match_reply(body.as_ref(), id) {
                        Some(Reply::Result(v)) => return Ok(v),
                        Some(Reply::Error(e)) => return Err(CdpError::Protocol(e)),
                        None => {}
                    }
                }
            }
        };
        tokio::time::timeout(budget, exchange)
            .await
            .unwrap_or(Err(CdpError::Timeout))
    }

    /// Sends one command without waiting; its reply is skipped later. For
    /// commands whose reply only comes after events were answered.
    pub async fn send(&mut self, method: &str, params: Value) -> Result<(), CdpError> {
        let id = self.next_id;
        self.next_id += 1;
        self.ws
            .send(Message::Text(encode_request(id, method, &params).into()))
            .await
            .map_err(|e| CdpError::Io(e.to_string()))
    }

    /// Waits for the next event. Dropping the future loses nothing.
    pub async fn next_event(&mut self) -> Result<Event, CdpError> {
        loop {
            let frame = self
                .ws
                .next()
                .await
                .ok_or_else(|| CdpError::Io("socket closed".into()))?
                .map_err(|e| CdpError::Io(e.to_string()))?;
            if let Message::Text(body) = frame
                && let Some(event) = parse_event(body.as_ref())
            {
                return Ok(event);
            }
        }
    }

    /// Evaluates a script in the page and returns its JSON value.
    /// `userGesture` lets fullscreen and playback calls through autoplay rules.
    pub async fn evaluate(
        &mut self,
        expression: &str,
        budget: Duration,
    ) -> Result<Value, CdpError> {
        let reply = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true,
                       "awaitPromise": true, "userGesture": true}),
                budget,
            )
            .await?;
        if reply.get("exceptionDetails").is_some() {
            return Err(CdpError::Protocol("script raised an exception".into()));
        }
        Ok(reply
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_size_overflow_is_refused_not_a_panic() {
        // A declared size near usize::MAX must not wrap around the length check.
        assert_eq!(decode_chunked(b"ffffffffffffffff\r\nabc"), None);
        assert_eq!(
            decode_chunked(b"5\r\nhello\r\n0\r\n\r\n"),
            Some(b"hello".to_vec())
        );
    }

    #[test]
    fn requests_and_replies() {
        let req = encode_request(
            7,
            "Page.navigate",
            &json!({"url": "https://www.youtube.com/"}),
        );
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["id"], 7);
        assert_eq!(v["method"], "Page.navigate");
        assert_eq!(
            match_reply(r#"{"id":7,"result":{"frameId":"x"}}"#, 7),
            Some(Reply::Result(json!({"frameId": "x"})))
        );
        assert_eq!(
            match_reply(r#"{"id":7,"error":{"code":-32000,"message":"nope"}}"#, 7),
            Some(Reply::Error("nope".into()))
        );
        // Events and other ids are skipped.
        assert!(match_reply(r#"{"method":"Page.loadEventFired","params":{}}"#, 7).is_none());
        assert!(match_reply(r#"{"id":8,"result":{}}"#, 7).is_none());
        assert!(match_reply("not json", 7).is_none());
        let event = parse_event(r#"{"method":"Fetch.requestPaused","params":{"a":1}}"#).unwrap();
        assert_eq!(event.method, "Fetch.requestPaused");
        assert_eq!(event.params["a"], 1);
        assert!(parse_event(r#"{"id":7,"result":{}}"#).is_none());
    }

    #[test]
    fn target_list_and_page_pick() {
        let json_text = r#"[
            {"type":"service_worker","url":"https://x/sw.js","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/SW"},
            {"type":"page","url":"https://www.youtube.com/","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/P1"}
        ]"#;
        let targets = parse_targets(json_text);
        assert_eq!(targets.len(), 2);
        assert_eq!(
            pick_page(&targets).as_deref(),
            Some("ws://127.0.0.1:9222/devtools/page/P1")
        );
        assert!(pick_page(&[]).is_none());
    }

    #[test]
    fn chunked_bodies() {
        assert_eq!(
            decode_chunked(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n").as_deref(),
            Some(&b"hello world"[..])
        );
        assert!(decode_chunked(b"zz\r\nbad\r\n").is_none());
        assert!(decode_chunked(b"9\r\nshort\r\n0\r\n\r\n").is_none());
    }

    #[tokio::test]
    async fn non_loopback_endpoints_are_refused() {
        let r = CdpSocket::connect("ws://example.com:9222/devtools/page/1").await;
        assert!(matches!(r, Err(CdpError::Protocol(_))));
        let s = CdpSocket::connect("wss://127.0.0.1:9222/devtools/page/1").await;
        assert!(matches!(s, Err(CdpError::Protocol(_))));
    }
}
