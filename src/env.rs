//! SPEC §4.3's interpolation and SPEC §6's environment contract.
//!
//! Pure by construction: config plus a port block in, a variable map out.
//! Nothing here spawns a process or touches the network, which is what makes
//! the rules that actually bite — dependency ordering, cycles, undefined
//! references, the ambient environment staying out of scope — cheap to test.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::alloc::Block;
use crate::config::{Config, Link};
use crate::error::Result;
use crate::{bail, err};

/// The variables that describe one lifecycle event rather than the checkout.
/// Everything else in the set stays true for as long as the block is allocated,
/// but these three are true only for the length of a hook — and `.paddock/env.sh`
/// is written once at setup and then sourced by every shell in that worktree for
/// days (SPEC §7.4), which would tell an ordinary terminal it is a `created` hook
/// and hand it a workspace id that closed long ago. The shim file carries them
/// empty rather than omitting them, so a script written against the §6 ABI still
/// reads them under `set -u`, and so a value inherited from an ancestor process
/// is cleared rather than left standing.
const LIFECYCLE_ONLY: [&str; 3] = ["PADDOCK_EVENT", "PADDOCK_WORKSPACE_ID", "PADDOCK_FORCED"];

/// Everything SPEC §6 says a hook receives beyond the repo's own names.
#[derive(Debug, Clone)]
pub struct Facts {
    /// `created` | `opened` | `removed`, or `""` for an action.
    pub event: String,
    pub worktree: PathBuf,
    pub primary: PathBuf,
    /// May be empty: a detached HEAD has no branch (SPEC §2.2).
    pub branch: String,
    pub repo_key: String,
    pub id: String,
    /// May be empty on `removed` (SPEC §2.2).
    pub workspace_id: String,
    pub block: Block,
    pub forced: bool,
}

/// The resolved variable set, in the order it should be presented: the
/// `PADDOCK_*` contract first, then the repo's port names, then `[env]`.
#[derive(Debug, Clone)]
pub struct Environment {
    vars: IndexMap<String, String>,
    seed_count: usize,
}

impl Environment {
    pub fn build(cfg: &Config, facts: &Facts) -> Result<Environment> {
        let mut seeds = IndexMap::new();

        seeds.insert("PADDOCK_EVENT".into(), facts.event.clone());
        seeds.insert(
            "PADDOCK_WORKTREE".into(),
            facts.worktree.display().to_string(),
        );
        seeds.insert(
            "PADDOCK_PRIMARY".into(),
            facts.primary.display().to_string(),
        );
        seeds.insert("PADDOCK_BRANCH".into(), facts.branch.clone());
        seeds.insert("PADDOCK_REPO_KEY".into(), facts.repo_key.clone());
        seeds.insert("PADDOCK_ID".into(), facts.id.clone());
        seeds.insert("PADDOCK_WORKSPACE_ID".into(), facts.workspace_id.clone());
        seeds.insert("PADDOCK_PORT_BASE".into(), facts.block.base.to_string());
        seeds.insert("PADDOCK_PORT_COUNT".into(), facts.block.size.to_string());
        seeds.insert(
            "PADDOCK_PORTS".into(),
            facts
                .block
                .ports()
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(","),
        );
        seeds.insert(
            "PADDOCK_FORCED".into(),
            if facts.forced {
                "1".into()
            } else {
                String::new()
            },
        );

        for (name, offset) in &cfg.ports.names {
            let port = facts
                .block
                .base
                .checked_add(*offset)
                .ok_or_else(|| err!("port {name} at offset {offset} overflows past 65535"))?;
            seeds.insert(name.clone(), port.to_string());
        }

        let seed_count = seeds.len();
        let vars = resolve(&cfg.env, seeds)?;
        Ok(Environment { vars, seed_count })
    }

    pub fn vars(&self) -> &IndexMap<String, String> {
        &self.vars
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// The `PADDOCK_*` and port variables, without the repo's `[env]`. Used by
    /// `paddock.status` to show the contract separately from the repo's values.
    pub fn seeds(&self) -> impl Iterator<Item = (&String, &String)> {
        self.vars.iter().take(self.seed_count)
    }

    /// Interpolate an arbitrary template — a `[links]` url or an inline
    /// `prompt` — against the resolved set (SPEC §4.3).
    pub fn interpolate(&self, template: &str) -> Result<String> {
        interpolate(template, &self.vars)
    }

    /// Every `[links]` entry with its url resolved and re-guarded. SPEC §7.6
    /// requires the guard at open time as well as at load time, because
    /// interpolation can compose a url from parts.
    pub fn links(&self, cfg: &Config) -> Result<Vec<ResolvedLink>> {
        let mut out = Vec::new();
        for (name, link) in &cfg.links.entries {
            let url = self
                .interpolate(&link.url)
                .map_err(|e| err!("[links] {name}: {e}"))?;
            crate::links::guard_url(&url).map_err(|e| err!("[links] {name}: {e}"))?;
            out.push(ResolvedLink {
                name: name.clone(),
                port: named_port(&url),
                url,
                label: link.label.clone(),
                icon: link.icon.clone(),
                primary: link.primary,
            });
        }
        Ok(out)
    }

    /// `export NAME='value'` lines for the SPEC §7.4 shell shim. Single quotes
    /// with the `'\''` dance is the only form that survives arbitrary bytes,
    /// which matters because these values can be secrets from
    /// `.paddock.local.toml`.
    pub fn to_shell(&self) -> String {
        let mut s = String::new();
        s.push_str(
            "# Written by paddock. Do not edit; it is rewritten on every setup and reopen.\n",
        );
        s.push_str("# Sourced by the optional shell shim documented in the paddock README.\n");
        for (k, v) in &self.vars {
            let v = if LIFECYCLE_ONLY.contains(&k.as_str()) {
                ""
            } else {
                v.as_str()
            };
            let _ = writeln!(s, "export {k}='{}'", v.replace('\'', r"'\''"));
        }
        s
    }
}

/// A `[links]` entry whose url is resolved — interpolated where it had
/// references, and guarded either way — which is the only shape in which a url
/// reaches SPEC §7.6's opener. Nothing may build one around a template:
/// `http://localhost:$WEB_PORT` satisfies the guard (right scheme, no
/// confusable characters) and would open a browser on that literal string.
#[derive(Debug, Clone)]
pub struct ResolvedLink {
    pub name: String,
    pub url: String,
    pub label: String,
    pub icon: Option<String>,
    pub primary: bool,
    /// The port this link's url names, and that this machine is the host of.
    ///
    /// This is the number SPEC §7.5's tab title and sidebar badge read, so it
    /// holds what the repo wrote and nothing more. A url on another host leaves
    /// it `None` however plainly it names a port, because that number is not
    /// one this pane holds — and `http://localhost` leaves it `None` too, since
    /// `:80` is a fact about the scheme rather than something the repo asked a
    /// human to read. [`ResolvedLink::watch_port`] is the other question.
    pub port: Option<u16>,
}

impl ResolvedLink {
    pub fn display(&self) -> String {
        match &self.icon {
            Some(i) => format!("{i} {}", self.label),
            None => self.label.clone(),
        }
    }

    /// The loopback port whose readiness answers for this link, when this
    /// machine can answer for it at all (SPEC §7.2, §7.5).
    ///
    /// Wider than [`ResolvedLink::port`] by exactly the scheme's own port: a
    /// plan whose only link is `http://localhost` still has something to wait
    /// for, instead of printing its banner in the instant the pane execs a dev
    /// server that has bound nothing yet. That number belongs to the watch plan
    /// and to nothing else — rendered, it is a `:80` in a tab title no repo
    /// wrote, next to a `dev` whose block owns quite different ports.
    pub fn watch_port(&self) -> Option<u16> {
        watchable_port(&self.url)
    }

    /// A `[links]` entry that refers to nothing, and so is already the url it
    /// will ever be.
    ///
    /// SPEC §10 leaves the primary checkout without a block, so there is no
    /// `Environment` there and `http://localhost:$WEB_PORT` genuinely has
    /// nothing to resolve against. `https://docs.example.com/guide` is not in
    /// that position: it reads the same in every checkout, and refusing to open
    /// it because some *other* entry in the same `[links]` table needs a block
    /// says something untrue about this one. `None` for anything that does
    /// refer to something, so §7.6's opener still cannot be reached by a
    /// template — the guard sees the right scheme and no confusable characters
    /// and would hand the literal `$WEB_PORT` to a browser.
    ///
    /// "Refers to nothing" is not "is already its own url": `$$` is §4.3's
    /// escape for a literal dollar, so `?amount=$$5` names no variable and is
    /// still not what a browser should be handed. It goes through the same
    /// [`interpolate`] every other checkout's copy of that declaration goes
    /// through — against nothing, since there is nothing to resolve — or one
    /// `[links]` line opens two different urls depending on whether the checkout
    /// that read it has a block.
    pub fn literal(name: &str, link: &Link) -> Option<ResolvedLink> {
        if !refs(&link.url).is_ok_and(|names| names.is_empty()) {
            return None;
        }
        let url = interpolate(&link.url, &IndexMap::new()).ok()?;
        crate::links::guard_url(&url).ok()?;
        Some(ResolvedLink {
            name: name.to_string(),
            port: named_port(&url),
            url,
            label: link.label.clone(),
            icon: link.icon.clone(),
            primary: link.primary,
        })
    }
}

/// The port a link's url names, when this machine is the host it names.
///
/// Read from the *authority* of the resolved url rather than from any digits in
/// it, which is exactly §7.5's "declared, never detected": `http://localhost:3110/v2`
/// names its port in the one position a port can be named, and the `2` in the
/// path never gets mistaken for one. Resolving first is what lets a port hide a
/// level down — `url = "$WEB_URL"` and `url = "$BASE_URL/v2"` carry theirs
/// inside a value that is itself a url.
///
/// The host decides whether the number means anything here. §7.5's surfaces are
/// this pane's tab title and this workspace's sidebar badge, and 3000 out of
/// `https://grafana.internal:3000` is a port on somebody else's machine
/// presented as one of the block's.
fn named_port(url: &str) -> Option<u16> {
    let (host, port) = split_authority(authority_of(url)?);
    if !is_loopback(host) {
        return None;
    }
    port?.parse().ok()
}

/// The loopback port a link's readiness can be decided by (SPEC §7.2, §7.5).
///
/// [`named_port`] plus the port the scheme names, and the same host rule: §7.2
/// gates the banner on a `connect` to `127.0.0.1:P`, so
/// `https://grafana.internal:3000` is not something this machine can answer for
/// — probing loopback there reports on whatever unrelated process happens to
/// hold 3000, and gating on it starves every other link in the plan for the
/// full timeout. A local url with no port still names one, so a plan whose only
/// link is `http://localhost` has something to wait for rather than printing
/// its banner in the instant the pane execs a dev server that has bound
/// nothing yet.
fn watchable_port(url: &str) -> Option<u16> {
    let (host, port) = split_authority(authority_of(url)?);
    if !is_loopback(host) {
        return None;
    }
    match port {
        Some(p) => p.parse().ok(),
        None => default_port_for_scheme(url),
    }
}

/// The `host:port` of a url: everything between the scheme separator and the
/// path, query or fragment — and `None` for a string that carries no scheme.
///
/// The anchor is `://` rather than the first `//` anywhere, because only a
/// scheme can promise that the `//` after it is the authority's. A doubled
/// slash is an ordinary thing to write in a path, and in `localhost:3111//static`
/// the first one belongs to it — read as the authority, `static` names no port
/// and no host.
///
/// A string with no scheme has no authority to read at all, rather than a
/// best-effort one. §7.6 admits `http` and `https` and nothing else, and
/// `guard_url` has passed on every url that reaches here, so the only way to
/// arrive without a scheme is for a future caller to ask this about something
/// that is not a url — a `[links]` template at config-validation time, where
/// §4.3's references are still unresolved. Answering `//$HOST/x` or
/// `localhost:$WEB_PORT` with a port read out of half a template is worse than
/// answering nothing.
fn authority_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    Some(rest.split(['/', '?', '#']).next().unwrap_or(rest))
}

/// The host an authority names, and the port if it names one. Userinfo is
/// dropped, because `https://user:pass@example.com` has a colon that separates
/// no port; an IPv6 literal keeps its brackets, which are the only thing that
/// tells `[::1]:3110`'s port from the address's own colons.
fn split_authority(authority: &str) -> (&str, Option<&str>) {
    let host = match authority.rsplit_once('@') {
        Some((_, h)) => h,
        None => authority,
    };
    if let Some(close) = host.rfind(']') {
        return match host[close + 1..].strip_prefix(':') {
            Some(port) => (&host[..=close], Some(port)),
            None => (host, None),
        };
    }
    match host.rsplit_once(':') {
        Some((h, port)) if !h.contains(':') => (h, Some(port)),
        // A bracketless IPv6 literal is all colons and names no port.
        _ => (host, None),
    }
}

/// Whether §7.5's readiness probe — a `connect` to 127.0.0.1 and to ::1 — is
/// able to answer for this host at all. The unspecified addresses count: a
/// service bound to `0.0.0.0:P` accepts on loopback, which is the only thing
/// the probe asks. Everything else names another machine.
fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost") || matches!(h, "127.0.0.1" | "0.0.0.0" | "::1" | "::")
}

/// The port a url names by naming its scheme. SPEC §7.6 admits `http` and
/// `https` and nothing else, and both have had a default port since they
/// existed, so an authority without one is not an authority without a port.
fn default_port_for_scheme(url: &str) -> Option<u16> {
    let scheme = url.split_once("://")?.0;
    if scheme.eq_ignore_ascii_case("http") {
        Some(80)
    } else if scheme.eq_ignore_ascii_case("https") {
        Some(443)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// The resolver
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Open,
    Done,
}

/// Resolve `[env]` against seeds. Order follows the dependency graph, not the
/// file, so a repo may declare keys in whatever order reads best.
pub fn resolve(
    templates: &IndexMap<String, String>,
    seeds: IndexMap<String, String>,
) -> Result<IndexMap<String, String>> {
    let mut out = seeds;
    let mut marks: IndexMap<String, Mark> = IndexMap::new();
    let mut stack: Vec<String> = Vec::new();

    for key in templates.keys() {
        visit(key, templates, &mut out, &mut marks, &mut stack)?;
    }
    Ok(out)
}

fn visit(
    key: &str,
    templates: &IndexMap<String, String>,
    out: &mut IndexMap<String, String>,
    marks: &mut IndexMap<String, Mark>,
    stack: &mut Vec<String>,
) -> Result<()> {
    match marks.get(key) {
        Some(Mark::Done) => return Ok(()),
        Some(Mark::Open) => {
            // Name the whole cycle, starting where it closes, so the message
            // points at the edges to cut rather than at one arbitrary key.
            let at = stack.iter().position(|k| k == key).unwrap_or(0);
            let mut path: Vec<&str> = stack[at..].iter().map(String::as_str).collect();
            path.push(key);
            bail!("[env] reference cycle: {}", path.join(" -> "));
        }
        None => {}
    }

    let template = match templates.get(key) {
        Some(t) => t,
        // A seed, or something already resolved. Nothing to walk into.
        None => return Ok(()),
    };

    marks.insert(key.to_string(), Mark::Open);
    stack.push(key.to_string());

    for name in refs(template).map_err(|e| err!("[env] {key}: {e}"))? {
        if templates.contains_key(&name) {
            visit(&name, templates, out, marks, stack)?;
        } else if !out.contains_key(&name) {
            bail!(
                "[env] {key} references ${name}, which is not defined. \
                 References resolve against [ports.names] keys, the PADDOCK_* variables, \
                 and other [env] keys — never the ambient environment, so that a committed \
                 .paddock.toml resolves the same way on every machine"
            );
        }
    }

    let value = interpolate(template, out).map_err(|e| err!("[env] {key}: {e}"))?;
    out.insert(key.to_string(), value);

    stack.pop();
    marks.insert(key.to_string(), Mark::Done);
    Ok(())
}

/// Substitute `$VAR` / `${VAR}` from `vars`. `$$` is a literal dollar, and a
/// `$` that cannot begin an identifier is left alone so prose like `costs $5`
/// needs no escaping.
pub fn interpolate(template: &str, vars: &IndexMap<String, String>) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'$' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'$' {
                i += 1;
            }
            out.push_str(&template[start..i]);
            continue;
        }

        match bytes.get(i + 1) {
            Some(b'$') => {
                out.push('$');
                i += 2;
            }
            Some(b'{') => {
                let close = match template[i + 2..].find('}') {
                    Some(o) => i + 2 + o,
                    None => bail!("unterminated ${{...}} in {template:?}"),
                };
                let name = &template[i + 2..close];
                if !is_identifier(name) {
                    bail!("${{{name}}} is not a usable variable name");
                }
                out.push_str(lookup(name, vars)?);
                i = close + 1;
            }
            Some(c) if is_ident_start(*c) => {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && is_ident_char(bytes[end]) {
                    end += 1;
                }
                out.push_str(lookup(&template[start..end], vars)?);
                i = end;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    Ok(out)
}

/// The names a template refers to, in order of appearance. Shares the scanner
/// above so the two can never disagree about what counts as a reference.
pub fn refs(template: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let bytes = template.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'$') => i += 2,
            Some(b'{') => {
                let close = match template[i + 2..].find('}') {
                    Some(o) => i + 2 + o,
                    None => bail!("unterminated ${{...}} in {template:?}"),
                };
                let name = &template[i + 2..close];
                if !is_identifier(name) {
                    bail!("${{{name}}} is not a usable variable name");
                }
                push_unique(&mut names, name);
                i = close + 1;
            }
            Some(c) if is_ident_start(*c) => {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && is_ident_char(bytes[end]) {
                    end += 1;
                }
                push_unique(&mut names, &template[start..end]);
                i = end;
            }
            _ => i += 1,
        }
    }
    Ok(names)
}

fn push_unique(v: &mut Vec<String>, name: &str) {
    if !v.iter().any(|n| n == name) {
        v.push(name.to_string());
    }
}

fn lookup<'a>(name: &str, vars: &'a IndexMap<String, String>) -> Result<&'a str> {
    vars.get(name).map(String::as_str).ok_or_else(|| {
        err!(
            "${name} is not defined. paddock never falls back to the ambient environment \
             or to an empty string — a url would silently become \"http://localhost:\""
        )
    })
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_identifier(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && is_ident_start(b[0]) && b.iter().all(|c| is_ident_char(*c))
}

/// SPEC §7.3: an inline `prompt` interpolates; a `prompt_file` is passed
/// through byte for byte, so another tool's `$ARGUMENTS` and `$1` survive.
pub fn prompt_text(src: &crate::config::PromptSource, env: &Environment) -> Result<String> {
    use crate::config::PromptSource;
    match src {
        PromptSource::Inline(t) => env.interpolate(t),
        PromptSource::File(p) => read_verbatim(p),
    }
}

fn read_verbatim(p: &Path) -> Result<String> {
    std::fs::read_to_string(p).map_err(|e| err!("reading prompt_file {}: {e}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeds() -> IndexMap<String, String> {
        let mut m = IndexMap::new();
        m.insert("WEB_PORT".to_string(), "3110".to_string());
        m.insert("API_PORT".to_string(), "3111".to_string());
        m.insert("PADDOCK_ID".to_string(), "repo_a3f19c22".to_string());
        m
    }

    fn tmpl(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn resolution_follows_dependencies_not_file_order() {
        // C is declared first and depends on B, which depends on A.
        let out = resolve(
            &tmpl(&[("C", "c=$B"), ("B", "b=$A"), ("A", "a=$WEB_PORT")]),
            seeds(),
        )
        .unwrap();
        assert_eq!(out["A"], "a=3110");
        assert_eq!(out["B"], "b=a=3110");
        assert_eq!(out["C"], "c=b=a=3110");
    }

    #[test]
    fn a_cycle_is_a_hard_error_that_names_its_members() {
        let e = resolve(&tmpl(&[("A", "$B"), ("B", "$C"), ("C", "$A")]), seeds())
            .unwrap_err()
            .to_string();
        assert!(e.contains("reference cycle"), "{e}");
        for k in ["A", "B", "C"] {
            assert!(e.contains(k), "{e} is missing {k}");
        }
    }

    #[test]
    fn a_self_reference_is_a_cycle_too() {
        let e = resolve(&tmpl(&[("A", "$A")]), seeds())
            .unwrap_err()
            .to_string();
        assert!(e.contains("reference cycle"), "{e}");
    }

    #[test]
    fn an_undefined_reference_errors_rather_than_yielding_empty() {
        let e = resolve(&tmpl(&[("WEB_URL", "http://localhost:$NOPE")]), seeds())
            .unwrap_err()
            .to_string();
        assert!(e.contains("$NOPE"), "{e}");
        assert!(e.contains("not defined"), "{e}");
    }

    #[test]
    fn the_ambient_environment_is_not_in_scope() {
        std::env::set_var("PADDOCK_TEST_AMBIENT", "leaked");
        let e = resolve(&tmpl(&[("A", "$PADDOCK_TEST_AMBIENT")]), seeds());
        assert!(e.is_err(), "the ambient environment must not resolve");
        std::env::remove_var("PADDOCK_TEST_AMBIENT");
    }

    #[test]
    fn dollar_forms() {
        let v = seeds();
        assert_eq!(interpolate("$WEB_PORT", &v).unwrap(), "3110");
        assert_eq!(interpolate("${WEB_PORT}x", &v).unwrap(), "3110x");
        assert_eq!(interpolate("a$$b", &v).unwrap(), "a$b");
        // A `$` that cannot begin an identifier is left alone.
        assert_eq!(interpolate("costs $5", &v).unwrap(), "costs $5");
        assert_eq!(interpolate("trailing $", &v).unwrap(), "trailing $");
        assert_eq!(interpolate("$ ", &v).unwrap(), "$ ");
        assert_eq!(
            interpolate("http://localhost:$WEB_PORT/docs", &v).unwrap(),
            "http://localhost:3110/docs"
        );
        // `$$WEB_PORT` is a literal dollar followed by literal text.
        assert_eq!(interpolate("$$WEB_PORT", &v).unwrap(), "$WEB_PORT");
    }

    #[test]
    fn braces_must_close() {
        let v = seeds();
        assert!(interpolate("${WEB_PORT", &v).is_err());
        assert!(interpolate("${}", &v).is_err());
        assert!(interpolate("${1BAD}", &v).is_err());
    }

    #[test]
    fn refs_are_collected_once_each_in_order() {
        assert_eq!(
            refs("$B and ${A} and $B again").unwrap(),
            vec!["B".to_string(), "A".to_string()]
        );
        assert!(refs("$$B costs $5").unwrap().is_empty());
    }

    #[test]
    fn the_shim_file_carries_no_lifecycle_state() {
        let mut vars = IndexMap::new();
        vars.insert("PADDOCK_EVENT".to_string(), "created".to_string());
        vars.insert("PADDOCK_WORKSPACE_ID".to_string(), "ws_7".to_string());
        vars.insert("PADDOCK_FORCED".to_string(), "1".to_string());
        vars.insert("WEB_PORT".to_string(), "3110".to_string());
        let env = Environment {
            vars,
            seed_count: 4,
        };
        let out = env.to_shell();
        assert!(out.contains("export PADDOCK_EVENT=''"), "{out}");
        assert!(out.contains("export PADDOCK_WORKSPACE_ID=''"), "{out}");
        assert!(out.contains("export PADDOCK_FORCED=''"), "{out}");
        assert!(out.contains("export WEB_PORT='3110'"), "{out}");
    }

    #[test]
    fn shell_output_quotes_values_that_contain_quotes() {
        let mut vars = IndexMap::new();
        vars.insert("K".to_string(), "it's \"fine\"".to_string());
        let env = Environment {
            vars,
            seed_count: 0,
        };
        let out = env.to_shell();
        assert!(out.contains(r#"export K='it'\''s "fine"'"#), "{out}");
    }

    /// A url template resolved the way `Environment::links` resolves it, so
    /// these ask about the same string the watcher and the opener are handed.
    fn watch(env: &Environment, template: &str) -> Option<u16> {
        watchable_port(&env.interpolate(template).unwrap())
    }

    /// The same string, asked the question §7.5's tab title and sidebar badge
    /// ask: which port does this link put in front of a human.
    fn shown(env: &Environment, template: &str) -> Option<u16> {
        named_port(&env.interpolate(template).unwrap())
    }

    fn linky() -> Environment {
        let mut vars = seeds();
        vars.insert("WEB_URL".to_string(), "http://localhost:3110".to_string());
        vars.insert("BASE_URL".to_string(), "http://localhost:3111".to_string());
        vars.insert("API_VERSION".to_string(), "2".to_string());
        vars.insert("PADDOCK_PORT_BASE".to_string(), "3110".to_string());
        vars.insert("STAGING".to_string(), "api.example.com:8443".to_string());
        Environment {
            vars,
            seed_count: 3,
        }
    }

    #[test]
    fn a_port_is_read_from_the_link_url_not_guessed_from_digits() {
        let env = linky();
        assert_eq!(watch(&env, "http://localhost:$API_PORT/docs"), Some(3111));
        assert_eq!(watch(&env, "$WEB_URL"), Some(3110), "one level down");
        assert_eq!(watch(&env, "https://docs.example.com"), None);
    }

    #[test]
    fn a_port_comes_from_the_port_position_not_the_first_number_that_fits() {
        let env = linky();
        assert_eq!(
            watch(&env, "$BASE_URL/v$API_VERSION"),
            Some(3111),
            "versioned"
        );
        assert_eq!(
            watch(&env, "https://docs.example.com/v2"),
            None,
            "numeric path"
        );
        assert_eq!(
            watch(&env, "http://localhost:$PADDOCK_PORT_BASE"),
            Some(3110),
            "paddock base"
        );
        assert_eq!(
            watch(&env, "http://localhost:3110/x"),
            Some(3110),
            "literal"
        );
        assert_eq!(
            watch(&env, "https://user:pass@example.com/x"),
            None,
            "userinfo"
        );
        assert_eq!(
            watch(&env, "http://[::1]:$API_PORT/x"),
            Some(3111),
            "ipv6 port"
        );
    }

    /// SPEC §7.2 answers readiness by connecting to `127.0.0.1:P`, so a link
    /// naming another machine has nothing here to wait for. Reading its port
    /// anyway gates the whole banner plan — every other link with it — on
    /// whatever unrelated process happens to hold that number on loopback.
    #[test]
    fn a_port_on_another_machine_is_not_one_this_machine_can_watch() {
        let env = linky();
        assert_eq!(watch(&env, "https://grafana.internal:3000"), None);
        assert_eq!(
            watch(&env, "https://$STAGING/health"),
            None,
            "one level down"
        );
        assert_eq!(watch(&env, "http://localhost:$WEB_PORT"), Some(3110));
        assert_eq!(watch(&env, "http://127.0.0.1:$WEB_PORT"), Some(3110));
        assert_eq!(watch(&env, "http://0.0.0.0:$WEB_PORT"), Some(3110));
        assert_eq!(watch(&env, "http://[::1]:$WEB_PORT"), Some(3110));
    }

    /// A local url with no port names one all the same, and a plan that reads
    /// it as portless has nothing to gate on: the banner prints in the same
    /// instant the pane execs the dev command, at a url nothing is serving.
    ///
    /// That port belongs to the watch plan alone. `[links] web =
    /// "http://localhost"` is a repo saying nothing about ports, and §7.5's tab
    /// title and sidebar badge exist to show the ones this worktree's block
    /// owns — so `dev · :80`, beside a block of 3110-3119, is a number the repo
    /// never wrote about a port it does not hold.
    #[test]
    fn a_local_url_with_an_implicit_port_still_has_something_to_wait_for() {
        let env = linky();
        assert_eq!(watch(&env, "http://localhost"), Some(80));
        assert_eq!(watch(&env, "https://localhost/app"), Some(443));
        assert_eq!(watch(&env, "http://[::1]/x"), Some(80));
        assert_eq!(watch(&env, "https://docs.example.com/guide"), None);

        assert_eq!(shown(&env, "http://localhost"), None);
        assert_eq!(shown(&env, "https://localhost/app"), None);
        assert_eq!(shown(&env, "http://[::1]/x"), None);
        // What the repo did write is still read, and still only when this
        // machine is the host of it.
        assert_eq!(shown(&env, "http://localhost:$WEB_PORT"), Some(3110));
        assert_eq!(shown(&env, "https://grafana.internal:3000"), None);
    }

    /// A doubled slash in a path is ordinary, and it is not an authority — and
    /// the only thing that says where the authority begins is the scheme.
    ///
    /// Reading from the first `//` anywhere gets the reachable cases right by
    /// accident (`guard_url` has already required a literal `http://` or
    /// `https://`, so the first `//` is the scheme's) and is wrong the moment
    /// anything asks about a string that is not yet a url: a `[links]` template
    /// still carrying §4.3's references, which is what config validation holds.
    #[test]
    fn only_a_scheme_says_where_the_authority_begins() {
        let env = linky();
        assert_eq!(watch(&env, "$BASE_URL//static"), Some(3111));
        assert_eq!(watch(&env, "http://localhost:3111//static"), Some(3111));
        assert_eq!(watch(&env, "//localhost:$WEB_PORT"), None, "no scheme");
        assert_eq!(watch(&env, "localhost:$WEB_PORT"), None, "no scheme");
        assert_eq!(watch(&env, "localhost:3111//static"), None, "no scheme");
    }

    #[test]
    fn a_url_that_refers_to_nothing_needs_no_environment_and_a_template_always_does() {
        let mk = |u: &str| Link {
            url: u.into(),
            label: "l".into(),
            icon: None,
            primary: false,
        };
        let l = ResolvedLink::literal("docs", &mk("https://docs.example.com/guide"))
            .expect("a url with no references resolves against nothing");
        assert_eq!(l.url, "https://docs.example.com/guide");
        assert_eq!(l.port, None);
        assert!(
            ResolvedLink::literal("dash", &mk("http://localhost:$WEB_PORT")).is_none(),
            "a template would have been handed to the system url opener"
        );
    }

    /// One `[links]` line has to mean one url. §4.3's `$$` is the escape that
    /// lets a url carry a literal dollar, and it is spent by the interpolation
    /// pass — so a checkout that skips that pass, which is every primary
    /// checkout (SPEC §10), opens a different address than the worktree beside
    /// it does from the same committed line.
    #[test]
    fn an_escaped_dollar_reads_the_same_with_a_block_and_without_one() {
        let link = Link {
            url: "https://example.com/checkout?amount=$$5".into(),
            label: "Pay".into(),
            icon: None,
            primary: false,
        };
        let with_block = linky().interpolate(&link.url).unwrap();
        let without = ResolvedLink::literal("pay", &link)
            .expect("$$ names no variable, so there is nothing to resolve against")
            .url;
        assert_eq!(without, "https://example.com/checkout?amount=$5");
        assert_eq!(
            without, with_block,
            "one committed [links] line opened two different urls"
        );
    }

    /// The two questions a resolved link answers about ports, at the one place
    /// they differ: readiness may lean on the scheme, and what a human reads
    /// may not (SPEC §7.2 against §7.5).
    #[test]
    fn a_scheme_supplies_a_port_to_wait_on_and_never_one_to_display() {
        let mk = |u: &str| Link {
            url: u.into(),
            label: "l".into(),
            icon: None,
            primary: false,
        };
        let l = ResolvedLink::literal("web", &mk("http://localhost")).unwrap();
        assert_eq!(l.port, None);
        assert_eq!(l.watch_port(), Some(80));

        let l = ResolvedLink::literal("web", &mk("http://localhost:3110/app")).unwrap();
        assert_eq!(l.port, Some(3110));
        assert_eq!(l.watch_port(), Some(3110));

        let l = ResolvedLink::literal("grafana", &mk("https://grafana.internal:3000")).unwrap();
        assert_eq!(l.port, None);
        assert_eq!(l.watch_port(), None);
    }
}
