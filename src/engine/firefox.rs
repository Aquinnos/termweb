use std::collections::HashMap;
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

use crate::engine::static_html::parse_html_with_js_snapshot;
use crate::engine::{Engine, EngineError, FormRequest, JsAction, JsInteractionOutcome, Page};
use crate::net::{MAX_BODY_BYTES, NetError, REQUEST_TIMEOUT};

const FIREFOX_BINARIES: &[&str] = &[
    "firefox",
    "firefox-esr",
    // macOS app bundle installed from a .dmg, which puts nothing in PATH.
    "/Applications/Firefox.app/Contents/MacOS/firefox",
];
const BIDI_LISTENING_MARKER: &str = "WebDriver BiDi listening on ";
const IO_POLL_INTERVAL: Duration = Duration::from_secs(1);
const EVENT_POLL_SLICE: Duration = Duration::from_millis(40);
const INTERACTION_SETTLE_WINDOW: Duration = Duration::from_millis(120);
const CLOSE_TAB_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PENDING_EVENTS: usize = 64;
const BIDI_SANDBOX: &str = "termweb";
// Allow overhead for the JSON-RPC envelope around a MAX_BODY_BYTES HTML payload.
const MAX_WS_MESSAGE_BYTES: usize = MAX_BODY_BYTES + 1024 * 1024;

const KEY_BACKSPACE: &str = "\u{E003}";
const KEY_ENTER: &str = "\u{E007}";

/// Shared JS helpers embedded in both snapshot and element-validation functions so
/// fingerprint computation and visibility checks are identical.
const JS_DOM_HELPERS: &str = r##"
const NATIVE_CONTROLS = new Set(["input", "textarea", "select", "button"]);
const CLICKABLE_ROLES = new Set([
  "button", "link", "tab", "menuitem", "switch", "checkbox", "radio", "option"
]);
const NON_CLICKABLE_TAGS = new Set([
  "html", "body", "head", "script", "style", "noscript", "template", "svg",
  "path", "input", "textarea", "select", "option", "optgroup", "button",
  "label", "form"
]);

function normText(raw) {
  return String(raw || "").replace(/\s+/g, " ").trim().slice(0, 120);
}

function isDisabledEl(el) {
  if (el.disabled) return true;
  if (el.getAttribute && el.getAttribute("aria-disabled") === "true") return true;
  if (typeof el.closest === "function" && el.closest("fieldset:disabled")) return true;
  return false;
}

function isHiddenEl(el) {
  if (!el || el.nodeType !== 1) return true;
  if (el.hidden) return true;
  const cs = window.getComputedStyle(el);
  if (!cs) return false;
  return cs.display === "none" || cs.visibility === "hidden";
}

function hasHttpHref(el) {
  const raw = el.getAttribute("href");
  if (!raw) return false;
  const trimmed = raw.trim();
  if (!trimmed || trimmed === "#") return false;
  try {
    const resolved = new URL(trimmed, document.baseURI);
    return resolved.protocol === "http:" || resolved.protocol === "https:";
  } catch (_) {
    return false;
  }
}

function isClickableWithoutHref(el) {
  const tag = el.tagName.toLowerCase();
  if (NON_CLICKABLE_TAGS.has(tag)) return false;
  if (tag === "a") return !hasHttpHref(el);
  if (tag === "summary") return true;
  const role = (el.getAttribute("role") || "").trim().toLowerCase();
  if (CLICKABLE_ROLES.has(role)) return true;
  const hasNativeChild = typeof el.querySelector === "function" &&
    el.querySelector("a[href], button, input, select, textarea") !== null;
  if (hasNativeChild) return false;
  if (el.hasAttribute("onclick") || typeof el.onclick === "function") return true;
  const tabIdx = el.getAttribute("tabindex");
  if (tabIdx !== null && tabIdx.trim() !== "") {
    const n = parseInt(tabIdx, 10);
    if (!Number.isNaN(n) && n >= 0) return true;
  }
  const cs = window.getComputedStyle(el);
  if (cs && cs.cursor === "pointer") {
    const pcs = el.parentElement ? window.getComputedStyle(el.parentElement) : null;
    if (!pcs || pcs.cursor !== "pointer") {
      const label = normText(el.innerText || el.textContent || el.getAttribute("aria-label") || el.getAttribute("title"));
      if (label.length > 0) return true;
    }
  }
  return false;
}

function computeFingerprint(el) {
  const tag = el.tagName.toLowerCase();
  const type = (tag === "input" || tag === "button") ? String(el.type || "").toLowerCase() : "";
  const name = el.getAttribute("name") || "";
  const role = (el.getAttribute("role") || "").trim().toLowerCase();
  const href = tag === "a" ? (el.getAttribute("href") || "") : "";
  let text = "";
  if (tag !== "input" && tag !== "textarea" && tag !== "select") {
    text = normText(el.innerText || el.textContent || el.getAttribute("aria-label") || el.getAttribute("title"));
  } else if (tag === "input" && (type === "submit" || type === "button" || type === "reset")) {
    text = normText(el.value || el.getAttribute("aria-label") || el.getAttribute("title"));
  }
  return { tag, type, name, role, href, text };
}

function fingerprintsMatch(a, b) {
  return a.tag === b.tag &&
    a.type === b.type &&
    a.name === b.name &&
    a.role === b.role &&
    a.href === b.href &&
    a.text === b.text;
}
"##;

fn build_snapshot_script() -> String {
    format!(
        r#"function(snapshotId) {{
{JS_DOM_HELPERS}
  if (!document.documentElement) return "";
  const cloneRoot = document.documentElement.cloneNode(true);
  const map = new Map();
  let nextId = 0;

  const stack = [[document.documentElement, cloneRoot]];
  while (stack.length > 0) {{
    const pair = stack.pop();
    const liveEl = pair[0];
    const cloneEl = pair[1];
    if (!liveEl || !cloneEl || liveEl.nodeType !== 1 || cloneEl.nodeType !== 1) continue;

    const tag = liveEl.tagName.toLowerCase();
    cloneEl.removeAttribute("data-termweb-id");
    cloneEl.removeAttribute("data-termweb-clickable");
    cloneEl.removeAttribute("data-termweb-pw-len");

    if (tag !== "html" && tag !== "head" && tag !== "title") {{
      const cs = window.getComputedStyle(liveEl);
      if (cs && cs.display === "none") {{
        cloneEl.setAttribute("hidden", "");
        continue;
      }}
    }}

    if (tag === "input") {{
      const type = String(liveEl.type || "text").toLowerCase();
      if (type === "password") {{
        // Never copy plaintext passwords into serialized HTML.
        cloneEl.removeAttribute("value");
        cloneEl.setAttribute("data-termweb-pw-len", String(liveEl.value.length));
      }} else if (type === "checkbox" || type === "radio") {{
        if (liveEl.checked) cloneEl.setAttribute("checked", "");
        else cloneEl.removeAttribute("checked");
      }} else if (type !== "file") {{
        cloneEl.setAttribute("value", liveEl.value);
      }}
      if (liveEl.disabled) cloneEl.setAttribute("disabled", "");
      else cloneEl.removeAttribute("disabled");
    }} else if (tag === "textarea") {{
      cloneEl.textContent = liveEl.value;
      if (liveEl.disabled) cloneEl.setAttribute("disabled", "");
      else cloneEl.removeAttribute("disabled");
    }} else if (tag === "select") {{
      if (liveEl.disabled) cloneEl.setAttribute("disabled", "");
      else cloneEl.removeAttribute("disabled");
    }} else if (tag === "option") {{
      if (liveEl.selected) cloneEl.setAttribute("selected", "");
      else cloneEl.removeAttribute("selected");
      if (liveEl.disabled) cloneEl.setAttribute("disabled", "");
      else cloneEl.removeAttribute("disabled");
    }} else if (tag === "button") {{
      if (liveEl.disabled) cloneEl.setAttribute("disabled", "");
      else cloneEl.removeAttribute("disabled");
    }}

    const hidden = isHiddenEl(liveEl);
    const disabled = isDisabledEl(liveEl);
    if (!hidden && !disabled) {{
      const isNativeControl = NATIVE_CONTROLS.has(tag) &&
        !(tag === "input" && String(liveEl.type || "text").toLowerCase() === "hidden");
      if (isNativeControl) {{
        const id = String(++nextId);
        cloneEl.setAttribute("data-termweb-id", id);
        map.set(id, {{ el: liveEl, fp: computeFingerprint(liveEl) }});
      }} else if (isClickableWithoutHref(liveEl)) {{
        const id = String(++nextId);
        cloneEl.setAttribute("data-termweb-id", id);
        cloneEl.setAttribute("data-termweb-clickable", "1");
        map.set(id, {{ el: liveEl, fp: computeFingerprint(liveEl) }});
      }}
    }}

    if (tag === "textarea") continue;
    const liveKids = liveEl.children;
    const cloneKids = cloneEl.children;
    const count = Math.min(liveKids.length, cloneKids.length);
    for (let i = count - 1; i >= 0; i--) {{
      stack.push([liveKids[i], cloneKids[i]]);
    }}
  }}

  globalThis.__twSnapshot = {{ id: snapshotId, map }};
  return cloneRoot.outerHTML;
}}"#
    )
}

fn build_locate_element_script() -> String {
    format!(
        r#"function(snapshotId, domId) {{
{JS_DOM_HELPERS}
  const snap = globalThis.__twSnapshot;
  if (!snap || snap.id !== snapshotId) {{
    return "stale:strona uległa zmianie";
  }}
  const entry = snap.map.get(domId);
  if (!entry || !entry.el) {{
    return "stale:nie znaleziono elementu";
  }}
  const el = entry.el;
  if (!el.isConnected) {{
    return "stale:element zniknął ze strony";
  }}
  if (isHiddenEl(el)) {{
    return "stale:element nie jest już widoczny";
  }}
  if (isDisabledEl(el)) {{
    return "stale:element jest nieaktywny";
  }}
  const currentFp = computeFingerprint(el);
  if (!fingerprintsMatch(entry.fp, currentFp)) {{
    return "stale:element zmienił swoją treść lub funkcję";
  }}
  if (typeof el.scrollIntoView === "function") {{
    el.scrollIntoView({{ block: "center", inline: "center", behavior: "instant" }});
  }}
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) {{
    return "stale:element nie ma widocznego obszaru";
  }}
  return el;
}}"#
    )
}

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
    /// Initial `about:blank` context kept open so closing all user tabs never terminates Firefox.
    _anchor_context_id: String,
    contexts: HashMap<u64, String>,
    next_id: u64,
    next_snapshot_id: u64,
    pending_events: Vec<Value>,
}

impl FirefoxSession {
    fn terminate(&mut self) {
        let _ = self.ws.close(None);
        let pid = self.child.id();
        kill_process_group(pid);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn push_event(&mut self, event: Value) {
        if self.pending_events.len() >= MAX_PENDING_EVENTS {
            self.pending_events.remove(0);
        }
        self.pending_events.push(event);
    }
}

enum LocatedElement {
    Ready { shared_id: String },
    Stale(String),
}

/// Browser engine backed by headless Firefox controlled over WebDriver BiDi.
///
/// Firefox is started lazily on the first [`Engine::load`] or [`Engine::load_in_tab`] call.
/// Each browser tab gets its own isolated BiDi browsing context, closed when the tab closes.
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
    /// Safe to call even while another thread is blocked inside a BiDi request.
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
            _anchor_context_id: String::new(),
            contexts: HashMap::new(),
            next_id: 0,
            next_snapshot_id: 0,
            pending_events: Vec::new(),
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
        self.load_in_tab(0, url)
    }

    fn load_in_tab(&self, tab_id: u64, url: &Url) -> Result<Page, EngineError> {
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

        let outcome = load_page_in_tab(session, tab_id, url, deadline, || self.is_shutting_down());
        match outcome {
            Ok(page) => Ok(page),
            Err(err) => {
                if should_reset_session(&err) {
                    self.clear_session(&mut guard);
                }
                Err(err)
            }
        }
    }

    fn interact(
        &self,
        tab_id: u64,
        snapshot_id: u64,
        action: &JsAction,
    ) -> Result<JsInteractionOutcome, EngineError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| EngineError::Browser("Wewnętrzny błąd blokady Firefoksa".to_string()))?;

        if self.is_shutting_down() {
            return Err(EngineError::Browser("Przeglądarka jest zamykana".to_string()));
        }

        let Some(session) = guard.as_mut() else {
            return Err(EngineError::Browser(
                "Brak aktywnej sesji Firefoksa — przeładuj stronę".to_string(),
            ));
        };

        let Some(ctx) = session.contexts.get(&tab_id).cloned() else {
            return Err(EngineError::Browser(
                "Brak aktywnego kontekstu karty — przeładuj stronę".to_string(),
            ));
        };

        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let outcome =
            interact_in_context(session, &ctx, snapshot_id, action, deadline, || {
                self.is_shutting_down()
            });
        match outcome {
            Ok(res) => Ok(res),
            Err(err) => {
                if should_reset_session(&err) {
                    self.clear_session(&mut guard);
                }
                Err(err)
            }
        }
    }

    fn close_tab(&self, tab_id: u64) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        let Some(session) = guard.as_mut() else {
            return;
        };
        let Some(ctx) = session.contexts.remove(&tab_id) else {
            return;
        };
        if self.is_shutting_down() {
            return;
        }
        let deadline = Instant::now() + CLOSE_TAB_TIMEOUT;
        let _ = send_bidi_command(
            session,
            "browsingContext.close",
            json!({ "context": ctx }),
            deadline,
            &|| self.is_shutting_down(),
        );
    }

    fn submit(&self, _request: &FormRequest) -> Result<Page, EngineError> {
        Err(EngineError::Form(
            "Wysyłanie formularzy przez HTTP nie jest używane w trybie Firefox (JS)".to_string(),
        ))
    }
}

fn should_reset_session(err: &EngineError) -> bool {
    matches!(err, EngineError::Browser(_))
}

fn ensure_tab_context(
    session: &mut FirefoxSession,
    tab_id: u64,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<String, EngineError> {
    if let Some(ctx) = session.contexts.get(&tab_id) {
        return Ok(ctx.clone());
    }

    let created = send_bidi_command(
        session,
        "browsingContext.create",
        json!({ "type": "tab" }),
        deadline,
        is_shutting_down,
    )?;
    let ctx = created
        .get("context")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            EngineError::Browser("Firefox nie zwrócił identyfikatora kontekstu karty".to_string())
        })?
        .to_string();
    session.contexts.insert(tab_id, ctx.clone());
    Ok(ctx)
}

fn load_page_in_tab(
    session: &mut FirefoxSession,
    tab_id: u64,
    url: &Url,
    deadline: Instant,
    is_shutting_down: impl Fn() -> bool,
) -> Result<Page, EngineError> {
    let ctx = ensure_tab_context(session, tab_id, deadline, &is_shutting_down)?;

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

    snapshot_live_page(session, &ctx, deadline, &is_shutting_down)
}

fn interact_in_context(
    session: &mut FirefoxSession,
    ctx: &str,
    snapshot_id: u64,
    action: &JsAction,
    deadline: Instant,
    is_shutting_down: impl Fn() -> bool,
) -> Result<JsInteractionOutcome, EngineError> {
    // Enforce http/https before touching the live page.
    read_and_validate_url(session, ctx, deadline, &is_shutting_down)?;

    let dom_id = match action {
        JsAction::Click { dom_id }
        | JsAction::TypeText { dom_id, .. }
        | JsAction::SelectOption { dom_id, .. } => dom_id.as_str(),
    };

    let shared_id = match locate_element_in_sandbox(
        session,
        ctx,
        snapshot_id,
        dom_id,
        deadline,
        &is_shutting_down,
    )? {
        LocatedElement::Ready { shared_id } => shared_id,
        LocatedElement::Stale(reason) => {
            let page = snapshot_live_page(session, ctx, deadline, &is_shutting_down)?;
            return Ok(JsInteractionOutcome::Stale { page, reason });
        }
    };

    session.pending_events.clear();

    match action {
        JsAction::Click { .. } => {
            perform_element_click(session, ctx, &shared_id, deadline, &is_shutting_down)?;
        }
        JsAction::TypeText {
            text,
            is_password,
            submit_enter,
            ..
        } => {
            perform_element_click(session, ctx, &shared_id, deadline, &is_shutting_down)?;
            let had_value =
                select_existing_value(session, ctx, &shared_id, deadline, &is_shutting_down)?;
            perform_type_text(
                session,
                ctx,
                had_value,
                text,
                *is_password,
                *submit_enter,
                deadline,
                &is_shutting_down,
            )?;
        }
        JsAction::SelectOption { index, .. } => {
            perform_select_option(session, ctx, &shared_id, *index, deadline, &is_shutting_down)?;
        }
    }

    wait_after_interaction(session, ctx, deadline, &is_shutting_down)?;
    let page = snapshot_live_page(session, ctx, deadline, &is_shutting_down)?;
    Ok(JsInteractionOutcome::Updated(page))
}

fn read_and_validate_url(
    session: &mut FirefoxSession,
    ctx: &str,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<Url, EngineError> {
    let final_url_str = evaluate_string(
        session,
        ctx,
        "window.location.href",
        deadline,
        is_shutting_down,
    )?;
    let final_url = Url::parse(&final_url_str).map_err(|e| {
        EngineError::Browser(format!("Nieprawidłowy końcowy adres URL po nawigacji: {e}"))
    })?;
    validate_http_url(&final_url)?;
    Ok(final_url)
}

fn snapshot_live_page(
    session: &mut FirefoxSession,
    ctx: &str,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<Page, EngineError> {
    // Always verify http/https BEFORE reading any DOM content.
    let final_url = read_and_validate_url(session, ctx, deadline, is_shutting_down)?;

    session.next_snapshot_id += 1;
    let snapshot_id = session.next_snapshot_id;

    let result = send_bidi_command(
        session,
        "script.callFunction",
        json!({
            "functionDeclaration": build_snapshot_script(),
            "target": { "context": ctx, "sandbox": BIDI_SANDBOX },
            "arguments": [
                { "type": "number", "value": snapshot_id }
            ],
            "awaitPromise": false
        }),
        deadline,
        is_shutting_down,
    )?;

    let html = extract_eval_string(&result)?;
    if html.len() > MAX_BODY_BYTES {
        return Err(EngineError::Net(NetError::ResponseTooLarge {
            limit_bytes: MAX_BODY_BYTES,
        }));
    }

    Ok(parse_html_with_js_snapshot(&html, &final_url, snapshot_id))
}

fn locate_element_in_sandbox(
    session: &mut FirefoxSession,
    ctx: &str,
    snapshot_id: u64,
    dom_id: &str,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<LocatedElement, EngineError> {
    let result = send_bidi_command(
        session,
        "script.callFunction",
        json!({
            "functionDeclaration": build_locate_element_script(),
            "target": { "context": ctx, "sandbox": BIDI_SANDBOX },
            "arguments": [
                { "type": "number", "value": snapshot_id },
                { "type": "string", "value": dom_id }
            ],
            "awaitPromise": false
        }),
        deadline,
        is_shutting_down,
    )?;

    match result.get("type").and_then(Value::as_str) {
        Some("success") => {
            let remote = result.get("result").ok_or_else(|| {
                EngineError::Browser("Brak pola result w odpowiedzi script.callFunction".to_string())
            })?;
            match remote.get("type").and_then(Value::as_str) {
                Some("string") => {
                    let msg = remote.get("value").and_then(Value::as_str).unwrap_or("");
                    let reason = msg
                        .strip_prefix("stale:")
                        .unwrap_or("element uległ zmianie")
                        .to_string();
                    Ok(LocatedElement::Stale(reason))
                }
                Some("node") => {
                    let shared_id = remote
                        .get("sharedId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            EngineError::Browser(
                                "Firefox nie zwrócił sharedId dla elementu DOM".to_string(),
                            )
                        })?;
                    Ok(LocatedElement::Ready {
                        shared_id: shared_id.to_string(),
                    })
                }
                _ => Err(EngineError::Browser(
                    "Nieoczekiwany wynik lokalizacji elementu DOM".to_string(),
                )),
            }
        }
        Some("exception") => {
            let text = result
                .get("exceptionDetails")
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("wyjątek JavaScript");
            Err(EngineError::Browser(format!(
                "Błąd lokalizacji elementu na stronie: {text}"
            )))
        }
        _ => Err(EngineError::Browser(
            "Nieoczekiwana odpowiedź script.callFunction".to_string(),
        )),
    }
}

fn perform_element_click(
    session: &mut FirefoxSession,
    ctx: &str,
    shared_id: &str,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<(), EngineError> {
    send_bidi_command(
        session,
        "input.performActions",
        json!({
            "context": ctx,
            "actions": [
                {
                    "type": "pointer",
                    "id": "mouse",
                    "parameters": { "pointerType": "mouse" },
                    "actions": [
                        {
                            "type": "pointerMove",
                            "x": 0,
                            "y": 0,
                            "origin": {
                                "type": "element",
                                "element": { "sharedId": shared_id }
                            }
                        },
                        { "type": "pointerDown", "button": 0 },
                        { "type": "pointerUp", "button": 0 }
                    ]
                }
            ]
        }),
        deadline,
        is_shutting_down,
    )?;
    Ok(())
}

/// Selects any existing text inside an input/textarea without ever reading its plaintext value.
fn select_existing_value(
    session: &mut FirefoxSession,
    ctx: &str,
    shared_id: &str,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<bool, EngineError> {
    let result = send_bidi_command(
        session,
        "script.callFunction",
        json!({
            "functionDeclaration": r#"function(el) {
                if (typeof el.focus === "function") el.focus();
                const hasVal = typeof el.value === "string" && el.value.length > 0;
                if (hasVal && typeof el.select === "function") {
                    el.select();
                }
                return hasVal;
            }"#,
            "target": { "context": ctx, "sandbox": BIDI_SANDBOX },
            "arguments": [
                { "sharedId": shared_id }
            ],
            "awaitPromise": false
        }),
        deadline,
        is_shutting_down,
    )?;

    let had_val = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(had_val)
}

#[allow(clippy::too_many_arguments)]
fn perform_type_text(
    session: &mut FirefoxSession,
    ctx: &str,
    clear_first: bool,
    text: &str,
    is_password: bool,
    submit_enter: bool,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<(), EngineError> {
    let mut key_actions: Vec<Value> = Vec::new();
    if clear_first {
        key_actions.push(json!({ "type": "keyDown", "value": KEY_BACKSPACE }));
        key_actions.push(json!({ "type": "keyUp", "value": KEY_BACKSPACE }));
    }

    let mut char_buf = [0u8; 4];
    for ch in text.chars() {
        let key_str = if ch == '\n' {
            KEY_ENTER
        } else {
            ch.encode_utf8(&mut char_buf)
        };
        key_actions.push(json!({ "type": "keyDown", "value": key_str }));
        key_actions.push(json!({ "type": "keyUp", "value": key_str }));
    }

    if submit_enter {
        key_actions.push(json!({ "type": "keyDown", "value": KEY_ENTER }));
        key_actions.push(json!({ "type": "keyUp", "value": KEY_ENTER }));
    }

    if key_actions.is_empty() {
        return Ok(());
    }

    let res = send_bidi_command(
        session,
        "input.performActions",
        json!({
            "context": ctx,
            "actions": [
                {
                    "type": "key",
                    "id": "keyboard",
                    "actions": key_actions
                }
            ]
        }),
        deadline,
        is_shutting_down,
    );

    match res {
        Ok(_) => Ok(()),
        Err(err) if is_password => {
            // Never allow any error detail to risk leaking password input.
            let _ = err;
            Err(EngineError::Browser(
                "Błąd wpisywania hasła w polu formularza".to_string(),
            ))
        }
        Err(err) => Err(err),
    }
}

fn perform_select_option(
    session: &mut FirefoxSession,
    ctx: &str,
    shared_id: &str,
    option_index: usize,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<(), EngineError> {
    let result = send_bidi_command(
        session,
        "script.callFunction",
        json!({
            "functionDeclaration": r#"function(el, idx) {
                if (typeof el.focus === "function") el.focus();
                if (idx < 0 || idx >= el.options.length) return "invalid";
                el.selectedIndex = idx;
                el.dispatchEvent(new Event("input", { bubbles: true }));
                el.dispatchEvent(new Event("change", { bubbles: true }));
                return "ok";
            }"#,
            "target": { "context": ctx, "sandbox": BIDI_SANDBOX },
            "arguments": [
                { "sharedId": shared_id },
                { "type": "number", "value": option_index }
            ],
            "awaitPromise": false
        }),
        deadline,
        is_shutting_down,
    )?;

    let status = extract_eval_string(&result)?;
    if status != "ok" {
        return Err(EngineError::Form(
            "Wybrana opcja nie istnieje już na liście".to_string(),
        ));
    }
    Ok(())
}

/// Waits for either a short DOM-settle window (for in-page JS updates) or for full
/// navigation completion if the interaction triggered a page load.
fn wait_after_interaction(
    session: &mut FirefoxSession,
    ctx: &str,
    deadline: Instant,
    is_shutting_down: &impl Fn() -> bool,
) -> Result<(), EngineError> {
    let mut nav_started = false;
    let mut nav_finished = false;
    let mut blocked_scheme: Option<String> = None;

    for ev in session.pending_events.drain(..) {
        update_nav_flags(
            &ev,
            ctx,
            &mut nav_started,
            &mut nav_finished,
            &mut blocked_scheme,
        );
    }
    if let Some(scheme) = blocked_scheme {
        return Err(EngineError::Net(NetError::UnsupportedScheme(scheme)));
    }

    let _ = session.ws.get_ref().set_read_timeout(Some(EVENT_POLL_SLICE));
    let settle_until = (Instant::now() + INTERACTION_SETTLE_WINDOW).min(deadline);

    let poll_res: Result<(), EngineError> = (|| {
        loop {
            if is_shutting_down() {
                return Err(EngineError::Browser(
                    "Przerwano ładowanie przy zamykaniu".to_string(),
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(EngineError::Browser(
                    "Przekroczono limit czasu oczekiwania na odpowiedź strony".to_string(),
                ));
            }
            if let Some(scheme) = blocked_scheme.take() {
                return Err(EngineError::Net(NetError::UnsupportedScheme(scheme)));
            }
            if nav_started && nav_finished {
                break;
            }
            if !nav_started && now >= settle_until {
                break;
            }

            match session.ws.read() {
                Ok(Message::Text(text)) => {
                    if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
                        update_nav_flags(
                            &parsed,
                            ctx,
                            &mut nav_started,
                            &mut nav_finished,
                            &mut blocked_scheme,
                        );
                    }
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
                Err(err) => {
                    return Err(EngineError::Browser(format!(
                        "Błąd komunikacji z Firefoksem po interakcji: {err}"
                    )));
                }
            }
        }
        Ok(())
    })();

    let _ = session.ws.get_ref().set_read_timeout(Some(IO_POLL_INTERVAL));
    poll_res?;

    // Ensure document.readyState is "complete" (handles late navigations cleanly).
    loop {
        if is_shutting_down() {
            return Err(EngineError::Browser(
                "Przerwano ładowanie przy zamykaniu".to_string(),
            ));
        }
        if Instant::now() >= deadline {
            return Err(EngineError::Browser(
                "Przekroczono limit czasu ładowania strony po interakcji".to_string(),
            ));
        }

        match evaluate_string(session, ctx, "document.readyState", deadline, is_shutting_down) {
            Ok(state) if state == "complete" => return Ok(()),
            Ok(_) => thread::sleep(EVENT_POLL_SLICE),
            Err(EngineError::Browser(_)) => {
                // Transient error during document swap — wait briefly and retry until deadline.
                thread::sleep(EVENT_POLL_SLICE);
            }
            Err(err) => return Err(err),
        }
    }
}

fn update_nav_flags(
    msg: &Value,
    ctx: &str,
    nav_started: &mut bool,
    nav_finished: &mut bool,
    blocked_scheme: &mut Option<String>,
) {
    if msg.get("type").and_then(Value::as_str) != Some("event") {
        return;
    }
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return;
    };
    let params = msg.get("params");
    let event_ctx = params.and_then(|p| p.get("context")).and_then(Value::as_str);
    if event_ctx != Some(ctx) {
        return;
    }
    match method {
        "browsingContext.navigationStarted" => {
            if let Some(raw_url) = params.and_then(|p| p.get("url")).and_then(Value::as_str)
                && let Ok(parsed) = Url::parse(raw_url)
                && !matches!(parsed.scheme(), "http" | "https")
            {
                *blocked_scheme = Some(parsed.scheme().to_string());
            }
            *nav_started = true;
            *nav_finished = false;
        }
        "browsingContext.load" | "browsingContext.navigationFailed" => {
            *nav_finished = true;
        }
        _ => {}
    }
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

    send_bidi_command(
        session,
        "session.subscribe",
        json!({
            "events": [
                "browsingContext.navigationStarted",
                "browsingContext.load",
                "browsingContext.navigationFailed"
            ]
        }),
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
        session._anchor_context_id = ctx.to_string();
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
    session._anchor_context_id = ctx.to_string();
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
                    if parsed.get("type").and_then(Value::as_str) == Some("event") {
                        session.push_event(parsed);
                    }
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
        assert!(err.to_string().contains("nie jest używane"));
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

    #[test]
    #[ignore = "requires local Firefox / firefox-esr binary"]
    fn live_firefox_js_interactions_tabs_stale_protection_and_security() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use crate::engine::{FieldKind, JsAction, JsInteractionOutcome};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let app_html = r#"<!doctype html>
<html>
<head><title>JS App</title></head>
<body>
  <div id="root"></div>
  <script>
    const root = document.getElementById("root");
    root.innerHTML = `
      <h1>Aplikacja JS</h1>
      <p id="status">gotowe</p>
      <label for="txt">Imię</label>
      <input id="txt" name="imie" type="text">
      <label for="pw">Sekret</label>
      <input id="pw" name="sekret" type="password">
      <label for="note">Uwagi</label>
      <textarea id="note" name="uwagi"></textarea>
      <label for="chk">Zgoda</label>
      <input id="chk" type="checkbox">
      <label for="r1">Opcja A</label>
      <input id="r1" type="radio" name="grp" value="a" checked>
      <label for="r2">Opcja B</label>
      <input id="r2" type="radio" name="grp" value="b">
      <label for="sel">Kolor</label>
      <select id="sel" name="kolor">
        <option value="red">Czerwony</option>
        <option value="green">Zielony</option>
        <option value="blue">Niebieski</option>
      </select>
      <button id="btn" type="button">Policz</button>
      <div id="divbtn" role="button" tabindex="0">Kliknij div</div>
      <a id="nohref">Link bez href</a>
      <form id="myform" method="GET" action="/submitted">
        <input id="fq" name="q" type="text">
        <button id="fsub" type="submit">Wyślij formularz</button>
      </form>
      <button id="mutate" type="button">Zmień przycisk</button>
      <button id="targetbtn" type="button">Bezpieczna akcja</button>
      <button id="badnav" type="button">Idź na data</button>
    `;

    const status = document.getElementById("status");
    let count = 0;
    document.getElementById("txt").addEventListener("input", (e) => {
      status.textContent = "txt:" + e.target.value + ":trusted=" + e.isTrusted;
    });
    document.getElementById("pw").addEventListener("input", (e) => {
      status.textContent = "pwlen:" + e.target.value.length + ":trusted=" + e.isTrusted;
    });
    document.getElementById("note").addEventListener("input", (e) => {
      status.textContent = "note:" + e.target.value;
    });
    document.getElementById("chk").addEventListener("change", (e) => {
      status.textContent = "chk:" + e.target.checked + ":trusted=" + e.isTrusted;
    });
    document.getElementById("r2").addEventListener("change", (e) => {
      status.textContent = "radio:" + e.target.value + ":trusted=" + e.isTrusted;
    });
    document.getElementById("sel").addEventListener("change", (e) => {
      status.textContent = "sel:" + e.target.value;
    });
    document.getElementById("btn").addEventListener("click", (e) => {
      count += 1;
      status.textContent = "btn:" + count + ":trusted=" + e.isTrusted;
    });
    document.getElementById("divbtn").addEventListener("click", (e) => {
      status.textContent = "div:clicked:trusted=" + e.isTrusted;
    });
    document.getElementById("nohref").addEventListener("click", (e) => {
      status.textContent = "nohref:clicked:trusted=" + e.isTrusted;
    });
    document.getElementById("mutate").addEventListener("click", () => {
      setTimeout(() => {
        document.getElementById("targetbtn").textContent = "Niebezpieczna akcja";
      }, 250);
    });
    document.getElementById("targetbtn").addEventListener("click", () => {
      status.textContent = "TARGET_CLICKED";
    });
    document.getElementById("badnav").addEventListener("click", () => {
      window.location.href = "data:text/html,<h1>Evil</h1>";
    });
  </script>
</body>
</html>"#;

        let tab_b_html = r#"<!doctype html>
<html>
<head><title>Karta B</title></head>
<body>
  <p id="info">Stan B: 0</p>
  <button id="incb" type="button">Zwiększ B</button>
  <script>
    let b = 0;
    document.getElementById("incb").addEventListener("click", () => {
      b += 1;
      document.getElementById("info").textContent = "Stan B: " + b;
    });
  </script>
</body>
</html>"#;

        let server = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let body = if path.starts_with("/tab-b") {
                            tab_b_html.to_string()
                        } else if path.starts_with("/submitted") {
                            format!(
                                "<!doctype html><html><head><title>Wysłano</title></head><body><h1>Wynik formularza</h1><p>PATH:{path}</p></body></html>"
                            )
                        } else {
                            app_html.to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let page_text = |page: &Page| -> String { format!("{:?}", page.blocks) };
        let find_field_dom = |page: &Page, label: &str| -> String {
            page.forms
                .iter()
                .flat_map(|f| f.fields.iter())
                .find(|f| f.label == label)
                .and_then(|f| f.dom_id.clone())
                .unwrap_or_else(|| panic!("missing field with label '{label}'"))
        };
        let find_clickable_dom = |page: &Page, label: &str| -> String {
            page.blocks
                .iter()
                .flat_map(|b| match b {
                    Block::Paragraph(spans) => spans.as_slice(),
                    _ => &[],
                })
                .find_map(|s| match s {
                    Span::Clickable { text, dom_id } if text == label => Some(dom_id.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing clickable '{label}'"))
        };

        let ff = FirefoxEngine::new();
        let url_a = Url::parse(&format!("http://{addr}/")).unwrap();
        let url_b = Url::parse(&format!("http://{addr}/tab-b")).unwrap();

        // 1. Load Tab 1 and Tab 2 in separate browsing contexts.
        let mut page = ff.load_in_tab(1, &url_a).unwrap();
        let page_b = ff.load_in_tab(2, &url_b).unwrap();
        assert_eq!(page.title, "JS App");
        assert_eq!(page_b.title, "Karta B");

        // 2. Type in text input with real events (isTrusted=true).
        let txt_id = find_field_dom(&page, "Imię");
        let snap = page.snapshot_id.unwrap();
        page = match ff
            .interact(
                1,
                snap,
                &JsAction::TypeText {
                    dom_id: txt_id,
                    text: "Jan".into(),
                    is_password: false,
                    submit_enter: false,
                },
            )
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("txt:Jan:trusted=true"));

        // 3. Type in password input: Firefox gets full password, Page has masked len only, NO plaintext!
        let secret = "TajneHaslo99!";
        let pw_id = find_field_dom(&page, "Sekret");
        let snap = page.snapshot_id.unwrap();
        page = match ff
            .interact(
                1,
                snap,
                &JsAction::TypeText {
                    dom_id: pw_id,
                    text: secret.into(),
                    is_password: true,
                    submit_enter: false,
                },
            )
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("pwlen:13:trusted=true"));
        assert!(!format!("{page:?}").contains(secret));
        let pw_field = page
            .forms
            .iter()
            .flat_map(|f| f.fields.iter())
            .find(|f| f.label == "Sekret")
            .unwrap();
        assert_eq!(pw_field.value, "");
        assert_eq!(pw_field.password_len, Some(13));

        // 4. Type in textarea.
        let note_id = find_field_dom(&page, "Uwagi");
        let snap = page.snapshot_id.unwrap();
        page = match ff
            .interact(
                1,
                snap,
                &JsAction::TypeText {
                    dom_id: note_id,
                    text: "Test textarea".into(),
                    is_password: false,
                    submit_enter: false,
                },
            )
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("note:Test textarea"));

        // 5. Checkbox toggle with real click.
        let chk_id = find_field_dom(&page, "Zgoda");
        let snap = page.snapshot_id.unwrap();
        page = match ff.interact(1, snap, &JsAction::Click { dom_id: chk_id }).unwrap() {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("chk:true:trusted=true"));
        let chk_field = page
            .forms
            .iter()
            .flat_map(|f| f.fields.iter())
            .find(|f| f.label == "Zgoda")
            .unwrap();
        assert_eq!(chk_field.kind, FieldKind::Checkbox { checked: true });

        // 6. Radio selection with real click.
        let r2_id = find_field_dom(&page, "Opcja B");
        let snap = page.snapshot_id.unwrap();
        page = match ff.interact(1, snap, &JsAction::Click { dom_id: r2_id }).unwrap() {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("radio:b:trusted=true"));

        // 7. Select option with real input/change events.
        let sel_id = find_field_dom(&page, "Kolor");
        let snap = page.snapshot_id.unwrap();
        page = match ff
            .interact(
                1,
                snap,
                &JsAction::SelectOption {
                    dom_id: sel_id,
                    index: 2,
                },
            )
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("sel:blue"));

        // 8. Click <button type="button">, <div role="button">, and <a> without href.
        let btn_id = find_field_dom(&page, "Policz");
        let snap = page.snapshot_id.unwrap();
        page = match ff.interact(1, snap, &JsAction::Click { dom_id: btn_id }).unwrap() {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("btn:1:trusted=true"));

        let div_id = find_clickable_dom(&page, "Kliknij div");
        let snap = page.snapshot_id.unwrap();
        page = match ff.interact(1, snap, &JsAction::Click { dom_id: div_id }).unwrap() {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("div:clicked:trusted=true"));

        let nohref_id = find_clickable_dom(&page, "Link bez href");
        let snap = page.snapshot_id.unwrap();
        page = match ff
            .interact(1, snap, &JsAction::Click { dom_id: nohref_id })
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page).contains("nohref:clicked:trusted=true"));

        // 9. Stale element protection: trigger async DOM mutation AFTER snapshot is taken
        // so snapshot_id is STILL current, and fingerprint check must catch the changed text!
        let mutate_id = find_field_dom(&page, "Zmień przycisk");
        let snap = page.snapshot_id.unwrap();
        let before_async_mutation = match ff
            .interact(1, snap, &JsAction::Click { dom_id: mutate_id })
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        let same_snap = before_async_mutation.snapshot_id.unwrap();
        let target_id = find_field_dom(&before_async_mutation, "Bezpieczna akcja");
        // Wait for the setTimeout to mutate the button text in the live DOM
        // (background tabs in Firefox clamp timers to 1000ms).
        thread::sleep(Duration::from_millis(1200));

        // Clicking with same_snap must detect the fingerprint mismatch, refuse to click,
        // NOT trigger TARGET_CLICKED, and return the refreshed page showing the new label!
        match ff
            .interact(1, same_snap, &JsAction::Click { dom_id: target_id })
            .unwrap()
        {
            JsInteractionOutcome::Stale { page: refreshed, .. } => {
                assert!(!page_text(&refreshed).contains("TARGET_CLICKED"));
                assert!(
                    refreshed
                        .forms
                        .iter()
                        .flat_map(|f| f.fields.iter())
                        .any(|f| f.label == "Niebezpieczna akcja")
                );
                page = refreshed;
            }
            JsInteractionOutcome::Updated(_) => panic!("stale element should NOT have been clicked"),
        }

        // 10. Tab 2 stayed completely isolated while Tab 1 was interacting; now interact in Tab 2.
        let incb_id = find_field_dom(&page_b, "Zwiększ B");
        let page_b2 = match ff
            .interact(2, page_b.snapshot_id.unwrap(), &JsAction::Click { dom_id: incb_id })
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page_b2).contains("Stan B: 1"));

        // 11. Submit form in Tab 1 -> triggers real navigation to /submitted?q=hello!
        let fq_id = find_field_dom(&page, "q");
        let snap = page.snapshot_id.unwrap();
        page = match ff
            .interact(
                1,
                snap,
                &JsAction::TypeText {
                    dom_id: fq_id,
                    text: "hello".into(),
                    is_password: false,
                    submit_enter: false,
                },
            )
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        let fsub_id = find_field_dom(&page, "Wyślij formularz");
        let snap = page.snapshot_id.unwrap();
        let submitted = match ff
            .interact(1, snap, &JsAction::Click { dom_id: fsub_id })
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert_eq!(submitted.title, "Wysłano");
        assert!(submitted.url.as_str().contains("/submitted?q=hello"));
        assert!(page_text(&submitted).contains("PATH:/submitted?q=hello"));

        // 12. Post-navigation scheme enforcement: navigating to data: URL must be rejected!
        let page_again = ff.load_in_tab(1, &url_a).unwrap();
        let badnav_id = find_field_dom(&page_again, "Idź na data");
        let err = ff
            .interact(
                1,
                page_again.snapshot_id.unwrap(),
                &JsAction::Click { dom_id: badnav_id },
            )
            .unwrap_err();
        assert!(
            matches!(err, EngineError::Net(NetError::UnsupportedScheme(ref s)) if s == "data"),
            "expected UnsupportedScheme(data), got: {err}"
        );

        // 13. Closing Tab 1 closes its context while Tab 2 continues to work!
        ff.close_tab(1);
        let incb_id2 = find_field_dom(&page_b2, "Zwiększ B");
        let page_b3 = match ff
            .interact(
                2,
                page_b2.snapshot_id.unwrap(),
                &JsAction::Click { dom_id: incb_id2 },
            )
            .unwrap()
        {
            JsInteractionOutcome::Updated(p) => p,
            JsInteractionOutcome::Stale { reason, .. } => panic!("unexpected stale: {reason}"),
        };
        assert!(page_text(&page_b3).contains("Stan B: 2"));

        ff.shutdown();
        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
    }
}
