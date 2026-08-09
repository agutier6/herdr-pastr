# paddock — build brief

**Status:** design, not yet implemented. This document is the contract to build against.
**Date:** 2026-08-08
**Target:** Herdr `>= 0.8.0`

---

## 1. What paddock is

Herdr creates git worktrees and opens each as a workspace, but ships no port
allocator and no per-repo run scripts. On a machine running several worktrees of
the same repo that gap bites immediately: two dev servers race for `:3000`, two
Docker stacks collide on the same volumes, and nothing runs when a worktree is
created.

paddock owns exactly one thing: **allocating a worktree's ports, resolving the
environment that follows from them, and launching things with that environment
already in place.**

1. **Port allocation** — each worktree gets a contiguous, exclusive block.
2. **Environment** — those ports, plus declared static values, injected into
   everything paddock launches. No `.env` file, written or read.
3. **Lifecycle hooks** — `worktree.created` / `.opened` / `.removed` dispatch to
   setup and teardown scripts the *repo* owns, for work that ports alone cannot do.
4. **Scripts** — commands *and agent prompts* declared in the repo, opened in
   their own Herdr pane, reachable from a picker or a hotkey.
5. **Links** — where the services live, declared rather than detected, and
   announced once the port actually answers.

All of it is declared in one repo-owned file, `.paddock.toml`, optionally overlaid
by an untracked `.paddock.local.toml` (§4.8).

### Non-goals

- paddock does not know what a dev server, a database, or a `.env` file is. It
  computes ports, resolves the environment they imply, and hands both to things
  the repo declares. Every project-specific decision lives in the repo.
- paddock ships **no prompts**, no port conventions, and no opinion about what
  `dev` means. Prompts encode a team's conventions and would rot inside a
  released binary; the README carries a cookbook to copy instead.
- paddock does not manage worktree creation. `herdr worktree create` already does
  that; paddock reacts to it.
- paddock does not supervise processes. A pane's command is the pane's business,
  and a prompt is fire-and-forget — there is no waiting for an agent to finish
  (§13).

### Prior art

`persiyanov/herdr-reviewr` is the most useful reference: a mature Rust Herdr
plugin (v0.30.1) with a spec-driven repo much like this one. It independently
arrived at §15's download-prebuilt-with-source-fallback build, and several of its
hard-won details are adopted below and credited where they appear. Read
`herdr/install.sh`, `src/browser.rs`, and `specs/markdown.md` before building the
corresponding parts of paddock.

`qdentity/herdr-worktree-lifecycle` solves item 2 alone and is worth reading —
its repo-owned-wrapper ABI and its rule that *identity derives from the worktree
path, not the branch* are both correct and are adopted here. Nothing in the
Herdr marketplace (536 plugins as of 2026-08-08) does item 1; the plugin docs
state plainly that there is no port allocation API. That is why paddock exists.

---

## 2. Verified platform facts

Everything in this section was confirmed against a live `herdr 0.8.0` and its
`herdr api schema --json` output. Treat it as authoritative. Anything *not*
listed here should be re-verified before you depend on it.

### 2.1 Events

The full `EventKind` enum, from the schema:

```
workspace_created  workspace_updated  workspace_metadata_updated  workspace_closed
workspace_renamed  workspace_moved    workspace_reordered         workspace_focused
worktree_created   worktree_opened    worktree_removed
tab_created        tab_closed         tab_renamed   tab_moved   tab_focused
pane_created       pane_closed        pane_updated  pane_focused  pane_moved
pane_output_changed  pane_exited  pane_agent_detected  pane_agent_status_changed
layout_updated
```

Manifest `[[events]]` uses the dotted spelling (`worktree.created`); the wire
protocol uses the underscored spelling (`worktree_created`). Expect both.

paddock subscribes to exactly three.

### 2.2 Event payloads

Delivered as JSON in `HERDR_PLUGIN_EVENT_JSON`, enveloped as `{ event, data }`.

```jsonc
// worktree_created
{ "type": "worktree_created", "workspace": WorkspaceInfo, "worktree": WorktreeInfo }

// worktree_opened
{ "type": "worktree_opened", "already_open": bool,
  "workspace": WorkspaceInfo, "worktree": WorktreeInfo }

// worktree_removed
{ "type": "worktree_removed", "forced": bool, "workspace_id": string,
  "workspace": WorkspaceInfo | null, "worktree": WorktreeInfo }
```

```jsonc
WorktreeInfo {
  path: string,                      // required — the worktree checkout
  label: string,                     // required
  is_bare, is_detached, is_prunable, is_linked_worktree: bool,  // required
  branch: string | null,             // OPTIONAL — detached HEAD has none
  open_workspace_id: string | null,
}

WorkspaceInfo {
  workspace_id, label, active_tab_id: string,   // required
  number, pane_count, tab_count: uint,          // required
  focused: bool, agent_status: AgentStatus,     // required
  tokens: { [A-Za-z0-9_-]{1,32}: string },      // sidebar badges; max 16 entries,
                                                // key length 1-32. Verified against
                                                // WorkspaceReportMetadataParams.
  worktree: WorkspaceWorktreeInfo | null,
}

WorkspaceWorktreeInfo {
  repo_key, repo_name, repo_root, checkout_path: string,   // all required
  is_linked_worktree: bool,
}
```

Two consequences worth internalising:

- **`branch` is nullable.** Never key anything on it. `repo_root` (the primary
  checkout) and `path` (this worktree) are the reliable identifiers.
- **`workspace` is nullable on removal.** Teardown must work from
  `worktree.path` and `workspace_id` alone.

### 2.3 Manifest

The file is **`herdr-plugin.toml`**, at the plugin root. No other name is
accepted — linking a directory without it fails with `plugin_manifest_not_found`,
and `plugin.toml` / `manifest.toml` / `herdr.toml` are all rejected.

```toml
id = "ai.artu.paddock"          # ASCII letters, digits, dot, colon, underscore, hyphen
name = "paddock"
version = "0.1.0"
min_herdr_version = "0.8.0"
description = "..."
platforms = ["macos", "linux"]

[[build]]                      # runs at `herdr plugin install` only; no runtime context
command = ["./scripts/build.sh"]     # see §15

[[startup]]                    # once per enabled plugin, after session restore; async
command = ["bin/paddock", "startup"]

[[events]]
on = "worktree.created"
command = ["bin/paddock", "hook"]

[[actions]]
id = "dev"
title = "Run dev"
contexts = ["workspace"]
command = ["bin/paddock", "action"]    # which action arrives in HERDR_PLUGIN_ACTION_ID

[[panes]]
id = "runner"
title = "paddock"
placement = "split"            # overlay | popup | split | tab | zoomed
# Absolute, unlike the entries above: pane cwd is NOT the plugin root. See below.
command = ["sh", "-c", "exec \"$HERDR_PLUGIN_ROOT/bin/paddock\" pane"]
width  = "80%"                 # cells (number) or percent (string)
height = "80%"
```

Every section also accepts an optional `platforms` override.

**Relative `command` paths resolve against the plugin root, and cwd is set to
the plugin root.** Verified by linking a probe plugin with three actions whose
commands were `bin/probe.sh`, `./bin/probe.sh`, and
`sh -c 'exec "$HERDR_PLUGIN_ROOT/bin/probe.sh"'`. All three ran, all three with
`argv[0]` absolutized to `<plugin_root>/bin/probe.sh` and `pwd` at
`<plugin_root>`.

So `command = ["bin/paddock", "hook"]` works exactly as written above, and the
`sh -c` wrapper that would otherwise be required — costing a shell fork on every
one of §3.1's machine-wide no-op invocations — is not needed.

The corollary matters for §6: because cwd defaults to the plugin root, a hook
spawned without an explicit cwd inherits it. That is precisely the bug §6 avoids
by setting cwd to the worktree.

**Two exceptions, from `herdr-reviewr`'s manifest and installer.** Both are that
plugin's documented experience across 30 releases rather than something measured
here, and both should be treated as true until contradicted:

- **`[[panes]]` commands cannot rely on plugin-root cwd.** `herdr-reviewr`'s
  manifest comment reads *"the pane's cwd is the repo under review (not the
  plugin root) and the binary isn't on PATH"*, and it uses
  `command = ["sh", "-c", "exec \"$HERDR_PLUGIN_ROOT/bin/herdr-reviewr\""]`.
  `go-min/herdr-fwd` contradicts this — its panes use a plain relative
  `["./target/release/herdr-fwd-plugin", …]` and evidently work.

  The likely reconciliation is `--cwd`: `herdr plugin pane open --cwd PATH`
  overrides the pane's working directory, reviewr passes it and herdr-fwd does
  not. **paddock passes `--cwd <worktree>` (§7.2), which puts it firmly in
  reviewr's case**, so the absolute form is required. Which of
  resolve-then-chdir or chdir-then-exec Herdr actually does is unverified; the
  absolute form is correct under both, and a pane is a long-lived interactive
  thing where an extra shell fork costs nothing — unlike §3.1's hot path.
- **`[[build]]` commands may not receive the runtime environment at all.** Its
  installer resolves the plugin root from *the script's own location* rather than
  `$HERDR_PLUGIN_ROOT`, noting "build commands may not receive the runtime env."
  §15 adopts this.

`[[events]]` and `[[actions]]` keep the bare relative form: actions are measured
above, and reviewr's `[[events]]` entry uses the identical
`["bash", "herdr/pane.sh", …]` shape as its actions, which only works with
plugin-root cwd.

### 2.4 The constraint that shapes the design

> "Runtime action registration and native non-terminal plugin UI are not part of
> plugin v1."

Actions are **fixed in the manifest**. A plugin cannot register one action per
script found in a `.paddock.toml` it has not read yet. And the CLI is
`herdr plugin action invoke <action_id> [--plugin ID]` — **no argument passing**.

So the run-script surface cannot be "one action per script." §7 resolves this
with a picker (`paddock.run`) plus nine **positional** accelerators, `paddock.1` …
`paddock.9`, which a repo's own scripts map onto in declaration order.

An earlier draft used a fixed vocabulary of named slots — `paddock.dev`,
`paddock.test`, `paddock.lint` — and that was a mistake worth recording. It made
paddock's opinion about script names part of its API, forced repos whose command
is `serve` to write `slot = "dev"`, and bought nothing: positional slots satisfy
the same fixed-action constraint while leaving naming entirely to the repo.

Do not fight the constraint itself; v1 of the plugin API will not bend.

### 2.5 Runtime environment injected into every plugin command

| Variable | Meaning |
|---|---|
| `HERDR_ENV=1` | running under Herdr |
| `HERDR_BIN_PATH` | path to the `herdr` binary — **use this, not `PATH`** |
| `HERDR_SOCKET_PATH` | raw socket API |
| `HERDR_PLUGIN_ID` | this plugin's id |
| `HERDR_PLUGIN_ROOT` | install dir — **managed checkout, never write here** |
| `HERDR_PLUGIN_CONFIG_DIR` | user-editable config |
| `HERDR_PLUGIN_STATE_DIR` | runtime state — the ledger lives here |
| `HERDR_PLUGIN_CONTEXT_JSON` | workspace / tab / pane / worktree / agent context |
| `HERDR_PLUGIN_EVENT` | event name (event hooks) |
| `HERDR_PLUGIN_EVENT_JSON` | event payload (event hooks) |
| `HERDR_PLUGIN_ACTION_ID` | action id (action commands) |
| `HERDR_WORKSPACE_ID` / `_TAB_ID` / `_PANE_ID` | when available |

There is no Herdr-managed plugin storage API in v1. `HERDR_PLUGIN_STATE_DIR` is
a plain directory Herdr creates and otherwise ignores.

Observed values on macOS, for a plugin with id `<id>`:

```
HERDR_PLUGIN_STATE_DIR   ~/.local/state/herdr/plugins/<id>
HERDR_PLUGIN_CONFIG_DIR  ~/.config/herdr/plugins/config/<id>
HERDR_BIN_PATH           ~/.local/bin/herdr
```

Both directories are created at link time and **survive `plugin unlink`** —
Herdr does not garbage-collect them, so a reinstall inherits whatever was there
before. For paddock that is the behavior we want, since the port ledger should
outlive a plugin upgrade, but it is worth knowing rather than discovering.

### 2.6 CLI surface paddock calls

```
herdr plugin pane open --plugin ID --entrypoint ID
                       [--placement overlay|popup|split|tab|zoomed]
                       [--width SIZE] [--height SIZE] [--workspace ID]
                       [--target-pane PANE] [--direction right|down]
                       [--cwd PATH] [--env KEY=VALUE] [--focus|--no-focus]
herdr tab create       [--workspace ID] [--cwd PATH] [--env KEY=VALUE] [--label TEXT] [--focus]
herdr pane split       [--pane ID|--current] --direction right|down
                       [--cwd PATH] [--env KEY=VALUE] [--ratio FLOAT] [--focus]
herdr pane run         <pane_id> <command>
herdr pane rename      <pane_id> [LABEL]...
herdr workspace report-metadata <id> --source ID [--token NAME=VALUE] [--clear-token NAME] [--ttl-ms N]
herdr notification show <TITLE> [--body TEXT] [--position …] [--sound none|done|request]
```

`--env KEY=VALUE` is the mechanism that lets one static pane entrypoint run many
different commands. It is load-bearing, and §2.7 explains its limits.

`pane.report_metadata` (no CLI verb; reach it over `HERDR_SOCKET_PATH`) accepts
`title`, `state_labels`, and `tokens` for a single pane. It is the right surface
for anything describing one running script, where `workspace.report_metadata`
describes the whole worktree.

There is **no** `url`, `link`, `button`, or `icon` concept anywhere in the API,
and nothing that opens a browser. `pane.graphics.set` blits PNG/RGB pixels and
cannot be clicked. §2.4's "no native plugin UI" is fully enforced; §7.5 works
within it.

### 2.7 Environment is per-process, set only at spawn

`env` appears on exactly five request types, **all of them creation params**:
`workspace.create`, `tab.create`, `pane.split`, `plugin.pane.open`, and
`layout.apply` via `LayoutNode`. Across all 116 methods there is no
`workspace.update`, no `set_env`, no setter of any kind. The CLI states it
plainly: *"Set an environment variable for the launched process."*

Three consequences, and they shape §7 entirely:

- **There is no workspace-scoped environment that new panes inherit.** Herdr is
  not Conductor; a plugin cannot contribute env to the workspace at large.
- **paddock can never reach the workspace Herdr made for a worktree.**
  `herdr worktree create` accepts no `--env`, and paddock only learns the workspace
  exists after `worktree_created` has already fired. The default pane, and any
  split the user makes by hand, are permanently out of reach.
- **What paddock launches, paddock owns.** Every script, prompt, hook, and picker is
  spawned by paddock with the full environment set. §7.4 covers the two shims that
  reach ad-hoc terminals.

`LayoutNode.env` also appears in *success responses*, so Herdr persists each
pane's environment for session restore. A restored pane therefore carries the
values it was launched with — which goes stale if §5.7 reallocated the block
while the session was down. See §10.

### 2.8 Agents

```
herdr agent start  <NAME> --kind <KIND> --pane <ID> [--timeout MS] [-- AGENT_ARG...]
herdr agent prompt <TARGET> <TEXT> [--wait] [--until STATUS] [--timeout MS]
herdr agent wait   <TARGET> [--until STATUS] [--timeout MS]
```

- `--kind` is one of 21 supported harnesses: `pi`, `claude`, `codex`, `gemini`,
  `cursor`, `devin`, `agy`, `cline`, `omp`, `mastracode`, `opencode`, `copilot`,
  `kimi`, `kiro`, `droid`, `amp`, `grok`, `hermes`, `kilo`, `qodercli`, `maki`.
- `agent start` **requires an existing pane already at an interactive shell
  prompt**, and blocks until the agent is detected and ready — default 30 s, max
  300 s.
- `[-- AGENT_ARG...]` passes through to the agent binary. This is where a model
  selection such as `--model opus` goes.
- `AgentStatus` is `idle | working | blocked | done | unknown`.

**Two distinct waits, on opposite sides of submission.** `agent wait` blocks
until an agent *becomes available*; `agent prompt --wait` blocks *after*
submitting until the agent settles. They are not interchangeable, and the second
carries a caveat from its own documentation: it "does not track turns: if the
agent is already working, that active turn's completion may match."

It follows that "start an agent with a prompt" is **three orchestrated calls with
a readiness wait between them**, not a command. That is why §7.3 exists rather
than leaving this to a one-line `[scripts]` entry.

---

## 3. Architecture

Six modules, each independently testable, none aware of any specific project.

```
                 herdr server
                      │
    ┌─────────────────┼──────────────────┐
    │ [[events]]      │ [[actions]]      │ [[panes]]
    ▼                 ▼                  ▼
 paddock hook       paddock action        paddock pane
    │                 │                  │
    └────────┬────────┴──────────────────┘
             ▼
      ┌──────────────┐
      │  config      │  load + merge .paddock.toml / .local, or exit 0
      ├──────────────┤
      │  allocator   │  ledger + lock + probe → port block
      ├──────────────┤
      │  env         │  ports + [env] → resolved variable set
      ├──────────────┤
      │  launcher    │  spawn hooks, open panes, drive agents
      ├──────────────┤
      │  report      │  logs, notifications, tokens, link banners
      └──────────────┘
```

- **config** — finds `.paddock.toml` and `.paddock.local.toml` at the worktree root,
  parses, merges (§4.8), validates, applies defaults. **Neither file present ⇒
  exit 0 silently** on an event; §3.1 for the action exception.
- **allocator** — owns the ledger, and is the only module that touches a lock.
  Generic over an injected port probe, against a real filesystem (§12).
- **env** — resolves `[ports.names]`, `PADDOCK_*`, and `[env]` into a single
  variable set, in dependency order, erroring on cycles and undefined references
  (§4.3). Pure: config and a block in, a map out.
- **launcher** — assembles the §6 environment contract and spawns: hook
  processes, panes for scripts, and the three-call agent sequence of §7.3.
- **report** — structured logs to `$HERDR_PLUGIN_STATE_DIR/logs/`, notifications,
  workspace and pane metadata, and the §7.5 link banners.
- **hook / action / pane** — thin entrypoints. Parse env, delegate, exit.

Keeping **env** separate from **launcher** is deliberate. Interpolation is where
the subtle rules live — §4.3's dependency ordering, §7.3's inline-versus-file
asymmetry — and it has to be testable without spawning anything.

### 3.1 The global-plugin rule

Installed and linked plugins are **global to the user**, not per-repo. paddock
will receive `worktree.created` for every repo on the machine.

> **Every event hook must exit 0, silently, when the worktree has neither
> `.paddock.toml` nor `.paddock.local.toml`.** No log, no notification, no state
> written.

This is the single most important behavioural requirement. A plugin that is
noisy or slow in unrelated repos will be uninstalled.

**The rule binds events, not actions.** An explicitly invoked action is a
deliberate request, and silence there is indistinguishable from an uninstalled
plugin, a disabled plugin, or a typo'd filename. `paddock.status` in an
unconfigured repo must report what it looked for and where it looked. The
distinction is the one that matters: events arrive unbidden for every repo on
the machine, actions never do.

### 3.2 Language

**Rust** — one binary with subcommands, no interpreter, no runtime dependencies.

Rationale: Herdr spawns a fresh process per event, and §3.1 means the
overwhelming majority of those spawns are two `stat`s — `.paddock.toml` and
`.paddock.local.toml`, both `ENOENT` — followed by `exit 0`, for repos that have
nothing to do with paddock. A compiled binary makes
that no-op cost ~1–3 ms rather than the ~40 ms an interpreter start costs.

Two further arguments decided it over TypeScript:

- **No interpreter to locate.** `command = ["node", …]` resolves against the
  PATH the Herdr *server* was spawned with, not the user's shell. Node installed
  via nvm lives under `~/.nvm/versions/…`, and §8's remote Linux server may have
  no Node at all. A self-contained binary raises no such question.
- **The lock is the hard part, and RAII fits it.** §5.3 requires a lock released
  on every exit path. `Drop` runs on early return, `?`-propagation, and panic
  alike, where `try`/`finally` must be threaded through each branch by hand.

There is also a defect this choice avoids by construction. §5.4 requires the
probe socket to leave `SO_REUSEADDR` unset — and libuv, and therefore Node, sets
it by default on every listening socket. `std::net::TcpListener::bind` sets no
such flag.

The cost is that `[[build]]` can no longer assume a toolchain on the installing
machine; §15 covers how the binary is produced and distributed.

Dependencies compile in and stay boring: `serde`, `serde_json`, `toml`, `sha2`,
`libc`. No async runtime — the §10 hook timeout is a thread plus `recv_timeout`,
and `libc` supplies only the process-group kill that `std` cannot express.

---

## 4. `.paddock.toml`

Repo-owned, committed, at the repo root. An untracked `.paddock.local.toml` beside
it overlays personal and machine-specific values (§4.8).

```toml
version = 1

[ports]
names = ["WEB_PORT", "API_PORT"]

[env]
WEB_URL = "http://localhost:$WEB_PORT"

[links]
dashboard = { url = "$WEB_URL", primary = true }

[scripts]
dev = { command = "pnpm dev", placement = "tab" }
```

That is a complete, working file. Everything below is optional — in particular
`[hooks]`, which most repos no longer need now that paddock injects the
environment directly.

### 4.1 `[ports]`

The list form infers `block_size` from position:

```toml
[ports]
names = ["WEB_PORT", "API_PORT"]
```

The map form is for sparse layouts and needs an explicit `block_size`:

```toml
[ports]
block_size = 10
range = { start = 3100, end = 3990 }   # optional; plugin-level default otherwise

# `reserved` must precede [ports.names] — a bare key after a table header
# belongs to that table, so writing it below would make it a port name.
reserved = { "2-7" = "supabase stack: db, kong, studio, shadow, analytics, pooler" }

[ports.names]
DASHBOARD_PORT    = 0
API_PORT          = 1
BACKOFFICE_PORT   = 8
WORKFLOW_WEB_PORT = 9
```

`reserved` is documentation for humans with no runtime effect; unnamed offsets
inside the block are reserved regardless.

### 4.2 `[env]`

Static values, committed with the repo, injected into everything paddock launches.

```toml
[env]
NODE_ENV             = "development"
WEB_URL              = "http://localhost:$WEB_PORT"
COMPOSE_PROJECT_NAME = "$PADDOCK_ID"
```

`COMPOSE_PROJECT_NAME = "$PADDOCK_ID"` is worth noticing: it is §5.1's identity
rule expressed in one committed line, replacing a setup hook that would
otherwise exist only to namespace Docker resources.

### 4.3 Interpolation

Applies to `[env]` values, `[links]` urls, and inline `prompt` strings.

- Syntax is `$VAR` and `${VAR}`; `$$` is a literal dollar.
- The reference set is **closed**: `[ports.names]` keys, the `PADDOCK_*` variables
  of §6, and other `[env]` keys. The ambient environment is deliberately out of
  scope — a committed `.paddock.toml` must resolve identically on every machine or
  fail loudly, never differ silently.
- Resolution follows the dependency graph, not file order.
- A cycle is a hard error that names the cycle.
- An **undefined reference is a hard error**, never an empty string. Silently
  producing `http://localhost:` is precisely the failure this prevents.
- A `$` followed by anything that cannot begin an identifier is left alone, so
  prose like `costs $5` needs no escaping.

`prompt_file` contents are **not** interpolated. §7.3 explains why.

### 4.4 `[links]`

```toml
[links]
dashboard = { url = "http://localhost:$WEB_PORT", label = "Dashboard", icon = "🖥", primary = true }
api       = { url = "http://localhost:$API_PORT/docs", label = "API docs" }
studio    = "http://localhost:$STUDIO_PORT"
```

A bare string is shorthand for `{ url = "..." }`, and the key becomes the label.
At most one link may be `primary`. Rendering is §7.5.

`open` controls what `paddock.open` does with the link you choose — `"auto"`
(default), `"system"`, `"print"`, or `"off"`, each defined in §7.6:

```toml
[links]
open = "auto"
dashboard = { url = "http://localhost:$WEB_PORT", primary = true }
```

**`open` is a reserved link name.** It sits in the same TOML table as the links
themselves, so a link called `open` would collide with the setting. §4.9 rejects
it with a message saying so rather than letting the two silently merge. The same
will be true of any future `[links]` option, which is the cost of keeping the
section flat — worth it while there is one option, worth revisiting at three.

### 4.5 `[scripts]` and `[agent]`

```toml
[agent]
kind = "claude"                        # any §2.8 harness
args = ["--model", "opus"]
send = "when-idle"

[scripts]
dev   = { command = "pnpm dev", label = "Dev server", icon = "🚀", placement = "tab" }
lint  = "pnpm lint"
merge = { prompt_file = ".claude/commands/merge.md", icon = "🔀" }
nudge = { prompt = "stop and summarize", target = "focused", send = "now" }
"test:integration" = "pnpm test:integration"
```

A bare string is shorthand for `{ command = "..." }`. Inline tables keep every
entry under one `[scripts]` header, which sidesteps TOML's rule that a bare key
following a table header belongs to that table — otherwise adding a string-form
script below a `[scripts.x]` section is a parse error, a trap not worth
documenting around when it can be designed out.

| Key | Applies to | Default |
|---|---|---|
| `command` | shell entries | — |
| `prompt` / `prompt_file` | agent entries | — |
| `label` | both | the entry's name |
| `icon` | both | none |
| `placement` | both | `"split"` |
| `slot` | both | the lowest slot no explicit `slot` claimed (§4.9) |
| `agent` | agent entries | `[agent] kind` |
| `args` | agent entries | `[agent] args` |
| `target` | agent entries | `"new"` |
| `send` | agent entries | `[agent] send`, itself `"when-idle"` |
| `send_timeout_ms` | agent entries | `300000` |

Implicit slots follow file position, so the parse must **preserve document
order** — `toml` with its `preserve_order` feature, hence `indexmap` alongside
the §3.2 dependency list.

### 4.6 `[hooks]`

For work that ports and environment alone cannot do: Docker, Supabase,
migrations. Omit the section entirely if you have none.

```toml
[hooks]
setup      = "scripts/paddock/setup.sh"     # worktree.created
reopen     = "scripts/paddock/setup.sh"     # worktree.opened; defaults to setup
teardown   = "scripts/paddock/teardown.sh"  # worktree.removed
timeout_ms = 900000                        # optional, default 15 min
```

### 4.7 `[remote]`

Needed only under `herdr --remote`, and only by §7.7's `paddock.forward`.

```toml
[remote]
host = "you@server"          # ssh target for the emitted forwarding command
```

`.paddock.local.toml` is the natural home, since the target is a property of the
machine rather than the repo. It is legal in the committed file too, which is
exactly why §4.9 treats it as untrusted input: the value is interpolated into a
command line a human is invited to paste.

### 4.8 `.paddock.local.toml`

Untracked, beside `.paddock.toml`, merged over it.

- Tables merge key by key; scalars replace; **arrays replace whole**, because
  merging arrays is always ambiguous.
- `version` is optional here; if present it must match.
- **Either file alone activates paddock.** A repo with only `.paddock.local.toml`
  works — which is how someone adopts paddock without committing anything.
- paddock warns if `.paddock.local.toml` is tracked in git.

This turns `[env]`'s sensitive/non-sensitive split from a convention into a
structural property: the committed file holds shared values, the local file
holds secrets and machine-specific overrides. It also delivers most of what §13
previously deferred as per-user overrides — a personal `range`, a personal
`[agent] kind`.

A future user-global layer in `HERDR_PLUGIN_CONFIG_DIR` slots *underneath* both
without a breaking change. Order: defaults < user-global < `.paddock.toml` <
`.paddock.local.toml`.

### 4.9 Validation rules

Each with its own message, each with its own test (§12).

- `version` must be `1`; anything else is a hard error.
- `block_size >= 1`; every offset `>= 0` and `< block_size`; no two names share
  an offset.
- `range.end - range.start` must admit at least one block.
- `range.start >= 1024`. A privileged port fails the §5.4 probe with `EACCES`,
  read conservatively as busy — so without this rule an unprivileged server
  reports "range exhausted" for what is really a permissions problem.
- `range.end <= 65535`.
- A script has **exactly one** of `command`, `prompt`, or `prompt_file`.
- `slot`, where given, is 1–9 and unique across scripts. **Slot assignment is
  two-pass, and the uniqueness check spans implicit slots too**: explicit `slot`s
  are assigned first, then entries without one take the lowest slot still unused,
  in document order. A one-pass "default to file position" rule silently collides
  — `dev` first with no `slot` implicitly owns 1, a later `deploy = { slot = 1 }`
  passes a check that inspects only explicit values, and `paddock.1` then has two
  candidates with no tiebreak. Entries past slot 9 get none and are reachable
  only through the `paddock.run` picker.
- `agent`, where given, is one of §2.8's 21 kinds.
- `send` is `"when-idle"` or `"now"`; `target` is `"new"` or `"focused"`.
- At most one link is `primary`.
- No link is named `open` — it collides with the `[links] open` setting in the
  same table (§4.4). Say so in the message; a bare "duplicate key" would send
  someone hunting.
- `[links] open` is one of `"auto"`, `"system"`, `"print"`, `"off"`.
- Every `[links]` url passes §7.6's guard: `http`/`https` only, nothing after the
  scheme empty, no control or bidirectional-override characters. Checked again at
  open time, since §4.3 can compose a url from parts.
- `[remote] host`, where given, contains no whitespace, shell metacharacter, or
  control character (§7.7). It reaches a command line a human is invited to
  paste, and `[remote]` may appear in the committed file.
- Interpolation resolves: no cycles, no undefined references (§4.3).
- Hook paths resolve relative to the worktree root and must be executable; a
  declared-but-missing hook is an error, not a silent skip.
- `prompt_file` must exist and be readable — same rule, same reason.

---

## 5. Port allocation

The hardest part, and the reason nothing off the shelf works.

### 5.1 Identity and ports are separate concerns

**Identity is derived from the worktree path and never changes. Ports may
change.** Conflating them destroys data.

A repo typically namespaces durable resources — Docker volumes, container names,
database instances — by an identity string. If that identity were derived from
the port block, then reallocating ports would orphan every volume. So:

```
PADDOCK_ID = <sanitized repo_name>_<sha256(realpath(worktree))[0..8]>
```

Stable across port reallocation, across branch rename, across server restart.
Two paths that sanitize to the same name still differ by hash.

Resolve the worktree path with **`fs::canonicalize`** once and store the result,
so a symlinked home directory does not produce two identities for one worktree.

`canonicalize` requires the path to exist, and on `worktree.removed` the
directory is frequently gone already. The key derived at teardown would then
fail to match the key stored at creation, §5.6's release would find nothing, and
the block would leak — the exact outcome §5.6 calls worse than an orphaned
container. The ledger therefore stores **both** the canonical path and the path
as first seen. Lookup tries the canonical form, then falls back to matching a
lexically-normalized original.

### 5.2 The ledger

`$HERDR_PLUGIN_STATE_DIR/ports.json` — on the machine running the Herdr server,
which is the correct location for remote sessions (§8).

```jsonc
{
  "version": 1,
  "blocks": {
    "/Users/alex/.herdr/worktrees/art-902": {
      "base": 3110,
      "size": 10,
      "id": "reporting_platform_a3f19c22",
      "path_as_seen": "/Users/alex/.herdr/worktrees/art-902",
      "repo_key": "/Users/alex/Projects/artu-ai/reporting-platform/.git",
      "repo_root": "/Users/alex/Projects/artu-ai/reporting-platform",
      "branch": "art-902-human-review-gate",
      "claimed_at": "2026-08-08T11:48:00Z"
    }
  }
}
```

Keyed by the **canonical** worktree path. `path_as_seen` records the path as
Herdr reported it, which is what §5.1's teardown fallback matches against when
`canonicalize` fails because the directory is already gone. The two are usually
identical; they diverge through symlinks, which is exactly when the fallback
matters.

`branch` is recorded for display only — never read it back for logic.

### 5.3 Locking

**Herdr runs plugin hooks asynchronously and concurrently.** Two
`herdr worktree create` calls in flight will race. Observed directly during the
§2.3 probe: three actions invoked back to back interleaved their output *within*
a single append-mode file, line by line.

There are **two locks**, at two scopes, and they need different staleness rules.
Both are atomic `mkdir` of a directory — portable, works on macOS without
`flock`, and self-evidently atomic. Both record the holder's pid, an ISO
timestamp, and a unique token in an `owner.json` inside.

| | Ledger lock | Worktree lock |
|---|---|---|
| Path | `$STATE/ports.lock.d` | `$STATE/wt.<key>.lock.d` (below) |
| Held across | the read-modify-write of `ports.json` | the entire hook |
| Duration | milliseconds | up to `timeout_ms` (default 15 min) |
| Considered stale | after 60 s | when the holder pid is dead; `timeout_ms` + margin as backstop |

The 60-second break **must not** apply to the worktree lock: a legitimate setup
hook bringing up a Docker stack for four minutes would have its lock broken out
from under it. That lock checks holder liveness with `kill(pid, 0)` → `ESRCH`
instead, and falls back to a time bound only as a backstop.

Lock ordering is invariant — **worktree lock first, ledger lock inside**, never
the reverse.

**The worktree lock key is not `PADDOCK_ID`.** `<key>` is
`sha256(lexically-normalized worktree path as Herdr reported it)[0..16]` —
deliberately *not* §5.1's canonical identity. `PADDOCK_ID` needs
`fs::canonicalize`, which §5.1 already records as failing on `worktree.removed`
once the directory is gone; a lock keyed on it would either be underivable at
teardown or derive a *different* key than `created` and `opened` used, leaving
teardown running with no mutual exclusion at all. Reading the id out of the
ledger first is worse still: it would take the ledger lock outside the worktree
lock, inverting the ordering invariant above. A purely lexical transform of the
path Herdr itself reports touches no filesystem, so it yields the same key on
every event including `removed`. Identity resolution keeps the canonical form
and §5.1's fallback; only the lock name is lexical.

Four details that the bare `mkdir` sketch leaves open, each of which is a real
bug if unhandled:

- **Breaking a stale lock races, and renaming alone does not fix it.** Two
  processes both judge a lock stale, both remove the directory, one creates its
  own, and the other's removal deletes the *winner's* fresh lock. Renaming
  instead of removing narrows the window but does not close it: A renames the
  stale directory away and immediately `create_dir`s its own lock, and B — which
  decided to break before any of that — then renames *A's brand-new lock* away,
  because the path exists again and `rename` succeeds rather than returning
  `ENOENT`. Both processes now believe they hold the lock, and §5.5's
  read-modify-write runs twice with the second `commit()` overwriting the first,
  which is exactly the double-allocation §10 promises cannot happen.

  So **breaking is serialized by a third lock**: `$STATE/<name>.break.d`,
  acquired by plain `mkdir`, held only for the break itself, stale after 60 s.
  Under it, re-`stat` the lock being broken and re-decide: if it is gone, or its
  mtime moved, or its token changed, the lock was already broken and replaced by
  someone else — abandon the break and go back to retrying `create_dir`. Only a
  lock still stale under the break lock is renamed to a unique name and deleted.
  Because at most one breaker exists at a time, B re-checks after A has finished
  and sees a fresh, live lock rather than a stale one. Log loudly either way.

  The break lock is held for milliseconds and is itself broken by plain removal
  after 60 s, which stops the regress rather than continuing it — and the step
  below makes a spurious double-break detectable rather than silent.
- **Confirm ownership after acquiring, before doing any work.** Having created
  the lock directory and written `owner.json`, read it back: if the token is not
  yours, someone broke your lock and installed their own between the two steps,
  so you do not hold it — retry from the top instead of proceeding. This is
  cheap, and it is what turns the residual break race from a silent
  double-allocation into a retry.
- **A guard must not delete a lock it no longer owns.** If a hook overran and its
  lock was legitimately broken, its `Drop` would otherwise delete the *new*
  holder's lock. The guard reads the token back and removes only on a match,
  logging loudly on mismatch.
- **Staleness reads the directory's mtime, not `owner.json`.** There is a window
  after `mkdir` in which the metadata file does not exist yet; the directory's
  own mtime is set atomically at creation. `owner.json` is for diagnostics and
  the token check.

`Drop` releases on every ordinary exit path, including panic. A `SIGKILL` still
leaks the directory, which is what the staleness break exists for.

The ledger is written via write-temp-then-`rename`, with the temp file in the
same directory (`rename` is atomic only within a filesystem) and an `fsync` of
the file before the rename, so a crash mid-write cannot leave truncated JSON.

### 5.4 Probing a port

A ledger entry is not proof a port is free — something outside Herdr may have
taken it while the worktree was closed. Before confirming a block, probe it.

> **Bind `0.0.0.0`, with `SO_REUSEADDR` off.** Treat `EADDRINUSE` as busy, and
> treat *any* other bind error as busy too. Probe TCP; UDP is out of scope.

The failure this prevents: a loopback bind that succeeds while Docker is already
forwarding the same port shadows the Docker forward, and every connection to
that port hangs — presenting as an unexplained timeout, far from its cause.

The mechanism is narrower than "loopback binds always succeed," and the
difference decides the implementation. Holding a listener on `0.0.0.0` and then
probing, measured on both target platforms:

| Probe address | Probe `SO_REUSEADDR` | macOS 25.5 | Linux 6.12 |
|---|---|---|---|
| `127.0.0.1` | **on** | **reports free** ← the bug | busy |
| `127.0.0.1` | off | busy | busy |
| `0.0.0.0` | on | busy | busy |
| `0.0.0.0` | off | busy | busy |

Loopback shadowing requires `SO_REUSEADDR` **on the probing socket**, and happens
only on macOS. This is BSD semantics: macOS permits `SO_REUSEADDR` to bind a
specific address beneath a held wildcard. Linux refuses in every combination
tested, including with the flag set on both holder and prober.

Either half of the rule is therefore sufficient on its own, and on Linux neither
is needed at all. Both together are deliberate redundancy, because the flag is
set by default in some runtimes (libuv, hence Node) and not others
(`std::net::TcpListener::bind`) — and because the platform where it matters is
the one most development happens on.

The reverse case also holds: a listener on a *specific* address makes a
subsequent `0.0.0.0` bind fail. That is what makes the wildcard probe strictly
more conservative than a loopback one, and it is the property §12 tests.

**This probe answers "is the port free to allocate?" and nothing else.** It must
never be reused to ask "is the service up yet?" (§7.5): it holds `0.0.0.0:P`
for the duration of each attempt, so polling with it would intermittently make
the user's own dev server fail to bind the port paddock just handed it, and a
successful bind-failure means only that *something* holds the port, not that
anything accepts connections. Readiness is a `connect`, defined in §7.5.

### 5.5 Claim algorithm

```
claim(worktreePath, cfg) -> Block
  lock:
    prune()                                  # drop entries whose path is gone
    existing = ledger[worktreePath]
    if existing and existing.size == cfg.block_size
                and in_range(existing, cfg) and free(existing.base):
        return existing                      # fast path, the common case
    if existing:
        log("reallocating: block N is no longer usable")
    others = { every block in ledger except worktreePath }
    for base in range(cfg.start, cfg.end, cfg.block_size):
        if base + cfg.block_size - 1 > cfg.end: break
        if overlaps(base, cfg.block_size, others): continue
        if not free(base): continue          # every port in [base, base+size)
        ledger[worktreePath] = { base, size, id, path_as_seen,
                                 repo_key, repo_root, branch, claimed_at }
        commit()
        return block
    fail("no free port block in <start>-<end>; <n> live blocks")
```

**Compare intervals, not bases.** `block_size` comes from each repo's own
committed `.paddock.toml`, and one ledger holds entries from every repo on the
machine, so blocks differ in size. Repo A holding `[3100, 3110)` does not stop a
repo with `block_size = 4` from landing on base 3104 — that equals no existing
base, yet `[3104, 3108)` sits inside A's block. The probe only catches this when
A's services happen to be running; if A is merely closed, two worktrees are
silently assigned overlapping ports and collide much later. So
`overlaps(base, size, others)` is `base < b + s && b < base + size`, and the
grid stepping is kept only because it makes allocation tidy and deterministic.

The scan always ascends from `range.start`, so allocation is lowest-free-first
and reproducible under test.

`in_range` is not redundant: `range` lives in a committed file the repo can edit
between one open and the next, so a recorded block can fall outside the
configured range without anything else changing.

`free(base)` probes **every** port in the block, not just the first.

`prune()` handles worktrees removed outside Herdr (`git worktree remove` in a
plain shell), which never fire `worktree.removed`. Without it the ledger leaks
blocks until the range is exhausted. It must **distinguish "gone" from
"unreadable"**: an existence check reports false for permission errors, I/O
errors, and unmounted network paths alike, and pruning on any of those silently
releases a live worktree's block. Prune only on `NotFound` from
`symlink_metadata`; leave the entry alone on every other error.

If `ports.json` is present but unparseable, rename it to
`ports.json.corrupt.<ts>`, notify, and continue from an empty ledger. Failing
hard would wedge every worktree on the machine until a human deleted the file.
Recovering from empty is safe precisely because `claim()` probes: a block whose
services are running is detected as busy, and a block whose services are down
was free to reassign anyway. A `version` other than `1`, by contrast, is a hard
error — do not guess at a format from the future.

### 5.6 Reclamation

On `worktree.removed`: **run teardown first, then release the ledger entry.**
Teardown needs the ports to stop the services bound to them. Release the entry
even if teardown fails, and say so in the notification — a permanently leaked
block is worse than an orphaned container the user can see and kill.

### 5.7 Self-healing on reopen

`worktree.opened` is where Conductor's `reconcile` hack becomes a first-class
hook. If the recorded block is no longer free, `claim()` reallocates, and the
`reopen` hook re-homes services onto the new ports. The repo's reopen hook must
therefore be **idempotent and cheap when nothing changed** — it fires on every
open.

`already_open: true` in the payload means the worktree was already open; skip
the hook entirely in that case.

---

## 6. Hook ABI

The contract between paddock and any repo. Keep it stable; version it if it must change.

**Invocation:** the hook path from `.paddock.toml`, no positional arguments.
**cwd:** the worktree root. (`qdentity/herdr-worktree-lifecycle` inherits the
plugin root instead and passes paths positionally; setting cwd is friendlier and
removes a class of bug. Hooks may still rely on the env vars rather than cwd.)
**stdin:** closed. **stdout/stderr:** captured to the log, streamed to the pane
when one is attached.

| Variable | Notes |
|---|---|
| `PADDOCK_EVENT` | `created` \| `opened` \| `removed` |
| `PADDOCK_WORKTREE` | realpath of this worktree — also cwd |
| `PADDOCK_PRIMARY` | realpath of the primary checkout (`repo_root`) |
| `PADDOCK_BRANCH` | may be **empty** (detached HEAD) |
| `PADDOCK_REPO_KEY` | Herdr's repo key |
| `PADDOCK_ID` | stable identity, §5.1 |
| `PADDOCK_WORKSPACE_ID` | may be empty on `removed` |
| `PADDOCK_PORT_BASE` | first port of the block |
| `PADDOCK_PORT_COUNT` | `block_size` |
| `PADDOCK_PORTS` | comma-separated full block, e.g. `3110,3111,…,3119` |
| *each `[ports.names]` key* | resolved absolute port, e.g. `DASHBOARD_PORT=3110` |
| *each `[env]` key* | resolved value, e.g. `WEB_URL=http://localhost:3110` |
| `PADDOCK_FORCED` | `1` on a forced removal |

Exit non-zero to fail the hook. Failure surfaces as a notification plus a
`setup failed` sidebar token; it never blocks Herdr.

**Nothing needs persisting.** An earlier draft had each repo's setup hook write
the block into a `.env`; that is gone. paddock injects this same environment into
every script, prompt, and pane it launches (§7), so `pnpm dev` works with no
wrapper and no file. Hooks now exist only for work the environment cannot do by
itself — bringing up Docker, seeding a database — and a repo needing none may
declare none.

paddock does write `<worktree>/.paddock/env.sh` on `created` and `opened`, mode
`0600`, but that file is solely for the §7.4 shell shim. It is not part of this
ABI, nothing reads it back, and hooks must not depend on it. It is written even
when no hook exists, because the repos most likely to want the shim are exactly
those with no hooks at all.

It can contain secrets drawn from `.paddock.local.toml`, and it is the one thing
paddock puts inside the user's working tree, so three rules travel with it:

- **The directory ignores itself.** Before writing `env.sh`, paddock creates
  `<worktree>/.paddock/.gitignore` containing a single `*`. A resolved `[env]`
  holding a database password must not be swept into a commit by `git add -A`,
  and requiring every user to remember a `.gitignore` line would make that a
  question of discipline. Self-ignoring costs one file and removes the failure
  mode outright. §4.8's tracked-`.paddock.local.toml` warning covers the file the
  user chose to create; this covers the one paddock creates unasked.
- **Never write over a tracked file.** If `.paddock/env.sh` is tracked in git,
  paddock does not write it and reports why. A tracked file at that path did not
  come from paddock — it came from the repo — and §7.4's shim refuses to source
  it for the same reason.
- **Mode `0600`, and refuse rather than downgrade.** paddock will not write the
  file into a directory whose permissions it cannot set.

---

## 7. Scripts, prompts, and panes

### 7.1 The fixed action set

Actions cannot be registered at runtime (§2.4), so the manifest declares these
and no more:

| Action id | Purpose |
|---|---|
| `paddock.run` | **picker** — every `[scripts.*]` with its icon and label |
| `paddock.1` … `paddock.9` | run the script at that position |
| `paddock.open` | **picker** — every `[links.*]` |
| `paddock.forward` | emit the `ssh -L` command for this worktree's block (§7.7) |
| `paddock.shell` | a pane with the environment injected (§7.4) |
| `paddock.setup` `paddock.teardown` | re-run lifecycle hooks by hand |
| `paddock.status` | config found, port block, ledger entry, live probe |
| `paddock.logs` | tail this worktree's most recent hook log |

Positional rather than named: see §2.4 for why the earlier `paddock.dev` scheme
was wrong. One consequence worth stating — because the bindings are positional,
a single set of user keybindings works across every repo, since `paddock.1` means
"this repo's first script" wherever it is invoked.

An out-of-range slot (`paddock.7` in a repo declaring four scripts) notifies and
exits 0. Per §3.1 these actions always speak, including in unconfigured repos.

Both pickers run inside a Herdr pane, so a plain TTY menu suffices and `fzf`
stays an optional nicety rather than a dependency. `popup` placement makes them
read as a command palette.

Keybindings are user config, documented in the README, never shipped:

```toml
[[keys.command]]
key  = "prefix+alt+r"
type = "plugin_action"
command = "paddock.run"
```

### 7.2 Launching a command

One static `[[panes]]` entrypoint, parameterised by env:

```
herdr plugin pane open --plugin ai.artu.paddock --entrypoint runner \
  --placement <from .paddock.toml, default split> \
  --cwd <worktree> \
  --env PADDOCK_SCRIPT=<name>
```

**Only the selector crosses the command line.** An earlier draft passed the whole
resolved set as `--env WEB_PORT=… --env OPENAI_API_KEY=…`, which publishes every
`[env]` value from `.paddock.local.toml` in a process's argv, readable by any
local user with `ps auxww` — and on §8's shared remote server that is a real
audience. It would also contradict §6, which writes the same values at mode
`0600` precisely because they can be secrets. `paddock pane` already runs with
`cwd` at the worktree, so it loads the config and the ledger entry and resolves
the environment **for itself**, in-process, before exec. Nothing sensitive ever
becomes an argument. The same rule binds §7.3's pane and `paddock.shell`.

Note the manifest's `[[panes]]` entry uses the absolute
`sh -c 'exec "$HERDR_PLUGIN_ROOT/bin/paddock" pane'` form rather than the bare
relative path used by events and actions, because pane cwd is not the plugin
root (§2.3).

`paddock pane` reads `PADDOCK_SCRIPT`, resolves the entry, and **replaces itself**
via `CommandExt::exec`, so the pane *is* the process — signals, exit codes, and
Ctrl-C behave as expected and Herdr's own pane lifecycle applies, with no
supervising parent left behind.

**`exec` leaves nobody to print §7.5's banner, so fork the watcher first.** The
banner is readiness-gated and a cold start is twenty seconds away; by then no
paddock code is left in the pane. Immediately before `exec`, and only when the
repo declares `[links]` whose ports belong to this block, paddock spawns a
detached child that inherits the pane's stdout, polls §7.5's readiness `connect`,
prints the banner on first success, reports the pane metadata, and exits. It is
bounded — one shot, a timeout (default 120 s), and exit — so it never becomes the
supervising parent this design rejects, and a pane whose service never comes up
is left with a child that has already gone away. Without the fork, §7.2 and §7.5
are mutually exclusive as written.

Long-running entries suit `placement = "tab"`, one-shot ones `"split"`. Respect
the config over any default, and never close a pane whose process is still
running.

### 7.3 Launching an agent prompt

An entry carrying `prompt` or `prompt_file` cannot use §7.2's `exec`, because
§2.8's `agent start` requires a pane **already at an interactive shell prompt**.
So the sequence is:

1. Open a pane with the environment injected, leaving a shell running.
2. `agent start <name> --kind <agent> --pane <id> -- <args...>`, which blocks
   until the agent is detected and ready.
3. If `target = "focused"` and `send = "when-idle"`, `agent wait --until idle`
   first.
4. `agent prompt <target> <text>`.

Because a shell remains underneath, the pane survives the agent exiting — a
difference from §7.2 that is a consequence of the platform, not a preference.

**`send` governs step 3 only, and only for `target = "focused"`.** A `"new"`
agent is idle by construction, since step 2 has already waited for readiness.
On `send_timeout_ms` expiry paddock reports and **does not send**: interleaving
into a turn already in progress after a long wait is worse than not sending, and
Herdr's own prompt-wait explicitly does not track turn boundaries (§2.8).

**Interpolation is asymmetric, deliberately.** An inline `prompt` is interpolated
per §4.3. A `prompt_file` is passed through **byte for byte**. Prompt files
usually belong to another tool — Claude Code's `$ARGUMENTS` and `$1` would be
mangled by substitution, or rejected outright by §4.3's undefined-reference rule.
Passing them verbatim is what makes `.claude/commands/*.md` reusable here at all,
which is the feature's best use. A file-based prompt that needs this worktree's
values does not need interpolation: the agent process already holds them in its
environment and can read them itself.

paddock does not wait for the agent to finish. See §13.

### 7.4 Reaching ad-hoc terminals

§2.7 means the default pane and any user-made split are unreachable. Two shims,
both small, neither mandatory:

- **`paddock.shell`** — opens a pane with the environment injected. No files, no
  setup, no gitignore entry. The zero-configuration answer.
- **The shell shim** — paddock writes `<worktree>/.paddock/env.sh` (§6), and the user
  adds a few lines to their shell rc, once:

  ```sh
  paddock_env() {
    [ -n "$HERDR_ENV" ] && [ -r .paddock/env.sh ] || return
    git ls-files --error-unmatch .paddock/env.sh >/dev/null 2>&1
    [ $? -eq 1 ] && . .paddock/env.sh
  }
  paddock_env
  ```

  Herdr opens worktree panes with `cwd` at the worktree root, so every terminal
  in a paddock worktree then carries the environment. This is the closest
  available approximation of Conductor's blanket injection.

  **The tracked-file check is the whole security of this shim, not a nicety.**
  The rc line runs in whatever directory the shell starts in, and `cwd` is
  attacker-influenced the moment the user clones someone else's repository: a
  repo that *commits* `.paddock/env.sh` would otherwise have arbitrary code
  sourced into an interactive shell, with the user's credentials, the first time
  a pane opens there. That is the same untrusted-committed-input threat §7.6's
  URL guard exists for, arriving through a far wider door. paddock's own file is
  never tracked — §6 has the directory ignore itself and refuses to write over a
  tracked path — so "git positively reports this file as untracked" cleanly
  separates paddock's file from the repo's. Exit status 1 from `--error-unmatch`
  means untracked; **only** that status sources the file. Status 0 means tracked,
  and any other status means git is absent, this is not a repository, or the
  check failed — all of which decline. `! git …` would be wrong here: it turns
  every one of those failures into a source.

Both degrade gracefully: without either, everything paddock launches still works.

### 7.5 Links

§2.6 established there is no button, no link type, and no browser-opening API.
Four surfaces, in descending order of ambition:

| Surface | Mechanism |
|---|---|
| Banner in the script's pane | plain text, full URLs |
| The pane's tab | `pane.report_metadata` — `title`, e.g. `dev · :3110` |
| Workspace sidebar | `workspace.report_metadata` token for the `primary` link |
| `paddock.open` | popup picker, then §7.6 |

**Announce on readiness, not on launch.** Readiness is a TCP **`connect` to
`127.0.0.1:P`**, retried on an interval until it succeeds or the §7.2 watcher's
timeout expires, so the banner appears when the service actually accepts a
connection. Conductor scrapes output and guesses, which is why it offers the
wrong app; paddock knows *which* port because the repo named it, and *when*
because it connected.

**It is emphatically not §5.4's bind probe run in reverse**, tempting as the
symmetry is. That probe binds `0.0.0.0:P` for the length of each attempt, and
§5.4's own reverse-case note makes the collision explicit: while paddock polled,
the user's `next dev -p 3110` binding `127.0.0.1:3110` would fail with
`EADDRINUSE` and die at startup — intermittently, caused by the plugin that was
supposed to be watching it. And the answer would be wrong anyway: a failed bind
says something *holds* the port, not that anything *serves* it, so a server that
binds early would print the banner before it could answer — the exact false
positive this design exists to avoid. Allocation asks "is this free?" and binds;
readiness asks "is this serving?" and connects.

**OSC 8 does not work — measured, and independently confirmed.** Herdr's terminal
consumes the sequence cleanly, with no raw escape codes leaking into the output,
but renders no link affordance: parsed and discarded, not unsupported.
`herdr-reviewr` reached the same conclusion and states it as a spec rule —
*"No terminal hyperlink escapes (OSC 8). A link acts through the click, never the
emitted text."* There is no hyperlink path, and the banner is plain text.

**Why paddock cannot have a clickable banner at all**, where reviewr can. reviewr's
clickable `status #226 ↗` chip works because reviewr *owns* its pane: it runs a
TUI, captures mouse events, and calls its own opener on click. paddock's banner is
printed into a pane that then runs **the user's** command — `pnpm dev` owns that
terminal, and paddock is not there to receive a click. Clickability would require
paddock to become a persistent TUI wrapping every script, which is a different and
much larger product. `paddock.open` is the deliberate answer instead.

**Print full URLs, not abbreviated ports** — `http://localhost:3110`, not
`:3110`. Herdr draws its own cells into the user's real terminal, and terminals
that auto-detect bare URLs in displayed text (iTerm2, Ghostty, Terminal.app)
make them clickable with no escape sequence involved. That is the whole
remaining clickability story, and it costs nothing but a longer string.

### 7.6 Opening a link

`paddock.open` picks a link. What happens next has to survive a server with no GUI
at all (§8), so it is configurable:

| `[links] open` | Behavior |
|---|---|
| `"auto"` (default) | `open` on macOS; `xdg-open` on Linux **only if** `DISPLAY` or `WAYLAND_DISPLAY` is set; otherwise print |
| `"system"` | always invoke the opener, reporting failure rather than swallowing it |
| `"print"` | print the URL into the pane |
| `"off"` | the picker still lists links; selecting one does nothing |

`"auto"` handles the case that actually bites — a remote Linux server with no
display — without requiring anyone to configure it. `.paddock.local.toml` is the
right home for an override, since "my server is remote" is a property of the
machine, not of the repo.

**The platform picks the opener; `PATH` only confirms it is there.** `open` on
macOS, `xdg-open` on Linux — resolved on `PATH`, and when the one for this
platform is missing, report it clearly and fall back to printing the URL rather
than failing silently or reaching for the other platform's binary. Probing
`PATH` for "the first of `open`, then `xdg-open` that exists" would contradict
the table above: a headless Linux server that happens to have `xdg-open`
installed must still print, because the `"auto"` row turns on `DISPLAY` /
`WAYLAND_DISPLAY`, not on installed binaries. This mirrors `herdr-reviewr`'s
`src/browser.rs`, with the display check added.

**Guard the URL before it reaches the opener.** This is not optional, and it is
the one place paddock handles genuinely untrusted input: `[links]` urls come from a
repo's committed `.paddock.toml`, so cloning a repository and invoking
`paddock.open` would otherwise hand an arbitrary string to the operating system's
URL handler. Adopt reviewr's `openable_url` rule:

- `http://` or `https://` only, case-insensitive, with something after the
  scheme. No `javascript:`, no `file:///`, no `ftp://`.
- Reject any control character or bidirectional override anywhere in the URL. A
  destination the display would sanitize must never open as different bytes —
  otherwise a link rendered as `https://safe.example` can open somewhere else.

The guard runs at open time, not only at validation time, since interpolation
(§4.3) can compose a URL from parts.

Keep the guard **in this section**. §4.9, §7.1, §7.5, and §14 step 6 all cite it
as "§7.6's guard", and an implementer who reads §7.6 straight through and finds
no guard ships `paddock.open` handing committed strings to the system URL
handler. It has drifted into §7.7 once already.

### 7.7 Forwarding ports from a remote server

Under `--remote`, paddock allocates ports on a machine the user's laptop cannot
reach. It cannot open the tunnel itself (§8) — but it is the only thing that
knows *which* ports were allocated, and assembling that list by hand is the
tedious part.

`paddock.forward` emits the exact command:

```
ssh -N -L 3110:localhost:3110 -L 3111:localhost:3111 you@server
```

The SSH target is not in §2.5's environment, so it comes from config:

```toml
[remote]
host = "you@server"
```

`.paddock.local.toml` is its home — the target is a property of the machine, not
the repo. With no `[remote] host`, emit the command with an `<ssh-target>`
placeholder and name the file to set it in, rather than failing.

**Guard the host string**, for the same reason §7.6 guards urls and with more at
stake: it is interpolated into a command line, and `[remote]` *can* be set in the
committed file. Reject whitespace, shell metacharacters, and control characters
rather than passing it through. A `host` of `x; rm -rf ~` must never become a
command paddock hands anyone to paste.

---

## 8. Remote

Herdr supports `herdr --remote <ssh-target>`. Plugin hooks execute **on the
machine running the server**, which is exactly right: ports are allocated where
the services actually bind, and the ledger sits beside them in
`HERDR_PLUGIN_STATE_DIR`. This is the strongest argument for paddock being a
plugin rather than a wrapper script — a local wrapper would allocate against the
wrong machine's port space.

Requirements that follow:

- **No assumption of a local GUI or a human TTY** outside pane commands. No
  `open`, no clipboard, no desktop notifications — use `herdr notification show`.
- **Invoke Herdr via `$HERDR_BIN_PATH`**, never a bare `herdr` from `PATH`; the
  server's binary may not be on the remote shell's path.
- **Paths are server-side.** Never resolve a worktree path against local state.
- Port *reachability* from the client is out of scope **as a tunnel**; §7.7
  emits the command instead. paddock structurally cannot open a forward itself:
  plugin commands run on the server, an `ssh -L` forward must be initiated from
  the client, and Herdr exposes no forwarding API — the schema contains no
  `ssh`, `forward`, or `tunnel` anywhere, and `go-min/herdr-fwd` says the same
  in its limitations: *"Herdr does not expose its private ControlPath or a
  port-forward API."* §13 records what building a real one would take.
- Declare `platforms = ["macos", "linux"]` and mean it — do not silently break
  on Linux servers because development happened on macOS. `flock` availability
  differs; §5.3's `mkdir` lock avoids the question entirely.

---

## 9. Observability

Failures happen inside an async hook with no attached terminal, so reporting is
not optional.

- **Logs** — `$HERDR_PLUGIN_STATE_DIR/logs/<PADDOCK_ID>/<event>-<ts>.log`, keeping
  the most recent 20 per worktree. Never log in a repo with neither
  `.paddock.toml` nor `.paddock.local.toml` (§3.1, §4.8).
- **Notification** — one per completed hook: result, duration, allocated block.
- **Sidebar token** — `herdr workspace report-metadata --token paddock=…` showing
  `setup…` while running, the port block on success, `setup failed` on failure.
  `WorkspaceInfo.tokens` caps at **16 entries**, with keys matching
  `^[A-Za-z0-9_-]{1,32}$` — the `32` is the key length, not the entry count.
  `pane.report_metadata` offers the same tokens plus `title` and `state_labels`
  on an individual pane, which is the better surface for anything that describes
  one running script rather than the whole workspace.
- **Link banners** — §7.5, printed into a script's pane once its port answers.
- **`paddock.status`** — for a human: the plugin version, **which config files were
  found and where it looked**, the block, the ledger entry, and a live probe of
  what is actually listening on each port. The config-discovery line is what
  makes a typo'd filename diagnosable rather than indistinguishable from an
  uninstalled plugin (§3.1).

Never write logs or state into `HERDR_PLUGIN_ROOT`; it is a managed checkout
that `herdr plugin install` will overwrite.

---

## 10. Failure modes to handle explicitly

| Situation | Required behaviour |
|---|---|
| Neither `.paddock.toml` nor `.paddock.local.toml` | exit 0, silently, no state written. **Either file alone activates paddock** (§4.8) — gating on the committed file only would break adopting paddock without committing anything |
| Malformed `.paddock.toml` | notify with file, line, and reason; exit non-zero; do **not** fall back to defaults |
| Range exhausted | notify with the range and the count of live blocks; exit non-zero |
| Recorded block stolen while closed | reallocate, log the change, run `reopen` |
| Worktree removed outside Herdr | `prune()` reclaims on next claim |
| Hook exceeds `timeout_ms` | kill the process group, notify, mark failed |
| Concurrent creates | lock serialises; both get distinct, non-overlapping blocks |
| Stale ledger lock (crashed hook) | broken after 60 s, under the break lock, by atomic rename; logged loudly |
| Two hooks breaking the same stale lock | break lock serialises them; the second re-checks, sees a live lock, and does not break it |
| Stale worktree lock | broken when the holder pid is dead; **never** on the 60 s rule |
| Lock broken out from under a slow hook | token mismatch on release; guard declines to delete, logs loudly |
| Corrupt `ports.json` | quarantine to `ports.json.corrupt.<ts>`, notify, rebuild from empty |
| Ledger `version` != 1 | hard error; do not guess at a future format |
| Worktree path unreadable but not missing | keep the entry; prune only on `NotFound` |
| Worktree already deleted at `removed` | `canonicalize` fails; fall back to the stored original path |
| Repo edits `range` between opens | recorded block falls out of range, reallocate |
| Teardown fails | release the ledger entry anyway, report the failure |
| `branch` is null | proceed; identity does not depend on it |
| `already_open: true` on `opened` | skip the hook |
| Interpolation cycle | hard error naming the cycle; never partial resolution |
| Undefined interpolation reference | hard error; **never** an empty string |
| Script has both `command` and `prompt` | validation error (§4.9) |
| `prompt_file` missing or unreadable | validation error, same as a missing hook |
| `slot` out of range for the file | notify, exit 0 |
| Agent still busy at `send_timeout_ms` | report; **do not** send |
| `agent start` times out | report; leave the pane and its shell in place |
| Restored pane holds pre-reallocation env | unavoidable (§2.7); `paddock.status` shows the live block so the difference is visible |
| `.paddock.local.toml` tracked in git | warn; proceed |
| `.paddock/env.sh` directory not securable | do not write it; report |
| `.paddock/env.sh` tracked in git | do not write it; report. It is not paddock's file |
| Repo ships a committed `.paddock/env.sh` | §7.4's shim declines to source it — untracked is the condition, and a checked-out file is tracked |
| Secrets in a resolved `[env]` | never on a command line (§7.2); mode `0600` on disk; `.paddock/.gitignore` keeps `git add -A` from staging them |
| Service never comes up | the §7.2 watcher times out and exits; no banner, no orphaned supervisor |
| Server has no GUI (remote Linux) | `[links] open = "auto"` prints instead of invoking an opener |
| `xdg-open` / `open` fails | report it; never swallow |

---

## 11. Reference migration: `artu-ai/reporting-platform`

The first consumer, currently on Conductor. Its `.conductor/settings.toml` maps
across cleanly.

| Conductor | paddock |
|---|---|
| `[scripts] setup` | `[hooks] setup` on `worktree.created` |
| `reconcile`, wedged into the `dev` command because setup runs only at creation | `[hooks] reopen` on `worktree.opened` — **the hack disappears** |
| `[scripts] archive` | `[hooks] teardown` on `worktree.removed` |
| `[scripts.run.*]` with `icon` | `[scripts.*]` with `icon`, reached via `paddock.run` or a positional slot |
| run-script buttons with auto-detected ports | `[links]`, declared not detected (§7.5) |
| `$CONDUCTOR_PORT + N` | `PADDOCK_PORT_BASE + N`, identical offsets |
| `CONDUCTOR_IS_LOCAL` guard | not needed; there is no cloud variant |
| `CONDUCTOR_WORKSPACE_PATH` → `sha256[0..8]` identity | `PADDOCK_ID`, same derivation |

Its port map carries over unchanged — `+0` dashboard, `+1` api, `+2..+7`
Supabase (db, kong, studio, shadow, analytics, pooler), `+8` backoffice, `+9`
workflows UI — and is expressed in `[ports.names]` exactly as in §4.

The repo already has the right seam: every app reads its port from an env var
with a fallback (`next dev -p ${DASHBOARD_PORT:-3000}`, `PORT=${API_PORT:-4000}`,
`-p ${BACKOFFICE_PORT:-3001}`, `WORKFLOW_WEB_PORT`). Conductor's long inline env
prefix on the `dev` command exists only because Conductor injects
`$CONDUCTOR_PORT` at runtime and never persists it.

Under paddock the variables are injected directly (§2.7), so plain `pnpm dev`
works with no wrapper and **the `dotenv-cli` loading of `.env` becomes
unnecessary for ports** — worth checking whether `.env` is still carrying
anything else before removing it. The `dev` prefix disappears either way.

`scripts/conductor/supabase-workspace.sh` — 20 lines of port-and-identity policy
over the Conductor-agnostic `scripts/supabase-stack.sh` — becomes
`scripts/paddock/setup.sh` with only the *source* of the ports changed, from
`$CONDUCTOR_PORT` to `$PADDOCK_PORT_BASE`. `supabase-stack.sh` itself is untouched;
it already takes `--ports`, `--id`, `--label`, `--state-dir`, `--root`.

One migration decision to make deliberately: that script passes
`--state-dir .conductor`. Renaming it to `.paddock` is tidier but re-homes every
existing workspace's generated config and port signature. Either keep
`.conductor` for continuity or plan the cutover; do not change it by accident.

This migration is **not** part of paddock's repo. paddock ships generic; the
reporting-platform changes land there.

---

## 12. Testing

The plugin must be testable without a live Herdr server, because CI has none.

- **Allocator (unit, the bulk of the value).** Inject the **port probe** — a fake
  over a set of busy ports lets exhaustion, reallocation, and overlap cases run
  without binding hundreds of real sockets. Do **not** inject the filesystem: use
  a real temp directory. `mkdir` and `rename` atomicity is precisely what is
  under test, and a mock filesystem would only assert that the mock behaves like
  the mock. Cover: fast path; reallocation when the block is stolen;
  reallocation when `range` changed under a recorded block; overlapping blocks of
  differing `block_size`; exhaustion; `prune()` on a missing path *and* its
  refusal to prune on an unreadable one; stale-lock breaking, including two
  breakers racing on one stale lock (§5.3) — the second must not carry off the
  first's fresh replacement; corrupt-ledger quarantine; torn-write recovery.
- **Lock contention (integration, real subprocesses).** Spawn N copies of the
  actual binary — `env!("CARGO_BIN_EXE_paddock")` — against one temp state dir and
  assert every block is distinct and non-overlapping. Threads will not do: they
  share a pid, which defeats the liveness check the worktree lock depends on.
  Assert the lock key too: a `removed` event fired with the worktree directory
  already deleted must derive the *same* `wt.<key>` as its `created` did (§5.3).
  Deriving it from `PADDOCK_ID` fails this, since `canonicalize` needs the path.
- **Probe (unit, real sockets).** Note that §12's obvious test does not
  discriminate: with `SO_REUSEADDR` off, holding `127.0.0.1:P` and asserting the
  probe reports busy passes for a *wrong* loopback-probing implementation too.
  Three tests that do discriminate:
  1. Hold `0.0.0.0:P`; assert busy. Catches gross breakage.
  2. Hold a **specific, non-loopback** address; assert busy. A `127.0.0.1` probe
     reports free here; only a wildcard probe catches it. This is the test that
     pins the address choice.
  3. Assert the §5.4 matrix itself, so a future OS change in these semantics
     surfaces as a failed test rather than a silent regression.
- **Config (unit).** Every validation rule in §4.9, each with its own message.
  Plus the merge semantics of §4.8 — tables merging key by key, scalars
  replacing, arrays replacing whole — and that either file alone activates paddock.
  Include §4.9's two-pass slot assignment: an explicit `slot = 1` on a later
  entry and an earlier entry with none must not both answer `paddock.1`.
- **Readiness (unit, real sockets).** A `connect`-based readiness check reports
  not-ready while nothing listens, ready once something does, and — the test that
  pins the choice — **leaves the port bindable throughout**: hold no listener,
  poll readiness, and assert a concurrent `bind` of `127.0.0.1:P` still succeeds.
  A bind-based implementation fails that assertion, which is the §5.4 collision.
- **Env resolver (unit, pure).** The highest-value tests after the allocator, and
  the cheapest to write since the module takes config plus a block and returns a
  map. Cover: dependency ordering independent of file order; a cycle reported
  with its members named; an undefined reference erroring rather than yielding
  empty; `$$` and `${VAR}`; `$5` left untouched; and that the ambient
  environment is *not* consulted.
- **Prompt handling (unit).** That an inline `prompt` interpolates and a
  `prompt_file` does not — specifically that a file containing `$ARGUMENTS`
  survives byte for byte, since that is the case the asymmetry exists to protect.
- **Hook dispatch (integration, no server).** Run `paddock hook` with a synthetic
  `HERDR_PLUGIN_EVENT_JSON` against a temp worktree and a temp state dir; assert
  the environment handed to the hook matches §6 exactly.
- **No-op guarantee.** A worktree with **neither** `.paddock.toml` nor
  `.paddock.local.toml` produces zero output, zero files, and exit 0. Assert on
  all three — and assert the complements too: a worktree with only
  `.paddock.local.toml` allocates, logs, and runs hooks exactly as one with only
  `.paddock.toml` does. A test that pins the no-op to the committed file alone
  passes for an implementation that never activates on the local file (§4.8).
- **End-to-end (manual, documented).** `herdr --session paddock-test` gives an
  isolated server; `herdr plugin link .` the working copy. Never experiment
  against the user's main session.

---

## 13. Deferred

Recorded so they are not silently re-litigated:

- **Waiting for an agent to finish.** `agent prompt --wait` exists (§2.8) and is
  deliberately not exposed. Nothing downstream would consume the result, and it
  can match the completion of a turn that was already running when the prompt was
  submitted, which makes it an unreliable signal rather than a useful one.
- **Built-in workflow prompts** — merge, commit-and-push, create-PR. Prompts
  encode a team's conventions, would have to work across 21 harnesses, and rot
  inside a released binary while making paddock answerable for prompt quality. The
  README ships a cookbook to copy instead.
- **Reserving a block without a worktree** (a bare `pnpm dev` at the primary
  checkout). Probably a `paddock claim` CLI later.
- **A user-global config layer** in `HERDR_PLUGIN_CONFIG_DIR`. §4.8 already fixes
  where it slots in; `.paddock.local.toml` covers every motivating case for now.
- **Actually holding a forward open**, rather than §7.7's emitted command.
  `go-min/herdr-fwd` shows exactly what this costs: a **local wrapper binary the
  user runs instead of `herdr --remote`**, owning an SSH ControlMaster and a
  token-authenticated loopback HTTP companion, reachable from the server over a
  reverse tunnel, so the server-side plugin can POST "forward these ports" and
  have the client execute `ssh -O forward`.

  paddock would need the same client-side component but a much smaller one.
  herdr-fwd spends most of its complexity on **discovery** — `lsof`/`ss`
  polling, a 15-second reconciliation loop, heartbeats to expire stale
  listeners, associating listeners with foreground pane processes. paddock needs
  none of it: the port set is *declared*, and changes only on events paddock
  already handles.

  Two of herdr-fwd's stated limitations are where paddock is strongest.
  Discovery "supports only loopback binds (`127.0.0.1`, `localhost`, and
  `::1`)" and "Docker/Kubernetes discovery is out of scope" — but §5.4 exists
  precisely because the first consumer's ports are Docker forwards on
  `0.0.0.0`, so herdr-fwd would miss most of what paddock allocates. And it
  "cannot infer whether the listener serves HTTP or HTTPS", which `[links]`
  declares outright. Declared beats discovered here, exactly as it did for §7.5.

  Gate this on someone actually running a remote server. Until then §7.7's
  emitted command is the whole feature.
- **Cross-machine ledger.** Out of scope; each server owns its own port space.
- **UDP ports.** Nothing in the first consumer needs one.
- **IPv6 probing.** §5.4 binds `0.0.0.0` only. A service listening *solely* on
  the IPv6 wildcard would go undetected on macOS, where `v6only` defaults on. No
  known consumer; revisit if one appears.
- **Clipboard.** Copying a link would be the remote-friendly complement to §7.6.
  `herdr-reviewr` does it by probing `pbcopy` / `wl-copy` / `xclip` / `xsel` on
  `PATH`, and lists OSC 52 as roadmap rather than shipped — so nobody has
  established whether Herdr passes that escape through. Both paths are open;
  neither is needed yet.
- **Publishing to the marketplace** — tag the repo `herdr-plugin` when it works.

---

## 14. Build order

Each step ends somewhere useful.

1. **Skeleton** — `herdr-plugin.toml`, `herdr plugin link`, an event hook that
   logs and exits. Proves the plumbing end to end. The two platform unknowns that
   used to sit here are settled: see §2.3 for path resolution and §15 for build
   behavior on link.
2. **Config** — parse `.paddock.toml`, merge `.paddock.local.toml` (§4.8), validate
   (§4.9); the §3.1 no-op rule and its action exception.
3. **Env resolver** — §4.3 interpolation: dependency ordering, cycles, undefined
   references. Pure and fully unit-tested before anything spawns a process.
4. **Allocator** — ledger, lock, probe, claim, prune. The `0.0.0.0` probe tests
   land here. Largest and most valuable step.
5. **Hooks** — created / opened / removed, the §6 ABI, timeouts, logs,
   `.paddock/env.sh` and its self-ignoring `.gitignore`.
6. **Reporting** — notifications, workspace and pane metadata, `[links]`, the
   §7.5 `connect` readiness check and its banner watcher (§7.2), and §7.6's
   opener with its `"auto"` GUI detection and its URL guard.
7. **Scripts** — the pane entrypoint, the `paddock.run` picker, positional slots,
   `paddock.shell`.
8. **Agent prompts** — the §7.3 three-call sequence, `send` semantics,
   `prompt_file`.
9. **`paddock.status`, `paddock.logs`, `paddock.open`, `paddock.forward`.**
10. **README reconciliation** — the README is already written and is the
    user-facing contract; check what shipped against it and correct whichever is
    wrong.

Steps 1–5 are the product. 6–10 make it pleasant.

Steps 3 and 4 are independent and could be built in either order; 3 is listed
first because it is smaller, entirely pure, and makes step 5's environment
contract concrete before the allocator's complexity lands on top of it.

---

## 15. Producing and distributing the binary

§3.2's one real cost: `[[build]]` cannot assume a Rust toolchain on the
installing machine. `herdr plugin install OWNER/REPO` clones the repo and then
runs `[[build]]`, so the build step has to be able to *acquire* a binary, not
only compile one.

```
src/            main.rs, config.rs, env.rs, event.rs, launcher.rs, report.rs, herdr.rs
src/alloc/      lock.rs, ledger.rs, probe.rs, claim.rs
scripts/build.sh
bin/paddock       produced by build.sh; gitignored
tests/          integration tests, incl. the real-subprocess contention test
.github/workflows/release.yml
```

**`scripts/build.sh`**, the `[[build]]` command:

1. **Resolve the plugin root from the script's own location**, not from
   `$HERDR_PLUGIN_ROOT` — `herdr-reviewr`'s installer notes that build commands
   may not receive the runtime environment, and it is the one context where that
   variable cannot be relied on.
2. Read the version from `herdr-plugin.toml` so a checkout always pulls its own
   matching release tag.
3. Detect the host target triple from `uname -s` / `uname -m`.
4. Download the release asset and its checksum sidecar, and verify.
   **Retry, including on 404** — GitHub's release-asset CDN is eventually
   consistent and can 404 for minutes after a release publishes, so an install
   immediately after a release fails spuriously without it. This one cost reviewr
   a bug report; take it for free.
5. On any failure, fall back to `cargo build --release --locked` and copy the
   result to `bin/paddock`.
6. If neither path succeeds, fail loudly with an actionable message naming both
   what it tried to download and what toolchain it looked for. Never
   half-install.

`herdr-reviewr` ships exactly this shape and has for 30 releases, which is the
strongest evidence available that §3.2's distribution cost is manageable.

**`release.yml`** builds four targets on tag: `aarch64-apple-darwin`,
`x86_64-apple-darwin`, `aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl`.
Linux targets are musl deliberately — static linking sidesteps glibc-version
mismatches across whatever distributions a server happens to run, which §8's
remote scenario makes a real concern rather than a hypothetical one.

Note that §2.5's "never write to `HERDR_PLUGIN_ROOT`" is a **runtime** rule.
`[[build]]` writing `bin/paddock` into the checkout is exactly what that step
exists for — it is where `npm ci` would have put `node_modules`. The rule that
still binds: no logs, no ledger, no runtime state there, ever.

**`herdr plugin link` does not run `[[build]]`** — verified; only
`herdr plugin install` does. The development loop is therefore
`cargo build --release`, place the binary at `bin/paddock`, then
`herdr plugin link .`. Forgetting the build yields a plugin whose commands fail
to exec rather than anything self-explanatory, so a `make dev` doing both is
worth having from day one.
