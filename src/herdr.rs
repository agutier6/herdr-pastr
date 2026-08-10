//! The Herdr client: newline-delimited JSON over the unix socket at
//! `$HERDR_SOCKET_PATH`.
//!
//! SPEC §2.6 documents a CLI, and paddock deliberately does not use it. The
//! socket is one `connect` instead of a process spawn on a path Herdr walks
//! several times per event; it returns structured results the CLI never prints —
//! §7.3's agent sequence needs `plugin_pane_opened.plugin_pane.pane.pane_id`,
//! which has no printed equivalent; and it accepts `placement: "popup"`, which
//! the CLI's `--placement` flag does not offer.
//!
//! The wire protocol, verified live against herdr 0.8.0 / protocol 19:
//! `{"id":"1","method":"ping","params":{}}\n` in — `params` is required even
//! when empty — and one line back, either `{"id":..,"result":{..}}` or
//! `{"id":..,"error":{"code":..,"message":..}}`. A connection carries one
//! request, so every call connects fresh and every call sets timeouts: a plugin
//! command that blocks forever on a socket read is a pane that never returns.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::ctx::Runtime;
use crate::error::{Context as _, Error, Result};

/// Enough for every call that only touches the server's in-memory state. The
/// blocking agent calls compute their own from the timeout they ask for.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Added on top of a server-side timeout so the socket read outlives the wait
/// the server is itself performing. Without the margin paddock reports a
/// timeout for a call that was one scheduler tick from answering.
const TIMEOUT_MARGIN: Duration = Duration::from_secs(30);

/// `agent.start` blocks until the agent is detected; SPEC §2.8 measures the
/// server's own default at 30 s.
const AGENT_START_DEFAULT_MS: u64 = 30_000;

/// SPEC §2.8: `agent.start`'s bounds, enforced here so a bad `send_timeout_ms`
/// names itself instead of arriving as an opaque server rejection.
const AGENT_TIMEOUT_MIN_MS: u64 = 3_000;
const AGENT_TIMEOUT_MAX_MS: u64 = 300_000;

/// SPEC §9: `WorkspaceInfo.tokens` caps at 16 entries with keys matching
/// `^[A-Za-z0-9_-]{1,32}$` — 32 is the key length, not the entry count.
const MAX_TOKENS: usize = 16;
const MAX_TOKEN_KEY_LEN: usize = 32;

/// The schema's own bound on a metadata `ttl_ms`: 24 hours.
const MAX_TTL_MS: u64 = 86_400_000;

/// `PopupSize`'s integer arm, in cells.
const MAX_POPUP_CELLS: u32 = 65_535;

/// A bound on lines read before giving up, so a server that streams events at
/// us cannot turn one call into an unbounded loop.
const MAX_LINES: usize = 64;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct Client {
    socket: PathBuf,
    /// `source` on every `*.report_metadata` call. Herdr scopes reported
    /// metadata by its reporter, so this is what keeps paddock's tokens from
    /// colliding with another plugin's. Read from the runtime rather than the
    /// compiled-in constant so a renamed install still reports under its real id.
    source: String,
}

/// Params for `plugin.pane.open`, in the schema's own field names.
#[derive(Debug, Clone, Default)]
pub struct PaneOpen {
    pub plugin_id: String,
    pub entrypoint: String,
    pub placement: Option<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub workspace_id: Option<String>,
    pub width: Option<String>,
    pub height: Option<String>,
    pub focus: bool,
    pub target_pane_id: Option<String>,
    pub direction: Option<String>,
}

/// What §7.3 needs back from a pane open, and the reason paddock talks to the
/// socket rather than the CLI at all.
#[derive(Debug, Clone)]
pub struct OpenedPane {
    pub pane_id: String,
    pub tab_id: String,
}

/// The subset of the schema's `PaneInfo` paddock reads. Unlisted fields
/// (`terminal_id`, `label`, `state_labels`, `tokens`, `focused`, `revision`) are
/// ignored so a newer Herdr adding one cannot break parsing.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PaneInfo {
    pub pane_id: String,
    pub tab_id: String,
    pub agent: Option<String>,
    #[serde(deserialize_with = "lenient_status")]
    pub agent_status: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
}

impl Default for PaneInfo {
    fn default() -> Self {
        PaneInfo {
            pane_id: String::new(),
            tab_id: String::new(),
            agent: None,
            // `unknown` is a real member of SPEC §2.8's AgentStatus enum, so an
            // absent status degrades into the enum rather than out of it.
            agent_status: "unknown".to_string(),
            title: None,
            cwd: None,
        }
    }
}

impl Client {
    pub fn connect(rt: &Runtime) -> Result<Client> {
        let socket = rt.socket_path.clone().ok_or_else(|| {
            crate::err!(
                "HERDR_SOCKET_PATH is not set, so there is no herdr server to talk to; \
                 this has to run as a herdr plugin command"
            )
        })?;
        if !socket.exists() {
            crate::bail!(
                "no herdr socket at {} — is the server running?",
                socket.display()
            );
        }
        Ok(Client {
            socket,
            source: rt.plugin_id.clone(),
        })
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_with_timeout(method, params, DEFAULT_TIMEOUT)
    }

    pub fn call_with_timeout(&self, method: &str, params: Value, t: Duration) -> Result<Value> {
        let id = format!("paddock-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let req = json!({ "id": id, "method": method, "params": params });

        let stream = UnixStream::connect(&self.socket).ctx(format!(
            "connecting to the herdr socket at {}",
            self.socket.display()
        ))?;
        stream
            .set_read_timeout(Some(t))
            .ctx("setting the herdr socket read timeout")?;
        stream
            .set_write_timeout(Some(t))
            .ctx("setting the herdr socket write timeout")?;

        {
            let mut line = serde_json::to_vec(&req)?;
            line.push(b'\n');
            let mut w = &stream;
            w.write_all(&line)
                .ctx(format!("sending {method} to herdr"))?;
            w.flush().ctx(format!("sending {method} to herdr"))?;
        }

        let mut reader = BufReader::new(stream);
        for _ in 0..MAX_LINES {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| read_error(e, method, t))?;
            if n == 0 {
                crate::bail!("herdr closed the connection before answering {method}");
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let v: Value = serde_json::from_str(line)
                .ctx(format!("herdr's reply to {method} is not JSON: {line}"))?;
            // Anything not carrying our id is the server talking about something
            // else; ignore it rather than mistaking it for the answer.
            if scalar(v.get("id")).as_deref() != Some(id.as_str()) {
                continue;
            }
            if let Some(e) = v.get("error") {
                // Verbatim, both halves: this string is what a user pastes into
                // an issue, and a paraphrase costs them the search hit.
                let code = scalar(e.get("code")).unwrap_or_else(|| "unknown".to_string());
                let message = scalar(e.get("message")).unwrap_or_else(|| e.to_string());
                crate::bail!("herdr rejected {method}: {code}: {message}");
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
        crate::bail!("herdr sent {MAX_LINES} lines without answering {method}")
    }

    pub fn notify(&self, title: &str, body: Option<&str>) -> Result<()> {
        let mut p = Map::new();
        p.insert("title".into(), json!(title));
        if let Some(b) = body {
            p.insert("body".into(), json!(b));
        }
        self.call("notification.show", Value::Object(p))?;
        Ok(())
    }

    /// Opens a plugin pane, answering `None` for the placements Herdr opens
    /// without naming.
    ///
    /// Measured against 0.8.0, because the schema types every field as
    /// independently optional and the real rules are not in it:
    ///
    /// | placement | target | reply |
    /// |---|---|---|
    /// | `overlay`, `popup` | **neither** `workspace_id` nor `target_pane_id` — "overlay and popup plugin panes target the active pane" | bare `ok`, **no pane id** |
    /// | `split`, `zoomed` | `target_pane_id` required — "split and zoomed plugin panes target an existing pane" | `plugin_pane_opened` |
    /// | `tab` | `workspace_id` | `plugin_pane_opened` |
    ///
    /// The missing pane id on a popup is why SPEC §7.3's agent sequence cannot
    /// use one: `agent start --pane <id>` has no id to be given.
    pub fn pane_open(&self, a: &PaneOpen) -> Result<Option<OpenedPane>> {
        let mut p = Map::new();
        p.insert("plugin_id".into(), json!(a.plugin_id));
        p.insert("entrypoint".into(), json!(a.entrypoint));
        if let Some(pl) = &a.placement {
            p.insert("placement".into(), json!(placement(pl)?));
        }
        if let Some(cwd) = &a.cwd {
            // A lossy conversion would open a *different* directory without
            // saying so, which is worse than refusing.
            let s = cwd.to_str().ok_or_else(|| {
                crate::err!(
                    "pane cwd {} is not valid utf-8, which the herdr api requires",
                    cwd.display()
                )
            })?;
            p.insert("cwd".into(), json!(s));
        }
        // Always present: the schema types `env` as an object, not an optional.
        let mut env = Map::new();
        for (k, v) in &a.env {
            env.insert(k.clone(), json!(v));
        }
        p.insert("env".into(), Value::Object(env));
        if let Some(w) = &a.workspace_id {
            p.insert("workspace_id".into(), json!(w));
        }
        if let Some(w) = &a.width {
            p.insert("width".into(), popup_size("width", w)?);
        }
        if let Some(h) = &a.height {
            p.insert("height".into(), popup_size("height", h)?);
        }
        p.insert("focus".into(), json!(a.focus));
        if let Some(t) = &a.target_pane_id {
            p.insert("target_pane_id".into(), json!(t));
        }
        if let Some(d) = &a.direction {
            p.insert("direction".into(), json!(direction(d)?));
        }

        let res = self.call("plugin.pane.open", Value::Object(p))?;
        let pane = res.get("plugin_pane").and_then(|pp| pp.get("pane"));
        let info: PaneInfo = match pane {
            Some(v) => serde_json::from_value(v.clone())
                .ctx("reading the pane out of plugin.pane.open's reply")?,
            // A bare `{"type":"ok"}` — the pane opened, Herdr just did not name
            // it. Only overlay and popup answer this way.
            None => return Ok(None),
        };
        if info.pane_id.is_empty() {
            crate::bail!("plugin.pane.open answered with an empty pane_id: {res}");
        }
        Ok(Some(OpenedPane {
            pane_id: info.pane_id,
            tab_id: info.tab_id,
        }))
    }

    pub fn pane_report(
        &self,
        pane_id: &str,
        title: Option<&str>,
        tokens: &[(String, Option<String>)],
    ) -> Result<()> {
        let tokens = tokens_object(tokens)?;
        let mut p = Map::new();
        p.insert("pane_id".into(), json!(pane_id));
        p.insert("source".into(), json!(self.source));
        if let Some(t) = title {
            p.insert("title".into(), json!(t));
        }
        p.insert("tokens".into(), tokens);
        // paddock owns no state labels. The field merges rather than replaces —
        // clearing has its own `clear_state_labels` flag — so an empty object
        // takes nothing away from anyone.
        p.insert("state_labels".into(), Value::Object(Map::new()));
        self.call("pane.report_metadata", Value::Object(p))?;
        Ok(())
    }

    pub fn workspace_report(
        &self,
        ws: &str,
        tokens: &[(String, Option<String>)],
        ttl_ms: Option<u64>,
    ) -> Result<()> {
        let tokens = tokens_object(tokens)?;
        let mut p = Map::new();
        p.insert("workspace_id".into(), json!(ws));
        p.insert("source".into(), json!(self.source));
        p.insert("tokens".into(), tokens);
        if let Some(ttl) = ttl_ms {
            check_ttl(ttl)?;
            p.insert("ttl_ms".into(), json!(ttl));
        }
        self.call("workspace.report_metadata", Value::Object(p))?;
        Ok(())
    }

    pub fn agent_start(
        &self,
        name: &str,
        kind: &str,
        pane_id: &str,
        args: &[String],
        timeout_ms: Option<u64>,
    ) -> Result<()> {
        if let Some(t) = timeout_ms {
            check_agent_timeout("agent.start", t)?;
        }
        let mut p = Map::new();
        p.insert("name".into(), json!(name));
        p.insert("kind".into(), json!(kind));
        p.insert("pane_id".into(), json!(pane_id));
        p.insert("args".into(), json!(args));
        if let Some(t) = timeout_ms {
            p.insert("timeout_ms".into(), json!(t));
        }
        // This call blocks server-side until the agent is detected, so the read
        // has to outlast the wait the server was asked for.
        let budget =
            Duration::from_millis(timeout_ms.unwrap_or(AGENT_START_DEFAULT_MS)) + TIMEOUT_MARGIN;
        self.call_with_timeout("agent.start", Value::Object(p), budget)?;
        Ok(())
    }

    /// Blocks until the agent reaches one of `until`, and answers with the
    /// status it landed on.
    pub fn agent_wait(
        &self,
        target: &str,
        until: &[&str],
        timeout_ms: Option<u64>,
    ) -> Result<String> {
        for u in until {
            check_agent_status(u)?;
        }
        let mut p = Map::new();
        p.insert("target".into(), json!(target));
        p.insert("until".into(), json!(until));
        if let Some(t) = timeout_ms {
            p.insert("timeout_ms".into(), json!(t));
        }
        // The server's own default for this wait is not documented, so the read
        // budget assumes the longest it could plausibly be. Over-generous costs
        // nothing — the server answers when it answers — while under-generous
        // truncates a legitimate wait.
        let budget =
            Duration::from_millis(timeout_ms.unwrap_or(AGENT_TIMEOUT_MAX_MS)) + TIMEOUT_MARGIN;
        let res = self.call_with_timeout("agent.wait", Value::Object(p), budget)?;
        Ok(status_of(&res).unwrap_or_else(|| "unknown".to_string()))
    }

    /// Fire and forget. SPEC §13 keeps `--wait` deliberately unexposed: nothing
    /// downstream consumes the result, and it can match the completion of a turn
    /// that was already running when the prompt was submitted.
    pub fn agent_prompt(&self, target: &str, text: &str) -> Result<()> {
        let mut p = Map::new();
        p.insert("target".into(), json!(target));
        p.insert("text".into(), json!(text));
        // `wait` is an options object in the schema, not a flag, and it is
        // nullable — so not sending it is how you decline the wait. A `false`
        // here is rejected outright as the wrong type.
        self.call("agent.prompt", Value::Object(p))?;
        Ok(())
    }

    pub fn pane_get(&self, pane_id: &str) -> Result<PaneInfo> {
        let res = self.call("pane.get", json!({ "pane_id": pane_id }))?;
        match res.get("pane") {
            Some(v) => serde_json::from_value(v.clone()).ctx("reading pane.get's reply"),
            None => crate::bail!("pane.get answered without a pane: {res}"),
        }
    }

    /// `agent.get` accepts any agent target, including a bare pane id, and its
    /// reply carries `interactive_ready` — the signal that says a pane has
    /// reached its shell prompt. SPEC §7.3's step 2 needs exactly that, and
    /// waiting on it beats sleeping a guessed number of milliseconds.
    pub fn agent_get(&self, target: &str) -> Result<AgentInfo> {
        let res = self.call("agent.get", json!({ "target": target }))?;
        match res.get("agent") {
            Some(v) => serde_json::from_value(v.clone()).ctx("reading agent.get's reply"),
            None => crate::bail!("agent.get answered without an agent: {res}"),
        }
    }
}

/// The subset of the schema's `AgentInfo` paddock reads.
///
/// `interactive_ready` and `launch_pending` are typed as plain booleans in the
/// schema and arrive as **`null`** from a live 0.8.0 — and `#[serde(default)]`
/// covers a *missing* field, not a null one. Deserializing them strictly makes
/// `agent.get` fail on a perfectly good reply, which silently defeats every
/// readiness gate built on it: they spin their whole budget and then act as if
/// nothing was ever ready. Hence the lenient readers.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AgentInfo {
    pub pane_id: String,
    pub name: Option<String>,
    pub agent: Option<String>,
    #[serde(deserialize_with = "lenient_status")]
    pub agent_status: String,
    #[serde(deserialize_with = "lenient_bool")]
    pub interactive_ready: bool,
    #[serde(deserialize_with = "lenient_bool")]
    pub launch_pending: bool,
}

impl Default for AgentInfo {
    fn default() -> Self {
        AgentInfo {
            pane_id: String::new(),
            name: None,
            agent: None,
            agent_status: "unknown".to_string(),
            interactive_ready: false,
            launch_pending: false,
        }
    }
}

fn lenient_bool<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(false))
}

fn lenient_status<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    // `unknown` is a real member of the AgentStatus enum, so an absent or null
    // status degrades into the enum rather than out of it.
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(|| "unknown".to_string()))
}

/// SPEC §9's cap and key pattern, enforced before the call rather than after:
/// Herdr rejects the whole report over one bad key, and a dropped report is a
/// sidebar that quietly stops updating.
fn tokens_object(tokens: &[(String, Option<String>)]) -> Result<Value> {
    if tokens.len() > MAX_TOKENS {
        crate::bail!(
            "herdr accepts at most {MAX_TOKENS} metadata tokens; {} were given",
            tokens.len()
        );
    }
    let mut map = Map::new();
    for (k, v) in tokens {
        if !valid_token_key(k) {
            crate::bail!(
                "metadata token key {k:?} is not usable: keys must match ^[A-Za-z0-9_-]{{1,{MAX_TOKEN_KEY_LEN}}}$"
            );
        }
        // A null value is how the api clears a token, so `None` maps to it
        // rather than to an empty string.
        map.insert(
            k.clone(),
            v.as_ref().map(|s| json!(s)).unwrap_or(Value::Null),
        );
    }
    Ok(Value::Object(map))
}

fn valid_token_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= MAX_TOKEN_KEY_LEN
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn check_agent_timeout(method: &str, t: u64) -> Result<()> {
    if t <= AGENT_TIMEOUT_MIN_MS || t > AGENT_TIMEOUT_MAX_MS {
        crate::bail!(
            "{method} timeout_ms must be greater than {AGENT_TIMEOUT_MIN_MS} and at most {AGENT_TIMEOUT_MAX_MS}; got {t}"
        );
    }
    Ok(())
}

/// The schema bounds `ttl_ms` at 1..=86400000. Zero is the tempting mistake —
/// it reads as "no expiry" and is rejected.
fn check_ttl(ttl: u64) -> Result<()> {
    if !(1..=MAX_TTL_MS).contains(&ttl) {
        crate::bail!("ttl_ms must be between 1 and {MAX_TTL_MS} (24h); got {ttl}");
    }
    Ok(())
}

/// SPEC §2.8's `AgentStatus`. `until` is typed as the enum, and a value outside
/// it fails to deserialize — which the server answers by closing the connection
/// rather than by replying.
fn check_agent_status(s: &str) -> Result<()> {
    const OK: [&str; 5] = ["idle", "working", "blocked", "done", "unknown"];
    if OK.contains(&s) {
        Ok(())
    } else {
        crate::bail!("agent status {s:?} is not one of {}", OK.join(", "))
    }
}

fn placement(p: &str) -> Result<&str> {
    const OK: [&str; 5] = ["overlay", "popup", "split", "tab", "zoomed"];
    if OK.contains(&p) {
        Ok(p)
    } else {
        crate::bail!("placement {p:?} is not one of {}", OK.join(", "))
    }
}

fn direction(d: &str) -> Result<&str> {
    const OK: [&str; 2] = ["right", "down"];
    if OK.contains(&d) {
        Ok(d)
    } else {
        crate::bail!("direction {d:?} is not one of {}", OK.join(", "))
    }
}

/// `PopupSize` is an integer number of cells or a string matching
/// `^(100|[1-9][0-9]?)%$`, so a config value arrives as text and has to be
/// re-typed on the way out.
fn popup_size(field: &str, raw: &str) -> Result<Value> {
    if let Ok(n) = raw.parse::<u32>() {
        if n <= MAX_POPUP_CELLS {
            return Ok(json!(n));
        }
    }
    if let Some(pct) = raw.strip_suffix('%') {
        if let Ok(v) = pct.parse::<u32>() {
            // `v.to_string()` rejects the leading zeros the pattern excludes.
            if (1..=100).contains(&v) && pct == v.to_string() {
                return Ok(json!(raw));
            }
        }
    }
    crate::bail!("{field} must be a cell count or a percentage like \"80%\"; got {raw:?}")
}

/// `agent.wait` answers with an `agent_info`, whose status sits one level down
/// under `agent` — measured against herdr 0.8.0. The other keys are searched
/// too because the schema does not pin a method to its result variant, so a
/// neighbouring shape costs nothing to accept.
fn status_of(v: &Value) -> Option<String> {
    for key in ["agent_status", "status"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            return Some(s.to_string());
        }
    }
    for key in ["agent", "pane", "event", "data", "result"] {
        if let Some(inner) = v.get(key) {
            if let Some(s) = status_of(inner) {
                return Some(s);
            }
        }
    }
    None
}

/// Render a JSON scalar as a string. Ids and error codes are documented as
/// strings but cost nothing to accept as numbers.
fn scalar(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        _ => None,
    }
}

fn read_error(e: std::io::Error, method: &str, t: Duration) -> Error {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    if matches!(e.kind(), WouldBlock | TimedOut) {
        crate::err!("herdr did not answer {method} within {t:?}")
    } else {
        crate::err!("reading herdr's reply to {method}: {e}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc::{channel, Receiver};
    use std::thread;

    /// A stand-in herdr: one canned reply per connection, each request line
    /// captured for inspection. `"$ID"` anywhere in a reply is replaced by the
    /// id the client actually sent, so a reply can also deliberately *not*
    /// carry it.
    struct Server {
        client: Client,
        requests: Receiver<Value>,
        dir: PathBuf,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    impl Server {
        fn start(replies: Vec<Vec<Value>>) -> Server {
            let dir =
                std::env::temp_dir().join(format!("paddock-herdr-{}", crate::util::unique_token()));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("s.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let (tx, rx) = channel();

            thread::spawn(move || {
                for lines in replies {
                    let stream = match listener.accept() {
                        Ok((s, _)) => s,
                        Err(_) => return,
                    };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(req);

                    let mut w = stream;
                    for reply in lines {
                        let mut out = reply;
                        if let Some(obj) = out.as_object_mut() {
                            if obj.get("id") == Some(&json!("$ID")) {
                                obj.insert("id".into(), id.clone());
                            }
                        }
                        writeln!(w, "{out}").unwrap();
                    }
                    let _ = w.flush();
                }
            });

            Server {
                client: Client {
                    socket: path,
                    source: "com.example.paddock".to_string(),
                },
                requests: rx,
                dir,
            }
        }

        fn one(reply: Value) -> Server {
            Server::start(vec![vec![reply]])
        }

        fn request(&self) -> Value {
            self.requests.recv().unwrap()
        }
    }

    /// A client whose socket does not exist, for the checks that must happen
    /// before anything is sent.
    fn offline() -> Client {
        Client {
            socket: PathBuf::from("/nonexistent/paddock/herdr.sock"),
            source: "com.example.paddock".to_string(),
        }
    }

    #[test]
    fn a_request_is_one_json_line_with_id_method_and_params() {
        let s = Server::one(json!({"id": "$ID", "result": {"pong": true}}));
        let res = s.client.call("ping", json!({})).unwrap();
        assert_eq!(res, json!({"pong": true}));

        let req = s.request();
        assert!(matches!(req.get("id"), Some(Value::String(_))), "{req}");
        assert_eq!(req["method"], json!("ping"));
        // `params` is required even when empty — the whole reason it is sent.
        assert_eq!(req.get("params"), Some(&json!({})));
    }

    #[test]
    fn an_error_reply_carries_herdrs_code_and_message_verbatim() {
        let s = Server::one(json!({
            "id": "$ID",
            "error": {"code": "pane_not_found", "message": "no pane with id 'p9'"}
        }));
        let e = s
            .client
            .call("pane.get", json!({"pane_id": "p9"}))
            .unwrap_err();
        assert!(e.message().contains("pane_not_found"), "{e}");
        assert!(e.message().contains("no pane with id 'p9'"), "{e}");
    }

    #[test]
    fn a_line_that_is_not_our_reply_is_skipped() {
        let s = Server::start(vec![vec![
            json!({"type": "pane_output_changed", "pane_id": "p1"}),
            json!({"id": "someone-else", "result": {"wrong": true}}),
            json!({"id": "$ID", "result": {"right": true}}),
        ]]);
        let res = s.client.call("ping", json!({})).unwrap();
        assert_eq!(res, json!({"right": true}));
    }

    #[test]
    fn a_closed_connection_is_reported_rather_than_hung() {
        let s = Server::start(vec![vec![]]);
        let e = s.client.call("ping", json!({})).unwrap_err();
        assert!(e.message().contains("closed the connection"), "{e}");
    }

    #[test]
    fn pane_open_sends_env_as_an_object_and_reads_the_nested_pane_id() {
        let s = Server::one(json!({
            "id": "$ID",
            "result": {
                "type": "plugin_pane_opened",
                "plugin_pane": {
                    "plugin_id": "com.example.paddock",
                    "entrypoint": "runner",
                    "pane": {
                        "pane_id": "pane-7", "tab_id": "tab-2", "terminal_id": "t1",
                        "cwd": "/wt", "label": null, "title": null,
                        "agent": null, "agent_status": "unknown",
                        "state_labels": {}, "tokens": {}, "focused": true, "revision": 3
                    }
                }
            }
        }));
        let opened = s
            .client
            .pane_open(&PaneOpen {
                plugin_id: "com.example.paddock".into(),
                entrypoint: "runner".into(),
                placement: Some("popup".into()),
                cwd: Some(PathBuf::from("/wt")),
                env: vec![("PADDOCK_SCRIPT".into(), "dev".into())],
                width: Some("80%".into()),
                height: Some("24".into()),
                focus: true,
                ..PaneOpen::default()
            })
            .unwrap();
        let opened = opened.expect("a named placement answers with its pane");
        assert_eq!(opened.pane_id, "pane-7");
        assert_eq!(opened.tab_id, "tab-2");

        let p = &s.request()["params"];
        assert_eq!(p["env"], json!({"PADDOCK_SCRIPT": "dev"}));
        assert_eq!(p["focus"], json!(true));
        assert_eq!(p["placement"], json!("popup"));
        // PopupSize is a percent *string* or an integer count of cells.
        assert_eq!(p["width"], json!("80%"));
        assert_eq!(p["height"], json!(24));
        assert!(p.get("workspace_id").is_none(), "{p}");
    }

    #[test]
    fn pane_open_rejects_sizes_and_placements_the_schema_would() {
        let c = offline();
        let base = PaneOpen {
            plugin_id: "com.example.paddock".into(),
            entrypoint: "runner".into(),
            ..PaneOpen::default()
        };

        let e = c
            .pane_open(&PaneOpen {
                width: Some("120%".into()),
                ..base.clone()
            })
            .unwrap_err();
        assert!(e.message().contains("width"), "{e}");

        let e = c
            .pane_open(&PaneOpen {
                height: Some("07%".into()),
                ..base.clone()
            })
            .unwrap_err();
        assert!(e.message().contains("height"), "{e}");

        let e = c
            .pane_open(&PaneOpen {
                placement: Some("floating".into()),
                ..base
            })
            .unwrap_err();
        assert!(e.message().contains("floating"), "{e}");
    }

    /// Captured verbatim from a live 0.8.0 `agent.list`: the schema types these
    /// as plain booleans and the server sends `null`. Reading them strictly made
    /// `agent.get` fail on a good reply, which made every readiness gate built
    /// on it spin its whole budget and then give up — the prompt was never sent.
    #[test]
    fn agent_info_survives_the_nulls_a_live_server_actually_sends() {
        let raw = json!({
            "pane_id": "w7:pB", "name": "paddock-ask", "agent": "claude",
            "agent_status": "idle", "interactive_ready": null, "launch_pending": null
        });
        let a: AgentInfo = serde_json::from_value(raw).expect("null must not be fatal");
        assert_eq!(a.agent_status, "idle");
        assert!(!a.interactive_ready);
        assert!(!a.launch_pending);

        // A null status degrades into the enum, not out of it.
        let b: AgentInfo =
            serde_json::from_value(json!({"pane_id": "p", "agent_status": null})).unwrap();
        assert_eq!(b.agent_status, "unknown");

        let c: PaneInfo =
            serde_json::from_value(json!({"pane_id": "p", "agent_status": null})).unwrap();
        assert_eq!(c.agent_status, "unknown");
    }

    /// Overlay and popup panes really do open — Herdr just answers `ok` without
    /// naming the pane. Measured against 0.8.0; treating that as an error would
    /// make every picker report a failure it did not have.
    #[test]
    fn an_unnamed_pane_reply_is_a_successful_open_with_no_id() {
        for reply in [json!({"type": "ok"}), json!({"type": "plugin_pane_opened"})] {
            let s = Server::one(json!({"id": "$ID", "result": reply}));
            let opened = s
                .client
                .pane_open(&PaneOpen {
                    plugin_id: "paddock".into(),
                    entrypoint: "runner".into(),
                    placement: Some("popup".into()),
                    ..PaneOpen::default()
                })
                .expect("an unnamed pane is not a failure");
            assert!(opened.is_none());
        }
    }

    #[test]
    fn tokens_are_validated_before_anything_is_sent() {
        let c = offline();

        let many: Vec<(String, Option<String>)> = (0..17)
            .map(|i| (format!("k{i}"), Some("v".to_string())))
            .collect();
        let e = c.pane_report("p1", None, &many).unwrap_err();
        assert!(e.message().contains("16"), "{e}");

        for bad in ["", "has space", "dot.ted", &"x".repeat(33)] {
            let e = c
                .workspace_report("ws1", &[(bad.to_string(), None)], None)
                .unwrap_err();
            assert!(
                e.message().contains("^[A-Za-z0-9_-]{1,32}$"),
                "{bad:?} -> {e}"
            );
        }

        // Sixteen well-formed tokens get as far as the socket, which is how we
        // know the cap is `>` and not `>=`.
        let ok: Vec<(String, Option<String>)> = (0..16)
            .map(|i| (format!("k{i}"), Some("v".to_string())))
            .collect();
        let e = c.pane_report("p1", None, &ok).unwrap_err();
        assert!(e.message().contains("herdr.sock"), "{e}");
    }

    #[test]
    fn report_metadata_names_its_source_and_clears_with_null() {
        let s = Server::one(json!({"id": "$ID", "result": {}}));
        s.client
            .workspace_report(
                "ws1",
                &[
                    ("paddock".to_string(), Some("3110-3119".to_string())),
                    ("paddock-old".to_string(), None),
                ],
                Some(60_000),
            )
            .unwrap();
        let p = &s.request()["params"];
        assert_eq!(p["workspace_id"], json!("ws1"));
        assert_eq!(p["source"], json!("com.example.paddock"));
        assert_eq!(p["tokens"]["paddock"], json!("3110-3119"));
        assert_eq!(p["tokens"]["paddock-old"], Value::Null);
        assert_eq!(p["ttl_ms"], json!(60_000));
    }

    #[test]
    fn pane_report_carries_the_title_and_an_empty_state_labels() {
        let s = Server::one(json!({"id": "$ID", "result": {}}));
        s.client
            .pane_report("p1", Some("dev · :3110"), &[])
            .unwrap();
        let p = &s.request()["params"];
        assert_eq!(p["pane_id"], json!("p1"));
        assert_eq!(p["title"], json!("dev · :3110"));
        assert_eq!(p["tokens"], json!({}));
        assert_eq!(p["state_labels"], json!({}));
    }

    #[test]
    fn notify_omits_the_body_when_there_is_none() {
        let s = Server::one(json!({"id": "$ID", "result": {}}));
        s.client.notify("paddock", None).unwrap();
        let p = &s.request()["params"];
        assert_eq!(p["title"], json!("paddock"));
        assert!(p.get("body").is_none(), "{p}");
    }

    #[test]
    fn the_values_the_schema_types_as_enums_are_checked_before_the_call() {
        let c = offline();

        // A `ttl_ms` of 0 reads as "no expiry" and is out of the schema's range.
        for bad in [0, MAX_TTL_MS + 1] {
            let e = c.workspace_report("ws1", &[], Some(bad)).unwrap_err();
            assert!(e.message().contains("ttl_ms"), "{bad} -> {e}");
        }
        assert!(c
            .workspace_report("ws1", &[], Some(MAX_TTL_MS))
            .unwrap_err()
            .message()
            .contains("herdr.sock"));

        let e = c.agent_wait("p1", &["ready"], None).unwrap_err();
        assert!(e.message().contains("\"ready\""), "{e}");

        let e = c
            .pane_open(&PaneOpen {
                plugin_id: "com.example.paddock".into(),
                entrypoint: "runner".into(),
                direction: Some("left".into()),
                ..PaneOpen::default()
            })
            .unwrap_err();
        assert!(e.message().contains("left"), "{e}");
    }

    #[test]
    fn agent_start_bounds_are_checked_before_the_call() {
        let c = offline();
        for bad in [0, 3_000, 300_001] {
            let e = c
                .agent_start("dev", "claude", "p1", &[], Some(bad))
                .unwrap_err();
            assert!(e.message().contains("timeout_ms"), "{bad} -> {e}");
        }
        // 3001 and 300000 are inside the bounds and so reach the socket.
        for ok in [3_001, 300_000] {
            let e = c
                .agent_start("dev", "claude", "p1", &[], Some(ok))
                .unwrap_err();
            assert!(e.message().contains("herdr.sock"), "{ok} -> {e}");
        }
    }

    #[test]
    fn agent_start_passes_args_through() {
        let s = Server::one(json!({"id": "$ID", "result": {}}));
        s.client
            .agent_start(
                "dev",
                "claude",
                "p1",
                &["--model".to_string(), "opus".to_string()],
                None,
            )
            .unwrap();
        let req = s.request();
        assert_eq!(req["method"], json!("agent.start"));
        assert_eq!(req["params"]["args"], json!(["--model", "opus"]));
        assert!(req["params"].get("timeout_ms").is_none());
    }

    #[test]
    fn agent_wait_returns_the_status_it_landed_on() {
        let s = Server::one(json!({"id": "$ID", "result": {"status": "idle"}}));
        let st = s.client.agent_wait("p1", &["idle"], Some(1_000)).unwrap();
        assert_eq!(st, "idle");
        let p = &s.request()["params"];
        assert_eq!(p["until"], json!(["idle"]));
        assert_eq!(p["timeout_ms"], json!(1_000));
    }

    #[test]
    fn agent_wait_falls_back_to_unknown_rather_than_failing() {
        let s = Server::one(json!({"id": "$ID", "result": {"ok": true}}));
        assert_eq!(
            s.client.agent_wait("p1", &["idle"], None).unwrap(),
            "unknown"
        );
    }

    #[test]
    fn agent_prompt_never_waits() {
        let s = Server::one(json!({"id": "$ID", "result": {}}));
        s.client
            .agent_prompt("focused", "stop and summarize")
            .unwrap();
        let p = &s.request()["params"];
        assert_eq!(p["target"], json!("focused"));
        assert_eq!(p["text"], json!("stop and summarize"));
        // Absent, not `false`: `wait` is an options object, and a boolean there
        // makes the server drop the connection rather than answer.
        assert!(p.get("wait").is_none(), "{p}");
    }

    #[test]
    fn agent_wait_reads_the_status_out_of_the_shape_herdr_actually_sends() {
        // Captured verbatim from herdr 0.8.0: `agent.wait` and `agent.get` both
        // answer with an `agent_info`, and the status is one level down.
        let s = Server::one(json!({
            "id": "$ID",
            "result": {
                "type": "agent_info",
                "agent": {
                    "terminal_id": "term_6588d0ef", "agent": "claude",
                    "agent_status": "working", "workspace_id": "w7",
                    "tab_id": "w7:t1", "pane_id": "w7:p1",
                    "focused": false, "revision": 33
                }
            }
        }));
        assert_eq!(
            s.client
                .agent_wait("w7:p1", &["working"], Some(4_000))
                .unwrap(),
            "working"
        );
    }

    #[test]
    fn agent_get_targets_by_target_and_defaults_interactive_ready_to_false() {
        let s = Server::one(json!({
            "id": "$ID",
            "result": {"type": "agent_info", "agent": {
                "pane_id": "w7:p1", "agent": "claude", "agent_status": "working",
                "tab_id": "w7:t1", "workspace_id": "w7", "focused": false, "revision": 33
            }}
        }));
        let a = s.client.agent_get("w7:p1").unwrap();
        assert_eq!(a.pane_id, "w7:p1");
        assert_eq!(a.agent.as_deref(), Some("claude"));
        // Absent in the live reply, so it has to default rather than fail —
        // §7.3's readiness loop reads it every 150 ms.
        assert!(!a.interactive_ready);
        assert!(a.name.is_none());
        // `agent.get` takes a *target*; sending `pane_id` drops the connection.
        assert_eq!(s.request()["params"], json!({"target": "w7:p1"}));
    }

    #[test]
    fn pane_get_tolerates_a_reply_missing_optional_fields() {
        let s = Server::one(json!({
            "id": "$ID",
            "result": {"type": "pane_info", "pane": {"pane_id": "p1", "tab_id": "t1"}}
        }));
        let info = s.client.pane_get("p1").unwrap();
        assert_eq!(info.pane_id, "p1");
        assert_eq!(info.agent_status, "unknown");
        assert!(info.agent.is_none());
    }

    #[test]
    fn connect_names_the_socket_it_could_not_find() {
        let mut rt = Runtime::from_env();
        rt.socket_path = Some(PathBuf::from("/nonexistent/paddock/herdr.sock"));
        let e = Client::connect(&rt).unwrap_err();
        assert!(
            e.message().contains("/nonexistent/paddock/herdr.sock"),
            "{e}"
        );

        rt.socket_path = None;
        let e = Client::connect(&rt).unwrap_err();
        assert!(e.message().contains("HERDR_SOCKET_PATH"), "{e}");
    }
}
