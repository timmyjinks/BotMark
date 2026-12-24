//! The colony control panel: a small web page served from the botmark process that shows
//! every bot's role, task, job and whereabouts and the colony's job board, and lets you pin
//! bots to roles, set how many bots each role gets, and change the order roles are filled in.
//!
//! The HTTP is hand-rolled and minimal (one request per connection), which is plenty for one
//! person watching a page that polls once a second.

use std::net::SocketAddr;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::colony::{Colony, Role};
use crate::world::World;

const PAGE: &str = include_str!("ui.html");
/// Requests bigger than this are refused; the API only takes tiny JSON bodies.
const MAX_REQUEST: usize = 64 * 1024;

pub async fn serve(address: SocketAddr) {
    let listener = match TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(e) => {
            log::error!("Couldn't start the control panel on {address}: {e}");
            return;
        }
    };
    log::info!("Colony control panel at http://{address}/");
    run(listener).await;
}

async fn run(listener: TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        tokio::spawn(async move {
            if let Err(e) = handle(stream).await {
                log::debug!("Control panel request failed: {e}");
            }
        });
    }
}

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        if buf.len() > MAX_REQUEST {
            return Ok(None);
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut start = lines.next().unwrap_or_default().split_whitespace();
    let method = start.next().unwrap_or_default().to_string();
    let path = start.next().unwrap_or_default().to_string();
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_REQUEST {
        return Ok(None);
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    Ok(Some(Request { method, path, body }))
}

async fn handle(mut stream: TcpStream) -> std::io::Result<()> {
    let Some(request) = read_request(&mut stream).await? else {
        return respond(&mut stream, 400, "text/plain", b"bad request").await;
    };
    let path = request.path.split('?').next().unwrap_or_default();
    match (request.method.as_str(), path) {
        ("GET", "/") => respond(&mut stream, 200, "text/html; charset=utf-8", PAGE.as_bytes()).await,
        ("GET", "/api/state") => {
            let snapshot = Colony::shared().snapshot(&World::shared());
            json_response(&mut stream, 200, &snapshot).await
        }
        ("POST", _) => {
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            let (status, reply) = match command(path, &body) {
                Ok(()) => (200, json!({"ok": true})),
                Err(e) => (400, json!({"ok": false, "error": e})),
            };
            json_response(&mut stream, status, &reply).await
        }
        _ => respond(&mut stream, 404, "text/plain", b"not found").await,
    }
}

/// Carries out a POST from the panel.
fn command(path: &str, body: &Value) -> Result<(), String> {
    let colony = Colony::shared();
    let role_of = |v: &Value| -> Result<Option<Role>, String> {
        match v {
            Value::Null => Ok(None),
            Value::String(name) if name == "auto" => Ok(None),
            Value::String(name) => Role::from_name(name).map(Some).ok_or_else(|| format!("no role called {name}")),
            _ => Err("role must be a name or null".into()),
        }
    };
    if let Some(id) = path.strip_prefix("/api/bots/").and_then(|p| p.strip_suffix("/role")) {
        let id: u32 = id.parse().map_err(|_| "bad bot id")?;
        let role = role_of(&body["role"])?;
        return if colony.pin_role(id, role) { Ok(()) } else { Err(format!("no bot {id}")) };
    }
    match path {
        "/api/quota" => {
            let role = role_of(&body["role"])?.ok_or("role is required")?;
            let count = match &body["count"] {
                Value::Null => None,
                v => Some(v.as_u64().ok_or("count must be a whole number or null")? as usize),
            };
            if colony.set_quota(role, count) {
                Ok(())
            } else {
                Err("lumberjacks are whoever is left over, so they can't be set".into())
            }
        }
        "/api/priority" => {
            let order = body["order"].as_array().ok_or("order must be a list of roles")?;
            let order: Vec<Role> = order
                .iter()
                .map(|v| role_of(v)?.ok_or_else(|| "order can't hold null".to_string()))
                .collect::<Result<_, _>>()?;
            if colony.set_priority(&order) {
                Ok(())
            } else {
                Err("order must name each specialist role at most once, and no lumberjacks".into())
            }
        }
        _ => Err(format!("unknown command {path}")),
    }
}

async fn json_response(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    respond(stream, status, "application/json", value.to_string().as_bytes()).await
}

async fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_commands() {
        assert!(command("/api/quota", &json!({"role": "lumberjack", "count": 3})).is_err());
        assert!(command("/api/quota", &json!({"role": "wizard", "count": 3})).is_err());
        assert!(command("/api/priority", &json!({"order": ["miner", "miner"]})).is_err());
        assert!(command("/api/bots/999999/role", &json!({"role": "miner"})).is_err());
        assert!(command("/api/nope", &json!({})).is_err());
    }

    async fn fetch(address: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    }

    #[tokio::test]
    async fn serves_the_page_state_and_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(run(listener));

        let page = fetch(address, "GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("BotMark colony"));
        let state = fetch(address, "GET /api/state HTTP/1.1\r\n\r\n").await;
        let body: Value = serde_json::from_str(state.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(body["roles"].as_array().is_some_and(|r| r.len() == Role::ALL.len()));
        assert!(body["jobs"].is_array() && body["job_counts"]["total"].is_u64());

        let order = r#"{"order":["hauler","miner"]}"#;
        let reply = fetch(address, &format!("POST /api/priority HTTP/1.1\r\nContent-Length: {}\r\n\r\n{order}", order.len())).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        let bad = r#"{"role":"lumberjack","count":2}"#;
        let reply = fetch(address, &format!("POST /api/quota HTTP/1.1\r\nContent-Length: {}\r\n\r\n{bad}", bad.len())).await;
        assert!(reply.starts_with("HTTP/1.1 400") && reply.contains("left over"), "{reply}");
        assert!(fetch(address, "GET /nope HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 404"));
        // Put the shared colony back for other tests.
        Colony::shared().set_priority(&[]);
    }
}
