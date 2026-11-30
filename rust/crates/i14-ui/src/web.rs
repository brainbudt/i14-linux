//! On-demand HTTP dashboard for the I14.
use crate::status;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const HEADER_LIMIT: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
pub const TOKEN_LIMIT: usize = 256;
const LOG_BYTES: usize = 65536;
pub const DEFAULT_BIND: &str = "127.0.0.1:8080";

pub trait WebBackend: Sync {
    fn status_json(&self) -> Value;
    fn services_json(&self) -> Value;
    fn service_action(&self, name: &str, action: &str) -> Result<String, String>;
    fn logs_json(&self, lines: usize) -> Value;
    fn docker_hub_search(&self, query: &str) -> Result<Value, String>;
}

pub struct RealWebBackend;

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn valid_action(action: &str) -> bool {
    matches!(action, "start" | "stop" | "restart")
}

fn parse_services(text: &str) -> Value {
    let mut services = BTreeMap::new();
    for line in text.lines() {
        if let Some((name, state)) = line
            .trim()
            .strip_suffix(']')
            .and_then(|s| s.split_once('['))
        {
            let name = name.trim();
            if valid_name(name) && !state.trim().is_empty() {
                services.insert(name, state.trim());
            }
        }
    }
    json!(services
        .into_iter()
        .map(|(name, state)| json!({ "name": name, "state": state }))
        .collect::<Vec<_>>())
}

fn command_output(program: &str, args: &[&str], seconds: u64, limit: usize) -> io::Result<Vec<u8>> {
    let out = crate::services::bounded_output(
        Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .env("RC_NOCOLOR", "YES"),
        Duration::from_secs(seconds),
        limit,
    )?;
    if !out.status.success() {
        return Err(io::Error::other(format!("{program} mislukt")));
    }
    Ok(out.stdout)
}

pub fn read_token_file(path: &Path, effective_uid: u32) -> Result<String, String> {
    let file =
        crate::files::open_regular(path).map_err(|e| format!("Cannot open token file: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|_| "Cannot check token file permissions")?;
    if meta.uid() != effective_uid || meta.mode() & 0o077 != 0 {
        return Err(
            "Token file must belong to the effective user and have owner-only permissions".into(),
        );
    }
    let mut data = String::new();
    // One extra byte beyond the largest valid token plus CRLF distinguishes oversize inputs.
    file.take((TOKEN_LIMIT + 3) as u64)
        .read_to_string(&mut data)
        .map_err(|_| "Cannot read token file")?;
    let token = data
        .strip_suffix("\r\n")
        .or_else(|| data.strip_suffix('\n'))
        .unwrap_or(&data);
    if token.len() > TOKEN_LIMIT {
        return Err("Token file exceeds the token length limit".into());
    }
    Ok(token.into())
}

fn log_tail(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = crate::files::open_regular(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(LOG_BYTES as u64)))?;
    let mut bytes = Vec::new();
    file.take(LOG_BYTES as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn valid_query(q: &str) -> bool {
    !q.trim().is_empty()
        && q.len() <= 100
        && q.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._/-".contains(&b))
}

fn encode_query(q: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in q.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
    out
}

impl WebBackend for RealWebBackend {
    fn status_json(&self) -> Value {
        let b = status::Paths::default().battery(i14_sys::monotonic());
        json!({
            "battery": {"cap":b.cap, "state":b.state, "word":b.word, "current":b.current, "volt":b.volt, "eta":b.eta},
            "addresses":status::addresses(), "disk":{"/":status::free("/"), "/mnt/data":status::free("/mnt/data")},
            "uptime":status::uptime(), "meminfo":status::read("/proc/meminfo",""),
            "loadavg":status::read("/proc/loadavg","")
        })
    }

    fn services_json(&self) -> Value {
        match command_output("rc-status", &["-a"], 5, LOG_BYTES) {
            Ok(v) => parse_services(&String::from_utf8_lossy(&v)),
            Err(_) => json!({"error":"OpenRC-status niet beschikbaar"}),
        }
    }

    fn service_action(&self, name: &str, action: &str) -> Result<String, String> {
        if !valid_name(name) || !valid_action(action) {
            return Err("Ongeldige serviceactie".into());
        }
        // Daemons started by OpenRC must not inherit a captured output pipe.
        let ok = Command::new("timeout")
            .args(["30", "rc-service", name, action])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if ok.is_ok_and(|s| s.success()) {
            Ok(format!("{name} · {action}"))
        } else {
            Err(format!("OpenRC kon {action} voor {name} niet bevestigen"))
        }
    }

    fn logs_json(&self, lines: usize) -> Value {
        let bytes = log_tail(Path::new("/var/log/messages"))
            .or_else(|_| command_output("dmesg", &["-s", "65536"], 5, LOG_BYTES * 2));
        match bytes {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let mut recent: Vec<_> = text.lines().rev().take(lines.min(200)).collect();
                recent.reverse();
                json!(recent)
            }
            Err(_) => json!({"error":"Logboek niet beschikbaar"}),
        }
    }

    fn docker_hub_search(&self, query: &str) -> Result<Value, String> {
        if !valid_query(query) {
            return Err("Ongeldige zoekterm".into());
        }
        let url = format!(
            "https://hub.docker.com/v2/search/repositories/?query={}&page_size=10",
            encode_query(query)
        );
        let limit = 256 * 1024;
        let result = command_output(
            "curl",
            &["-q", "--fail", "--silent", "--max-time", "8", &url],
            8,
            limit,
        )
        .or_else(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                command_output("wget", &["-q", "-O", "-", &url], 8, limit)
            } else {
                Err(e)
            }
        });
        let bytes = result.map_err(|_| "Docker Hub niet bereikbaar".to_string())?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| "Ongeldig Docker Hub-antwoord")?;
        if !value["results"].is_array() {
            return Err("Onbekend Docker Hub-antwoord".into());
        }
        Ok(value)
    }
}

pub struct HttpRequest<'a> {
    method: &'a str,
    target: &'a str,
    host: &'a str,
    authorization: Option<&'a str>,
    origin: Option<&'a str>,
    dashboard_header: bool,
}

fn token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

// Only HTTP/1.1 origin-form and empty request bodies are needed by these routes.
// Each connection serves one request. Ambiguous framing is rejected.
pub fn parse_http_request(bytes: &[u8]) -> Result<HttpRequest<'_>, u16> {
    let end = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4);
    if end.unwrap_or(bytes.len()) > HEADER_LIMIT {
        return Err(431);
    }
    let end = end.ok_or(400u16)?;
    let head = std::str::from_utf8(&bytes[..end - 4]).map_err(|_| 400u16)?;
    let mut lines = head.split("\r\n");
    let mut start = lines.next().unwrap().split(' ');
    let method = start.next().unwrap();
    let target = start.next().ok_or(400u16)?;
    if method.is_empty()
        || !method.bytes().all(token_char)
        || !target.starts_with('/')
        || target.starts_with("//")
        || target.contains('#')
        || !target.bytes().all(|b| b.is_ascii_graphic())
        || start.next() != Some("HTTP/1.1")
        || start.next().is_some()
    {
        return Err(400);
    }
    let (mut host, mut authorization, mut origin, mut length) = (None, None, None, None);
    let mut dashboard_header = None;
    for line in lines {
        let (key, raw) = line.split_once(':').ok_or(400u16)?;
        if key.is_empty()
            || !key.bytes().all(token_char)
            || raw.bytes().any(|b| b != b'\t' && !(32..127).contains(&b))
        {
            return Err(400);
        }
        let value = raw.trim_matches([' ', '\t']);
        let slot = match key.to_ascii_lowercase().as_str() {
            "host" => &mut host,
            "authorization" => &mut authorization,
            "origin" => &mut origin,
            "x-i14-web" => &mut dashboard_header,
            "content-length" => &mut length,
            "transfer-encoding" => return Err(400),
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return Err(400);
        }
    }
    let host = host
        .filter(|h| {
            !h.is_empty()
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        })
        .ok_or(400u16)?;
    if let Some(n) = length {
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
            return Err(400);
        }
        let n = n.parse::<usize>().map_err(|_| 413u16)?;
        if n > HEADER_LIMIT {
            return Err(413);
        }
        if n != 0 {
            return Err(400);
        }
    }
    if end != bytes.len() {
        return Err(400);
    }
    Ok(HttpRequest {
        method,
        target,
        host,
        authorization,
        origin,
        dashboard_header: dashboard_header == Some("1"),
    })
}

pub struct HttpResponse {
    status: u16,
    content_type: &'static str,
    body: String,
}
impl HttpResponse {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: value.to_string(),
        }
    }
    fn error(code: u16) -> Self {
        Self::json(code, json!({"error":reason(code)}))
    }
    pub fn write_to(&self, mut out: impl Write) -> io::Result<()> {
        write!(
            out,
            concat!(
                "HTTP/1.1 {} {}\r\n",
                "Content-Type: {}; charset=utf-8\r\n",
                "Content-Length: {}\r\n",
                "Connection: close\r\n",
                "Cache-Control: no-store\r\n",
                "X-Content-Type-Options: nosniff\r\n",
                "X-Frame-Options: DENY\r\n",
                "Referrer-Policy: no-referrer\r\n",
                "Content-Security-Policy: default-src 'self'; script-src 'unsafe-inline'; ",
                "style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n",
            ),
            self.status,
            reason(self.status),
            self.content_type,
            self.body.len(),
        )?;
        if self.status == 401 {
            out.write_all(b"WWW-Authenticate: Bearer\r\n")?;
        }
        out.write_all(b"\r\n")?;
        out.write_all(self.body.as_bytes())
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        _ => "Internal Server Error",
    }
}

// Compare fixed-width, zero-padded buffers. Valid tokens cannot contain NUL.
struct Token([u8; TOKEN_LIMIT]);
impl Token {
    fn new(s: &str) -> Option<Self> {
        if s.is_empty() || s.len() > TOKEN_LIMIT || !s.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let mut buf = [0; TOKEN_LIMIT];
        buf[..s.len()].copy_from_slice(s.as_bytes());
        Some(Self(buf))
    }
    fn matches(&self, candidate: &str) -> bool {
        let Some(other) = Self::new(candidate) else {
            return false;
        };
        let mut diff = 0u8;
        for (a, b) in self.0.iter().zip(other.0) {
            diff |= std::hint::black_box(*a ^ b);
        }
        diff == 0
    }
}

pub struct WebServer {
    bind_addr: SocketAddr,
    auth_token: Option<Token>,
}

impl WebServer {
    pub fn new(
        bind_addr: SocketAddr,
        auth_token: Option<String>,
        allow_unauthenticated: bool,
    ) -> Result<Self, String> {
        if !bind_addr.ip().is_loopback() {
            return Err("Plain HTTP requires a loopback bind address".into());
        }
        let token = match auth_token {
            Some(s) => {
                Some(Token::new(&s).ok_or("Token moet 1–256 zichtbare ASCII-tekens bevatten")?)
            }
            None if allow_unauthenticated => None,
            None => {
                return Err(
                    "Token vereist (uitsluitend lokaal is --allow-unauthenticated mogelijk)".into(),
                )
            }
        };
        Ok(Self {
            bind_addr,
            auth_token: token,
        })
    }

    pub fn bind(&self) -> io::Result<TcpListener> {
        TcpListener::bind(self.bind_addr)
    }

    pub fn serve(
        &self,
        listener: TcpListener,
        backend: &impl WebBackend,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let local = listener.local_addr()?;
        if local.ip() != self.bind_addr.ip()
            || (self.bind_addr.port() != 0 && local.port() != self.bind_addr.port())
        {
            return Err(io::Error::other("Listener wijkt af van bindadres"));
        }
        listener.set_nonblocking(true)?;
        let active = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            while !stop.load(Ordering::Acquire) && !i14_sys::term_signal::requested() {
                if active.load(Ordering::Acquire) < 4 {
                    match listener.accept() {
                        Ok((mut socket, _)) => {
                            active.fetch_add(1, Ordering::Relaxed);
                            let count = &active;
                            scope.spawn(move || {
                                let _ = self.serve_client(&mut socket, backend);
                                count.fetch_sub(1, Ordering::Release);
                            });
                            continue;
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e),
                        _ => (),
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(())
        })
    }

    fn serve_client(&self, socket: &mut TcpStream, backend: &impl WebBackend) -> io::Result<()> {
        socket.set_nonblocking(false)?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let deadline = Instant::now() + TIMEOUT;
        let mut bytes = Vec::new();
        let mut buf = [0; 2048];
        let response = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break HttpResponse::error(408);
            }
            socket.set_read_timeout(Some(remaining))?;
            let n = match socket.read(&mut buf) {
                Ok(0) => break HttpResponse::error(400),
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    break HttpResponse::error(408)
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            let start = bytes.len().saturating_sub(3);
            bytes.extend_from_slice(&buf[..n]);
            if bytes[start..].windows(4).any(|w| w == b"\r\n\r\n") {
                break match parse_http_request(&bytes) {
                    Ok(req) => self.handle_request(&req, backend),
                    Err(code) => HttpResponse::error(code),
                };
            }
            if bytes.len() >= HEADER_LIMIT {
                break HttpResponse::error(431);
            }
        };
        response.write_to(socket)
    }

    pub fn handle_request(&self, req: &HttpRequest<'_>, backend: &impl WebBackend) -> HttpResponse {
        // In local anonymous mode, reject DNS rebinding and cross-origin forms.
        if self.auth_token.is_none() && !loopback_host(req.host) {
            return HttpResponse::error(403);
        }
        if req.method == "GET" && req.target == "/" {
            return HttpResponse {
                status: 200,
                content_type: "text/html",
                body: DASHBOARD.replace(
                    "AUTH_REQUIRED",
                    if self.auth_token.is_some() {
                        "true"
                    } else {
                        "false"
                    },
                ),
            };
        }
        if let Some(expected) = &self.auth_token {
            let ok = req
                .authorization
                .and_then(|v| v.split_once(' '))
                .is_some_and(|(scheme, s)| {
                    scheme.eq_ignore_ascii_case("Bearer") && expected.matches(s)
                });
            if !ok {
                return HttpResponse::error(401);
            }
        }
        if req.method == "POST"
            && self.auth_token.is_none()
            && !req.dashboard_header
            && !req.origin.is_some_and(|origin| {
                origin
                    .strip_prefix("http://")
                    .is_some_and(|host| host.eq_ignore_ascii_case(req.host))
            })
        {
            return HttpResponse::error(403);
        }
        let (path, params) = req
            .target
            .split_once('?')
            .map_or((req.target, None), |(p, q)| (p, Some(q)));
        if params.is_some() && !matches!(path, "/api/logs" | "/api/docker/search") {
            return HttpResponse::error(400);
        }
        let result = match (req.method, path) {
            ("GET", "/api/health") => json!({"ok":true}),
            ("GET", "/api/status") => backend.status_json(),
            ("GET", "/api/services") => backend.services_json(),
            ("GET", "/api/logs") => {
                let lines = match params {
                    None => 60,
                    Some(p) => match parameter(p, "lines")
                        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|s| s.parse().ok())
                    {
                        Some(n @ 1..=200) => n,
                        _ => return HttpResponse::error(400),
                    },
                };
                backend.logs_json(lines)
            }
            ("GET", "/api/docker/search") => {
                let Some(q) = params
                    .and_then(|p| parameter(p, "q"))
                    .filter(|q| valid_query(q))
                else {
                    return HttpResponse::error(400);
                };
                match backend.docker_hub_search(&q) {
                    Ok(v) => v,
                    Err(e) => return HttpResponse::json(502, json!({"error":e})),
                }
            }
            ("POST", p) if p.starts_with("/api/services/") => {
                let Some((name, action)) = p["/api/services/".len()..].split_once('/') else {
                    return HttpResponse::error(400);
                };
                if !valid_name(name) || !valid_action(action) {
                    return HttpResponse::error(400);
                }
                match backend.service_action(name, action) {
                    Ok(s) => json!({"message":s}),
                    Err(e) => return HttpResponse::json(500, json!({"error":e})),
                }
            }
            ("GET" | "POST", _) => return HttpResponse::error(404),
            _ => return HttpResponse::error(405),
        };
        HttpResponse::json(
            if result.get("error").is_some() {
                500
            } else {
                200
            },
            result,
        )
    }
}

fn loopback_host(host: &str) -> bool {
    if let Ok(a) = host.parse::<SocketAddr>() {
        return a.ip().is_loopback();
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return ip
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    }
    host.parse::<std::net::Ipv4Addr>()
        .is_ok_and(|ip| ip.is_loopback())
        || host.eq_ignore_ascii_case("localhost")
        || host.split_once(':').is_some_and(|(h, p)| {
            h.eq_ignore_ascii_case("localhost")
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>().is_ok()
        })
}

fn parameter(params: &str, name: &str) -> Option<String> {
    let (key, value) = params.split_once('=')?;
    if key != name || value.contains('&') {
        return None;
    }
    let mut bytes = value.bytes();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'+' => b' ',
            b'%' => {
                let hi = char::from(bytes.next()?).to_digit(16)?;
                let lo = char::from(bytes.next()?).to_digit(16)?;
                (hi * 16 + lo) as u8
            }
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

const DASHBOARD: &str = r##"<!doctype html>
<html lang="nl">
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>I14 · Systeemoverzicht</title>
<style>
:root{color-scheme:dark;font:16px/1.5 system-ui,sans-serif;background:#101615;color:#edf6ef}
*{box-sizing:border-box}body{max-width:64rem;margin:auto;padding:clamp(1rem,4vw,3rem)}
header,form,.service,.tools{display:flex;align-items:center;justify-content:space-between;gap:.7rem;flex-wrap:wrap}
h1{font-size:clamp(1.8rem,5vw,3rem);letter-spacing:-.05em;margin:.4rem 0 1rem}h2{font-size:1.1rem;margin:0 0 .8rem}
main{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,16rem),1fr));gap:1rem}
section{background:#19221f;border:1px solid #34453d;border-radius:14px;padding:1.2rem;min-width:0}
.wide{grid-column:1/-1}button,input{font:inherit;padding:.45rem .75rem;border:1px solid #52665a;border-radius:6px;background:#24362c;color:inherit}
button{cursor:pointer}button:hover,button:focus-visible{border-color:#9beebf}button:disabled{opacity:.5}
input{background:#121a16;max-width:100%}.primary{background:#adeec6;color:#14231a;font-weight:600}
strong{font-size:2.6rem;color:#adeec6}p{margin:.45rem 0}small,dt{color:#bbcabf}
dl{margin:0}dd{margin:0 0 .5rem;overflow-wrap:anywhere}.service{border-top:1px solid #34453d;padding:.6rem 0}
.service button{font-size:.85rem}.tools{justify-content:flex-start}pre{max-height:20rem;overflow:auto;white-space:pre-wrap;overflow-wrap:anywhere}
[hidden]{display:none!important}#notice{min-height:1.5em;color:#c3d6ca}li{overflow-wrap:anywhere}
</style>
<header><h1>I14 <small> / </small> Systeemoverzicht</h1>
<div class="tools"><button id="refresh" hidden>Vernieuwen</button><button id="logout" hidden>Afmelden</button></div></header>
<p id="notice" role="status"></p>
<section id="login" hidden><h2>Aanmelden</h2><form id="credentials" class="tools">
<label>Toegangstoken <input id="token" type="password" autocomplete="off" required maxlength="256"></label>
<button class="primary">Aanmelden</button></form></section>
<main id="panel" hidden>
<section><h2>Accu · HW-CAR</h2><strong id="cap">—</strong><p id="battery"></p></section>
<section><h2>Netwerk</h2><dl id="net"></dl></section>
<section><h2>Opslag</h2><dl id="disk"></dl></section>
<section class="wide"><h2>Systeem</h2><p id="system"></p></section>
<section class="wide"><h2>Services</h2><div id="services"></div></section>
<section class="wide"><h2>Logs</h2><pre id="logs"></pre></section>
<section class="wide"><h2>Docker Hub</h2><form id="search" class="tools"><label>Zoekterm <input id="query" type="search" required maxlength="100"></label>
<button>Zoeken</button></form><ul id="results"></ul></section></main>
<script>
'use strict';
const auth=AUTH_REQUIRED, key='i14-web-token', el=id=>document.getElementById(id);
let token=auth?sessionStorage.getItem(key):null;
function showLogin() {
  token=null;sessionStorage.removeItem(key);el('panel').hidden=true;el('logout').hidden=true;
  el('refresh').hidden=true;el('login').hidden=false;el('token').focus();
}
async function api(path,method='GET') {
  const headers=auth && token?{Authorization:'Bearer '+token}:{};
  if(method==='POST')headers['X-I14-Web']='1';
  const res=await fetch(path,{method,headers,credentials:'omit',redirect:'error',cache:'no-store'});
  if(res.status===401){showLogin();throw Error('Toegangstoken geweigerd.');}
  const data=await res.json();
  if(!res.ok)throw Error(data.error || 'Aanvraag mislukt');
  return data;
}
function text(tag,value){const node=document.createElement(tag);node.textContent=value;return node;}
function pairs(id,items){
  el(id).replaceChildren();
  for(const [k,v] of items)el(id).append(text('dt',k),text('dd',v));
  if(!items.length)el(id).textContent='Geen adressen beschikbaar';
}
function services(items){
  el('services').replaceChildren();
  if(!items.length)el('services').textContent='Geen services gevonden';
  for(const s of items){
    const row=document.createElement('div');row.className='service';
    row.append(text('span',s.name+' · '+s.state));
    const buttons=document.createElement('div');buttons.className='tools';
    for(const [action,label] of [['start','Start'],['stop','Stop'],['restart','Herstart']]){
      const btn=text('button',label);btn.setAttribute('aria-label',label+' '+s.name);
      btn.onclick=async()=>{
        if(!window.confirm(label+' uitvoeren voor '+s.name+'?'))return;
        for(const b of buttons.children)b.disabled=true;
        try{const v=await api('/api/services/'+encodeURIComponent(s.name)+'/'+action,'POST');
          el('notice').textContent=v.message;services(await api('/api/services'));}
        catch(e){el('notice').textContent=e.message;}
        finally{for(const b of buttons.children)b.disabled=false;}
      };buttons.append(btn);
    }
    row.append(buttons);el('services').append(row);
  }
}
async function refresh(){
  el('notice').textContent='Gegevens ophalen…';el('refresh').disabled=true;
  try{
    const s=await api('/api/status');
    if(auth)sessionStorage.setItem(key,token);
    el('login').hidden=true;el('panel').hidden=false;el('logout').hidden=!auth;el('refresh').hidden=false;
    el('cap').textContent=s.battery.cap+'%';el('battery').textContent=[s.battery.word,s.battery.current,s.battery.volt,s.battery.eta].filter(Boolean).join(' · ');
    pairs('net',s.addresses);pairs('disk',Object.entries(s.disk));
    const mem=s.meminfo.split('\n').find(l=>l.startsWith('MemAvailable:'));
    el('system').textContent='Uptime '+Math.floor(s.uptime/60)+' min · Belasting '+(s.loadavg.split(' ').slice(0,3).join(' ')||'—')+' · Geheugen vrij '+(mem?mem.split(':')[1].trim():'—');
    try{services(await api('/api/services'));}catch(e){el('services').textContent=e.message;}
    try{el('logs').textContent=(await api('/api/logs')).join('\n')||'Geen logregels';}catch(e){el('logs').textContent=e.message;}
    el('notice').textContent='Bijgewerkt om '+new Date().toLocaleTimeString('nl-NL');
  }catch(e){el('notice').textContent=e.message;}
  finally{el('refresh').disabled=false;}
}
el('credentials').onsubmit=e=>{e.preventDefault();token=el('token').value;el('token').value='';refresh();};
el('logout').onclick=()=>{showLogin();location.reload();};el('refresh').onclick=refresh;
el('search').onsubmit=async e=>{
  e.preventDefault();el('results').replaceChildren(text('li','Zoeken…'));
  try{const v=await api('/api/docker/search?q='+encodeURIComponent(el('query').value.trim()));
    el('results').replaceChildren(...v.results.map(r=>text('li',r.repo_name+(r.short_description?' — '+r.short_description:''))));
    if(!v.results.length)el('results').append(text('li','Geen resultaten'));}
  catch(e){el('results').replaceChildren(text('li',e.message));}
};
if(auth && !token)showLogin();else refresh();
</script></html>"##;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        actions: Mutex<Vec<String>>,
    }
    impl WebBackend for Fake {
        fn status_json(&self) -> Value {
            json!({"battery":{"cap":"~78"}})
        }
        fn services_json(&self) -> Value {
            json!([{"name":"unbound","state":"started"}])
        }
        fn service_action(&self, name: &str, action: &str) -> Result<String, String> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("{name}/{action}"));
            Ok("done".into())
        }
        fn logs_json(&self, lines: usize) -> Value {
            json!([format!("limit {lines}")])
        }
        fn docker_hub_search(&self, q: &str) -> Result<Value, String> {
            Ok(json!({"query":q}))
        }
    }

    fn server(token: Option<&str>) -> WebServer {
        WebServer::new(
            "127.0.0.1:0".parse().unwrap(),
            token.map(str::to_string),
            token.is_none(),
        )
        .unwrap()
    }

    #[test]
    fn log_reader_rejects_special_files_and_limits_the_tail() {
        let dir = std::env::temp_dir().join(format!("i14-web-log-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let log = dir.join("messages");
        let mut bytes = vec![b'a'; LOG_BYTES + 32];
        bytes[LOG_BYTES] = b'z';
        fs::write(&log, &bytes).unwrap();
        assert_eq!(log_tail(&log).unwrap(), bytes[32..]);
        let link = dir.join("symlink");
        std::os::unix::fs::symlink(&log, &link).unwrap();
        assert!(log_tail(&link).is_err());
        assert!(log_tail(&dir).is_err());
        let fifo = dir.join("fifo");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        assert!(log_tail(&fifo).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn log_fallback_deadline_bounds_silent_commands() {
        let start = Instant::now();
        assert_eq!(
            command_output("sleep", &["15"], 1, LOG_BYTES)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn anonymous_mutations_require_same_origin_or_dashboard_header() {
        let server = server(None);
        let backend = Fake::default();
        for (headers, expected) in [
            ("Host: localhost", 403),
            ("Host: localhost\r\nX-I14-Web: 0", 403),
            ("Host: example.org\r\nX-I14-Web: 1", 403),
            ("Host: localhost:8080\r\nOrigin: http://localhost:8081", 403),
            ("Host: localhost:8080\r\nOrigin: http://localhost:8080", 200),
            ("Host: [::1]:8080\r\nOrigin: http://[::1]:8080", 200),
            ("Host: localhost\r\nx-i14-web: 1", 200),
        ] {
            let raw = format!("POST /api/services/unbound/restart HTTP/1.1\r\n{headers}\r\n\r\n");
            assert_eq!(
                server
                    .handle_request(&parse_http_request(raw.as_bytes()).unwrap(), &backend)
                    .status,
                expected,
                "{headers}"
            );
        }
        assert_eq!(backend.actions.lock().unwrap().len(), 3);
    }

    #[test]
    fn rejects_malformed_http_and_ambiguous_framing() {
        for head in [
            "GET / HTTP/1.0\r\nHost: ok",
            "GET  / HTTP/1.1\r\nHost: ok",
            "GET https://host/ HTTP/1.1\r\nHost: ok",
            "GET / HTTP/1.1",
            "GET / HTTP/1.1\r\nHost:",
            "GET / HTTP/1.1\r\nHost: a\r\nHoSt: b",
            "POST / HTTP/1.1\r\nHost: localhost\r\nX-I14-Web: 1\r\nx-i14-web: 0",
            "GET / HTTP/1.1\r\nHost : x",
            "GET / HTTP/1.1\r\nHost: a\nX: y",
            "GET / HTTP/1.1\r\nHost: a\r\n Authorization: x",
            "GET / HTTP/1.1\r\nHost: a\r\nAuthorization: x\r\nAuthorization: y",
            "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked",
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: +0",
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 0\r\nContent-Length: 0",
        ] {
            assert_eq!(
                parse_http_request(format!("{head}\r\n\r\n").as_bytes()).err(),
                Some(400),
                "{head}"
            );
        }
        assert_eq!(
            parse_http_request(b"GET / HTTP/1.1\r\nHost: a\r\n").err(),
            Some(400)
        );
        assert_eq!(
            parse_http_request(b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 16385\r\n\r\n")
                .err(),
            Some(413)
        );
        let prefix = "GET / HTTP/1.1\r\nHost: x\r\nX-Fill: ";
        for (size, err) in [(HEADER_LIMIT, None), (HEADER_LIMIT + 1, Some(431))] {
            let msg = format!("{prefix}{}\r\n\r\n", "a".repeat(size - prefix.len() - 4));
            assert_eq!(parse_http_request(msg.as_bytes()).err(), err);
        }
    }

    #[test]
    fn authentication_policy_and_secret_comparison() {
        for address in [
            "127.0.0.1:0",
            "[::1]:0",
            "0.0.0.0:0",
            "[::]:0",
            "192.0.2.1:0",
        ] {
            let addr: SocketAddr = address.parse().unwrap();
            assert!(WebServer::new(addr, None, false).is_err());
            assert_eq!(
                WebServer::new(addr, None, true).is_ok(),
                addr.ip().is_loopback()
            );
            assert_eq!(
                WebServer::new(addr, Some("test-only".into()), false).is_ok(),
                addr.ip().is_loopback()
            );
            for bad in ["", " x", "x\ny"] {
                assert!(WebServer::new(addr, Some(bad.into()), false).is_err());
            }
        }
        let t = Token::new("test-only").unwrap();
        for s in [
            "",
            "Test-only",
            "test-onlY",
            "test-onl",
            "test-onlyx",
            "test-only\0",
        ] {
            assert!(!t.matches(s));
        }
        assert!(t.matches("test-only"));
    }

    #[test]
    fn rejects_unsafe_inputs_before_backend_calls() {
        let backend = Fake::default();
        let server = server(None);
        for target in [
            "/api/services/../restart",
            "/api/services/-x/start",
            "/api/services/a/b/start",
            "/api/services/a%2Fb/start",
            "/api/services/x/exec",
            "/api/services/x/restart?y=1",
        ] {
            let raw = format!("POST {target} HTTP/1.1\r\nHost: localhost\r\nX-I14-Web: 1\r\n\r\n");
            assert_eq!(
                server
                    .handle_request(&parse_http_request(raw.as_bytes()).unwrap(), &backend)
                    .status,
                400
            );
        }
        for headers in [
            "Host: example.org",
            "Host: localhost\r\nOrigin: http://other.test",
            "Host: localhost\r\nOrigin: null",
            "Host: localhost\r\nOrigin: https://localhost",
        ] {
            let raw = format!("POST /api/services/unbound/restart HTTP/1.1\r\n{headers}\r\n\r\n");
            assert_eq!(
                server
                    .handle_request(&parse_http_request(raw.as_bytes()).unwrap(), &backend)
                    .status,
                403
            );
        }
        assert!(backend.actions.lock().unwrap().is_empty());
        for path in [
            "/api/logs?lines=0",
            "/api/logs?lines=201",
            "/api/logs?n=2",
            "/api/docker/search",
            "/api/docker/search?q=%ff",
            "/api/docker/search?q=%1",
            "/api/docker/search?q=%zz",
            "/api/docker/search?q=%00",
            "/api/docker/search?q=a&q=b",
            "/api/docker/search?q=%26",
            "/api/docker/search?q=+",
        ] {
            let raw = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            assert_eq!(
                server
                    .handle_request(&parse_http_request(raw.as_bytes()).unwrap(), &backend)
                    .status,
                400,
                "{path}"
            );
        }
        assert_eq!(parameter("q=a%2Fb+c", "q").unwrap(), "a/b c");
        assert_eq!(encode_query("a/b c"), "a%2Fb%20c");
        assert_eq!(parse_services("Runlevel: default\n unbound  [ started ]\nDynamic Runlevel: hotplugged\n i14-ui [ stopped ]\n unbound [ started ]"),json!([{"name":"i14-ui","state":"stopped"},{"name":"unbound","state":"started"}]));
    }

    fn request(addr: SocketAddr, raw: &str) -> (u16, String) {
        let mut socket = TcpStream::connect(addr).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        socket.write_all(raw.as_bytes()).unwrap();
        let mut msg = String::new();
        socket.read_to_string(&mut msg).unwrap();
        let (headers, body) = msg.split_once("\r\n\r\n").unwrap();
        for header in ["X-Content-Type-Options: nosniff","X-Frame-Options: DENY","Referrer-Policy: no-referrer","Content-Security-Policy: default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'"] {
            assert!(headers.contains(header),"{headers}");
        }
        assert!(headers.contains(&format!("Content-Length: {}\r\n", body.len())));
        (
            headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
            body.into(),
        )
    }

    #[test]
    fn loopback_serves_all_routes_and_stops_with_idle_client() {
        let server = server(Some("test-only"));
        let listener = server.bind().unwrap();
        let addr = listener.local_addr().unwrap();
        let backend = Fake::default();
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| server.serve(listener, &backend, &stop));
            // Always stop the server if an assertion unwinds.
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            let guard = Stop(&stop);
            let idle = TcpStream::connect(addr).unwrap();
            let get = |method, path, headers| {
                request(
                    addr,
                    &format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{headers}\r\n"),
                )
            };
            let (code, html) = get("GET", "/", "");
            assert_eq!(code, 200);
            assert!(html.contains("sessionStorage"));
            assert!(!html.contains("test-only"));
            for header in [
                "",
                "Authorization: Bearer invalid\r\n",
                "Authorization: Basic test-only\r\n",
            ] {
                assert_eq!(get("GET", "/api/status", header).0, 401);
                assert_eq!(get("POST", "/api/services/unbound/restart", header).0, 401);
            }
            for (method, path, expected) in [
                ("GET", "/api/health", json!({"ok":true})),
                ("GET", "/api/status", backend.status_json()),
                ("GET", "/api/services", backend.services_json()),
                (
                    "POST",
                    "/api/services/unbound/restart",
                    json!({"message":"done"}),
                ),
                ("GET", "/api/logs", json!(["limit 60"])),
                ("GET", "/api/logs?lines=3", json!(["limit 3"])),
                (
                    "GET",
                    "/api/docker/search?q=alpine",
                    json!({"query":"alpine"}),
                ),
            ] {
                let (code, body) = get(method, path, "Authorization: Bearer test-only\r\n");
                assert_eq!(code, 200, "{path}");
                assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), expected);
            }
            assert_eq!(request(addr, "GET / HTTP/1.1\r\n\r\n").0, 400);
            assert_eq!(*backend.actions.lock().unwrap(), ["unbound/restart"]);
            drop(idle);
            drop(guard);
            worker.join().unwrap().unwrap();
        });
    }
}
