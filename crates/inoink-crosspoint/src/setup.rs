//! One-time authorization on the trusted host, independent of the reader's HTTP API.

use crate::{enter_data, invalid, lock_data, save_setup_credentials, setup_binding};
use axum::body::{to_bytes, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use inoink::accounts::{self, RELAY_REDIRECT_URI};
use inoink::api::auth::authorize_url;
use inoink::api::{AppConfig, Clock, SystemClock, Transport, UreqTransport};
use inoink::credentials::Credentials;
use inoink::util::random_hex;
use inoink::{Error, Result};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::io::{self, BufRead, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::Notify;
use url::form_urlencoded;

const HOST: &str = "127.0.0.1:8788";
const ORIGIN: &str = "http://127.0.0.1:8788";
const PORT: u16 = 8788;
const LIFETIME: Duration = Duration::from_secs(15 * 60);
const SUCCESS_GRACE: Duration = Duration::from_secs(12);
const BODY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BODY: usize = 8 * 1024;

const SETUP_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>InoInk setup</title>
<link rel="stylesheet" href="/setup.css">
<script defer src="/setup.js"></script>
</head>
<body><main>
<h1>InoInk setup</h1>
<p>This page is served by the temporary companion on this computer, not by your reader.</p>
<p role="status" id="status">Opening a setup session…</p>
<p id="instructions">Register an app on the Inoreader developer page and set its redirect URI to
<code>https://justmytwospence.github.io/InoInk/callback.html</code> exactly. InoInk requests read-only access. The companion sends your App key only to Inoreader, never to your reader.</p>
<form id="app" hidden>
<label>App ID <input name="client_id" type="text" required autocomplete="off" maxlength="1024"></label>
<label>App key <input name="client_secret" type="password" required autocomplete="off" maxlength="1024"></label>
<button>Sign in with Inoreader</button>
</form>
<form id="fallback" hidden>
<p>If the browser does not return automatically, copy the URL from the project callback page or the local recovery page and paste it here in this tab.</p>
<label>Callback URL <input name="callback" type="url" required autocomplete="off" maxlength="7900"></label>
<button>Finish sign-in</button>
</form>
<p id="next" hidden>Next, use <code>inoink-crosspoint pair</code> to configure the reader and <code>inoink-crosspoint serve</code> to start the companion. See the InoInk CrossPoint setup instructions.</p>
</main></body>
</html>"#;

const CALLBACK_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>InoInk sign-in</title>
<script defer src="/setup.js"></script>
<link rel="stylesheet" href="/setup.css">
</head>
<body><main>
<h1>InoInk sign-in</h1>
<p role="status" id="status">Finishing sign-in…</p>
<section id="recovery" hidden>
<p>Switch back to the original, approved setup tab and paste the callback address there. If needed, reopen <code>http://127.0.0.1:8788/setup</code> in that tab. Do not share this address.</p>
<button type="button" id="show-callback">Show callback address</button>
<label id="recovery-field" hidden>Callback address <input id="recovery-address" type="text" readonly autocomplete="off" spellcheck="false"></label>
</section>
<p id="retry" hidden><a href="/setup">Return to InoInk setup</a></p>
<p id="next" hidden>Next, use <code>inoink-crosspoint pair</code> to configure the reader and <code>inoink-crosspoint serve</code> to start the companion. See the InoInk CrossPoint setup instructions.</p>
</main></body>
</html>"#;

const CSS: &str = r#"
:root { color-scheme: light dark; font: 1rem system-ui, sans-serif; }
main { max-width: 40rem; margin: 2rem auto; padding: 0 1rem; }
form { margin: 1.5rem 0; }
label { display: block; margin: .65rem 0; }
input { display: block; width: 100%; max-width: 30rem; }
input, button { font: inherit; padding: .3rem; box-sizing: border-box; }
code { overflow-wrap: anywhere; }
"#;

const JS: &str = r#"
'use strict';
(async () => {
  const returning = location.pathname === '/callback';
  const query = returning ? location.search.slice(1) : '';
  if (returning) history.replaceState(null, '', '/callback');
  const byId = id => document.getElementById(id);
  const status = byId('status');
  const storageKey = 'inoink.setup.capability';
  let capability;
  const message = 'Sign-in could not be completed. Check the setup instructions and try again.';
  function recover() {
    const prefix = 'https://justmytwospence.github.io/InoInk/callback.html?';
    if (query && prefix.length + query.length <= 7900) {
      // Keep the reply only in this page's memory and let the operator carry it to their
      // approved tab. No cross-tab message, storage, request, or credential-bearing link.
      byId('recovery').hidden = false;
      const field = byId('recovery-address');
      byId('show-callback').addEventListener('click', () => {
        field.value = prefix + query;
        byId('recovery-field').hidden = false;
        field.select();
      });
      window.addEventListener('pagehide', () => {
        field.value = '';
        byId('recovery-field').hidden = true;
      });
    } else {
      byId('retry').hidden = false;
    }
  }
  async function request(path, options = {}) {
    const headers = capability ? {Authorization: `Bearer ${capability}`} : {};
    const post = Object.hasOwn(options, 'body');
    if (post) headers['Content-Type'] = 'application/json';
    const response = await fetch(path, {method: post ? 'POST' : 'GET', headers,
      body: post ? JSON.stringify(options.body) : undefined, cache: 'no-store',
      credentials: 'omit', mode: 'cors', redirect: 'error'});
    return {status: response.status, data: await response.json()};
  }
  function success({name, warning}) {
    try { sessionStorage.removeItem(storageKey); } catch {}
    capability = null;
    status.textContent = `Signed in as ${name}. ${warning || 'You can close this page.'}`;
    byId('next').hidden = false;
    for (const id of ['app', 'fallback', 'instructions', 'retry']) {
      if (byId(id)) byId(id).hidden = true;
    }
  }
  async function finish(body) {
    const answer = await request('/setup/finish', {body});
    if (answer.status === 200) success(answer.data);
    else status.textContent = answer.data.error || message;
    return answer.status;
  }
  try {
    capability = sessionStorage.getItem(storageKey);
    if (returning) {
      if (!capability || !query) {
        status.textContent = query ? 'Use the original setup tab to finish sign-in.' : message;
        recover();
      } else {
        const result = await finish({query});
        if (result === 401) recover();
        else if (result !== 200) byId('retry').hidden = false;
      }
      return;
    }
    let result = capability && await request('/setup/status');
    if (!result || result.status === 401) {
      capability = null;
      sessionStorage.removeItem(storageKey);
      result = await request('/setup/session', {body: {}});
      if (result.status !== 201) {
        status.textContent = result.data.error || message;
        return;
      }
      capability = result.data.capability;
      sessionStorage.setItem(storageKey, capability);
      status.textContent = `Type exactly this in the setup terminal, then press Enter: ${result.data.approval_command}`;
    }
    for (;;) {
      result = await request('/setup/status');
      if (result.status !== 200) throw new Error();
      if (result.data.status === 'done') { success(result.data); return; }
      if (result.data.status === 'approved') break;
      status.textContent = result.data.status === 'exchanging' ? 'Finishing sign-in…' :
        `Type exactly this in the setup terminal, then press Enter: ${result.data.approval_command}`;
      await new Promise(resolve => setTimeout(resolve, 1000));
    }
    status.textContent = 'This tab is approved. Enter the App ID and App key to sign in, or paste a callback URL below.';
    const app = byId('app');
    const fallback = byId('fallback');
    app.hidden = fallback.hidden = false;
    app.addEventListener('submit', async event => {
      event.preventDefault();
      const key = app.elements.client_secret;
      const body = {client_id: app.elements.client_id.value, client_secret: key.value};
      key.value = '';
      const button = app.querySelector('button');
      button.disabled = true;
      try {
        const answer = await request('/setup/start', {body});
        if (answer.status === 200) location.assign(answer.data.consent_url);
        else status.textContent = answer.data.error || message;
      } catch { status.textContent = message; }
      finally { button.disabled = false; }
    });
    fallback.addEventListener('submit', async event => {
      event.preventDefault();
      const field = fallback.elements.callback;
      const callback = field.value;
      field.value = '';
      const button = fallback.querySelector('button');
      button.disabled = true;
      try { await finish({callback}); }
      catch { status.textContent = message; }
      finally { button.disabled = false; }
    });
  } catch {
    status.textContent = message;
    if (returning) recover();
  }
})();
"#;

struct Setup {
    data: PathBuf,
    prior_binding: Option<String>,
    transport: Arc<dyn Transport>,
    clock: Arc<dyn Clock>,
    elapsed: Box<dyn Fn() -> Duration + Send + Sync>,
    session: Mutex<Option<Session>>,
    closed: AtomicBool,
    success: Notify,
}

struct Session {
    capability: String,
    confirmation: String,
    phase: Phase,
}

enum Phase {
    Pending,
    Approved(Option<Attempt>),
    Exchanging,
    Done(Completion),
}

struct Completion {
    name: String,
    durable: bool,
}

impl Completion {
    const WARNING: &str =
        "Credentials were published, but storage did not confirm they will survive a restart.";

    fn json(&self) -> serde_json::Value {
        json!({"status": "done", "name": self.name, "warning": (!self.durable).then_some(Self::WARNING)})
    }
}

struct Attempt {
    state: String,
    config: AppConfig,
}

impl Setup {
    fn new(
        data: &Path,
        prior_binding: Option<String>,
        transport: Arc<dyn Transport>,
        clock: Arc<dyn Clock>,
        elapsed: impl Fn() -> Duration + Send + Sync + 'static,
    ) -> Self {
        Self {
            data: data.to_owned(),
            prior_binding,
            transport,
            clock,
            elapsed: Box::new(elapsed),
            session: Mutex::new(None),
            closed: AtomicBool::new(false),
            success: Notify::new(),
        }
    }

    fn expired(&self) -> bool {
        self.closed.load(Ordering::Acquire) || (self.elapsed)() >= LIFETIME
    }

    fn approval_prefix(&self) -> &'static str {
        if self.prior_binding.is_some() {
            "reauthorize "
        } else {
            "confirm "
        }
    }

    fn approval_command(&self, confirmation: &str) -> String {
        format!("{}{confirmation}", self.approval_prefix())
    }

    // Only the terminal thread calls this; there is no HTTP approval route.
    fn approve(&self, line: &str) -> bool {
        let mut guard = self.session.lock().unwrap();
        let Some(session) = guard.as_mut() else {
            return false;
        };
        let action = self.approval_prefix();
        if self.expired()
            || !matches!(session.phase, Phase::Pending)
            || !line.strip_prefix(action).is_some_and(|code| {
                bool::from(code.as_bytes().ct_eq(session.confirmation.as_bytes()))
            })
        {
            return false;
        }
        session.phase = Phase::Approved(None);
        session.confirmation.clear();
        true
    }

    fn close(&self) -> Option<Completion> {
        // Serialize with persistence before allowing run() to release the directory lock.
        let mut guard = self.session.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        match guard.take()?.phase {
            Phase::Done(completion) => Some(completion),
            _ => None,
        }
    }
}

fn failure(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn bad_request() -> Response {
    failure(StatusCode::BAD_REQUEST, "Invalid setup request.")
}

fn unavailable() -> Response {
    failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Sign-in could not be completed. Try again.",
    )
}

fn conflict() -> Response {
    failure(
        StatusCode::CONFLICT,
        "This step is not available. Check the setup tab and try again.",
    )
}

fn single_header(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn authorized_origin(headers: &HeaderMap, method: &Method) -> bool {
    if headers.contains_key(header::ORIGIN) {
        return single_header(headers, header::ORIGIN) == Some(ORIGIN);
    }
    // Browsers omit Origin on same-origin GET. For the capability-protected, read-only status
    // lookup, require the browser's same-origin Fetch Metadata instead. POST always needs Origin.
    method == Method::GET
        && single_header(headers, header::HeaderName::from_static("sec-fetch-site"))
            == Some("same-origin")
}

fn capability(headers: &HeaderMap) -> Option<&str> {
    single_header(headers, header::AUTHORIZATION)?.strip_prefix("Bearer ")
}

fn matches_session(session: &Session, headers: &HeaderMap) -> bool {
    capability(headers)
        .is_some_and(|cap| bool::from(cap.as_bytes().ct_eq(session.capability.as_bytes())))
}

fn unauthorized() -> Response {
    failure(StatusCode::UNAUTHORIZED, "Use the original setup tab.")
}

fn create_session(state: &Setup, headers: &HeaderMap, body: &Bytes) -> Response {
    if headers.contains_key(header::AUTHORIZATION)
        || !serde_json::from_slice::<serde_json::Value>(body)
            .is_ok_and(|value| value.as_object().is_some_and(|o| o.is_empty()))
    {
        return bad_request();
    }
    let mut guard = state.session.lock().unwrap();
    if guard.is_some() {
        return failure(
            StatusCode::CONFLICT,
            "A setup tab already exists. Use it, or restart the setup command if it was closed.",
        );
    }
    let (Ok(capability), Ok(confirmation)) = (random_hex(32), random_hex(5)) else {
        return unavailable();
    };
    let response = (
        StatusCode::CREATED,
        Json(
            json!({"capability": capability, "confirmation": confirmation,
            "approval_command": state.approval_command(&confirmation)}),
        ),
    )
        .into_response();
    *guard = Some(Session {
        capability,
        confirmation,
        phase: Phase::Pending,
    });
    response
}

fn status(state: &Setup, headers: &HeaderMap) -> Response {
    let guard = state.session.lock().unwrap();
    let Some(session) = guard.as_ref().filter(|s| matches_session(s, headers)) else {
        return unauthorized();
    };
    let status = match &session.phase {
        Phase::Pending => json!({"status": "pending", "confirmation": session.confirmation,
            "approval_command": state.approval_command(&session.confirmation)}),
        Phase::Approved(_) => json!({"status": "approved"}),
        Phase::Exchanging => json!({"status": "exchanging"}),
        Phase::Done(completion) => completion.json(),
    };
    Json(status).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppFields {
    client_id: String,
    client_secret: String,
}

fn nonempty_field(value: &str, max: usize) -> bool {
    value.len() <= max && !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn start(state: &Setup, headers: &HeaderMap, body: &Bytes) -> Response {
    let mut guard = state.session.lock().unwrap();
    let Some(session) = guard.as_mut().filter(|s| matches_session(s, headers)) else {
        return unauthorized();
    };
    let Phase::Approved(attempt) = &mut session.phase else {
        return conflict();
    };
    let Ok(fields) = serde_json::from_slice::<AppFields>(body) else {
        return bad_request();
    };
    if !nonempty_field(&fields.client_id, 1024) || !nonempty_field(&fields.client_secret, 1024) {
        return bad_request();
    }
    let Ok(nonce) = random_hex(16) else {
        return unavailable();
    };
    let state = accounts::relay_state(&nonce, "127.0.0.1", PORT);
    let config = AppConfig::new(&fields.client_id, &fields.client_secret, RELAY_REDIRECT_URI);
    let consent_url = authorize_url(&config, &state, "read");
    *attempt = Some(Attempt { state, config });
    Json(json!({"consent_url": consent_url})).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FinishInput {
    Query(String),
    Callback(String),
}

struct Callback {
    state: String,
    // None means a provider denial whose state still needs to be checked.
    code: Option<String>,
}

fn parse_finish(body: &Bytes) -> Option<Callback> {
    let input = serde_json::from_slice::<FinishInput>(body).ok()?;
    let query = match &input {
        FinishInput::Query(query) => query,
        FinishInput::Callback(address) => {
            // Compare the raw URL prefix, not a URL normalized by a parser. Never fetch it.
            address
                .strip_prefix(RELAY_REDIRECT_URI)?
                .strip_prefix('?')?
        }
    };
    if query
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '#' | '\\'))
    {
        return None;
    }
    let (mut state, mut code, mut denial) = (None, None, None);
    let mut seen = HashSet::new();
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if !seen.insert(key.clone()) {
            return None;
        }
        match key.as_ref() {
            "state" => state = Some(value.into_owned()),
            "code" => code = Some(value.into_owned()),
            "error" => denial = Some(value.into_owned()),
            _ => (), // E.g. error_description or other provider metadata, never echoed.
        }
    }
    let state = state.filter(|s| nonempty_field(s, 128))?;
    match (&code, &denial) {
        (Some(code), None) if nonempty_field(code, MAX_BODY) => (),
        (None, Some(denial)) if nonempty_field(denial, MAX_BODY) => (),
        _ => return None,
    }
    Some(Callback { state, code })
}

fn account_name(credentials: &Credentials, code: &str) -> String {
    let name = credentials.user_name.trim();
    if name.is_empty()
        || [
            credentials.client_secret.as_str(),
            credentials.access_token.as_str(),
            credentials.refresh_token.as_str(),
            code,
        ]
        .into_iter()
        .any(|part| !part.is_empty() && name.contains(part))
    {
        return "Inoreader user".into();
    }
    // Sent as JSON; the page inserts the name via textContent, never HTML.
    name.chars().filter(|c| !c.is_control()).take(160).collect()
}

async fn finish(state: &Arc<Setup>, headers: &HeaderMap, body: &Bytes) -> Response {
    let (config, code) = {
        let mut guard = state.session.lock().unwrap();
        let Some(session) = guard.as_mut().filter(|s| matches_session(s, headers)) else {
            return unauthorized();
        };
        let Phase::Approved(Some(ref mut attempt)) = session.phase else {
            return conflict();
        };
        let Some(callback) = parse_finish(body) else {
            return bad_request();
        };
        if state.expired() || !bool::from(callback.state.as_bytes().ct_eq(attempt.state.as_bytes()))
        {
            return bad_request();
        }
        let Some(code) = callback.code else {
            session.phase = Phase::Approved(None);
            return failure(
                StatusCode::BAD_REQUEST,
                "Inoreader did not grant access. Start sign-in again.",
            );
        };
        // Claim once under the same lock as state/session validation. No new attempt can start
        // while the claimed callback is exchanging; a failed exchange needs fresh OAuth state.
        let Phase::Approved(Some(attempt)) =
            std::mem::replace(&mut session.phase, Phase::Exchanging)
        else {
            unreachable!();
        };
        (attempt.config, code)
    };
    // A dropped browser connection must not strand a claimed attempt in Exchanging.
    let state = state.clone();
    tokio::spawn(async move { exchange(&state, config, code).await })
        .await
        .unwrap_or_else(|_| unavailable())
}

async fn exchange(state: &Setup, config: AppConfig, code: String) -> Response {
    let transport = state.transport.clone();
    let clock = state.clock.clone();
    // The non-cancellable network task does not own the data directory or write credentials.
    let exchanged = tokio::task::spawn_blocking(move || {
        let credentials = accounts::sign_in_inoreader_read_only(&config, transport, clock, &code)?;
        let name = account_name(&credentials, &code);
        Ok::<_, inoink::Error>((credentials, name))
    })
    .await;
    let mut guard = state.session.lock().unwrap();
    if state.expired() {
        return failure(
            StatusCode::GONE,
            "Setup has expired. Restart the setup command.",
        );
    }
    let session = guard
        .as_mut()
        .expect("the setup session is not replaceable");
    let Ok(Ok((credentials, name))) = exchanged else {
        return retry_sign_in(session);
    };
    let result = save_setup_credentials(&state.data, state.prior_binding.as_deref(), &credentials);
    finish_publication(state, session, name, result)
}

fn retry_sign_in(session: &mut Session) -> Response {
    session.phase = Phase::Approved(None);
    failure(
        StatusCode::BAD_REQUEST,
        "Sign-in failed. Use a read-only grant for the same account and start sign-in again.",
    )
}

fn finish_publication(
    state: &Setup,
    session: &mut Session,
    name: String,
    result: Result<()>,
) -> Response {
    let durable = match result {
        Ok(()) => true,
        // FileCredentials returns UnknownOutcome only after the credential rename committed.
        // Do not allow another exchange to replace these credentials as if nothing happened.
        Err(Error::UnknownOutcome(_)) => false,
        Err(Error::PermissionDenied(_) | Error::InvalidRequest(_)) => {
            return retry_sign_in(session)
        }
        Err(_) => {
            session.phase = Phase::Approved(None);
            return failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Credentials were not published. Check the companion data directory and start sign-in again for the same account.",
            );
        }
    };
    let completion = Completion { name, durable };
    let response = Json(completion.json()).into_response();
    session.phase = Phase::Done(completion);
    state.success.notify_one();
    response
}

fn static_asset(kind: &'static str, content: &'static str) -> Response {
    ([(header::CONTENT_TYPE, kind)], content).into_response()
}

async fn route(state: &Arc<Setup>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if single_header(&parts.headers, header::HOST) != Some(HOST) {
        return failure(StatusCode::FORBIDDEN, "Use the local setup address.");
    }
    if state.expired() {
        return failure(
            StatusCode::GONE,
            "Setup has expired. Restart the setup command.",
        );
    }
    let path = parts.uri.path();
    let method = parts.method;
    let privileged = matches!(
        path,
        "/setup/session" | "/setup/status" | "/setup/start" | "/setup/finish"
    );
    if privileged && (!authorized_origin(&parts.headers, &method) || parts.uri.query().is_some()) {
        return failure(StatusCode::FORBIDDEN, "Use the original local setup tab.");
    }
    if method == Method::POST
        && single_header(&parts.headers, header::CONTENT_TYPE) != Some("application/json")
    {
        return failure(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Invalid setup request.");
    }
    let body = match tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, MAX_BODY)).await {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return failure(StatusCode::PAYLOAD_TOO_LARGE, "Invalid setup request body."),
        Err(_) => return failure(StatusCode::REQUEST_TIMEOUT, "Setup request timed out."),
    };
    if state.expired() {
        return failure(
            StatusCode::GONE,
            "Setup has expired. Restart the setup command.",
        );
    }
    if method != Method::POST && !body.is_empty() {
        return bad_request();
    }
    match (method, path) {
        (Method::GET, "/setup") => static_asset("text/html; charset=utf-8", SETUP_HTML),
        (Method::GET, "/callback") => static_asset("text/html; charset=utf-8", CALLBACK_HTML),
        (Method::GET, "/setup.js") => static_asset("text/javascript; charset=utf-8", JS),
        (Method::GET, "/setup.css") => static_asset("text/css; charset=utf-8", CSS),
        (Method::POST, "/setup/session") => create_session(state, &parts.headers, &body),
        (Method::GET, "/setup/status") => status(state, &parts.headers),
        (Method::POST, "/setup/start") => start(state, &parts.headers, &body),
        (Method::POST, "/setup/finish") => finish(state, &parts.headers, &body).await,
        _ => failure(StatusCode::NOT_FOUND, "Setup page not found."),
    }
}

async fn secured_route(State(state): State<Arc<Setup>>, request: Request) -> Response {
    let mut response = route(&state, request).await;
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'"),
    ] {
        response.headers_mut().insert(name, header::HeaderValue::from_static(value));
    }
    response
}

fn router(state: Arc<Setup>) -> Router {
    Router::new().fallback(secured_route).with_state(state)
}

fn read_approval(state: &Setup, stopped: &Notify) {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    loop {
        let mut line = Vec::new();
        if (&mut input)
            .take(128)
            .read_until(b'\n', &mut line)
            .unwrap_or(0)
            == 0
        {
            stopped.notify_one();
            return;
        }
        let line = std::str::from_utf8(&line)
            .unwrap_or("")
            .trim_end_matches(['\r', '\n']);
        if line == "cancel" {
            stopped.notify_one();
            return;
        }
        if state.approve(line) {
            eprintln!("Setup tab approved. Continue in that tab.");
            return;
        }
        eprintln!("Not approved. Enter the command and code shown in the local setup instructions, or type cancel.");
    }
}

pub(crate) fn run(data: &Path) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(invalid(
            "Run setup from an interactive terminal to approve your local browser tab.",
        ));
    }
    let data = enter_data(data)?;
    let _lock = lock_data(data)?;
    let prior_binding = setup_binding(data)?;
    let listener = std::net::TcpListener::bind(HOST)
        .map_err(|_| invalid("Could not start setup on 127.0.0.1:8788. Do not enter credentials at that address until this command starts successfully."))?;
    listener.set_nonblocking(true)?;
    let started = Instant::now();
    let state = Arc::new(Setup::new(
        data,
        prior_binding,
        Arc::new(UreqTransport::new()),
        Arc::new(SystemClock),
        move || started.elapsed(),
    ));
    let stopped = Arc::new(Notify::new());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    eprintln!("Setup is listening on {ORIGIN}/setup. Open it directly or from CrossPoint on this computer.");
    if state.prior_binding.is_some() {
        eprintln!("This directory is already bound. To explicitly reauthorize the same account, enter: reauthorize CODE");
    } else {
        eprintln!("To approve only the tab at {ORIGIN}/setup, enter: confirm CODE");
    }
    eprintln!("Replace CODE with the confirmation code from that local tab, not a code shown by the reader. Setup expires after 15 minutes. Type cancel to stop here, or press Ctrl-C at any time.");
    {
        let (state, stopped) = (state.clone(), stopped.clone());
        std::thread::Builder::new()
            .name("setup-approval".into())
            .spawn(move || read_approval(&state, &stopped))?;
    }
    let result = runtime.block_on(async {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let lifetime = tokio::time::sleep(LIFETIME.saturating_sub(started.elapsed()));
        let completed = async {
            state.success.notified().await;
            tokio::time::sleep(SUCCESS_GRACE).await;
        };
        let served = tokio::select! {
            result = axum::serve(listener, router(state.clone())) => result,
            () = lifetime => Ok(()),
            () = completed => Ok(()),
            () = stopped.notified() => Ok(()),
        };
        let done = state.close();
        if let Some(completion) = done {
            if !completion.durable {
                return Err(invalid(Completion::WARNING));
            }
            Ok(())
        } else {
            served?;
            Err(invalid("Setup ended without completing sign-in."))
        }
    });
    // Don't keep the listener alive waiting for a stalled client or a blocking provider request.
    runtime.shutdown_background();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use inoink::api::{Body as ApiBody, HttpRequest, HttpResponse, Method as ApiMethod};
    use inoink::credentials::FileCredentials;
    use serde_json::Value;
    use std::fs;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::mpsc;
    use tempfile::TempDir;
    use tokio::sync::oneshot;
    use tower::ServiceExt;
    use url::Url;

    const SECRET: &str = "sensitive-app-key";
    const ACCESS: &str = "sensitive-access-token";
    const REFRESH: &str = "sensitive-refresh-token";
    const ROTATED_ACCESS: &str = "sensitive-rotated-access-token";
    const ROTATED_REFRESH: &str = "sensitive-rotated-refresh-token";
    const CODE: &str = "sensitive-callback-code";
    const NAME: &str = "<img src=x onerror=alert(1)>";

    struct FakeClock;
    impl Clock for FakeClock {
        fn now(&self) -> i64 {
            500
        }
    }

    type Gate = (oneshot::Sender<()>, mpsc::Receiver<()>);

    struct FakeTransport {
        grant: Mutex<(Option<&'static str>, &'static str)>,
        token_failure: AtomicBool,
        exchanges: AtomicUsize,
        // Outer Some triggers a 401/refresh, inner None omits scope from the refresh response.
        refresh_scope: Mutex<Option<Option<&'static str>>>,
        refreshes: AtomicUsize,
        user_infos: AtomicUsize,
        gate: Mutex<Option<Gate>>,
    }

    impl Transport for FakeTransport {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse> {
            let (scope, account) = *self.grant.lock().unwrap();
            let refresh_scope = *self.refresh_scope.lock().unwrap();
            let (status, body) = match &request.body {
                Some(ApiBody::Form(form))
                    if form.contains(&("grant_type".into(), "refresh_token".into())) =>
                {
                    assert_eq!(request.method, ApiMethod::Post);
                    assert_eq!(request.url, AppConfig::new("", "", "").token_url);
                    assert!(form.contains(&("refresh_token".into(), REFRESH.into())));
                    let scope = refresh_scope.expect("unexpected refresh");
                    self.refreshes.fetch_add(1, Ordering::Relaxed);
                    let mut body = json!({"access_token": ROTATED_ACCESS, "refresh_token": ROTATED_REFRESH, "expires_in": 600});
                    if let Some(scope) = scope {
                        body["scope"] = json!(scope);
                    }
                    (200, body)
                }
                Some(ApiBody::Form(form)) => {
                    assert_eq!(request.method, ApiMethod::Post);
                    assert_eq!(request.url, AppConfig::new("", "", "").token_url);
                    assert!(form.contains(&("code".into(), CODE.into())));
                    assert!(form.contains(&("client_secret".into(), SECRET.into())));
                    assert!(form.contains(&("redirect_uri".into(), RELAY_REDIRECT_URI.into())));
                    self.exchanges.fetch_add(1, Ordering::Relaxed);
                    let gate = self.gate.lock().unwrap().take();
                    if let Some((entered, release)) = gate {
                        let _ = entered.send(());
                        release.recv().unwrap();
                    }
                    if self.token_failure.load(Ordering::Relaxed) {
                        (
                            400,
                            json!({"provider_error": format!("{SECRET}/{CODE}/{ACCESS}")}),
                        )
                    } else {
                        let mut body = json!({"access_token": ACCESS, "refresh_token": REFRESH});
                        if let Some(scope) = scope {
                            body["scope"] = json!(scope);
                        }
                        (200, body)
                    }
                }
                None => {
                    assert_eq!(request.method, ApiMethod::Get);
                    assert!(request.url.ends_with("/user-info"));
                    self.user_infos.fetch_add(1, Ordering::Relaxed);
                    let initial = request
                        .headers
                        .contains(&("Authorization".into(), format!("Bearer {ACCESS}")));
                    if initial && refresh_scope.is_some() {
                        (401, json!({}))
                    } else {
                        assert!(
                            initial
                                || request.headers.contains(&(
                                    "Authorization".into(),
                                    format!("Bearer {ROTATED_ACCESS}"),
                                ))
                        );
                        (200, json!({"userId": account, "userName": NAME}))
                    }
                }
                _ => panic!("unexpected request body kind"),
            };
            Ok(HttpResponse {
                status,
                body: serde_json::to_vec(&body).unwrap(),
                ..HttpResponse::default()
            })
        }
    }

    // Manual browser smoke test (never run in the normal suite):
    // cargo test --locked -p inoink-crosspoint manual_browser_setup -- --ignored --nocapture
    // Open http://127.0.0.1:8788/setup in one Chrome tab, enter `confirm CODE`
    // here, then use App ID `test-client` and App key `sensitive-app-key`.
    // Read `state` from the consent URL in that same tab; the fake client may
    // show invalid_client. Do not sign in. No browser storage need be read.
    // Navigate that tab to http://127.0.0.1:8788/callback?code=sensitive-callback-code&state=STATE
    // with STATE copied unchanged from the consent URL. Token exchange and
    // account requests are faked; do not sign in or use real credentials.
    #[tokio::test]
    #[ignore = "manual browser smoke fixture; binds localhost and reads stdin"]
    async fn manual_browser_setup() {
        use std::os::unix::fs::PermissionsExt;

        let h = Harness::new(false);
        let listener = tokio::net::TcpListener::bind(HOST).await.unwrap();
        let stopped = Arc::new(Notify::new());
        let (state, approval_stopped) = (h.state.clone(), stopped.clone());
        std::thread::spawn(move || read_approval(&state, &approval_stopped));
        eprintln!("Manual test fixture: open {ORIGIN}/setup and enter confirm CODE here; timeout 180 seconds.");
        let completed = tokio::select! {
            result = axum::serve(listener, router(h.state.clone())) => {
                result.unwrap();
                false
            },
            () = tokio::time::sleep(Duration::from_secs(180)) => false,
            () = stopped.notified() => false,
            () = h.state.success.notified() => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                true
            },
        };
        let completion = h.state.close();
        assert!(completed, "fixture stopped or timed out before success");
        assert!(completion.unwrap().durable);
        let credentials = FileCredentials::new(h.data.path())
            .load_credentials()
            .unwrap()
            .unwrap();
        assert_eq!(credentials.client_id, "test-client");
        assert_eq!(credentials.user_id, "account");
        assert_eq!(credentials.scope, "read");
        assert_eq!(credentials.access_token, ACCESS);
        assert_eq!(credentials.refresh_token, REFRESH);
        assert_eq!(
            fs::metadata(h.data.path().join("credentials.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 1);
        assert_eq!(h.transport.user_infos.load(Ordering::Relaxed), 1);
        eprintln!("Manual browser smoke passed: fake account, read scope, and private credentials verified.");
    }

    struct Harness {
        data: TempDir,
        state: Arc<Setup>,
        transport: Arc<FakeTransport>,
        elapsed: Arc<AtomicU64>,
        _lock: fs::File,
    }

    impl Harness {
        fn new(existing: bool) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let data = tempfile::tempdir().unwrap();
            fs::set_permissions(data.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let _lock = lock_data(data.path()).unwrap();
            if existing {
                let mut credentials = Credentials::new(
                    &AppConfig::new("old-client", "old-key", RELAY_REDIRECT_URI),
                    &inoink::api::Tokens {
                        access_token: "old-access".into(),
                        refresh_token: "old-refresh".into(),
                        expires_at: 42,
                        scope: "read".into(),
                    },
                );
                credentials.user_id = "account".into();
                save_setup_credentials(data.path(), None, &credentials).unwrap();
            }
            let elapsed = Arc::new(AtomicU64::new(0));
            let fake_elapsed = elapsed.clone();
            let transport = Arc::new(FakeTransport {
                grant: Mutex::new((Some("read"), "account")),
                token_failure: AtomicBool::new(false),
                exchanges: AtomicUsize::new(0),
                refresh_scope: Mutex::new(None),
                refreshes: AtomicUsize::new(0),
                user_infos: AtomicUsize::new(0),
                gate: Mutex::new(None),
            });
            let state = Arc::new(Setup::new(
                data.path(),
                setup_binding(data.path()).unwrap(),
                transport.clone(),
                Arc::new(FakeClock),
                move || Duration::from_secs(fake_elapsed.load(Ordering::Relaxed)),
            ));
            Self {
                data,
                state,
                transport,
                elapsed,
                _lock,
            }
        }

        async fn send(&self, request: Request) -> Response {
            router(self.state.clone()).oneshot(request).await.unwrap()
        }

        async fn json(
            &self,
            method: Method,
            path: &str,
            capability: Option<&str>,
            message: Value,
            expected: StatusCode,
        ) -> Value {
            checked_json(
                self.send(request(method, path, capability, message.to_string()))
                    .await,
                expected,
            )
            .await
        }

        async fn pending(&self) -> (String, String) {
            let answer = self
                .json(
                    Method::POST,
                    "/setup/session",
                    None,
                    json!({}),
                    StatusCode::CREATED,
                )
                .await;
            let capability = answer["capability"].as_str().unwrap().to_owned();
            let confirmation = answer["confirmation"].as_str().unwrap().to_owned();
            assert_eq!(capability.len(), 64);
            assert_eq!(confirmation.len(), 10);
            assert!(capability
                .bytes()
                .chain(confirmation.bytes())
                .all(|b| b.is_ascii_hexdigit()));
            (capability, confirmation)
        }

        async fn approved(&self) -> String {
            let (capability, confirmation) = self.pending().await;
            let action = if self.state.prior_binding.is_some() {
                "reauthorize"
            } else {
                "confirm"
            };
            assert!(self.state.approve(&format!("{action} {confirmation}")));
            capability
        }

        async fn start(&self, capability: &str) -> String {
            let answer = self
                .json(
                    Method::POST,
                    "/setup/start",
                    Some(capability),
                    app_fields(),
                    StatusCode::OK,
                )
                .await;
            let consent = Url::parse(answer["consent_url"].as_str().unwrap()).unwrap();
            assert_eq!(consent.host_str(), Some("www.inoreader.com"));
            let args: std::collections::HashMap<_, _> =
                consent.query_pairs().into_owned().collect();
            assert_eq!(args["scope"], "read");
            assert_eq!(args["redirect_uri"], RELAY_REDIRECT_URI);
            assert_eq!(args["client_id"], "test-app-id");
            assert!(!args.contains_key("client_secret"));
            assert!(args["state"].ends_with("_127.0.0.1_8788"));
            args["state"].clone()
        }

        async fn finish(&self, capability: &str, body: Value, status: StatusCode) -> Value {
            self.json(
                Method::POST,
                "/setup/finish",
                Some(capability),
                body,
                status,
            )
            .await
        }
    }

    #[tokio::test]
    async fn browser_advertises_exact_terminal_approval_command() {
        for existing in [false, true] {
            let h = Harness::new(existing);
            let session = h
                .json(
                    Method::POST,
                    "/setup/session",
                    None,
                    json!({}),
                    StatusCode::CREATED,
                )
                .await;
            let capability = session["capability"].as_str().unwrap();
            let code = session["confirmation"].as_str().unwrap();
            let action = if existing { "reauthorize" } else { "confirm" };
            let command = format!("{action} {code}");
            assert_eq!(session["approval_command"], command);
            let mut status_request = request(
                Method::GET,
                "/setup/status",
                Some(capability),
                String::new(),
            );
            status_request.headers_mut().insert(
                "sec-fetch-site",
                header::HeaderValue::from_static("same-origin"),
            );
            let pending = checked_json(h.send(status_request).await, StatusCode::OK).await;
            assert_eq!(pending["approval_command"], command);
            assert!(!h.state.approve(code));
            let wrong = if existing { "confirm" } else { "reauthorize" };
            assert!(!h.state.approve(&format!("{wrong} {code}")));
            assert!(h.state.approve(&command));
        }
    }

    fn request(method: Method, path: &str, capability: Option<&str>, body: String) -> Request {
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(header::HOST, HOST);
        if method == Method::POST {
            builder = builder
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, ORIGIN);
        }
        if let Some(capability) = capability {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {capability}"));
        }
        builder
            .body(if method == Method::GET {
                Body::empty()
            } else {
                Body::from(body)
            })
            .unwrap()
    }

    async fn checked_json(response: Response, expected: StatusCode) -> Value {
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let actual = response.status();
        let bytes = to_bytes(response.into_body(), MAX_BODY).await.unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        for secret in [
            SECRET,
            CODE,
            ACCESS,
            REFRESH,
            ROTATED_ACCESS,
            ROTATED_REFRESH,
        ] {
            assert!(!text.contains(secret));
        }
        assert_eq!(actual, expected, "{text}");
        serde_json::from_slice(&bytes).unwrap()
    }

    fn app_fields() -> Value {
        json!({"client_id": "test-app-id", "client_secret": SECRET})
    }

    fn callback_query(state: &str) -> String {
        format!("state={state}&code={CODE}")
    }

    #[tokio::test]
    async fn setup_trust_boundaries_and_terminal_approval() {
        let h = Harness::new(false);
        assert!(!h.data.path().join("credentials.json").exists());
        let req = || request(Method::POST, "/setup/session", None, "{}".into());
        for (name, value) in [
            (header::HOST, "localhost:8788"),
            (header::ORIGIN, "http://reader.example"),
            (header::ORIGIN, "null"),
        ] {
            let mut forged = req();
            forged
                .headers_mut()
                .insert(name, header::HeaderValue::from_static(value));
            checked_json(h.send(forged).await, StatusCode::FORBIDDEN).await;
        }
        for name in [header::HOST, header::ORIGIN] {
            let mut duplicate = req();
            let value = duplicate.headers()[&name].clone();
            duplicate.headers_mut().append(name, value);
            checked_json(h.send(duplicate).await, StatusCode::FORBIDDEN).await;
        }
        let mut absent_origin = req();
        absent_origin.headers_mut().remove(header::ORIGIN);
        checked_json(h.send(absent_origin).await, StatusCode::FORBIDDEN).await;
        let oversized = request(
            Method::POST,
            "/setup/session",
            None,
            " ".repeat(MAX_BODY + 1),
        );
        checked_json(h.send(oversized).await, StatusCode::PAYLOAD_TOO_LARGE).await;
        h.json(
            Method::POST,
            "/setup/session",
            Some("reader-token"),
            json!({}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        let (capability, confirmation) = h.pending().await;
        h.json(
            Method::POST,
            "/setup/session",
            None,
            json!({}),
            StatusCode::CONFLICT,
        )
        .await;
        h.json(
            Method::POST,
            "/setup/start",
            None,
            app_fields(),
            StatusCode::UNAUTHORIZED,
        )
        .await;
        h.json(
            Method::POST,
            "/setup/start",
            Some("reader-token"),
            app_fields(),
            StatusCode::UNAUTHORIZED,
        )
        .await;
        let mut duplicate = request(
            Method::POST,
            "/setup/start",
            Some(&capability),
            app_fields().to_string(),
        );
        duplicate.headers_mut().append(
            header::AUTHORIZATION,
            "Bearer reader-token".parse().unwrap(),
        );
        checked_json(h.send(duplicate).await, StatusCode::UNAUTHORIZED).await;
        h.json(
            Method::POST,
            "/setup/start",
            Some(&capability),
            app_fields(),
            StatusCode::CONFLICT,
        )
        .await;
        h.json(
            Method::POST,
            "/setup/approve",
            Some(&capability),
            json!({"confirmation": confirmation}),
            StatusCode::NOT_FOUND,
        )
        .await;
        assert!(!h.state.approve("confirm wrong-code"));
        assert!(!h.state.approve(&format!("reauthorize {confirmation}")));
        let status = || {
            request(
                Method::GET,
                "/setup/status",
                Some(&capability),
                String::new(),
            )
        };
        checked_json(h.send(status()).await, StatusCode::FORBIDDEN).await;
        let mut browser = status();
        browser
            .headers_mut()
            .insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert_eq!(
            checked_json(h.send(browser).await, StatusCode::OK).await["status"],
            "pending"
        );
        assert!(h.state.approve(&format!("confirm {confirmation}")));
        assert!(!h.state.approve(&format!("confirm {confirmation}")));
        h.json(
            Method::POST,
            "/setup/start",
            Some(&capability),
            json!({"client_id":"", "client_secret":SECRET}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        h.json(
            Method::POST,
            "/setup/start",
            Some(&capability),
            json!({"client_id":"id", "client_secret":"x".repeat(1025)}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        h.start(&capability).await;
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn static_callback_no_exchange_then_one_validated_callback() {
        let h = Harness::new(false);
        let capability = h.approved().await;
        let state = h.start(&capability).await;
        let response = h
            .send(request(
                Method::GET,
                &format!("/callback?{}", callback_query(&state)),
                None,
                String::new(),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY");
        assert!(!response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        assert!(response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'"));
        let body = to_bytes(response.into_body(), MAX_BODY).await.unwrap();
        assert_eq!(body.as_ref(), CALLBACK_HTML.as_bytes());
        assert!(
            JS.find("history.replaceState").unwrap() < JS.find("await finish({query})").unwrap()
        );
        assert!(JS.contains("status.textContent = `Signed in as ${name}"));
        assert!(!JS.contains("innerHTML"));
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 0);
        for query in [
            format!("state=wrong&error={CODE}"),
            format!("state={state}&state={state}&code={CODE}"),
            format!("state={state}&code={CODE}&%63ode={CODE}"),
            format!("state={state}&code={CODE}&error=denied"),
            format!("state={state}&error=denied&error=denied"),
            format!("state={state}&code=%20"),
            format!("state={state}&error="),
            format!("code={CODE}"),
        ] {
            assert_eq!(
                h.finish(
                    &capability,
                    json!({"query": query}),
                    StatusCode::BAD_REQUEST
                )
                .await["error"],
                "Invalid setup request."
            );
        }
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 0);
        let answer = h
            .finish(
                &capability,
                json!({"query": callback_query(&state)}),
                StatusCode::OK,
            )
            .await;
        assert_eq!(answer["name"], NAME);
        let credentials = FileCredentials::new(h.data.path())
            .load_credentials()
            .unwrap()
            .unwrap();
        assert_eq!(credentials.scope, "read");
        assert_eq!(credentials.user_id, "account");
        assert_eq!(credentials.expires_at, 4100);
        assert_eq!(h.state.prior_binding, None);
        assert!(h.data.path().join("account.sha256").is_file());
        h.finish(
            &capability,
            json!({"query": callback_query(&state)}),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn denial_and_exact_paste_callback_require_fresh_matching_state() {
        let h = Harness::new(false);
        let capability = h.approved().await;
        let denied = h.start(&capability).await;
        let answer = h.finish(&capability, json!({"callback": format!("{RELAY_REDIRECT_URI}?state={denied}&error=denied&error_description={SECRET}")}), StatusCode::BAD_REQUEST).await;
        assert!(answer["error"].as_str().unwrap().contains("did not grant"));
        h.finish(
            &capability,
            json!({"query": callback_query(&denied)}),
            StatusCode::CONFLICT,
        )
        .await;
        let state = h.start(&capability).await;
        assert_ne!(state, denied);
        let query = callback_query(&state);
        for address in [
            format!("{ORIGIN}/callback?{query}"),
            format!("{RELAY_REDIRECT_URI}/?{query}"),
            format!("{RELAY_REDIRECT_URI}?{query}#fragment"),
            format!("https://justmytwospence.github.io:443/InoInk/callback.html?{query}"),
            format!("https://justmytwospence.github.io/InoInk/x/../callback.html?{query}"),
        ] {
            h.finish(
                &capability,
                json!({"callback": address}),
                StatusCode::BAD_REQUEST,
            )
            .await;
        }
        h.finish(
            &capability,
            json!({"query": callback_query(&denied)}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        let pasted = json!({"callback": format!("{RELAY_REDIRECT_URI}?{query}")});
        h.json(
            Method::POST,
            "/setup/finish",
            None,
            pasted.clone(),
            StatusCode::UNAUTHORIZED,
        )
        .await;
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 0);
        h.finish(&capability, pasted, StatusCode::OK).await;
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn exchange_failures_preserve_existing_credentials_then_allow_retry() {
        let h = Harness::new(true);
        let (capability, confirmation) = h.pending().await;
        assert!(!h.state.approve(&format!("confirm {confirmation}")));
        assert!(h.state.approve(&format!("reauthorize {confirmation}")));
        let path = h.data.path().join("credentials.json");
        let original = fs::read(&path).unwrap();
        for (bad_exchange, scope, account) in [
            (true, Some("read"), "account"),
            (false, Some("read write"), "account"),
            (false, None, "account"),
            (false, Some("read"), " "),
            (false, Some("read"), "wrong-account"),
        ] {
            *h.transport.grant.lock().unwrap() = (scope, account);
            h.transport
                .token_failure
                .store(bad_exchange, Ordering::Relaxed);
            let state = h.start(&capability).await;
            h.finish(
                &capability,
                json!({"query": callback_query(&state)}),
                StatusCode::BAD_REQUEST,
            )
            .await;
            assert_eq!(fs::read(&path).unwrap(), original);
            h.finish(
                &capability,
                json!({"query": callback_query(&state)}),
                StatusCode::CONFLICT,
            )
            .await;
        }
        *h.transport.grant.lock().unwrap() = (Some("read"), "account");
        let state = h.start(&capability).await;
        h.finish(
            &capability,
            json!({"query": callback_query(&state)}),
            StatusCode::OK,
        )
        .await;
        assert_ne!(fs::read(path).unwrap(), original);
    }

    #[tokio::test]
    async fn a_401_requires_a_read_only_final_grant_and_saves_its_rotated_tokens() {
        let h = Harness::new(true);
        let cap = h.approved().await;
        let path = h.data.path().join("credentials.json");
        let original = fs::read(&path).unwrap();
        for scope in [None, Some("read write")] {
            *h.transport.refresh_scope.lock().unwrap() = Some(scope);
            let state = h.start(&cap).await;
            h.finish(
                &cap,
                json!({"query": callback_query(&state)}),
                StatusCode::BAD_REQUEST,
            )
            .await;
            assert_eq!(fs::read(&path).unwrap(), original);
        }
        assert_eq!(h.transport.refreshes.load(Ordering::Relaxed), 2);
        // Only the two initial lookups reached the provider. Neither expanded nor missing
        // refresh scope was accepted even for a follow-up read request.
        assert_eq!(h.transport.user_infos.load(Ordering::Relaxed), 2);
        *h.transport.refresh_scope.lock().unwrap() = Some(Some("read"));
        let state = h.start(&cap).await;
        h.finish(
            &cap,
            json!({"query": callback_query(&state)}),
            StatusCode::OK,
        )
        .await;
        let credentials = FileCredentials::new(h.data.path())
            .load_credentials()
            .unwrap()
            .unwrap();
        assert_eq!(credentials.access_token, ROTATED_ACCESS);
        assert_eq!(credentials.refresh_token, ROTATED_REFRESH);
        assert_eq!(credentials.expires_at, 1100);
        assert_eq!(credentials.scope, "read");
        assert_eq!(h.transport.refreshes.load(Ordering::Relaxed), 3);
        assert_eq!(h.transport.user_infos.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn after_marker_only_publication_the_same_approved_session_can_retry() {
        let h = Harness::new(false);
        let cap = h.approved().await;
        // Fail deterministically after the marker link, before publishing any credentials.
        // The session's original, terminal-approved binding is still None.
        let digest = inoink::util::sha256_hex(b"account");
        let result = crate::bind_account_with_sync(h.data.path(), &digest, |data| {
            assert!(data.join("account.sha256").is_file());
            Err(io::Error::from_raw_os_error(libc::EIO))
        });
        assert!(result.is_err());
        assert!(h.state.prior_binding.is_none());
        *h.transport.grant.lock().unwrap() = (Some("read"), "wrong-account");
        let state = h.start(&cap).await;
        h.finish(
            &cap,
            json!({"query": callback_query(&state)}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(!h.data.path().join("credentials.json").exists());
        *h.transport.grant.lock().unwrap() = (Some("read"), "account");
        let state = h.start(&cap).await;
        h.finish(
            &cap,
            json!({"query": callback_query(&state)}),
            StatusCode::OK,
        )
        .await;
        let credentials = FileCredentials::new(h.data.path())
            .load_credentials()
            .unwrap()
            .unwrap();
        // The exception for a marker-only retry must not allow replacing actual credentials.
        assert!(save_setup_credentials(h.data.path(), None, &credentials).is_err());
    }

    #[tokio::test]
    async fn published_but_unsynced_credentials_are_reported_and_not_retried() {
        let h = Harness::new(false);
        let cap = h.approved().await;
        let state = h.start(&cap).await;
        let response = {
            let mut session = h.state.session.lock().unwrap();
            finish_publication(
                &h.state,
                session.as_mut().unwrap(),
                NAME.into(),
                Err(Error::UnknownOutcome(SECRET.into())),
            )
        };
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), MAX_BODY).await.unwrap();
        assert!(!std::str::from_utf8(&body).unwrap().contains(SECRET));
        let answer: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer["name"], NAME);
        assert_eq!(answer["warning"], Completion::WARNING);
        let mut poll = request(Method::GET, "/setup/status", Some(&cap), String::new());
        poll.headers_mut()
            .insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert_eq!(
            checked_json(h.send(poll).await, StatusCode::OK).await,
            answer
        );
        h.finish(
            &cap,
            json!({"query": callback_query(&state)}),
            StatusCode::CONFLICT,
        )
        .await;
        assert!(!h.state.close().unwrap().durable);
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn parallel_finish_is_rejected_and_expired_exchange_cannot_publish() {
        let h = Harness::new(false);
        let capability = h.approved().await;
        let state = h.start(&capability).await;
        let (entered, waiting) = oneshot::channel();
        let (release, waiting_on_release) = mpsc::channel();
        *h.transport.gate.lock().unwrap() = Some((entered, waiting_on_release));
        let body = json!({"query": callback_query(&state)});
        let first = tokio::spawn(router(h.state.clone()).oneshot(request(
            Method::POST,
            "/setup/finish",
            Some(&capability),
            body.to_string(),
        )));
        waiting.await.unwrap();
        h.finish(&capability, body.clone(), StatusCode::CONFLICT)
            .await;
        h.json(
            Method::POST,
            "/setup/start",
            Some(&capability),
            app_fields(),
            StatusCode::CONFLICT,
        )
        .await;
        h.elapsed.store(LIFETIME.as_secs(), Ordering::Relaxed);
        h.finish(&capability, body, StatusCode::GONE).await;
        release.send(()).unwrap();
        checked_json(first.await.unwrap().unwrap(), StatusCode::GONE).await;
        assert_eq!(h.transport.exchanges.load(Ordering::Relaxed), 1);
        assert!(!h.data.path().join("credentials.json").exists());
        assert!(!h.data.path().join("account.sha256").exists());
    }
}
