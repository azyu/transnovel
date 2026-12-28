//! Loopback HTTP server for provider tests. It answers one request and never
//! reaches the network.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Serves one canned response and returns the base URL plus a handle that
/// yields the raw request head (request line and headers).
pub(crate) async fn serve_once(
    status: u16,
    content_type: &str,
    body: &str,
) -> (String, JoinHandle<String>) {
    serve_once_with_headers(status, &[], content_type, body).await
}

pub(crate) async fn serve_once_with_headers(
    status: u16,
    extra_headers: &[(&str, &str)],
    content_type: &str,
    body: &str,
) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let base_url = format!("http://{}", listener.local_addr().expect("local addr"));
    let extra_headers: String = extra_headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    let response = format!(
        "HTTP/1.1 {status} Mock\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n{extra_headers}connection: close\r\n\r\n{body}",
        body.len()
    );

    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept request");
        let mut received = Vec::new();
        let mut buffer = [0_u8; 4096];
        let head = loop {
            let read = socket.read(&mut buffer).await.expect("read request");
            assert!(read > 0, "client closed before sending a full request");
            received.extend_from_slice(&buffer[..read]);
            let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&received[..end]).into_owned();
            let content_length = header_value(&head, "content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            if received.len() >= end + 4 + content_length {
                break head;
            }
        };
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write response");
        let _ = socket.shutdown().await;
        head
    });

    (base_url, handle)
}

/// Base URL of a loopback port with no listener, so connecting fails.
pub(crate) async fn refused_base_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("local addr");
    drop(listener);
    format!("http://{address}")
}

pub(crate) fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

pub(crate) fn request_line(head: &str) -> &str {
    head.lines().next().unwrap_or_default()
}

/// Writes every character of `secret` as a JSON `\uXXXX` escape.
pub(crate) fn json_escaped(secret: &str) -> String {
    secret
        .chars()
        .map(|c| format!("\\u{:04x}", c as u32))
        .collect()
}

/// Raw JSON string content in which the characters of `secret` cycle through
/// a double escape (decodes to the literal text `\u0041`), a single escape
/// (decodes to `A`) and the plain character.
pub(crate) fn mixed_json_escaped(secret: &str) -> String {
    secret
        .chars()
        .enumerate()
        .map(|(index, c)| match index % 3 {
            0 => format!("\\\\u{:04x}", c as u32),
            1 => format!("\\u{:04x}", c as u32),
            _ => c.to_string(),
        })
        .collect()
}

/// Decodes one level of JSON string escapes (`\\`, `\/`, `\"`, `\uXXXX`).
fn unescape_once(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('\\') {
        out.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        let decoded = match after.chars().next() {
            Some(c @ ('\\' | '/' | '"')) => Some((c, 1)),
            Some('u') => after
                .get(1..5)
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .and_then(char::from_u32)
                .map(|c| (c, 5)),
            _ => None,
        };
        match decoded {
            Some((c, consumed)) => {
                out.push(c);
                rest = &after[consumed..];
            }
            None => {
                out.push('\\');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// True when `text` shows `secret` as is or after decoding JSON escapes up to
/// three levels deep, the way repeated `JSON.parse` or a reader would.
pub(crate) fn reveals(text: &str, secret: &str) -> bool {
    let mut decoded = text.to_string();
    for _ in 0..3 {
        if decoded.contains(secret) {
            return true;
        }
        decoded = unescape_once(&decoded);
    }
    decoded.contains(secret)
}

/// `reveals` applied to the raw text and, when it is JSON, to every decoded
/// string value.
pub(crate) fn json_reveals(text: &str, secret: &str) -> bool {
    fn strings(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
            serde_json::Value::Object(map) => map.values().for_each(|v| strings(v, out)),
            _ => {}
        }
    }
    let mut values = Vec::new();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        strings(&value, &mut values);
    }
    reveals(text, secret) || values.iter().any(|value| reveals(value, secret))
}
