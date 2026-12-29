use std::fs;
use std::io::{BufRead, BufReader, ErrorKind};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};
use url::{Host, Url};

use crate::engine::static_html::parse_html;
use crate::engine::{Engine, EngineError, FormRequest, Page};
use crate::net::{MAX_BODY_BYTES, NetError, REQUEST_TIMEOUT};

const FIREFOX_BINARIES: &[&str] = &["firefox", "firefox-esr"];
const BIDI_LISTENING_MARKER: &str = "WebDriver BiDi listening on ";
const IO_POLL_INTERVAL: Duration = Duration::from_secs(1);
// Allow overhead for the JSON-RPC envelope around a MAX_BODY_BYTES HTML payload.
const MAX_WS_MESSAGE_BYTES: usize = MAX_BODY_BYTES + 1024 * 1024;

#[derive(Default)]
struct Lifecycle {
    shutting_down: bool,
    child_pid: Option<u32>,
    profile_dir: Option<PathBuf>,
}

struct FirefoxSession {
    child: Child,
    _profile_dir: TempDir,
    ws: WebSocket<TcpStream>,
    context_id: String,
    next_id: u64,
}

impl FirefoxSession {
    fn terminate(&mut self) {
        let _ = self.ws.close(None);
        let pid = self.child.id();
        kill_process_group(pid);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Browser engine backed by headless Firefox controlled over WebDriver BiDi.
///
/// Firefox is started lazily on the first [`Engine::load`] call and shut down cleanly
/// when [`FirefoxEngine::shutdown`] is called or when the engine is dropped.
pub struct FirefoxEngine {
    state: Mutex<Option<FirefoxSession>>,
    lifecycle: Mutex<Lifecycle>,
}

impl FirefoxEngine {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(None),
            lifecycle: Mutex::new(Lifecycle::default()),
        }
    }

    /// Terminates any running Firefox process group and deletes its temporary profile.
    ///
    /// Safe to call even while another thread is blocked inside [`Engine::load`].
    pub fn shutdown(&self) {
        let (pid, profile_dir) = {
            let mut lc = self
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            lc.shutting_down = true;
            (lc.child_pid.take(), lc.profile_dir.take())
        };

        // Kill process group first so any blocked BiDi read/write wakes up immediately.
        if let Some(pid) = pid {
            kill_process_group(pid);
        }

        if let Ok(mut guard) = self.state.lock()
            && let Some(mut session) = guard.take()
        {
            session.terminate();
        }

        if let Some(dir) = profile_dir
            && dir.exists()
        {
            let _ = fs::remove_dir_all(&dir);
        }
    }

    fn is_shutting_down(&self) -> bool {
        self.lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .shutting_down
    }

    fn clear_session(&self, guard: &mut Option<FirefoxSession>) {
        if let Some(mut session) = guard.take() {
            session.terminate();
        }
        let mut lc = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lc.child_pid = None;
        lc.profile_dir = None;
    }

    fn start_session(&self) -> Result<FirefoxSession, EngineError> {
        if self.is_shutting_down() {
            return Err(EngineError::Browser("Przeglądarka jest zamykana".to_string()));
        }

        let profile_dir = create_private_profile_dir()?;
        let mut child = spawn_firefox(profile_dir.path())?;
        let pid = child.id();

        {
            let mut lc = self
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if lc.shutting_down {
                kill_process_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(EngineError::Browser("Przeglądarka jest zamykana".to_string()));
            }
            lc.child_pid = Some(pid);
            lc.profile_dir = Some(profile_dir.path().to_path_buf());
        }

        let stderr = match child.stderr.take() {
            Some(stderr) => stderr,
            None => {
                kill_process_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(EngineError::Browser(
                    "Nie udało się przechwycić wyjścia błędów Firefoksa".to_string(),
                ));
            }
        };

        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let ws_base = match wait_for_bidi_endpoint(stderr, deadline, || self.is_shutting_down()) {
            Ok(url) => url,
            Err(err) => {
                kill_process_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                self.reset_lifecycle_pid(pid);
                return Err(err);
            }
        };

        let ws = match connect_bidi(&ws_base, deadline) {
            Ok(ws) => ws,
            Err(err) => {
                kill_process_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                self.reset_lifecycle_pid(pid);
                return Err(err);
            }
        };

        let mut session = FirefoxSession {
            child,
            _profile_dir: profile_dir,
            ws,
            context_id: String::new(),
            next_id: 0,
        };

        if let Err(err) = init_bidi_session(&mut session, deadline, || self.is_shutting_down()) {
            session.terminate();
            self.reset_lifecycle_pid(pid);
            return Err(err);
        }

        Ok(session)
    }

    fn reset_lifecycle_pid(&self, pid: u32) {
        let mut lc = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if lc.child_pid == Some(pid) {
            lc.child_pid = None;
            lc.profile_dir = None;
        }
    }
}

impl Default for FirefoxEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FirefoxEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Engine for FirefoxEngine {
    fn load(&self, url: &Url) -> Result<Page, EngineError> {
        validate_http_url(url)?;

        let mut guard = self
            .state
            .lock()
            .map_err(|_| EngineError::Browser("Wewnętrzny błąd blokady Firefoksa".to_string()))?;

        if self.is_shutting_down() {
            return Err(EngineError::Browser("Przeglądarka jest zamykana".to_string()));
        }

        if guard.is_none() {
            let session = self.start_session()?;
            *guard = Some(session);
        }

        let session = guard.as_mut().expect("session was just initialized");
        let deadline = Instant::now() + REQUEST_TIMEOUT;

        let outcome = load_page_in_session(session, url, deadline, || self.is_shutting_down());
        match outcome {
            Ok(page) => Ok(page),
            Err(err) => {
                // Reset session on transport/timeout/crash errors so the next request starts fresh.
                if should_reset_session(&err) {
                    self.clear_session(&mut guard);
                }
                Err(err)
            }
        }
    }

    fn submit(&self, _request: &FormRequest) -> Result<Page, EngineError> {
        Err(EngineError::Form(
            "Wysyłanie formularzy nie jest obsługiwane w trybie Firefox (JS)".to_string(),
        ))
    }
}

fn should_reset_session(err: &EngineError) -> bool {
    matches!(err, EngineError::Browser(_))
}

fn load_page_in_session(
    session: &mut FirefoxSession,
    url: &Url,
    deadline: Instant,
    is_shutting_down: impl Fn() -> bool,
) -> Result<Page, EngineError> {
    let ctx = session.context_id.clone();

    send_bidi_command(
        session,
        "browsingContext.navigate",
        json!({
            "context": ctx,
            "url": url.as_str(),
            "wait": "complete"
        }),
        deadline,
        &is_shutting_down,
    )?;

    let final_url_str = evaluate_string(
        session,
        &ctx,
        "window.location.href",
        deadline,
        &is_shutting_down,
    )?;
    let final_url = Url::parse(&final_url_str).map_err(|e| {
        EngineError::Browser(format!("Nieprawidłowy końcowy adres URL po nawigacji: {e}"))
    })?;
    validate_http_url(&final_url)?;

    let html = evaluate_string(
        session,
        &ctx,
        "document.documentElement ? document.documentElement.outerHTML : ''",
        deadline,
        &is_shutting_down,
    )?;

    if html.len() > MAX_BODY_BYTES {
        return Err(EngineError::Net(NetError::ResponseTooLarge {
            limit_bytes: MAX_BODY_BYTES,
        }));
    }

    Ok(parse_html(&html, &final_url))
}

fn init_bidi_session(
    session: &mut FirefoxSession,
    deadline: Instant,
    is_shutting_down: impl Fn() -> bool,
) -> Result<(), EngineError> {
    send_bidi_command(
        session,
        "session.new",
        json!({ "capabilities": {} }),
        deadline,
        &is_shutting_down,
    )?;

    let tree = send_bidi_command(
        session,
        "browsingContext.getTree",
        json!({}),
        deadline,
        &is_shutting_down,
    )?;

    if let Some(ctx) = tree
        .get("contexts")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|entry| entry.get("context"))
        .and_then(Value::as_str)
    {
        session.context_id = ctx.to_string();
        return Ok(());
    }

    let created = send_bidi_command(
        session,
        "browsingContext.create",
        json!({ "type": "tab" }),
        deadline,
        &is_shutting_down,
    )?;
    let ctx = created
        .get("context")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            EngineError::Browser("Firefox nie zwrócił identyfikatora kontekstu".to_string())
        })?;
    session.context_id = ctx.to_string();
    Ok(())
}

fn evaluate_string(
    session: &mut FirefoxSession,
    context_id: &str,
    expression: &str,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<String, EngineError> {
    let result = send_bidi_command(
        session,
        "script.evaluate",
        json!({
            "expression": expression,
            "target": { "context": context_id },
            "awaitPromise": false
        }),
        deadline,
        is_shutting_down,
    )?;

    extract_eval_string(&result)
}

fn extract_eval_string(result: &Value) -> Result<String, EngineError> {
    match result.get("type").and_then(Value::as_str) {
        Some("success") => {
            let remote = result.get("result").ok_or_else(|| {
                EngineError::Browser("Brak pola result w odpowiedzi script.evaluate".to_string())
            })?;
            if remote.get("type").and_then(Value::as_str) == Some("string")
                && let Some(val) = remote.get("value").and_then(Value::as_str)
            {
                return Ok(val.to_string());
            }
            Err(EngineError::Browser(
                "Nieoczekiwany typ wyniku script.evaluate".to_string(),
            ))
        }
        Some("exception") => {
            let text = result
                .get("exceptionDetails")
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("wyjątek JavaScript");
            Err(EngineError::Browser(format!("Błąd skryptu na stronie: {text}")))
        }
        _ => Err(EngineError::Browser(
            "Nieoczekiwana odpowiedź z script.evaluate".to_string(),
        )),
    }
}

fn send_bidi_command(
    session: &mut FirefoxSession,
    method: &str,
    params: Value,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<Value, EngineError> {
    session.next_id += 1;
    let id = session.next_id;
    let payload = json!({
        "id": id,
        "method": method,
        "params": params
    });

    session
        .ws
        .send(Message::Text(payload.to_string().into()))
        .map_err(|e| EngineError::Browser(format!("Błąd wysyłania polecenia {method}: {e}")))?;

    loop {
        if is_shutting_down() {
            return Err(EngineError::Browser("Przerwano ładowanie przy zamykaniu".to_string()));
        }
        if Instant::now() >= deadline {
            return Err(EngineError::Browser(format!(
                "Przekroczono limit czasu oczekiwania na Firefox ({method})"
            )));
        }

        match session.ws.read() {
            Ok(Message::Text(text)) => {
                let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                    EngineError::Browser(format!("Niepoprawny JSON z WebDriver BiDi: {e}"))
                })?;

                if parsed.get("id").and_then(Value::as_u64) != Some(id) {
                    // Ignore asynchronous BiDi events or unrelated messages.
                    continue;
                }

                return parse_bidi_response(&parsed, method);
            }
            Ok(Message::Ping(data)) => {
                let _ = session.ws.send(Message::Pong(data));
            }
            Ok(Message::Pong(_)) | Ok(Message::Binary(_)) | Ok(Message::Frame(_)) => {}
            Ok(Message::Close(_)) => {
                return Err(EngineError::Browser(
                    "Firefox zamknął połączenie WebDriver BiDi".to_string(),
                ));
            }
            Err(tungstenite::Error::Io(ref err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(tungstenite::Error::Capacity(_)) => {
                return Err(EngineError::Net(NetError::ResponseTooLarge {
                    limit_bytes: MAX_BODY_BYTES,
                }));
            }
            Err(err) => {
                return Err(EngineError::Browser(format!(
                    "Błąd komunikacji z Firefoksem ({method}): {err}"
                )));
            }
        }
    }
}

fn parse_bidi_response(msg: &Value, method: &str) -> Result<Value, EngineError> {
    match msg.get("type").and_then(Value::as_str) {
        Some("success") => msg.get("result").cloned().ok_or_else(|| {
            EngineError::Browser(format!("Brak pola result w odpowiedzi na {method}"))
        }),
        Some("error") => {
            let code = msg
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let detail = msg.get("message").and_then(Value::as_str).unwrap_or("");
            if detail.is_empty() {
                Err(EngineError::Browser(format!(
                    "Firefox zwrócił błąd ({method}): {code}"
                )))
            } else {
                Err(EngineError::Browser(format!(
                    "Firefox zwrócił błąd ({method}): {code} — {detail}"
                )))
            }
        }
        _ => Err(EngineError::Browser(format!(
            "Nieoczekiwana odpowiedź WebDriver BiDi na {method}"
        ))),
    }
}

fn create_private_profile_dir() -> Result<TempDir, EngineError> {
    let dir = tempfile::Builder::new()
        .prefix("termweb-firefox-")
        .tempdir()
        .map_err(|e| {
            EngineError::Browser(format!("Nie udało się utworzyć tymczasowego profilu: {e}"))
        })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).map_err(|e| {
            EngineError::Browser(format!("Nie udało się ustawić uprawnień profilu: {e}"))
        })?;
    }

    Ok(dir)
}

fn spawn_firefox(profile_path: &std::path::Path) -> Result<Child, EngineError> {
    for binary in FIREFOX_BINARIES {
        let mut cmd = Command::new(binary);
        cmd.arg("--headless")
            .arg("--no-remote")
            .arg("--profile")
            .arg(profile_path)
            .arg("--remote-debugging-port")
            .arg("0")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Put Firefox and all its content/GPU subprocesses in their own process group
            // so shutdown can terminate the entire tree without leaving orphans.
            cmd.process_group(0);
        }

        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(EngineError::Browser(format!(
                    "Nie udało się uruchomić {binary}: {err}"
                )));
            }
        }
    }

    Err(EngineError::Browser(
        "Nie znaleziono przeglądarki Firefox (firefox ani firefox-esr) w PATH".to_string(),
    ))
}

fn wait_for_bidi_endpoint(
    stderr: std::process::ChildStderr,
    deadline: Instant,
    is_shutting_down: impl Fn() -> bool,
) -> Result<Url, EngineError> {
    let (tx, rx) = mpsc::channel::<Result<Url, String>>();

    // Read stderr in a background thread and keep draining after finding the endpoint
    // so Firefox never blocks on a full stderr pipe.
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let mut found = false;
        let mut last_line = String::new();

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        last_line = trimmed.to_string();
                    }
                    if !found && let Some(url) = parse_bidi_listening_line(trimmed) {
                        let _ = tx.send(Ok(url));
                        found = true;
                    }
                }
                Err(_) => break,
            }
        }

        if !found {
            let _ = tx.send(Err(last_line));
        }
    });

    loop {
        if is_shutting_down() {
            return Err(EngineError::Browser("Przeglądarka jest zamykana".to_string()));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(EngineError::Browser(
                "Przekroczono limit czasu uruchamiania Firefoksa".to_string(),
            ));
        }
        let wait = (deadline - now).min(Duration::from_millis(200));
        match rx.recv_timeout(wait) {
            Ok(Ok(url)) => return Ok(url),
            Ok(Err(last_line)) => {
                if last_line.is_empty() {
                    return Err(EngineError::Browser(
                        "Firefox zakończył się przed uruchomieniem WebDriver BiDi".to_string(),
                    ));
                }
                return Err(EngineError::Browser(format!(
                    "Firefox zakończył się przed uruchomieniem WebDriver BiDi ({last_line})"
                )));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(EngineError::Browser(
                    "Firefox zamknął strumień stderr przed uruchomieniem WebDriver BiDi"
                        .to_string(),
                ));
            }
        }
    }
}

/// Parses `WebDriver BiDi listening on ws://127.0.0.1:<port>` and enforces localhost-only.
fn parse_bidi_listening_line(line: &str) -> Option<Url> {
    let idx = line.find(BIDI_LISTENING_MARKER)?;
    let raw = line[idx + BIDI_LISTENING_MARKER.len()..].trim();
    let url = Url::parse(raw).ok()?;

    if url.scheme() != "ws" {
        return None;
    }
    if !is_loopback_host(&url) || url.port().is_none() {
        return None;
    }

    // Firefox prints `ws://127.0.0.1:<port>`; BiDi sessions connect at `/session`.
    if url.path() == "/" || url.path().is_empty() {
        url.join("/session").ok()
    } else {
        Some(url)
    }
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

fn connect_bidi(ws_url: &Url, deadline: Instant) -> Result<WebSocket<TcpStream>, EngineError> {
    if !is_loopback_host(ws_url) {
        return Err(EngineError::Browser(
            "Odrzucono adres WebDriver BiDi spoza localhost".to_string(),
        ));
    }

    let port = ws_url.port().ok_or_else(|| {
        EngineError::Browser("Brak numeru portu w adresie WebDriver BiDi".to_string())
    })?;
    let addr: SocketAddr = match ws_url.host() {
        Some(Host::Ipv4(ip)) => SocketAddr::from((ip, port)),
        Some(Host::Ipv6(ip)) => SocketAddr::from((ip, port)),
        Some(Host::Domain(_)) => SocketAddr::from(([127, 0, 0, 1], port)),
        None => {
            return Err(EngineError::Browser(
                "Brak hosta w adresie WebDriver BiDi".to_string(),
            ));
        }
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(EngineError::Browser(
            "Przekroczono limit czasu połączenia z Firefoksem".to_string(),
        ));
    }

    let stream = TcpStream::connect_timeout(&addr, remaining).map_err(|e| {
        EngineError::Browser(format!("Nie udało się połączyć z Firefoksem na {addr}: {e}"))
    })?;
    stream
        .set_read_timeout(Some(IO_POLL_INTERVAL))
        .map_err(|e| EngineError::Browser(format!("Błąd konfiguracji gniazda: {e}")))?;
    stream
        .set_write_timeout(Some(REQUEST_TIMEOUT))
        .map_err(|e| EngineError::Browser(format!("Błąd konfiguracji gniazda: {e}")))?;

    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    config.max_frame_size = Some(MAX_WS_MESSAGE_BYTES);

    let (ws, _resp) =
        tungstenite::client::client_with_config(ws_url.as_str(), stream, Some(config)).map_err(
            |e| EngineError::Browser(format!("Błąd handshake WebSocket WebDriver BiDi: {e}")),
        )?;
    Ok(ws)
}

fn validate_http_url(url: &Url) -> Result<(), EngineError> {
    if matches!(url.scheme(), "http" | "https") {
        Ok(())
    } else {
        Err(EngineError::Net(NetError::UnsupportedScheme(
            url.scheme().to_string(),
        )))
    }
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    // Negative PID targets the entire process group created via `process_group(0)`.
    let pgid_arg = format!("-{pid}");
    let _ = Command::new("kill")
        .args(["-KILL", &pgid_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Block, Span};

    #[test]
    fn parses_localhost_bidi_listening_line_and_rejects_remote_hosts() {
        let url = parse_bidi_listening_line("WebDriver BiDi listening on ws://127.0.0.1:41234")
            .unwrap();
        assert_eq!(url.as_str(), "ws://127.0.0.1:41234/session");

        let with_session =
            parse_bidi_listening_line("WebDriver BiDi listening on ws://localhost:9222/session")
                .unwrap();
        assert_eq!(with_session.as_str(), "ws://localhost:9222/session");

        let ipv6 =
            parse_bidi_listening_line("WebDriver BiDi listening on ws://[::1]:9222").unwrap();
        assert_eq!(ipv6.as_str(), "ws://[::1]:9222/session");

        assert!(
            parse_bidi_listening_line("WebDriver BiDi listening on ws://0.0.0.0:9222").is_none()
        );
        assert!(
            parse_bidi_listening_line("WebDriver BiDi listening on ws://192.168.1.10:9222")
                .is_none()
        );
        assert!(
            parse_bidi_listening_line("WebDriver BiDi listening on http://127.0.0.1:9222")
                .is_none()
        );
        assert!(parse_bidi_listening_line("unrelated stderr line").is_none());
    }

    #[test]
    fn parses_bidi_responses_and_script_eval_results() {
        let ok_msg = json!({
            "type": "success",
            "id": 1,
            "result": {
                "type": "success",
                "realm": "r1",
                "result": { "type": "string", "value": "<html><body>Hi</body></html>" }
            }
        });
        let result = parse_bidi_response(&ok_msg, "script.evaluate").unwrap();
        assert_eq!(
            extract_eval_string(&result).unwrap(),
            "<html><body>Hi</body></html>"
        );

        let err_msg = json!({
            "type": "error",
            "id": 2,
            "error": "unknown error",
            "message": "net::ERR_CONNECTION_REFUSED"
        });
        let err = parse_bidi_response(&err_msg, "browsingContext.navigate").unwrap_err();
        assert!(err.to_string().contains("unknown error"));

        let exc_result = json!({
            "type": "exception",
            "exceptionDetails": { "text": "ReferenceError: x is not defined" }
        });
        let exc = extract_eval_string(&exc_result).unwrap_err();
        assert!(exc.to_string().contains("ReferenceError"));
    }

    #[test]
    fn rejects_non_http_urls_before_starting_firefox() {
        let engine = FirefoxEngine::new();
        let file_url = Url::parse("file:///etc/passwd").unwrap();
        let err = engine.load(&file_url).unwrap_err();
        assert!(matches!(
            err,
            EngineError::Net(NetError::UnsupportedScheme(_))
        ));
        assert!(engine.state.lock().unwrap().is_none());
    }

    #[test]
    fn submit_returns_clear_polish_unsupported_error() {
        let engine = FirefoxEngine::new();
        let req = FormRequest {
            method: crate::engine::FormMethod::Post,
            url: Url::parse("https://example.com/login").unwrap(),
            body: Some("a=1".into()),
            source_url: Url::parse("https://example.com/").unwrap(),
            has_password: false,
        };
        let err = engine.submit(&req).unwrap_err();
        assert!(err.to_string().contains("nie jest obsługiwane"));
    }

    #[test]
    #[ignore = "requires local Firefox / firefox-esr binary"]
    fn live_firefox_renders_javascript_injected_content_and_cleans_up() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let html_body = r#"<!doctype html>
<html>
  <head><title>JS Test</title></head>
  <body>
    <div id="app"></div>
    <script>
      document.getElementById("app").innerHTML = "<h1>Witaj z JavaScriptu</h1><p>Dynamiczna treść działa.</p>";
    </script>
  </body>
</html>"#;

        let server = thread::spawn(move || {
            // Serve two requests: one for StaticHtml and one for FirefoxEngine.
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        html_body.len(),
                        html_body
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            }
        });

        let url = Url::parse(&format!("http://{addr}/")).unwrap();

        // Without JS: StaticHtml sees no rendered text (empty-page JS hint).
        let static_engine = crate::engine::static_html::StaticHtml::new().unwrap();
        let static_page = static_engine.load(&url).unwrap();
        assert!(
            static_page.blocks.iter().all(|b| !matches!(
                b,
                Block::Heading { spans, .. }
                    if spans.iter().any(|s| matches!(s, Span::Text(t) if t.contains("Witaj z JavaScriptu")))
            )),
            "static HTML should not execute script"
        );

        // With JS: FirefoxEngine renders the script-injected heading and paragraph.
        let ff_engine = FirefoxEngine::new();
        let js_page = ff_engine.load(&url).unwrap();
        assert_eq!(js_page.title, "JS Test");
        assert!(js_page.blocks.iter().any(|b| matches!(
            b,
            Block::Heading { level: 1, spans }
                if spans.iter().any(|s| matches!(s, Span::Text(t) if t == "Witaj z JavaScriptu"))
        )));
        assert!(js_page.blocks.iter().any(|b| matches!(
            b,
            Block::Paragraph(spans)
                if spans.iter().any(|s| matches!(s, Span::Text(t) if t.contains("Dynamiczna treść działa.")))
        )));

        let profile_path = ff_engine
            .lifecycle
            .lock()
            .unwrap()
            .profile_dir
            .clone()
            .expect("profile dir should exist while running");
        assert!(profile_path.exists());

        ff_engine.shutdown();
        assert!(!profile_path.exists(), "profile dir should be deleted on shutdown");

        let _ = server.join();
    }
}
