//! `.paddock.toml`, its untracked `.paddock.local.toml` overlay, and every
//! validation rule in SPEC §4.
//!
//! Parsing happens twice per file on purpose. The first pass deserializes each
//! file on its own so a syntax or type error can be reported with the file it
//! came from and the line it is on; the second collects `toml::Value`s so the
//! two documents can be merged generically by SPEC §4.8's rules (tables merge
//! key by key, scalars replace, arrays replace whole) before the merged
//! document is validated as a whole.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use indexmap::IndexMap;
use serde::Deserialize;

use crate::error::{Context as _, Result};
use crate::links::OpenMode;
use crate::{bail, err, CONFIG_NAME, LOCAL_CONFIG_NAME};

/// The 21 harnesses `herdr agent start --kind` accepts (SPEC §2.8).
pub const AGENT_KINDS: [&str; 21] = [
    "pi",
    "claude",
    "codex",
    "gemini",
    "cursor",
    "devin",
    "agy",
    "cline",
    "omp",
    "mastracode",
    "opencode",
    "copilot",
    "kimi",
    "kiro",
    "droid",
    "amp",
    "grok",
    "hermes",
    "kilo",
    "qodercli",
    "maki",
];

pub const DEFAULT_RANGE_START: u16 = 3100;
pub const DEFAULT_RANGE_END: u16 = 3990;
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 900_000;
pub const DEFAULT_SEND_TIMEOUT_MS: u64 = 300_000;
/// SPEC §7.2: the readiness watcher is one-shot and bounded, so a service that
/// never comes up leaves nothing behind.
pub const DEFAULT_LINK_TIMEOUT_MS: u64 = 120_000;

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Where paddock looked and what it found. Produced even when nothing was
/// found, because SPEC §3.1's action exception requires `paddock.status` to be
/// able to say where it looked.
#[derive(Debug, Clone)]
pub struct Discovery {
    pub root: PathBuf,
    pub main: Option<PathBuf>,
    pub local: Option<PathBuf>,
}

impl Discovery {
    pub fn at(root: &Path) -> Discovery {
        let main = root.join(CONFIG_NAME);
        let local = root.join(LOCAL_CONFIG_NAME);
        Discovery {
            root: root.to_path_buf(),
            main: main.is_file().then_some(main),
            local: local.is_file().then_some(local),
        }
    }

    /// SPEC §4.8: **either** file activates paddock.
    pub fn found(&self) -> bool {
        self.main.is_some() || self.local.is_some()
    }

    /// The paths that were checked, for the `paddock.status` report.
    pub fn looked_at(&self) -> Vec<PathBuf> {
        vec![
            self.root.join(CONFIG_NAME),
            self.root.join(LOCAL_CONFIG_NAME),
        ]
    }
}

// ---------------------------------------------------------------------------
// Resolved configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Config {
    pub version: u32,
    pub ports: Ports,
    /// Raw templates. Interpolation happens in `crate::env`, which is the only
    /// place that knows the port block.
    pub env: IndexMap<String, String>,
    pub links: Links,
    pub scripts: IndexMap<String, Script>,
    pub agent: AgentDefaults,
    pub hooks: Hooks,
    pub remote: Remote,
    pub discovery: Discovery,
    /// SPEC §4.8 warns, and proceeds, when the local overlay is committed.
    pub local_tracked: bool,
}

#[derive(Debug, Clone)]
pub struct Ports {
    pub block_size: u16,
    /// name → offset within the block, in declaration order.
    pub names: IndexMap<String, u16>,
    pub range: Range,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: u16,
    pub end: u16,
}

#[derive(Debug, Clone, Default)]
pub struct Links {
    pub open: OpenMode,
    pub entries: IndexMap<String, Link>,
}

impl Links {
    pub fn primary(&self) -> Option<(&String, &Link)> {
        self.entries.iter().find(|(_, l)| l.primary)
    }
}

#[derive(Debug, Clone)]
pub struct Link {
    pub url: String,
    pub label: String,
    pub icon: Option<String>,
    pub primary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Overlay,
    Popup,
    Split,
    Tab,
    Zoomed,
}

impl Placement {
    pub fn as_str(&self) -> &'static str {
        match self {
            Placement::Overlay => "overlay",
            Placement::Popup => "popup",
            Placement::Split => "split",
            Placement::Tab => "tab",
            Placement::Zoomed => "zoomed",
        }
    }

    pub fn parse(s: &str) -> Result<Placement> {
        Ok(match s {
            "overlay" => Placement::Overlay,
            "popup" => Placement::Popup,
            "split" => Placement::Split,
            "tab" => Placement::Tab,
            "zoomed" => Placement::Zoomed,
            other => {
                bail!("placement must be one of overlay, popup, split, tab, zoomed; got {other:?}")
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    New,
    Focused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Send {
    WhenIdle,
    Now,
}

impl Send {
    pub fn parse(s: &str) -> Result<Send> {
        Ok(match s {
            "when-idle" => Send::WhenIdle,
            "now" => Send::Now,
            other => bail!("send must be \"when-idle\" or \"now\"; got {other:?}"),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Script {
    pub name: String,
    pub label: String,
    pub icon: Option<String>,
    pub placement: Placement,
    /// 1–9 after SPEC §4.9's two-pass assignment; `None` past nine entries.
    pub slot: Option<u8>,
    pub body: Body,
}

impl Script {
    pub fn is_agent(&self) -> bool {
        matches!(self.body, Body::Agent(_))
    }

    /// `🚀 Dev server`, for a picker row.
    pub fn display(&self) -> String {
        match &self.icon {
            Some(i) => format!("{i} {}", self.label),
            None => self.label.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Body {
    Command(String),
    Agent(AgentScript),
}

#[derive(Debug, Clone)]
pub struct AgentScript {
    pub prompt: PromptSource,
    pub kind: String,
    pub args: Vec<String>,
    pub target: Target,
    pub send: Send,
    pub send_timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub enum PromptSource {
    /// Interpolated per SPEC §4.3.
    Inline(String),
    /// Read byte for byte at launch (SPEC §7.3). Path is relative to the
    /// worktree root; stored resolved so nothing has to re-derive it.
    File(PathBuf),
}

#[derive(Debug, Clone, Default)]
pub struct AgentDefaults {
    pub kind: Option<String>,
    pub args: Vec<String>,
    pub send: Option<Send>,
}

#[derive(Debug, Clone)]
pub struct Hooks {
    pub setup: Option<PathBuf>,
    pub reopen: Option<PathBuf>,
    pub teardown: Option<PathBuf>,
    pub timeout_ms: u64,
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks {
            setup: None,
            reopen: None,
            teardown: None,
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
        }
    }
}

impl Hooks {
    pub fn any(&self) -> bool {
        self.setup.is_some() || self.reopen.is_some() || self.teardown.is_some()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Remote {
    pub host: Option<String>,
}

// ---------------------------------------------------------------------------
// Raw parse layer
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoot {
    version: Option<toml::Value>,
    ports: Option<RawPorts>,
    env: Option<IndexMap<String, toml::Value>>,
    links: Option<IndexMap<String, toml::Value>>,
    scripts: Option<IndexMap<String, toml::Value>>,
    agent: Option<RawAgent>,
    hooks: Option<RawHooks>,
    remote: Option<RawRemote>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPorts {
    block_size: Option<toml::Value>,
    range: Option<RawRange>,
    /// Documentation for humans; SPEC §4.1 gives it no runtime effect. Declared
    /// only so `deny_unknown_fields` does not reject it.
    #[allow(dead_code)]
    reserved: Option<toml::Value>,
    names: Option<toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRange {
    start: toml::Value,
    end: toml::Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAgent {
    kind: Option<String>,
    args: Option<Vec<String>>,
    send: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHooks {
    setup: Option<String>,
    reopen: Option<String>,
    teardown: Option<String>,
    timeout_ms: Option<toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRemote {
    host: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScript {
    command: Option<String>,
    prompt: Option<String>,
    prompt_file: Option<String>,
    label: Option<String>,
    icon: Option<String>,
    placement: Option<String>,
    slot: Option<toml::Value>,
    agent: Option<String>,
    args: Option<Vec<String>>,
    target: Option<String>,
    send: Option<String>,
    send_timeout_ms: Option<toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLink {
    url: String,
    label: Option<String>,
    icon: Option<String>,
    primary: Option<bool>,
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// Load and validate. Only call when `discovery.found()`.
pub fn load(discovery: &Discovery) -> Result<Config> {
    let mut merged = toml::value::Table::new();

    for file in [discovery.main.as_ref(), discovery.local.as_ref()]
        .into_iter()
        .flatten()
    {
        let text = fs::read_to_string(file).ctx(format!("reading {}", file.display()))?;

        // Per-file pass: the only place a syntax or type error still knows
        // which file and which line it came from.
        toml::from_str::<RawRoot>(&text).map_err(|e| toml_error(file, &text, &e))?;

        let value: toml::Value = toml::from_str(&text).map_err(|e| toml_error(file, &text, &e))?;
        let table = match value {
            toml::Value::Table(t) => t,
            _ => bail!("{}: top level must be a table", file.display()),
        };
        merge_table(&mut merged, table);
    }

    let raw: RawRoot = toml::Value::Table(merged)
        .try_into()
        .map_err(|e: toml::de::Error| err!("{}: {e}", describe(discovery)))?;

    validate(raw, discovery)
}

/// SPEC §4.8's merge: tables merge key by key, everything else replaces. A
/// value that changes shape between the two files (a `names` list overlaid by a
/// `names` table) replaces, because there is no coherent way to merge them.
fn merge_table(base: &mut toml::value::Table, overlay: toml::value::Table) {
    for (k, v) in overlay {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge_table(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

fn describe(d: &Discovery) -> String {
    match (&d.main, &d.local) {
        (Some(_), Some(_)) => format!("{CONFIG_NAME} + {LOCAL_CONFIG_NAME}"),
        (Some(_), None) => CONFIG_NAME.to_string(),
        (None, Some(_)) => LOCAL_CONFIG_NAME.to_string(),
        (None, None) => CONFIG_NAME.to_string(),
    }
}

/// Turn a byte span into `file:line:col: message`, which is what SPEC §10 asks
/// a malformed-config notification to carry.
fn toml_error(file: &Path, text: &str, e: &toml::de::Error) -> crate::Error {
    let msg = e.message().trim().to_string();
    match e.span() {
        Some(span) => {
            let upto = &text[..span.start.min(text.len())];
            let line = upto.matches('\n').count() + 1;
            let col = upto
                .rsplit('\n')
                .next()
                .map(|l| l.chars().count())
                .unwrap_or(0)
                + 1;
            err!("{}:{line}:{col}: {msg}", file.display())
        }
        None => err!("{}: {msg}", file.display()),
    }
}

// ---------------------------------------------------------------------------
// Validation — SPEC §4.9, one message per rule
// ---------------------------------------------------------------------------

fn validate(raw: RawRoot, discovery: &Discovery) -> Result<Config> {
    let version = match raw.version {
        Some(toml::Value::Integer(1)) => 1u32,
        Some(other) => bail!(
            "version must be 1; got {}. A newer paddock will accept newer versions",
            render(&other)
        ),
        // Only ever legal when the committed file is absent: SPEC §4.8 makes
        // `version` optional in the local overlay alone.
        None if discovery.main.is_none() => 1,
        None => bail!("{CONFIG_NAME} is missing `version = 1`"),
    };

    let ports = validate_ports(raw.ports)?;
    let env = validate_env(raw.env)?;
    let links = validate_links(raw.links)?;
    let agent = validate_agent_defaults(raw.agent)?;
    let scripts = validate_scripts(raw.scripts, &agent, &discovery.root)?;
    let hooks = validate_hooks(raw.hooks, &discovery.root)?;
    let remote = validate_remote(raw.remote)?;

    // A name cannot be both a port and an `[env]` value: SPEC §4.3's reference
    // set would then have two answers for one `$NAME`, and whichever won would
    // be an implementation detail rather than a decision the repo made.
    for k in env.keys() {
        if ports.names.contains_key(k) {
            bail!("{k} is declared as both a port name and an [env] key; pick one");
        }
    }

    Ok(Config {
        version,
        ports,
        env,
        links,
        scripts,
        agent,
        hooks,
        remote,
        local_tracked: discovery
            .local
            .as_ref()
            .map(|p| is_tracked(&discovery.root, p))
            .unwrap_or(false),
        discovery: discovery.clone(),
    })
}

fn validate_ports(raw: Option<RawPorts>) -> Result<Ports> {
    let Some(raw) = raw else {
        // No `[ports]` at all still gets a block, so the SPEC §6 ABI is total
        // and `paddock.status` has something to report. One port is the
        // cheapest thing that keeps every downstream path uniform.
        return Ok(Ports {
            block_size: 1,
            names: IndexMap::new(),
            range: Range {
                start: DEFAULT_RANGE_START,
                end: DEFAULT_RANGE_END,
            },
        });
    };

    let explicit_size = raw
        .block_size
        .as_ref()
        .map(|v| int(v, "[ports] block_size"))
        .transpose()?;

    let mut names: IndexMap<String, u16> = IndexMap::new();
    let mut inferred_size: Option<i64> = None;

    match raw.names {
        Some(toml::Value::Array(list)) => {
            for (i, item) in list.iter().enumerate() {
                let toml::Value::String(name) = item else {
                    bail!(
                        "[ports] names must be a list of strings; entry {i} is {}",
                        render(item)
                    );
                };
                check_var_name(name, "[ports] names")?;
                if names.insert(name.clone(), i as u16).is_some() {
                    bail!("[ports] names lists {name} twice");
                }
            }
            inferred_size = Some(list.len() as i64);
        }
        Some(toml::Value::Table(map)) => {
            let mut by_offset: IndexMap<u16, String> = IndexMap::new();
            for (name, v) in map {
                check_var_name(&name, "[ports.names]")?;
                let off = int(&v, &format!("[ports.names] {name}"))?;
                if off < 0 {
                    bail!("[ports.names] {name} = {off}: offsets start at 0");
                }
                let off = u16::try_from(off)
                    .map_err(|_| err!("[ports.names] {name} = {off} is out of range"))?;
                if let Some(other) = by_offset.insert(off, name.clone()) {
                    bail!("[ports.names] {other} and {name} both use offset {off}");
                }
                names.insert(name, off);
            }
            if explicit_size.is_none() {
                bail!(
                    "[ports] needs an explicit block_size when [ports.names] is a table; \
                     the list form infers it from position instead"
                );
            }
        }
        Some(other) => bail!(
            "[ports] names must be a list of names or a table of name = offset; got {}",
            render(&other)
        ),
        None => {}
    }

    let block_size = explicit_size.or(inferred_size).unwrap_or(1);
    if block_size < 1 {
        bail!("[ports] block_size must be at least 1; got {block_size}");
    }
    let block_size = u16::try_from(block_size)
        .map_err(|_| err!("[ports] block_size = {block_size} is far too large"))?;

    for (name, off) in &names {
        if *off >= block_size {
            bail!(
                "[ports.names] {name} = {off} falls outside block_size = {block_size}; \
                 offsets run 0..{}",
                block_size - 1
            );
        }
    }

    let range = match raw.range {
        Some(r) => {
            let start = int(&r.start, "[ports] range.start")?;
            let end = int(&r.end, "[ports] range.end")?;
            if start < 1024 {
                bail!(
                    "[ports] range.start must be at least 1024; got {start}. \
                     Binding a privileged port fails with EACCES, which paddock reads \
                     conservatively as busy — so a low range reports \"range exhausted\" \
                     for what is really a permissions problem"
                );
            }
            if end > 65535 {
                bail!("[ports] range.end must be at most 65535; got {end}");
            }
            if end < start {
                bail!("[ports] range.end ({end}) is below range.start ({start})");
            }
            Range {
                start: start as u16,
                end: end as u16,
            }
        }
        None => Range {
            start: DEFAULT_RANGE_START,
            end: DEFAULT_RANGE_END,
        },
    };

    if (range.end as u32 - range.start as u32 + 1) < block_size as u32 {
        bail!(
            "[ports] range {}-{} is too small for block_size = {block_size}",
            range.start,
            range.end
        );
    }

    Ok(Ports {
        block_size,
        names,
        range,
    })
}

fn validate_env(raw: Option<IndexMap<String, toml::Value>>) -> Result<IndexMap<String, String>> {
    let mut out = IndexMap::new();
    for (k, v) in raw.unwrap_or_default() {
        check_var_name(&k, "[env]")?;
        match v {
            toml::Value::String(s) => {
                out.insert(k, s);
            }
            other => bail!(
                "[env] {k} must be a string; got {}. Quote it: {k} = \"{}\"",
                render(&other),
                render_bare(&other)
            ),
        }
    }
    Ok(out)
}

fn validate_links(raw: Option<IndexMap<String, toml::Value>>) -> Result<Links> {
    let mut links = Links::default();
    let mut primary_seen: Option<String> = None;

    for (key, value) in raw.unwrap_or_default() {
        if key == "open" {
            let toml::Value::String(s) = &value else {
                bail!("[links] open must be a string; got {}", render(&value));
            };
            links.open = OpenMode::parse(s)?;
            continue;
        }

        let link = match value {
            toml::Value::String(url) => Link {
                url,
                label: key.clone(),
                icon: None,
                primary: false,
            },
            toml::Value::Table(_) => {
                let r: RawLink = value
                    .try_into()
                    .map_err(|e: toml::de::Error| err!("[links] {key}: {e}"))?;
                Link {
                    url: r.url,
                    label: r.label.unwrap_or_else(|| key.clone()),
                    icon: r.icon,
                    primary: r.primary.unwrap_or(false),
                }
            }
            other => bail!(
                "[links] {key} must be a url string or a table; got {}",
                render(&other)
            ),
        };

        // Interpolation can compose a url from parts, so the scheme can only be
        // judged once the template has no references left. Characters that can
        // make a rendered url open somewhere else are rejected right here,
        // whatever the shape (SPEC §7.6).
        crate::links::guard_url_chars(&link.url).map_err(|e| err!("[links] {key}: {e}"))?;
        if !link.url.contains('$') {
            crate::links::guard_url(&link.url).map_err(|e| err!("[links] {key}: {e}"))?;
        }

        if link.primary {
            if let Some(other) = &primary_seen {
                bail!("[links] {other} and {key} are both primary; at most one may be");
            }
            primary_seen = Some(key.clone());
        }
        links.entries.insert(key, link);
    }

    if links.entries.contains_key("open") {
        // Unreachable via the loop above, kept as a guard if the shape changes.
        bail!(
            "[links] cannot contain a link named `open`; it is the name of the open-mode setting"
        );
    }

    Ok(links)
}

fn validate_agent_defaults(raw: Option<RawAgent>) -> Result<AgentDefaults> {
    let Some(raw) = raw else {
        return Ok(AgentDefaults::default());
    };
    if let Some(k) = &raw.kind {
        check_agent_kind(k, "[agent] kind")?;
    }
    Ok(AgentDefaults {
        kind: raw.kind,
        args: raw.args.unwrap_or_default(),
        send: raw.send.as_deref().map(Send::parse).transpose()?,
    })
}

fn validate_scripts(
    raw: Option<IndexMap<String, toml::Value>>,
    defaults: &AgentDefaults,
    root: &Path,
) -> Result<IndexMap<String, Script>> {
    let raw = raw.unwrap_or_default();
    let mut scripts: IndexMap<String, Script> = IndexMap::new();
    let mut explicit: IndexMap<String, u8> = IndexMap::new();

    for (name, value) in raw {
        if name.trim().is_empty() {
            bail!("[scripts] has an entry with an empty name");
        }
        let r: RawScript = match value {
            toml::Value::String(cmd) => RawScript {
                command: Some(cmd),
                prompt: None,
                prompt_file: None,
                label: None,
                icon: None,
                placement: None,
                slot: None,
                agent: None,
                args: None,
                target: None,
                send: None,
                send_timeout_ms: None,
            },
            toml::Value::Table(_) => value
                .try_into()
                .map_err(|e: toml::de::Error| err!("[scripts] {name}: {e}"))?,
            other => bail!(
                "[scripts] {name} must be a command string or a table; got {}",
                render(&other)
            ),
        };

        let forms = [
            r.command.is_some().then_some("command"),
            r.prompt.is_some().then_some("prompt"),
            r.prompt_file.is_some().then_some("prompt_file"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

        let body = match forms.as_slice() {
            [] => bail!("[scripts] {name} needs one of command, prompt, or prompt_file"),
            [_, ..] if forms.len() > 1 => bail!(
                "[scripts] {name} sets {}; an entry has exactly one of command, prompt, or prompt_file",
                forms.join(" and ")
            ),
            ["command"] => {
                let cmd = r.command.clone().unwrap();
                if cmd.trim().is_empty() {
                    bail!("[scripts] {name} has an empty command");
                }
                if let Some(key) = [
                    r.agent.is_some().then_some("agent"),
                    r.args.is_some().then_some("args"),
                    r.target.is_some().then_some("target"),
                    r.send.is_some().then_some("send"),
                    r.send_timeout_ms.is_some().then_some("send_timeout_ms"),
                ]
                .into_iter()
                .flatten()
                .next()
                {
                    bail!("[scripts] {name} sets {key}, which only applies to prompt entries");
                }
                Body::Command(cmd)
            }
            _ => {
                let prompt = match (&r.prompt, &r.prompt_file) {
                    (Some(p), None) => {
                        if p.trim().is_empty() {
                            bail!("[scripts] {name} has an empty prompt");
                        }
                        PromptSource::Inline(p.clone())
                    }
                    (None, Some(f)) => {
                        let path = root.join(f);
                        // SPEC §4.9: a missing prompt_file is an error at load,
                        // not a silent skip — same rule as a missing hook.
                        if !path.is_file() {
                            bail!(
                                "[scripts] {name}: prompt_file {f} does not exist \
                                 (looked at {})",
                                path.display()
                            );
                        }
                        fs::read(&path).map_err(|e| {
                            err!("[scripts] {name}: prompt_file {f} is unreadable: {e}")
                        })?;
                        PromptSource::File(path)
                    }
                    _ => unreachable!("exactly-one-form checked above"),
                };

                let kind = r
                    .agent
                    .clone()
                    .or_else(|| defaults.kind.clone())
                    .ok_or_else(|| {
                        err!(
                            "[scripts] {name} is a prompt but no agent harness is set; \
                             add `agent = \"claude\"` to the entry or `[agent] kind = \"claude\"`"
                        )
                    })?;
                check_agent_kind(&kind, &format!("[scripts] {name}: agent"))?;

                let target = match r.target.as_deref() {
                    None | Some("new") => Target::New,
                    Some("focused") => Target::Focused,
                    Some(other) => bail!(
                        "[scripts] {name}: target must be \"new\" or \"focused\"; got {other:?}"
                    ),
                };
                let send = match r.send.as_deref() {
                    Some(s) => Send::parse(s).map_err(|e| err!("[scripts] {name}: {e}"))?,
                    None => defaults.send.unwrap_or(Send::WhenIdle),
                };
                let send_timeout_ms = match &r.send_timeout_ms {
                    Some(v) => {
                        let n = int(v, &format!("[scripts] {name}: send_timeout_ms"))?;
                        if n <= 0 {
                            bail!("[scripts] {name}: send_timeout_ms must be positive");
                        }
                        n as u64
                    }
                    None => DEFAULT_SEND_TIMEOUT_MS,
                };

                Body::Agent(AgentScript {
                    prompt,
                    kind,
                    args: r.args.clone().unwrap_or_else(|| defaults.args.clone()),
                    target,
                    send,
                    send_timeout_ms,
                })
            }
        };

        let slot = match &r.slot {
            Some(v) => {
                let n = int(v, &format!("[scripts] {name}: slot"))?;
                if !(1..=9).contains(&n) {
                    bail!("[scripts] {name}: slot must be between 1 and 9; got {n}");
                }
                let n = n as u8;
                if let Some((other, _)) = explicit.iter().find(|(_, v)| **v == n) {
                    bail!("[scripts] {other} and {name} both claim slot {n}");
                }
                explicit.insert(name.clone(), n);
                Some(n)
            }
            None => None,
        };

        let placement = match &r.placement {
            Some(p) => Placement::parse(p).map_err(|e| err!("[scripts] {name}: {e}"))?,
            None => Placement::Split,
        };
        // Herdr opens overlay and popup panes against the active pane and
        // answers without naming the pane it made — measured against 0.8.0 — and
        // `agent start` takes a pane id. A prompt in one of those placements
        // could never be delivered, so it is rejected here rather than failing
        // the first time someone presses the key.
        if matches!(placement, Placement::Overlay | Placement::Popup)
            && matches!(body, Body::Agent(_))
        {
            bail!(
                "[scripts] {name}: placement = \"{}\" cannot carry a prompt. Herdr opens \
                 overlay and popup panes without naming them, and starting an agent needs \
                 the pane's id — use \"split\", \"tab\", or \"zoomed\"",
                placement.as_str()
            );
        }

        scripts.insert(
            name.clone(),
            Script {
                label: r.label.unwrap_or_else(|| name.clone()),
                icon: r.icon,
                placement,
                slot,
                body,
                name,
            },
        );
    }

    assign_slots(&mut scripts);
    Ok(scripts)
}

/// SPEC §4.9's two-pass rule. Explicit slots are already claimed; the rest take
/// the lowest slot still free, in document order. A one-pass "default to file
/// position" rule collides silently, which is the bug this shape exists to
/// prevent.
fn assign_slots(scripts: &mut IndexMap<String, Script>) {
    let taken: Vec<u8> = scripts.values().filter_map(|s| s.slot).collect();
    let mut next = 1u8;
    for s in scripts.values_mut() {
        if s.slot.is_some() {
            continue;
        }
        while next <= 9 && taken.contains(&next) {
            next += 1;
        }
        if next > 9 {
            // Reachable only through the `paddock.run` picker (SPEC §4.9).
            s.slot = None;
            continue;
        }
        s.slot = Some(next);
        next += 1;
    }
}

fn validate_hooks(raw: Option<RawHooks>, root: &Path) -> Result<Hooks> {
    let Some(raw) = raw else {
        return Ok(Hooks::default());
    };

    let resolve = |declared: Option<String>, which: &str| -> Result<Option<PathBuf>> {
        let Some(rel) = declared else {
            return Ok(None);
        };
        let path = root.join(&rel);
        if !path.is_file() {
            bail!(
                "[hooks] {which} = {rel:?} does not exist (looked at {})",
                path.display()
            );
        }
        if !is_executable(&path) {
            bail!(
                "[hooks] {which} = {rel:?} is not executable; run `chmod +x {rel}`. \
                 paddock runs it directly, so it needs its own execute bit and a shebang"
            );
        }
        Ok(Some(path))
    };

    let setup = resolve(raw.setup, "setup")?;
    let reopen = match raw.reopen {
        Some(r) => resolve(Some(r), "reopen")?,
        // SPEC §4.6: reopen defaults to setup.
        None => setup.clone(),
    };
    let teardown = resolve(raw.teardown, "teardown")?;

    let timeout_ms = match &raw.timeout_ms {
        Some(v) => {
            let n = int(v, "[hooks] timeout_ms")?;
            if n <= 0 {
                bail!("[hooks] timeout_ms must be positive; got {n}");
            }
            n as u64
        }
        None => DEFAULT_HOOK_TIMEOUT_MS,
    };

    Ok(Hooks {
        setup,
        reopen,
        teardown,
        timeout_ms,
    })
}

fn validate_remote(raw: Option<RawRemote>) -> Result<Remote> {
    let Some(raw) = raw else {
        return Ok(Remote::default());
    };
    if let Some(h) = &raw.host {
        crate::links::guard_ssh_host(h).map_err(|e| err!("[remote] host: {e}"))?;
    }
    Ok(Remote { host: raw.host })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn int(v: &toml::Value, what: &str) -> Result<i64> {
    match v {
        toml::Value::Integer(i) => Ok(*i),
        other => bail!("{what} must be an integer; got {}", render(other)),
    }
}

/// Environment variable names have to survive being exported to a shell, so the
/// rule is the POSIX one rather than anything looser.
fn check_var_name(name: &str, what: &str) -> Result<()> {
    let mut chars = name.chars();
    let ok = match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    };
    if !ok {
        bail!(
            "{what} {name:?} is not a usable variable name; \
             use letters, digits and underscores, starting with a letter or underscore"
        );
    }
    if name.starts_with("PADDOCK_") {
        bail!("{what} {name:?} is reserved; PADDOCK_* names are set by paddock itself (SPEC §6)");
    }
    Ok(())
}

fn check_agent_kind(kind: &str, what: &str) -> Result<()> {
    if !AGENT_KINDS.contains(&kind) {
        bail!(
            "{what} {kind:?} is not a Herdr harness; one of: {}",
            AGENT_KINDS.join(", ")
        );
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_p: &Path) -> bool {
    true
}

/// SPEC §4.8 warns when the untracked overlay turns out to be committed. Git's
/// absence, or a directory that is not a repository, is not a warning.
fn is_tracked(root: &Path, file: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("ls-files")
        .arg("--error-unmatch")
        .arg(file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn render(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => format!("the string {s:?}"),
        toml::Value::Integer(i) => format!("the integer {i}"),
        toml::Value::Float(f) => format!("the float {f}"),
        toml::Value::Boolean(b) => format!("the boolean {b}"),
        toml::Value::Array(_) => "an array".into(),
        toml::Value::Table(_) => "a table".into(),
        toml::Value::Datetime(d) => format!("the datetime {d}"),
    }
}

fn render_bare(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => f.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        other => render(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Repo {
            let d =
                std::env::temp_dir().join(format!("paddock-cfg-{}", crate::util::unique_token()));
            fs::create_dir_all(&d).unwrap();
            Repo(d)
        }
        fn write(&self, name: &str, body: &str) -> &Repo {
            fs::write(self.0.join(name), body).unwrap();
            self
        }
        fn exec(&self, rel: &str, body: &str) -> &Repo {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            self
        }
        fn discovery(&self) -> Discovery {
            Discovery::at(&self.0)
        }
        fn load(&self) -> Result<Config> {
            load(&self.discovery())
        }
        fn err(&self) -> String {
            self.load().unwrap_err().to_string()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn neither_file_means_not_found() {
        let r = Repo::new();
        assert!(!r.discovery().found());
        assert_eq!(r.discovery().looked_at().len(), 2);
    }

    #[test]
    fn either_file_alone_activates_paddock() {
        let a = Repo::new();
        a.write(CONFIG_NAME, "version = 1\n");
        assert!(a.discovery().found());
        assert!(a.load().is_ok());

        // SPEC §4.8: adopting paddock without committing anything has to work,
        // and `version` is optional when the committed file is absent.
        let b = Repo::new();
        b.write(LOCAL_CONFIG_NAME, "[ports]\nnames = [\"WEB_PORT\"]\n");
        assert!(b.discovery().found());
        let cfg = b.load().unwrap();
        assert_eq!(cfg.ports.block_size, 1);
        assert!(cfg.ports.names.contains_key("WEB_PORT"));
    }

    #[test]
    fn list_form_infers_block_size_from_position() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nnames = [\"WEB_PORT\", \"API_PORT\"]\n",
        );
        let c = r.load().unwrap();
        assert_eq!(c.ports.block_size, 2);
        assert_eq!(c.ports.names["WEB_PORT"], 0);
        assert_eq!(c.ports.names["API_PORT"], 1);
        assert_eq!(
            c.ports.range,
            Range {
                start: 3100,
                end: 3990
            }
        );
    }

    #[test]
    fn map_form_requires_an_explicit_block_size() {
        let r = Repo::new();
        r.write(CONFIG_NAME, "version = 1\n[ports.names]\nWEB_PORT = 0\n");
        assert!(r.err().contains("explicit block_size"));
    }

    #[test]
    fn map_form_rejects_duplicate_offsets_and_out_of_block_offsets() {
        let a = Repo::new();
        a.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nblock_size = 4\n[ports.names]\nA_PORT = 1\nB_PORT = 1\n",
        );
        assert!(a.err().contains("both use offset 1"));

        let b = Repo::new();
        b.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nblock_size = 2\n[ports.names]\nA_PORT = 5\n",
        );
        assert!(b.err().contains("outside block_size"));
    }

    #[test]
    fn reserved_is_documentation_and_never_becomes_a_port_name() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nblock_size = 10\nreserved = { \"2-7\" = \"supabase\" }\n[ports.names]\nWEB_PORT = 0\n",
        );
        let c = r.load().unwrap();
        assert_eq!(c.ports.names.len(), 1);
    }

    #[test]
    fn range_rules_each_have_their_own_message() {
        let a = Repo::new();
        a.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nrange = { start = 80, end = 900 }\n",
        );
        assert!(a.err().contains("at least 1024"));

        let b = Repo::new();
        b.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nrange = { start = 3000, end = 70000 }\n",
        );
        assert!(b.err().contains("at most 65535"));

        let c = Repo::new();
        c.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nblock_size = 10\nrange = { start = 3000, end = 3004 }\n[ports.names]\nA_PORT = 0\n",
        );
        assert!(c.err().contains("too small for block_size"));
    }

    #[test]
    fn version_must_be_one() {
        let r = Repo::new();
        r.write(CONFIG_NAME, "version = 2\n");
        assert!(r.err().contains("version must be 1"));

        let m = Repo::new();
        m.write(CONFIG_NAME, "[ports]\nnames = [\"A_PORT\"]\n");
        assert!(m.err().contains("missing `version = 1`"));
    }

    #[test]
    fn a_syntax_error_names_the_file_and_the_line() {
        let r = Repo::new();
        r.write(CONFIG_NAME, "version = 1\n[ports\nnames = []\n");
        let e = r.err();
        assert!(e.contains(CONFIG_NAME), "{e}");
        assert!(e.contains(":2:"), "{e}");
    }

    #[test]
    fn env_values_must_be_strings_and_the_message_shows_the_fix() {
        let r = Repo::new();
        r.write(CONFIG_NAME, "version = 1\n[env]\nPORT = 3000\n");
        let e = r.err();
        assert!(e.contains("must be a string"), "{e}");
        assert!(e.contains("PORT = \"3000\""), "{e}");
    }

    #[test]
    fn paddock_prefixed_names_are_reserved() {
        let r = Repo::new();
        r.write(CONFIG_NAME, "version = 1\n[env]\nPADDOCK_ID = \"nope\"\n");
        assert!(r.err().contains("reserved"));
    }

    #[test]
    fn merge_is_tables_key_by_key_scalars_replace_arrays_whole() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nnames = [\"WEB_PORT\", \"API_PORT\"]\nrange = { start = 3100, end = 3990 }\n[env]\nNODE_ENV = \"development\"\nSHARED = \"base\"\n",
        );
        r.write(
            LOCAL_CONFIG_NAME,
            "[ports]\nrange = { start = 4200, end = 4600 }\n[env]\nSHARED = \"local\"\nOPENAI_API_KEY = \"sk-x\"\n",
        );
        let c = r.load().unwrap();
        // Table merged key by key: NODE_ENV survived, SHARED replaced, the new key landed.
        assert_eq!(c.env["NODE_ENV"], "development");
        assert_eq!(c.env["SHARED"], "local");
        assert_eq!(c.env["OPENAI_API_KEY"], "sk-x");
        // Scalars inside a merged sub-table replace.
        assert_eq!(
            c.ports.range,
            Range {
                start: 4200,
                end: 4600
            }
        );
        // The array was not overlaid, so it is untouched.
        assert_eq!(c.ports.block_size, 2);
    }

    #[test]
    fn an_overlaid_array_replaces_whole_rather_than_appending() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[ports]\nnames = [\"A_PORT\", \"B_PORT\", \"C_PORT\"]\n",
        );
        r.write(LOCAL_CONFIG_NAME, "[ports]\nnames = [\"Z_PORT\"]\n");
        let c = r.load().unwrap();
        assert_eq!(c.ports.names.len(), 1);
        assert_eq!(c.ports.block_size, 1);
        assert!(c.ports.names.contains_key("Z_PORT"));
    }

    #[test]
    fn a_bare_string_script_is_shorthand_for_a_command() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[scripts]\nlint = \"pnpm lint\"\n",
        );
        let c = r.load().unwrap();
        let s = &c.scripts["lint"];
        assert_eq!(s.label, "lint");
        assert_eq!(s.placement, Placement::Split);
        assert!(matches!(&s.body, Body::Command(c) if c == "pnpm lint"));
    }

    #[test]
    fn a_script_has_exactly_one_of_command_prompt_or_prompt_file() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[agent]\nkind = \"claude\"\n[scripts]\nx = { command = \"a\", prompt = \"b\" }\n",
        );
        let e = r.err();
        assert!(e.contains("exactly one"), "{e}");

        let n = Repo::new();
        n.write(
            CONFIG_NAME,
            "version = 1\n[scripts]\nx = { icon = \"z\" }\n",
        );
        assert!(n.err().contains("needs one of"));
    }

    #[test]
    fn slots_are_assigned_in_two_passes_so_an_explicit_slot_never_collides() {
        // SPEC §4.9's exact counter-example: `dev` first with no slot, then a
        // later entry claiming slot 1. A one-pass rule gives paddock.1 two
        // candidates.
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[scripts]\ndev = \"a\"\ntest = \"b\"\ndeploy = { command = \"c\", slot = 1 }\n",
        );
        let c = r.load().unwrap();
        assert_eq!(c.scripts["deploy"].slot, Some(1));
        assert_eq!(c.scripts["dev"].slot, Some(2));
        assert_eq!(c.scripts["test"].slot, Some(3));
        let mut slots: Vec<_> = c.scripts.values().filter_map(|s| s.slot).collect();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), 3);
    }

    #[test]
    fn entries_past_nine_get_no_slot_and_stay_picker_only() {
        let mut body = String::from("version = 1\n[scripts]\n");
        for i in 0..12 {
            body.push_str(&format!("s{i} = \"cmd{i}\"\n"));
        }
        let r = Repo::new();
        r.write(CONFIG_NAME, &body);
        let c = r.load().unwrap();
        assert_eq!(c.scripts["s8"].slot, Some(9));
        assert_eq!(c.scripts["s9"].slot, None);
        assert_eq!(c.scripts.len(), 12);
    }

    #[test]
    fn two_explicit_slots_may_not_collide() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[scripts]\na = { command = \"x\", slot = 3 }\nb = { command = \"y\", slot = 3 }\n",
        );
        assert!(r.err().contains("both claim slot 3"));
    }

    #[test]
    fn prompt_entries_inherit_agent_defaults_and_reject_unknown_harnesses() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[agent]\nkind = \"claude\"\nargs = [\"--model\", \"opus\"]\nsend = \"now\"\n[scripts]\nmerge = { prompt = \"go\" }\nnudge = { prompt = \"stop\", target = \"focused\", send = \"when-idle\" }\n",
        );
        let c = r.load().unwrap();
        let Body::Agent(a) = &c.scripts["merge"].body else {
            panic!("expected agent")
        };
        assert_eq!(a.kind, "claude");
        assert_eq!(a.args, vec!["--model", "opus"]);
        assert_eq!(a.send, Send::Now);
        assert_eq!(a.target, Target::New);
        assert_eq!(a.send_timeout_ms, DEFAULT_SEND_TIMEOUT_MS);
        let Body::Agent(n) = &c.scripts["nudge"].body else {
            panic!("expected agent")
        };
        assert_eq!(n.send, Send::WhenIdle);
        assert_eq!(n.target, Target::Focused);

        let bad = Repo::new();
        bad.write(
            CONFIG_NAME,
            "version = 1\n[scripts]\nx = { prompt = \"a\", agent = \"gpt\" }\n",
        );
        assert!(bad.err().contains("not a Herdr harness"));
    }

    #[test]
    fn a_prompt_without_any_harness_says_what_to_add() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[scripts]\nx = { prompt = \"hi\" }\n",
        );
        let e = r.err();
        assert!(e.contains("[agent] kind"), "{e}");
    }

    #[test]
    fn a_missing_prompt_file_is_an_error_not_a_silent_skip() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[agent]\nkind = \"claude\"\n[scripts]\nm = { prompt_file = \".claude/commands/merge.md\" }\n",
        );
        assert!(r.err().contains("does not exist"));

        r.exec(".claude/commands/merge.md", "merge $ARGUMENTS\n");
        let c = r.load().unwrap();
        let Body::Agent(a) = &c.scripts["m"].body else {
            panic!()
        };
        assert!(matches!(&a.prompt, PromptSource::File(_)));
    }

    #[test]
    fn command_entries_reject_agent_only_keys() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[scripts]\nx = { command = \"a\", send = \"now\" }\n",
        );
        assert!(r.err().contains("only applies to prompt entries"));
    }

    #[test]
    fn links_shorthand_primary_and_the_reserved_open_name() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[links]\nopen = \"print\"\ndashboard = { url = \"http://localhost:3000\", primary = true }\nstudio = \"http://localhost:3001\"\n",
        );
        let c = r.load().unwrap();
        assert_eq!(c.links.open, OpenMode::Print);
        assert_eq!(c.links.entries["studio"].label, "studio");
        assert_eq!(c.links.primary().unwrap().0, "dashboard");

        let two = Repo::new();
        two.write(
            CONFIG_NAME,
            "version = 1\n[links]\na = { url = \"http://a.test\", primary = true }\nb = { url = \"http://b.test\", primary = true }\n",
        );
        assert!(two.err().contains("both primary"));

        let bad = Repo::new();
        bad.write(CONFIG_NAME, "version = 1\n[links]\nopen = \"nope\"\n");
        assert!(bad.err().contains("auto"));
    }

    #[test]
    fn an_interpolated_url_defers_its_scheme_check_but_never_its_character_check() {
        let ok = Repo::new();
        ok.write(CONFIG_NAME, "version = 1\n[links]\nd = \"$WEB_URL\"\n");
        assert!(ok.load().is_ok());

        let literal = Repo::new();
        literal.write(
            CONFIG_NAME,
            "version = 1\n[links]\nd = \"javascript:alert(1)\"\n",
        );
        assert!(literal.err().contains("http"));

        let bidi = Repo::new();
        bidi.write(
            CONFIG_NAME,
            "version = 1\n[links]\nd = \"http://safe.test/\u{202e}x\"\n",
        );
        assert!(bidi.load().is_err());
    }

    #[test]
    fn hooks_default_reopen_to_setup_and_reject_a_non_executable_script() {
        let r = Repo::new();
        r.exec("scripts/paddock/setup.sh", "#!/bin/sh\n");
        r.write(
            CONFIG_NAME,
            "version = 1\n[hooks]\nsetup = \"scripts/paddock/setup.sh\"\n",
        );
        let c = r.load().unwrap();
        assert_eq!(c.hooks.reopen, c.hooks.setup);
        assert_eq!(c.hooks.timeout_ms, DEFAULT_HOOK_TIMEOUT_MS);

        let missing = Repo::new();
        missing.write(CONFIG_NAME, "version = 1\n[hooks]\nsetup = \"nope.sh\"\n");
        assert!(missing.err().contains("does not exist"));

        #[cfg(unix)]
        {
            let noexec = Repo::new();
            noexec.write("plain.sh", "#!/bin/sh\n");
            noexec.write(CONFIG_NAME, "version = 1\n[hooks]\nsetup = \"plain.sh\"\n");
            assert!(noexec.err().contains("chmod +x"));
        }
    }

    #[test]
    fn remote_host_is_guarded_because_it_reaches_a_command_line() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n[remote]\nhost = \"x; rm -rf ~\"\n",
        );
        assert!(r.err().contains("[remote] host"));

        let ok = Repo::new();
        ok.write(
            CONFIG_NAME,
            "version = 1\n[remote]\nhost = \"you@server\"\n",
        );
        assert_eq!(
            ok.load().unwrap().remote.host.as_deref(),
            Some("you@server")
        );
    }

    #[test]
    fn an_unknown_key_is_reported_rather_than_ignored() {
        let r = Repo::new();
        r.write(CONFIG_NAME, "version = 1\n[ports]\nblocksize = 4\n");
        let e = r.err();
        assert!(e.contains("blocksize"), "{e}");
    }

    #[test]
    fn the_readme_quickstart_loads() {
        let r = Repo::new();
        r.write(
            CONFIG_NAME,
            "version = 1\n\n[ports]\nnames = [\"WEB_PORT\", \"API_PORT\"]\n\n[env]\nWEB_URL = \"http://localhost:$WEB_PORT\"\n\n[scripts]\ndev = \"pnpm dev\"\n",
        );
        let c = r.load().unwrap();
        assert_eq!(c.ports.block_size, 2);
        assert_eq!(c.env["WEB_URL"], "http://localhost:$WEB_PORT");
        assert_eq!(c.scripts["dev"].slot, Some(1));
    }
}
