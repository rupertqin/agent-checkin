//! CDP 协议适配层：极简本地 HTTP /json 探测、WebSocket 握手与带超时的 RPC，
//! 通过 `CdpClient` / `CdpBackend` trait 与业务策略解耦，便于替换与测试。

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use thiserror::Error;
use tungstenite::{client as ws_handshake, Message, WebSocket};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum CdpError {
    #[error("连接失败: {0}")]
    Connect(String),
    #[error("WebSocket 握手失败: {0}")]
    Handshake(String),
    #[error("CDP 请求超时 ({0:?})")]
    Timeout(Duration),
    #[error("连接已关闭")]
    Closed,
    #[error("CDP 协议错误: {0}")]
    Protocol(String),
    #[error("JS 执行异常: {0}")]
    JsException(String),
    #[error("JS 表达式未返回值")]
    NoValue,
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
}

fn map_ws_err(err: tungstenite::Error) -> CdpError {
    match err {
        tungstenite::Error::Io(e) => CdpError::Io(e),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => CdpError::Closed,
        other => CdpError::Protocol(other.to_string()),
    }
}

/// 业务策略依赖的最小 CDP 能力集合。
pub trait CdpClient {
    fn evaluate(&mut self, expr: &str) -> Result<Option<Value>, CdpError>;
    fn evaluate_in(&mut self, expr: &str, context_id: Option<u64>) -> Result<Option<Value>, CdpError>;
    fn frame_urls(&mut self) -> Result<Vec<(String, String)>, CdpError>;
    fn isolated_context(&mut self, frame_id: &str, world_name: &str) -> Result<Option<u64>, CdpError>;
    /// 列出独立进程 iframe（OOPIF）目标：(target_id, url)。
    fn iframe_targets(&mut self) -> Result<Vec<(String, String)>, CdpError>;
    /// 列出顶层 page 目标（例如活动弹窗独立窗口）：(target_id, url)。
    fn page_targets(&mut self) -> Result<Vec<(String, String)>, CdpError> {
        Ok(Vec::new())
    }
    /// 在独立进程 iframe 或顶层 page 目标中执行表达式。
    fn evaluate_in_target(&mut self, target_id: &str, expr: &str) -> Result<Option<Value>, CdpError>;
}

/// 连接与探测能力抽象，便于编排层用 mock 做回归测试。
pub trait CdpBackend: Send + Sync {
    fn find_target_ws(
        &self,
        port: u16,
        keywords: &[String],
        timeout: Duration,
    ) -> Result<Option<String>, CdpError>;

    fn wait_for_target(
        &self,
        port: u16,
        keywords: &[String],
        timeout: Duration,
        poll_interval: Duration,
    ) -> Option<String>;

    fn connect(
        &self,
        ws_url: &str,
        connect_timeout: Duration,
        call_timeout: Duration,
    ) -> Result<Box<dyn CdpClient>, CdpError>;
}

pub struct RealCdpBackend;

impl CdpBackend for RealCdpBackend {
    fn find_target_ws(
        &self,
        port: u16,
        keywords: &[String],
        timeout: Duration,
    ) -> Result<Option<String>, CdpError> {
        find_target_ws(port, keywords, timeout)
    }

    fn wait_for_target(
        &self,
        port: u16,
        keywords: &[String],
        timeout: Duration,
        poll_interval: Duration,
    ) -> Option<String> {
        wait_for_target(port, keywords, timeout, poll_interval)
    }

    fn connect(
        &self,
        ws_url: &str,
        connect_timeout: Duration,
        call_timeout: Duration,
    ) -> Result<Box<dyn CdpClient>, CdpError> {
        WsCdpClient::connect(ws_url, connect_timeout, call_timeout)
            .map(|client| Box::new(client) as Box<dyn CdpClient>)
    }
}

/// 极简本地 HTTP GET，只用于读取 CDP 的 /json 端点，避免引入 HTTP 客户端库。
fn http_get_json(port: u16, path: &str, timeout: Duration) -> Result<Value, CdpError> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| CdpError::Connect(format!("127.0.0.1:{port}: {e}")))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;

    // 逐字节读到头部结束，避免 read_to_end 因服务端不关连接而阻塞
    let mut header = Vec::new();
    loop {
        let mut b = [0u8; 1];
        match stream.read(&mut b) {
            Ok(0) => return Err(CdpError::Protocol("HTTP 响应头不完整".into())),
            Ok(_) => {}
            Err(e) => return Err(CdpError::Io(e)),
        }
        header.push(b[0]);
        if header.len() > MAX_HEADER_BYTES {
            return Err(CdpError::Protocol("HTTP 响应头过大".into()));
        }
        if header.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let header_str = String::from_utf8_lossy(&header);
    let mut lines = header_str.lines();
    let status_line = lines.next().unwrap_or("");
    if !status_line.contains(" 200") {
        return Err(CdpError::Protocol(format!("HTTP 状态异常: {status_line}")));
    }

    let len: usize = lines
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .ok_or_else(|| CdpError::Protocol("HTTP 响应缺少 Content-Length".into()))?;
    if len > MAX_BODY_BYTES {
        return Err(CdpError::Protocol("HTTP 响应体过大".into()));
    }

    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|e| CdpError::Protocol(format!("JSON 解析失败: {e}")))
}

/// 找到匹配 url_keywords 的 page target，返回其 webSocketDebuggerUrl。
pub fn find_target_ws(
    port: u16,
    keywords: &[String],
    timeout: Duration,
) -> Result<Option<String>, CdpError> {
    let value = http_get_json(port, "/json", timeout)?;
    let arr = value
        .as_array()
        .ok_or_else(|| CdpError::Protocol("/json 返回非数组".into()))?;

    let matches_keywords = |url: &str, title: &str| {
        keywords.iter().any(|k| {
            let k = k.to_lowercase();
            url.contains(&k) || title.contains(&k)
        })
    };

    for t in arr {
        if t.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let url = t.get("url").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let title = t
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        if url.contains("background") {
            continue;
        }
        if matches_keywords(&url, &title) {
            if let Some(ws) = t.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                return Ok(Some(ws.to_string()));
            }
        }
    }
    Ok(None)
}

/// 条件轮询等待 CDP 端口与目标页面就绪。
pub fn wait_for_target(
    port: u16,
    keywords: &[String],
    timeout: Duration,
    poll_interval: Duration,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    let interval = if poll_interval.is_zero() {
        Duration::from_millis(100)
    } else {
        poll_interval
    };
    loop {
        if let Ok(Some(ws)) = find_target_ws(port, keywords, Duration::from_millis(1000)) {
            return Some(ws);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::sleep(interval.min(deadline.saturating_duration_since(now)));
    }
}

/// 真实 WebSocket CDP 客户端，所有读写都有超时上限。
pub struct WsCdpClient {
    ws: WebSocket<TcpStream>,
    timeout: Duration,
    next_id: u64,
}

impl WsCdpClient {
    pub fn connect(
        ws_url: &str,
        connect_timeout: Duration,
        call_timeout: Duration,
    ) -> Result<Self, CdpError> {
        let rest = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| CdpError::Connect(format!("仅支持 ws:// 地址: {ws_url}")))?;
        let hostport = rest
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CdpError::Connect(format!("无效的 ws 地址: {ws_url}")))?;

        let addrs: Vec<SocketAddr> = hostport
            .to_socket_addrs()
            .map_err(|e| CdpError::Connect(format!("解析 {hostport} 失败: {e}")))?
            .collect();
        let mut stream = None;
        let mut last_err = String::new();
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, connect_timeout) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        let stream = stream
            .ok_or_else(|| CdpError::Connect(format!("连接 {hostport} 失败: {last_err}")))?;
        stream.set_read_timeout(Some(connect_timeout))?;
        stream.set_write_timeout(Some(connect_timeout))?;

        let (mut ws, _resp) =
            ws_handshake(ws_url, stream).map_err(|e| CdpError::Handshake(e.to_string()))?;
        ws.get_mut().set_read_timeout(Some(call_timeout))?;
        ws.get_mut().set_write_timeout(Some(call_timeout))?;
        Ok(Self {
            ws,
            timeout: call_timeout,
            next_id: 1,
        })
    }

    /// 发送任意 CDP 命令并返回完整 result 对象，超时返回 CdpError::Timeout。
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, CdpError> {
        self.call_session(method, params, None)
    }

    fn call_session(
        &mut self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, CdpError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            msg["sessionId"] = json!(sid);
        }
        self.ws
            .send(Message::Text(msg.to_string()))
            .map_err(map_ws_err)?;

        let deadline = Instant::now() + self.timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(CdpError::Timeout(self.timeout));
            }
            let remaining = deadline.saturating_duration_since(now);
            self.ws.get_mut().set_read_timeout(Some(remaining))?;
            match self.ws.read() {
                Ok(Message::Text(txt)) => {
                    let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                        continue;
                    };
                    if v.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = v.get("error") {
                            let message = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("CDP error");
                            return Err(CdpError::Protocol(message.to_string()));
                        }
                        return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
                Ok(Message::Ping(p)) => {
                    let _ = self.ws.send(Message::Pong(p));
                }
                Ok(Message::Close(_)) => return Err(CdpError::Closed),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Err(CdpError::Timeout(self.timeout));
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return Err(CdpError::Closed)
                }
                Err(e) => return Err(map_ws_err(e)),
            }
        }
    }

    fn eval_in(
        &mut self,
        expr: &str,
        context_id: Option<u64>,
    ) -> Result<Option<Value>, CdpError> {
        self.eval_in_session(expr, context_id, None)
    }

    fn eval_in_session(
        &mut self,
        expr: &str,
        context_id: Option<u64>,
        session_id: Option<&str>,
    ) -> Result<Option<Value>, CdpError> {
        let mut params = json!({
            "expression": expr,
            "returnByValue": true,
            "awaitPromise": true,
        });
        if let Some(cid) = context_id {
            params["contextId"] = json!(cid);
        }
        let r = self.call_session("Runtime.evaluate", params, session_id)?;
        if let Some(exc) = r.get("exceptionDetails") {
            let desc = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(Value::as_str)
                .or_else(|| exc.get("text").and_then(Value::as_str))
                .unwrap_or("JS exception");
            return Err(CdpError::JsException(desc.to_string()));
        }
        match r.get("result").and_then(|x| x.get("value")) {
            Some(v) => Ok(Some(v.clone())),
            None => Err(CdpError::NoValue),
        }
    }
}

impl CdpClient for WsCdpClient {
    fn evaluate(&mut self, expr: &str) -> Result<Option<Value>, CdpError> {
        self.eval_in(expr, None)
    }

    fn evaluate_in(
        &mut self,
        expr: &str,
        context_id: Option<u64>,
    ) -> Result<Option<Value>, CdpError> {
        self.eval_in(expr, context_id)
    }

    fn frame_urls(&mut self) -> Result<Vec<(String, String)>, CdpError> {
        fn walk(node: &Value, out: &mut Vec<(String, String)>) {
            if let Some(f) = node.get("frame") {
                let id = f.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                let url = f.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                out.push((id, url));
            }
            if let Some(children) = node.get("childFrames").and_then(Value::as_array) {
                for c in children {
                    walk(c, out);
                }
            }
        }
        let mut out = Vec::new();
        let ft = self.call("Page.getFrameTree", json!({}))?;
        if let Some(root) = ft.get("frameTree") {
            walk(root, &mut out);
        }
        Ok(out)
    }

    fn isolated_context(&mut self, frame_id: &str, world_name: &str) -> Result<Option<u64>, CdpError> {
        let r = self.call(
            "Page.createIsolatedWorld",
            json!({ "frameId": frame_id, "worldName": world_name }),
        )?;
        Ok(r.get("executionContextId").and_then(Value::as_u64))
    }

    fn iframe_targets(&mut self) -> Result<Vec<(String, String)>, CdpError> {
        let r = self.call("Target.getTargets", json!({}))?;
        let mut out = Vec::new();
        if let Some(arr) = r.get("targetInfos").and_then(Value::as_array) {
            for t in arr {
                if t.get("type").and_then(Value::as_str) != Some("iframe") {
                    continue;
                }
                let id = t
                    .get("targetId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let url = t
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !id.is_empty() {
                    out.push((id, url));
                }
            }
        }
        Ok(out)
    }

    fn page_targets(&mut self) -> Result<Vec<(String, String)>, CdpError> {
        let r = self.call("Target.getTargets", json!({}))?;
        let mut out = Vec::new();
        if let Some(arr) = r.get("targetInfos").and_then(Value::as_array) {
            for t in arr {
                if t.get("type").and_then(Value::as_str) != Some("page") {
                    continue;
                }
                let id = t
                    .get("targetId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let url = t
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !id.is_empty() {
                    out.push((id, url));
                }
            }
        }
        Ok(out)
    }

    fn evaluate_in_target(&mut self, target_id: &str, expr: &str) -> Result<Option<Value>, CdpError> {
        let attached = self.call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
        )?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::Protocol("attachToTarget 缺少 sessionId".into()))?
            .to_string();
        let result = self.eval_in_session(expr, None, Some(&session_id));
        let _ = self.call("Target.detachFromTarget", json!({ "sessionId": session_id }));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn find_target_ws_parses_http_json_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = r#"[{"type":"page","url":"file:///app/renderer/index.html","title":"WorkBuddy","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/1"}]"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let ws = find_target_ws(port, &["workbuddy".to_string()], Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(ws, "ws://127.0.0.1:1/devtools/page/1");
        server.join().unwrap();
    }

    #[test]
    fn ws_client_evaluate_and_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            if let Ok(Message::Text(txt)) = ws.read() {
                let v: Value = serde_json::from_str(&txt).unwrap();
                let id = v["id"].as_u64().unwrap();
                let resp = json!({
                    "id": id,
                    "result": { "result": { "type": "number", "value": 42 } }
                });
                ws.send(Message::Text(resp.to_string())).unwrap();
            }
            let _ = ws.read();
            std::thread::sleep(Duration::from_millis(600));
        });
        let mut client = WsCdpClient::connect(
            &format!("ws://{addr}/devtools/page/1"),
            Duration::from_secs(2),
            Duration::from_millis(200),
        )
        .unwrap();
        assert_eq!(client.evaluate("1+1").unwrap(), Some(json!(42)));
        let err = client.evaluate("never-returns").unwrap_err();
        assert!(matches!(err, CdpError::Timeout(_)));
        server.join().unwrap();
    }

    #[test]
    fn connect_refused_returns_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = match WsCdpClient::connect(
            &format!("ws://127.0.0.1:{port}/x"),
            Duration::from_millis(200),
            Duration::from_millis(200),
        ) {
            Ok(_) => panic!("expected connect failure"),
            Err(e) => e,
        };
        assert!(matches!(err, CdpError::Connect(_)));
    }
}
