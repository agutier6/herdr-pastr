# paddock — build brief

**Status:** built. This document was the contract; §16 records where the contract
turned out to be wrong once it met a live server.
**Date:** 2026-08-08, corrected 2026-08-09
**Target:** Herdr `>= 0.8.0`

> **Read §16 before trusting §2.** Six "verified platform facts" below did not
> survive contact with `herdr 0.8.0`, and two of them would have shipped real
> bugs. Each is corrected in place *and* listed in §16 with what it cost.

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
id = "paddock"                 # ASCII letters, digits, dot, colon, underscore, hyphen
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

**An action id may not contain a dot.** Measured: `id = "paddock.run"` fails the
whole link with `invalid_plugin_action_id`, while `run`, `paddock_run`,
`paddock-run`, `paddock:run` and `1` are all accepted. The reason shows up in
keybindings, which name an action `<plugin_id>.<action_id>` — a dot inside the
action id would make that string ambiguous.

That decides the plugin id. paddock's actions are bare (`run`, `1`…`9`, `open`,
`forward`, `shell`, `status`, `logs`, `setup`, `teardown`) and the plugin id is
the bare `paddock` rather than a reverse-DNS `com.example.paddock`, because that is
the only id under which the name a user binds is `paddock.run`. Both the
qualified `herdr plugin action invoke paddock.run` and the explicit
`invoke run --plugin paddock` resolve.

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

**paddock does not use this CLI.** It speaks the socket at `$HERDR_SOCKET_PATH`
directly: newline-delimited JSON, `{"id","method","params"}` in — `params` is
required even when empty — and one line back, `{"id","result"}` or
`{"id","error":{"code","message"}}`. Three reasons, each measured:

- **The CLI cannot return a pane id.** §7.3's agent sequence needs
  `plugin_pane_opened.plugin_pane.pane.pane_id`, and no CLI verb prints it.
- **The CLI cannot request `popup`.** `--placement` accepts
  `overlay|split|tab|zoomed`; the protocol accepts `popup` as well.
- It is one `connect` instead of a process spawn on a path Herdr walks several
  times per event.

**`plugin.pane.open`'s targeting rules are not in the schema**, which types every
field as independently optional. Measured against 0.8.0:

| placement | target | reply |
|---|---|---|
| `overlay`, `popup` | **neither** `workspace_id` nor `target_pane_id` — *"overlay and popup plugin panes target the active pane"* | bare `{"type":"ok"}`, **no pane id** |
| `split`, `zoomed` | `target_pane_id` required — *"split and zoomed plugin panes target an existing pane"* | `plugin_pane_opened` |
| `tab` | `workspace_id` | `plugin_pane_opened` |

Only one popup may be open at a time; a second is `plugin_pane_open_failed:
popup already open`. And because a popup is never named, §7.3's agent sequence
cannot use one — which is why §4.9 rejects a prompt entry that asks for it.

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

Over the socket, `wait` on `agent.prompt` is an **options object**
(`{until[], timeout_ms}`), not the flag the CLI makes it look like. Sending
`"wait": false` makes the server drop the connection without answering. Not
sending it is how you decline the wait.

**`agent.start` returns before the agent will accept a prompt.** Measured with
`claude`, second by second after `agent.start` answered `agent_started`:

| | `agent_status` | `interactive_ready` | `agent.prompt` |
|---|---|---|---|
| +0 s | `unknown` | `null` | `agent_not_ready` |
| +1 s | `idle` | `null` | `agent_not_ready` |
| +3 s | `idle` | `true` | accepted |

So neither the name resolving nor the status settling is the signal —
**`interactive_ready` is**. Two traps around it: it is the same field that says
a bare pane has reached its shell prompt (which is what step 1 of §7.3 waits
for, ~12–30 s for a cold shell), and it arrives as **`null`** before it is
known, even though the schema types it as a plain boolean. A strict
deserializer therefore fails on a perfectly good reply and silently defeats
every readiness gate built on it.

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

**A `removed` has no config files to look at** — Herdr deleted them with the
checkout (§5.6) — so it decides the same question from state paddock itself
wrote: a ledger entry for this path, or a staged teardown under this key. With
neither, it exits 0 having written nothing. That includes the failure to read the
ledger: `ports.json` is one machine-wide file, so it answers identically for a
worktree that has an entry and one that never did, and reporting it before the
gate would put a line in the plugin command log for every `worktree.removed` on
the machine, nearly all of them in repos paddock has never touched.

That gate decides more than this event's own work. §5.6's garbage collection of
staged teardowns is machine-wide rather than the removed repo's, and a removal
is what performs it, so it too runs only for a removal past the gate: the tree
may be shared, but what the collection says about it lands in the command log of
the one repo Herdr fired the event for.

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

~~There is also a defect this choice avoids by construction. §5.4 requires the
probe socket to leave `SO_REUSEADDR` unset — and libuv, and therefore Node, sets
it by default on every listening socket. `std::net::TcpListener::bind` sets no
such flag.~~

**That paragraph is wrong, and it is the most expensive error in this document.**
`std::net::TcpListener::bind` sets `SO_REUSEADDR` on **every** listener on every
non-Windows platform. Measured: hold `0.0.0.0:P` with a `std` listener, then
`getsockopt(SO_REUSEADDR)` reads back non-zero, and a `std` bind of
`127.0.0.1:P` **succeeds** — which is §5.4's matrix row 1, the exact bug that
section exists to prevent. Rust and Node are in the same boat here; Rust is
still the right choice for the other two reasons.

So §5.4's probe cannot be written with `std::net`. It is `libc::socket` /
`bind` / `close` with a hand-filled `sockaddr_in` and no `setsockopt` — the
smallest thing that satisfies the rule.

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
- A prompt entry may not set `placement = "popup"` or `"overlay"`. Herdr opens
  those without naming the pane (§2.6) and `agent start` takes a pane id, so the
  prompt could never be delivered. Reject it at load rather than at keypress.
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

That fallback is how a removal finds its entry at all, so it also settles what
else may be named after the path. §5.6's staged teardown is named after the
**recorded** original rather than the spelling its own event carried, because
anything keyed on a spelling the ledger does not hold is reachable in fewer
cases than the entry is — and a removal that finds its ports but not its hook
tears nothing down while reporting that there was nothing to tear down.

### 5.2 The ledger

`$HERDR_PLUGIN_STATE_DIR/ports.json` — on the machine running the Herdr server,
which is the correct location for remote sessions (§8).

```jsonc
{
  "version": 1,
  "blocks": {
    "/Users/you/.herdr/worktrees/feature-a": {
      "base": 3110,
      "size": 10,
      "id": "web_app_a3f19c22",
      "path_as_seen": "/Users/you/.herdr/worktrees/feature-a",
      "repo_key": "/Users/you/Projects/example-org/web-app/.git",
      "repo_root": "/Users/you/Projects/example-org/web-app",
      "branch": "feature-a-human-review-gate",
      "claimed_at": "2026-08-08T11:48:00Z"
    }
  }
}
```

Keyed by the **canonical** worktree path. `path_as_seen` records the path as
Herdr reported it, which is what §5.1's teardown fallback matches against when
`canonicalize` fails because the directory is already gone — and, for the same
reason, what §5.6's staged teardown directory is named after and what §5.5's
`prune()` asks its busy question about. The two paths are usually identical;
they diverge through symlinks, which is exactly when all three uses matter.

An entry written by a paddock predating this field carries an empty one, and
each reader above is then left with what it holds on its own: §5.6's staged copy
is keyed on whichever spelling the event carried, `prune()` asks about the
entry's key. Those agree only while §5.1's two spellings do, and where they
diverge the removal runs no teardown and leaves a `0600` copy of the resolved
`[env]` with nothing to consume it. §5.5's next claim writes the field in from
the event that found the entry — the one moment it can be filled honestly, since
the checkout exists and the event names it. An entry still blank when its own
`removed` arrives is past that moment, and §5.5 says what is left of the case
there: the copy survives its removal unrun, for §5.6's sweep to collect once the
block is released.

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
| Considered stale | after 60 s | when the holder pid is dead, or when that holder has gone a day without touching the lock; for a lock that names no holder, `timeout_ms` + margin — or 60 s when the caller has no hook to size that with (§5.6) |

The 60-second break **must not** apply to a worktree lock that names a holder: a
legitimate setup hook bringing up a Docker stack for four minutes would have its
lock broken out from under it. That lock checks holder liveness with
`kill(pid, 0)` → `ESRCH` instead, and falls back to a time bound only for a
directory no holder ever wrote itself into.

A recorded pid is evidence that expires, so liveness is not the *whole* rule
either. A machine losing power mid-hook leaks the directory with a pid inside,
and after the reboot that number belongs to some unrelated process which answers
`kill(pid, 0)` exactly as the holder did; believing it forever would wedge the
key permanently and hold the block out of circulation with it (§5.5).

So the day-long bound measures the holder's **silence**, not the lock's age:
**a worktree holder touches its own lock directory once a second for as long as
it works**, and a contender reads that mtime. Age would condemn live hooks. §4.6
puts no ceiling on `timeout_ms`, so a day is a legal committed value; and the
deadline that kills an overrunning hook is monotonic while a directory's mtime is
wall-clock, so a laptop shut for a day mid-teardown presents a live pid on a lock
whose mtime is a day old with nothing wrong at all. A holder still working says
so every second, which makes a day of silence a crash whatever the pid says.
That asymmetry has one consequence for the breaker: waking from suspend
manufactures silence that never happened, so a breaker that has decided a *live*
pid's lock is silent waits out a few heartbeats before acting, and abandons the
break when a beat lands.

A clock is left with the one case no pid can decide: a directory naming nobody,
from a `SIGKILL` landing between the `mkdir` and the ownership write, or from
that write failing on a full `$STATE`. Nothing ever runs under one — a guard is
handed out only once the ownership write has landed and been read back — so it is
debris rather than somebody's hook, and which number clears it follows from what
the reader can honestly claim. A contender that is about to run a hook has that
hook's `timeout_ms` and uses it plus a margin, since it can afford to wait the
debris out under its own budget. Every reader that has no hook to name uses
60 s: `prune()` (§5.5), the "setup is still running here" wait a script pane
makes before it starts, §5.6's removal with nothing staged, and §5.6's sweep of
the staged copies, which asks `prune()`'s question of the same directory. They
read one directory and must not disagree — one of them freeing the block while
another still refuses the key it belongs to is a block handed out under a key
nobody can take.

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

Five details that the bare `mkdir` sketch leaves open, each of which is a real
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
- **A contender's wait has to outlast the bound it breaks on.** Give the two the
  same number and the one case a clock still decides — the ownerless directory
  above — becomes breakable at the exact instant the wait expires: the contender
  spins the whole backstop, breaks the directory, and gives up on the next line,
  a quarter of an hour of nothing and no hook run, from one failed ownership
  write on `$STATE`. The slack has to cover the break lock's own wait, the break,
  and one poll, so the process that did the breaking is the one that then takes
  the lock. The ledger lock has the property already, by waiting 75 s on a bound
  of 60.
- **Staleness reads the directory's mtime, not `owner.json`.** There is a window
  after `mkdir` in which the metadata file does not exist yet; the directory's
  own mtime is set atomically at creation, and it is the same field a live holder
  refreshes — so one `stat` answers both how old the lock is and whether anyone
  is still behind it. `owner.json` is for diagnostics and the token check.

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
        if not existing.path_as_seen:        # only ever blank, only ever once
            existing.path_as_seen = worktreePath; commit()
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

**The fast path writes one field, and only when it is blank.** §5.6 hangs on
this path leaving a recorded spelling alone, so that a worktree's staged copy
stays where its first claim put it and every later open finds it there; a blank
`path_as_seen` (§5.2's entry from an older paddock) is not a spelling to keep,
and leaving it blank costs a secret per legacy worktree: the readers that reach
the entry are left keying on different things — the staged copy on whichever
spelling the event carried, `prune()` on the entry's key — and a removal
arriving under the other spelling misses the copy entirely. Writing it
changes nothing about the open that does it — what lands is the spelling that
claim would have keyed on regardless, so only the removal that follows can tell
the difference — and a repaired entry never comes back here, since a non-empty
field is never rewritten however this event spells the path.

**What the repair does not reach is a blank entry whose next event is its own
`removed`**, and no keying rule reaches that one either. §5.1's lookup answers
for a blank entry through its canonical key alone — the other two readings
compare against the blank field and against that same key — so the spelling such
a removal keys §5.6's copy on *is* the key, and there is no second spelling left
to try. The copy is wherever the last open put it, under the spelling that event
carried and which nothing surviving the removal records: that removal reports no
`teardown` declared when one was and releases the block with the repo's
containers still up, which is the same harm as the reverse gap in §5.6 and is
reached the same way. The copy itself is not lost to the machine. Once the block
is released it belongs to no worktree the ledger records, and §5.6's sweep
collects it by the canonical path it holds as `PADDOCK_WORKTREE`. That is the
one reading left: nothing surviving the removal names the spelling the copy's
directory is called after, so no event of that worktree's own can reach it
again.

`prune()` handles worktrees removed outside Herdr (`git worktree remove` in a
plain shell), which never fire `worktree.removed`. Without it the ledger leaks
blocks until the range is exhausted. It must **distinguish "gone" from
"unreadable"**: an existence check reports false for permission errors, I/O
errors, and unmounted network paths alike, and pruning on any of those silently
releases a live worktree's block. Prune only on `NotFound` from
`symlink_metadata`; leave the entry alone on every other error.

A missing directory is not sufficient on its own either.
`herdr worktree remove` deletes the checkout **before** the event fires, so an
entry reads as garbage for the whole length of its own teardown (§5.6).
`prune()` therefore also leaves alone an entry whose `wt.<key>.lock.d` is held
by a live process. That is a `stat` of the lock directory and never an
acquisition, so §5.3's worktree-lock-first ordering is intact even though the
check runs under the ledger lock.

`prune()` asks that of **both spellings the entry knows** — the recorded
`path_as_seen` and the entry's own key — because the two keyings of §5.3's lock
are not one string. A lifecycle event keys the lock on the path *that event*
reported, since only a lexical transform survives a checkout the removal can no
longer resolve, while everything reached through the entry keys on the spelling
the entry recorded; §5.1's two spellings diverge through a symlink, and a
`removed` arriving under the resolved name then holds the lock named from the
entry's key while `path_as_seen` still names the symlinked one. Asking about the
recorded spelling alone finds that lock free and hands the block on while the
staged teardown is still stopping the services bound to those ports — the case
this paragraph exists to prevent, arrived at through the one input §5.6's keying
rule is about. An entry naming no spelling falls back to its key, which makes
the second question the same as the first. The pair is everything the entry can
name, and §5.3's ban on deriving a lock key from the ledger is why there is
nothing else to ask; it costs nothing to be sure of, because a removal reporting
a third spelling reaches neither the entry (§5.1) nor the copy (§5.6), so it
runs no teardown and releases nothing, and what it leaves behind is exactly the
garbage collected here.

A dead holder pid reads as free — the same rule `worktree_lock` breaks on — and
so does a live one that has not touched its
lock for a day, on §5.3's reasoning that a pid silent that long is a recycled
number rather than a hook, since a working holder refreshes the directory every
second: the checkout is already gone, so nothing will ever acquire the key again
and settle the question, and a block held out on that evidence never comes back.
A directory with no `owner.json` at all reads as free after 60 s, so a process
killed between the `mkdir` and the ownership write cannot wedge a block against
prune either. Both bounds are the ones §5.3 breaks on, so prune stops honouring a
lock at the same moment acquisition stops believing it — the 60 s here is the
same 60 s §5.6's hookless removal breaks an ownerless directory with, because a
lock nobody ever wrote an owner into records a process that died before it could
do any work. Nothing is *broken* by these rules; they only decide whether a block
may be reclaimed, so §5.3's ban on applying the 60 s clock to a worktree lock
that names a holder is untouched.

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

**Herdr deletes the checkout before it fires the event** — forced or not,
measured both ways. So at `removed` there is no `.paddock.toml` to read and no
`scripts/paddock/teardown.sh` to execute: both lived in the directory that just
went away. Taken literally, the paragraph above describes a hook that could
never run once.

The fix is to take the copy while the worktree still exists. On every `created`
and `opened`, paddock stages the teardown script and the resolved environment
under `$HERDR_PLUGIN_STATE_DIR/teardown/<key>/`, mode `0700`/`0600` —
the same posture as `.paddock/env.sh`, and for the same reason, since the
environment can hold secrets. On removal it runs that copy, with `cwd` at the
**primary checkout**, since the worktree is precisely what is gone.
`PADDOCK_WORKTREE` still names the old path, and the ports are unchanged, so
`docker compose -p "$COMPOSE_PROJECT_NAME" down -v` works untouched.

**`<key>` is §5.3's digest of the spelling the *ledger* recorded, not of the one
the event carried.** §5.1 is why the two can differ at all: identity and the
path spelling are separate things, they diverge through a symlink — a symlinked
home, macOS's `/tmp` — and at `removed` the ledger is the only surviving record
of either, because the directory that could settle the question is gone. A
removal reaches its entry through §5.1's fallback, which matches the canonical
key *and* the recorded `path_as_seen`, so a directory named from whichever
spelling this event happened to arrive with answers for strictly less than the
lookup that found the entry. Where the entry is found and the directory is not,
three things follow at once: the removal reports that no `teardown` was declared
when one was, the repo's `docker compose down -v` never runs, and the copy —
`0600`, holding the resolved `[env]`, so possibly a live API key — is left with
nothing that will ever run it, for the sweep below to collect long after the
removal it belonged to could have. So the key reaches
exactly as far as the lookup does: the copy is named after what the entry says,
and `created` stages it under the spelling the claim recorded rather than the
one it asked with, since §5.5's fast path leaves a recorded spelling alone and
an entry therefore keeps its first claim's spelling for every open that follows.
Only when no entry names a spelling is the event's own all there is to key on:
none was ever claimed here or the ledger could not be read, which is exactly the
case where §3.1 lets the directory decide whether paddock may speak at all, or
the entry predates the field and no open has repaired it yet — and that open is
where §5.5 fills the field in, precisely so that this is the last removal for
which the two can disagree.

The reverse gap does not close, and no keying rule closes it. A `removed` that
names a symlinked path whose `created` named the resolved one matches no entry
at all — nothing surviving the removal names the setup's spelling — so §5.5's
`prune()` reclaims the block and the staged copy stays where it is, unrun, until
the sweep below collects it.

That removal takes the same per-worktree lock every other lifecycle event
takes, keyed on the as-seen path *this event* carried — which is *why* §5.3's
key is lexical rather than canonical, since the checkout is already gone by the
time it is derived. Only the staged copy takes its key from the ledger, and it
takes it from a plain read made before the lock rather than under the ledger
lock, so §5.3's ordering invariant is untouched: it governs acquisitions, and
this acquires nothing. A *lock* named out of the ledger is the case §5.3 rules
out on its own terms.
Because Herdr deletes the checkout first, a removal has no config to find and so
never reaches the lock the ordinary dispatch takes: it takes one of its own —
and with a hook staged to run under it, it takes that lock on §5.3's ordinary
terms, **waiting** on a holder rather than declining on the first miss. A
removal arriving while a setup or reopen hook is
running therefore blocks behind that hook instead of answering at once, which
is the one thing it must not do: answering at once releases a block whose ports
the running hook is still binding, and the next `claim()` hands them straight
on. §10 lists this among the cases a repo can hit, because a
`herdr worktree remove` that sits there for minutes is otherwise
indistinguishable from one that has wedged. How long it waits is the *staged*
hook's own `timeout_ms` plus §5.3's margins, because that hook is what it is
about to run under the lock — and since §4.6 gives a repo one `timeout_ms` for
all three hooks, a removal is willing to wait exactly as long as the setup it is
queued behind is allowed to take.

The deletion order is another program's, so **neither route may be the only one
that is right.** A `removed` whose checkout is somehow still on disk is routed
like any other event — config, ordinary dispatch, ordinary lock — and from there
it owes exactly what this section asks of the orphan path: the same
re-confirmation below, the same notifications, and the same three obligations:
the staged teardown is run or deliberately not run, the staged copy is cleared or
deliberately kept — a kept copy is the copy of the worktree that holds the path
now, for that worktree's own `removed` to consume, and the sweep below is what
reaches a copy no `removed` will ever name — and the
sidebar tokens go with the worktree they described. Which route runs is decided by a race
inside Herdr, and a user cannot tell from the outside which they got.

**A removal with nothing staged does not queue at all.** A repo that declares no
`teardown` leaves this path an entry to release and no hook to run, so no
`timeout_ms` describes anything it is about to do, and borrowing the fifteen
minutes of §4.6's default would hold a Herdr event process open for a quarter of
an hour to do what §5.5's `prune()` does for free the moment the holder exits. It
waits a second — enough to catch a holder already inside its `Drop`, which turns
a "busy" into a finished removal — and otherwise takes the paragraph below. It
takes nothing from a holder either: with no hook of its own it has no honest
bound to judge somebody else's by. A lock naming *nobody* is not somebody else's
hook, though, and this path is both the one that leaks such directories and,
with the checkout gone, often the last event a key will ever see — so it ages one
out at §5.3's 60 s, the bound `prune()` and the pane's wait already apply to the
same evidence.

If the lock cannot be taken, paddock releases nothing, runs nothing, reports
it, and leaves the entry for `prune()` to reclaim once the holding process is
gone: whoever holds that lock is running a hook against these exact ports, and
a teardown beside it is precisely the concurrency §5.3 exists to forbid. The
staged copy does not survive that exit unless something is there to want it.
With the checkout gone nothing will ever fire for this path again, so keeping
the file leaves a resolved `[env]` on disk at `0600` until some later removal's
sweep happens to pass it — an unbounded wait for a file this event can delete
now: it is discarded unrun, and the notification says so. A *configured* worktree back at
the same path is the other case — the copy under this key is that worktree's,
written by a `created` holding the lock we just failed to take, and it stays for
that worktree's own `removed`.

**Once the lock is held, nothing read before the wait is evidence any more.** A
removal can sit behind a setup for a repo's whole `timeout_ms`, and every key in
this section is the worktree path, so a `herdr worktree remove` followed by a
create that lands on that same path leaves the
ledger entry, the staged copy and the lock all reading as the old worktree's
while describing the new one. Run blind, that tears down a stack whose setup has
just finished and hands a live worktree's ports to the next claim. So a removal
re-reads three things under the lock and compares them with what it saw before
the wait:

- **the checkout** — one standing here now, where this removal's own was already
  gone, is a `created` that has taken the key over;
- **the staged copy**, which every `created` and `opened` rewrites, and which is
  the only reading that catches §5.5's fast path, where a second claim finds the
  recorded block still the right shape and still free and rewrites nothing at
  all;
- **the ledger entry**, which catches a second claim that *did* reallocate. It is
  read under the ledger lock — §5.3's ordering holds, worktree lock first, and
  the guard is dropped again before the hook runs rather than stalling every
  claim on the machine for the length of a teardown. That lock is also what
  orders the read against `prune()`: prune publishes its decision under it, and a
  prune that has not yet looked finds this worktree's lock held and leaves the
  entry alone.

Any of the three having changed means the state under this key belongs to
another worktree: nothing is torn down, nothing released, the staged copy stays
for the worktree that owns the path now, and the event says so and exits 0. No
entry at all means `prune()` took it while the removal waited, or none was ever
claimed here — the ports are the ledger's to hand on, so nothing is released and
the staged copy is discarded unrun rather than left `0600` on disk. An entry
nobody can read is §10's "unknown, never no entry": neither half of the removal
runs, and the copy is discarded when the checkout is gone and kept when a
configured worktree is back at the path, which is the same question the busy
exit above answers the same way. None of the three readings is a proof and
neither is the conjunction — a re-staging byte-identical to the last, after a
fast-path re-claim, leaves nothing to see — but they refuse every case where a
replacement worktree is live and observable, and what a removal declines to
touch `prune()` reclaims later.

**One notification per completed hook, and none for a removal that ran none**
(§9). A teardown that ran reports its result, its duration and the block that
went back, on both routes above; a repo with no `teardown` completed no hook, and
a block returning to circulation is not news. Failure is the other way round and
reports which half failed, because a teardown that left containers running and a
release that left the block recorded are different problems with different fixes.

**Once it has finished being a removal, a `removed` that found state of
paddock's own sweeps `$STATE/teardown`.**
`created` writes the staged copies and `removed` consumes them, which leaves on
disk for the life of the machine every copy that pair never meets over: the
reverse gap above, where neither the entry nor the copy is reachable, and a
reallocating open reporting a spelling other than the recorded one, which stages
under the new key and abandons the old — §5.5 rewrites a recorded spelling when
it reallocates, and only then. A third path arrives at the same place: §5.5's
entry that records no spelling, met by its own `removed` before any claim
repaired it, is found by its key while its copy sits under whichever spelling
the last open carried. Each abandoned directory is `0600` over a
resolved `[env]`, so possibly a live API key, and nothing in that pair will ever
come back for it: the same harm the keying rule above exists to prevent, arrived
at down three paths no keying rule reaches.

A removal is the only event that owes the sweep. It is the only one that can
make a copy garbage at all, since nothing else stops a worktree claiming ports;
it is the first moment a reallocation's leftovers can be told apart from a copy
the next `removed` will run, because until then the worktree they belong to is
still recorded; and it is the only one that can afford a directory scan, since
`created` and `opened` fire on every open and every session restore for every
repo on the machine while a removal has already run a hook and waited on two
locks. It runs after the event's own work and under none of the locks that work
took: under this removal's own worktree lock the sweep would read that hold as a
removal in flight and skip precisely the copies its own worktree stranded.
§5.5's `prune()` and `claim()` hold the live set already and are still the wrong
home for it — §3 layers the launcher above the allocator, and both hold the
ledger lock, one file every repo on the machine shares, so a directory scan
taken there stalls every other claim for its duration.

**Deleting a copy a removal is about to run would be far worse than the leak.**
So the question is not which copy is garbage but whether anything can still
claim this one, and it has to be answered for every input §5.1's lookup answers
for. The live set is therefore **every spelling that lookup matches an entry
by** — each entry's key and its recorded `path_as_seen` — taken from the ledger
as the strings they are and never resolved against the filesystem. Resolving
them would answer nothing here and could answer wrongly: an entry outlives its
checkout for the whole length of its own teardown, and `canonicalize` failing on
it is exactly when the recorded spelling stops resolving to the key. Every
worktree the lookup still answers for therefore keeps its copy, which is the
property this sweep lives or dies by: a copy it discards is a copy no removal
could have reached through the ledger.

A staged copy names its worktree twice, and the two names are §5.1's two
spellings — which is what lets both be checked against that one list:

- **The directory's own name**, §5.3's digest of the spelling the ledger
  recorded. A copy belonging to a live entry is named after one of that entry's
  own spellings whatever the copy says about itself, so this reading holds where
  `teardown.json` is unreadable, truncated, or half re-staged.
- **`PADDOCK_WORKTREE`**, the canonical path resolved while the checkout still
  existed, which is that worktree's ledger key. It is the one fact in the copy
  that does not depend on how any event spelled the path, and it is the reading
  that reaches a copy staged under a spelling the entry no longer holds — which
  is precisely what a reallocating open abandons.

Between them they cover both halves of §5.1. A worktree reached through a
symlink has a copy that names the resolved path and a directory named after the
symlinked one, so matching on either alone reads a live worktree's copy as
unclaimed the moment the other half is the one the ledger happens to hold — the
common case, not a rare one, since a symlinked home or macOS's `/tmp` produces
it. Neither reading widens what is deleted: each one only keeps.

Three further readings keep a copy the live set does not name, and a copy
survives if *any* of them says so:

- **A checkout still on disk**, judged by §5.5's rule that only `NotFound`
  counts as gone, since permission and I/O errors report the same absence for a
  worktree that is merely unreachable.
- **Either worktree lock** — the digest naming the staging directory, and the
  copy's own canonical path — the same pair `prune()` asks about and for the
  same reason, so a removal in flight is visible under whichever spelling its
  event reported. Both are a `stat` and a read; neither acquires anything.
- **Anything the sweep cannot identify.** A directory with no readable
  `teardown.json` is a staging caught between its two writes, for a worktree
  that is very much alive. This is the one thing the sweep can never reclaim: a
  copy whose `teardown.json` never becomes readable again — a torn write nothing
  re-stages over, because the worktree it belonged to is gone — stays for the
  life of the machine. Deleting on ignorance is the trade it exists to refuse,
  and a directory that will not say whose it is offers nothing else to check.

What makes a copy collectable at all is `PADDOCK_WORKTREE` alone: a directory
named by a digest cannot be read back into a path, so the directory's name can
keep a copy but never condemn one. An entry that records no spelling (§5.2's legacy
case) contributes its key alone — an empty string normalizes to `.` and a `.` in
the live set would claim every copy that resolved to one — and its key is the
very path its copy holds as `PADDOCK_WORKTREE`, so the one name such an entry
has is the one that defends it.

A ledger nobody can read stops the sweep rather than emptying it — this
section's refusal to hear "unknown" as "no entry" bites hardest here, where an
empty live set is every staged copy on the machine. Every other failure is
swallowed: this is garbage collection, and a state directory that cannot be read
is no reason to fail the removal that asked. Each collected copy is named on
stderr, which §6 puts in the plugin command log for whoever asks later where a
worktree's resolved `[env]` went.

**§3.1 gates the sweep**, on the same reading that decides whether the removal
may speak at all: a config found on the ordinary route, or — with the checkout
gone — a ledger entry or a staged copy under this key. The tree being swept is
machine-wide while the event that triggers it is not. `worktree.removed` fires
for every repo on the machine, and the one line the sweep can print goes to
stderr, which Herdr keeps in the plugin command log of *the repo that got the
event*: in a repo paddock was never set up in that is a line about some other
repo's worktree, and "no log, no notification, no state" forbids it. Nothing is
lost by waiting. A stray copy is stray until something collects it, and the next
removal in a repo paddock is set up in takes it — which is the only kind of repo
that can have staged one.

Two consequences a repo has to design around, both in the README: the script
that runs is the one staged at the last open rather than whatever HEAD says now,
and `cwd` is the primary checkout. The staged copy is deleted with the ledger
entry, and re-staged with no teardown declared clears it — so dropping the hook
does not leave the old one queued.

This is also why §5.1's "the ledger stores both paths" matters more than it
looks: at `removed` the ledger is the *only* surviving record of the worktree,
and the identity in it is the one the log directory and `PADDOCK_ID` must keep
using. Re-deriving identity at teardown reads the worktree label instead of the
repo name and produces a different id.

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
**stdin:** `/dev/null`. **stdout/stderr:** the log file, opened for append and
handed to the hook directly rather than a pipe paddock reads — `/dev/null` when
no log could be opened, never an inherited descriptor. Anything the hook
backgrounds inherits those descriptors and keeps them after paddock exits, so a
hook ending in `npm run dev &` leaves a live server whose output keeps landing
in that log; redirect (`>/dev/null 2>&1 &`, or `nohup`) if you would rather it
did not. §9 is where that file's bounds live, because most of what a long-lived
log holds is written by a descendant paddock never sees. paddock's own lines go
to the same file and to stderr, which Herdr records in the plugin command log.

Two properties follow from the log being a real file rather than a pipe, and
both are load-bearing. **`O_APPEND` is what makes one open file description safe
to share**: every write lands at the end whatever the offset says, so a hook that
seeks on fd 1 cannot land on top of paddock's own lines. And **the log carries no
write bit** once it is open. Opening it *by name* is the one way past append-only
ordering, and on Linux `/dev/stdout` and `/dev/fd/1` are symlinks through
`/proc/self/fd` to whatever fd 1 is — so `echo x > /dev/stdout` and
`… | tee /dev/stdout`, ordinary things for a hook to write, re-open this file
with `O_TRUNC` and discard everything in it, including the ERROR line the failure
notification is about to point at. What is left reads as an unremarkable log that
started later, which is worse than a missing one. The re-open re-checks the mode
and fails with `EACCES`; the descriptor the hook inherited was checked when
paddock opened it and keeps working. Root bypasses the mode check, so this
narrows the exposure rather than closing it — the path cannot be hidden from
`/proc/self/fd`. macOS is unaffected either way, since `/dev/fd/N` there dups
rather than re-opens.

| Variable | Notes |
|---|---|
| `PADDOCK_EVENT` | `created` \| `opened` \| `removed` when a `worktree.*` event ran the hook; **empty** otherwise |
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

**"Otherwise" includes a hook.** §7.1's `paddock.setup` and `paddock.teardown`
re-run the very hooks this section describes, from a keypress rather than an
event, and §7.2's scripts, §7.3's agents and `paddock.shell` are handed this
same environment; none of them is a `worktree.*` event, so none of them can
name one. A hook that dispatches on the variable —
`case "$PADDOCK_EVENT" in created) seed_db ;; opened) migrate ;; esac` — then
falls through every arm and exits 0 having done nothing, in the one situation
where somebody is watching it run. Give the empty value an arm, or branch on
what the worktree looks like rather than on how the hook was reached.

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

`PADDOCK_EVENT`, `PADDOCK_WORKSPACE_ID` and `PADDOCK_FORCED` are written into
it empty. They describe one lifecycle event and the file outlives that event by
days: a shell that sources it is not running a hook, and does not belong to the
workspace that happened to be open when it was written.

It can contain secrets drawn from `.paddock.local.toml`, and it is the one thing
paddock puts inside the user's working tree, so four rules travel with it:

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
- **Nothing under `.paddock` is followed.** paddock creates the directory only
  if the name is free and refuses if a symlink or a non-directory is already
  there; `env.sh` and `.gitignore` inside it are held to the same rule.
  `create_dir_all` treats a symlink to a directory as the directory, `chmod` is
  not `lchmod`, and an atomic rename lands wherever the parent resolves to — so
  a repo committing `.paddock` as a symlink to `$HOME` would get `$HOME`
  chmod'd `0700` and `$HOME/.gitignore` replaced with `*`. paddock is a global
  plugin (§3.1): every repo on the machine reaches this code.

---

## 7. Scripts, prompts, and panes

### 7.1 The fixed action set

Actions cannot be registered at runtime (§2.4), so the manifest declares these
and no more:

Names below are the full `<plugin_id>.<action_id>` form a keybinding uses; the
manifest ids themselves are bare (`run`, `1`…`9`, `open`, …) because §2.4 bans
the dot, and the plugin id is `paddock` so the two compose to exactly this.

| Action | Purpose |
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

`paddock.setup` and `paddock.teardown` run the §6 hook under §5.3's worktree
lock, keyed the way §7.2's wait is — on the path the ledger recorded, never the
pane's own `getcwd`. A pane keyed on the resolved path takes a lock nobody else
holds and runs a second setup beside the lifecycle event's, against one port
block, printing exactly the lines it prints when it did not.
The lock ends with the hook: a pane holds its popup open on `stdin` until
somebody presses Enter, which may be tomorrow, and a guard living that long is
indistinguishable from a wedged setup to the next `worktree.opened`. What the
popup shows on failure is the end of that hook's log and the log's path, because
§6 sends the hook's own output to the file rather than through this pane, and an
`exited 3` alone names neither the reason nor where to find it.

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
herdr plugin pane open --plugin paddock --entrypoint runner \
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

**`exec` leaves nobody to print §7.5's banner, so fork the watcher first.**
The banner is readiness-gated and a cold start is twenty seconds away; by then
no paddock code is left in the pane. Immediately before `exec`, and only when
the repo declares `[links]`, paddock spawns a detached child that inherits the
pane's stdout, polls §7.5's readiness `connect`, prints each link's line on
first success, and exits. Gating is **per link**, and what it gates on is
§7.5's `connect` to loopback — so the *host* decides, not the digits. A url
this machine can answer for (`localhost`, `127.0.0.1`, `0.0.0.0`, `::1`) is
watched on the port its authority names, or on its scheme's own default when it
names none: `http://localhost` is `:80`, and a plan that read it as portless
would print its banner in the instant the pane execs a server that has bound
nothing yet. **That default is the watcher's alone.** §7.5's other two surfaces
render a port for a human to read, and `:80` in a tab title is a number no repo
wrote, sitting beside a `dev` whose block owns quite different ones — so they
show only what the url actually names. A url naming another machine is watched on nothing at all, however
plainly it names a port — probing loopback for `https://grafana.internal:3000`
answers about whatever unrelated process happens to hold 3000 here, and gating
the plan on that starves every other link in it for the full timeout. Such a
link has nothing to wait for, so it rides along with the first link that does
answer, on the reasoning that one service in a plan coming up is the best
available evidence the pane is serving. A plan in which *no* link has a
local port to watch waits for nothing at all: it prints at once and exits,
rather than sitting out the timeout holding a banner it can never release. It
is bounded — one shot, a timeout (default 120 s), and exit — so it
never becomes the supervising parent this design rejects, and a pane whose
service never comes up is left with a child that has already gone away. Without
the fork, §7.2 and §7.5 are mutually exclusive as written.

**A script launched while setup is still running waits for it.** Setup can take
minutes, and a dev server started against a database that is still coming up
looks like a bug in the app rather than a race. Before it execs, the pane asks
§5.3 whether a live process holds this worktree's lock — a read of the directory,
never an acquisition, so it takes nothing and orders against nothing — prints
that it is waiting, and waits, bounded by the same `timeout_ms` the hook is and
interruptible with Ctrl-C. `paddock.shell` and the pane an agent starts in do the
same, for the same reason. The key is the path Herdr reported, which is the one
the ledger recorded at `created`, and not the pane's own `getcwd`: the two differ
on a checkout reached through a symlink — a symlinked home, macOS's `/tmp` — and
a pane keyed on the resolved path asks about a lock nobody holds, starts at once,
and prints exactly the lines it prints when the wait worked.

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
    [ -n "$HERDR_ENV" ] || return
    [ -d .paddock ] && [ ! -L .paddock ] || return
    [ -r .paddock/env.sh ] && [ ! -L .paddock/env.sh ] || return
    git ls-files --error-unmatch .paddock/env.sh >/dev/null 2>&1
    [ $? -eq 1 ] && . .paddock/env.sh
  }
  paddock_env
  ```

  Herdr opens worktree panes with `cwd` at the worktree root, so every terminal
  in a paddock worktree then carries the environment. This is the closest
  available approximation of Conductor's blanket injection.

  **The tracked-file check is what makes this shim safe, and it only holds
  while the path it checks is the path it sources.**
  The rc line runs in whatever directory the shell starts in, and `cwd` is
  attacker-influenced the moment the user clones someone else's repository: a
  repo that *commits* `.paddock/env.sh` would otherwise have arbitrary code
  sourced into an interactive shell, with the user's credentials, the first time
  a pane opens there. That is the same untrusted-committed-input threat §7.6's
  URL guard exists for, arriving through a far wider door. paddock's own file is
  never tracked — §6 has the directory ignore itself and refuses to write over a
  tracked path — so "git positively reports this file as untracked" cleanly
  separates paddock's file from the repo's.

  That separation is a claim about *paths*, and a symlink breaks it:
  `--error-unmatch` matches index entries, so a repo that commits `.paddock` as
  a symlink to a tracked directory gets exit status 1 — "untracked" — for a
  file git is very much tracking, and the shim would source it. Hence the two
  `[ ! -L … ]` guards ahead of the git call. §6 has paddock write a real
  directory holding real files and refuse anything else, so the guards never
  reject paddock's own output; they reject only a layout paddock did not
  create.

  Exit status 1 from `--error-unmatch` means untracked; **only** that status
  sources the file. Status 0 means tracked, and any other status means git is
  absent, this is not a repository, or the check failed — all of which decline.
  `! git …` would be wrong here: it turns every one of those failures into a
  source.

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

The two middle rows read a port out of a link's url and print it only when the
url names one on a host this machine answers for.
`https://grafana.internal:3000` is a port on somebody else's machine presented as
one of the block's, and `http://localhost` names none at all; both leave a bare
`dev` in the tab and an unadorned badge in the sidebar. §7.2's watcher asks a
different question of the same url and rightly gets a different answer. Which
link each row reads differs: the tab takes the `primary` one, or the first
declared where no link is primary, since a pane with a title and no port is
still a pane worth labelling; the badge is the `primary` link's alone, and a repo
that marks none gets no badge rather than an arbitrary one.

**Announce on readiness, not on launch.** Readiness is a TCP **`connect` to
loopback** — `127.0.0.1:P`, then `[::1]:P`, because `localhost` resolves to the
v6 address first on a good many systems and some servers bind only that —
retried on an interval until it succeeds or the §7.2 watcher's timeout expires,
so the banner appears when the service actually accepts a connection. Conductor scrapes output and guesses, which is why it offers the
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

**A checkout with no block still has links.** Worktree events fire only for
worktrees, so the primary checkout has no block and nothing to interpolate
against; `http://localhost:$WEB_PORT` genuinely cannot be resolved there. A url
that refers to nothing is in no such position — it reads the same in every
checkout — so `paddock.open` offers it and opens it normally, and refusing it
because some *other* entry in the same table needs a block would say something
untrue about this one. The entries that do refer to something are listed as
written, `$WEB_PORT` and all, and opened not at all: the guard above passes a
template happily, since its subject is schemes and confusable characters rather
than substitution, and would hand the literal string to a browser.

"Refers to nothing" is not "is already its own url", and the difference is one
character. §4.3 makes `$$` a literal dollar, so `?amount=$$5` names no variable
and is offered here — but it is still a template, and handing it over unchanged
opens `…=$$5` in the primary checkout and `…=$5` in a worktree, from one
committed line. It goes through the same interpolation every other checkout runs
it through, against an empty set since there is nothing to resolve.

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
  the most recent 20 per worktree and none of them over 4 MiB. Never log in a repo
  with neither `.paddock.toml` nor `.paddock.local.toml` (§3.1, §4.8).

  **A file count is not a bound on a file.** §6 hands the hook this file rather
  than a pipe, so whatever it backgrounds keeps appending for the rest of its
  life with paddock long exited — a dev server in a crash-restart loop, a watcher
  at a megabyte a second, tens of gigabytes over a workday on somebody's home
  filesystem. An event is the only moment paddock is running for that worktree
  and therefore the only place either bound can be applied at all: it prunes the
  count and empties anything over the cap, leaving a note in place of what it
  dropped. Between events a log may exceed the cap; the next event for that
  worktree reclaims it.

  Both bounds have to respect a writer paddock cannot see. A log over the cap is
  **emptied, not unlinked** — the process filling it holds a descriptor on that
  exact file, so unlinking frees the space only when it exits and loses every
  line until then, while `O_APPEND` puts its next line at the front of an emptied
  file rather than four megabytes into a hole. The count spares such a file for
  the same reason: a candidate for deletion whose mtime is *newer* than that of
  the oldest log being kept still has one of its own run's descendants behind it,
  so it stays until it falls quiet. This run's own log is never a candidate at
  all — two events inside one second share a stamp, so even a chronological sort
  can leave it in the oldest slice, and unlinking it would send the rest of the
  hook's output to a deleted inode.
- **Notification** — one per completed hook: result, duration, allocated block.
  Per hook and not per event, so a removal in a repo that declares no `teardown`
  ran nothing and says nothing (§5.6), while one that ran a staged teardown
  reports it on either of that section's two routes.
- **Sidebar token** — `herdr workspace report-metadata --token paddock=…` showing
  `setup…` while running, the port block on success, `setup failed` on failure,
  and cleared when the worktree it described is removed. §7.5's `primary` link
  gets a second token of its own rather than sharing that one, so the block and
  the link are both visible instead of one overwriting the other.
  `WorkspaceInfo.tokens` caps at **16 entries**, with keys matching
  `^[A-Za-z0-9_-]{1,32}$` — the `32` is the key length, not the entry count.
  `pane.report_metadata` offers the same tokens plus `title` and `state_labels`
  on an individual pane, which is the better surface for anything that describes
  one running script rather than the whole workspace.
- **Link banners** — §7.5, printed into a script's pane once its port answers.
- **`paddock.status`** — for a human: the plugin version, **which config files were
  found and where it looked**, the block, the ledger entry, a live probe of
  what is actually listening on each port, and any `[links]` entry whose url did
  not resolve. The config-discovery line is what makes a typo'd filename
  diagnosable rather than indistinguishable from an uninstalled plugin (§3.1);
  the links line is the same argument one section over, since a repo whose link
  names an undefined variable would otherwise get the report of a repo that
  declares none, while `paddock.open` one action away refuses with the reason.
- **`paddock.logs`** — the end of the most recent log for this worktree, decoded
  leniently. A log is a byte sink rather than text: §6 makes it the hook's own
  stdout and stderr, so a latin-1 filename or a progress spinner lands in it as
  written, and those two descriptors share one open file description, so a
  block-buffered flush can end mid-character with an unbuffered line between the
  halves. Decoding strictly puts a UTF-8 error where the account of the hook
  should be and takes paddock's own lines down with it — every line the reader
  came for, lost to one byte from somebody else's tool.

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
| Stale worktree lock | broken when the holder pid is dead, and — because a pid is evidence that expires — when a live holder has gone a day without touching its lock, which it does every second while it works; **never** on the 60 s rule while it names a holder. A lock naming no holder falls to `timeout_ms` + margin, or to 60 s for a caller with no hook to size that with (§5.6) |
| Live holder looks silent because the machine slept | the breaker listens for a few of its heartbeats before acting on silence, and abandons the break when one lands |
| Lock broken out from under a slow hook | token mismatch on release; guard declines to delete, logs loudly |
| Ownership write fails on a full `$STATE` | the directory is left rather than removed — it may be someone else's lock by then — and the contender's wait outlasts the bound that breaks it, so the process that breaks the debris is the one that takes the lock |
| Script or shell launched while a hook holds the worktree lock | the pane says setup is running and waits it out rather than racing it; a directory naming nobody stops counting as held after 60 s, so leaked debris cannot make every launch wait `timeout_ms` |
| Corrupt `ports.json` | quarantine to `ports.json.corrupt.<ts>`, notify, rebuild from empty |
| Ledger `version` != 1 | hard error; do not guess at a future format |
| Worktree path unreadable but not missing | keep the entry; prune only on `NotFound` |
| Worktree already deleted at `removed` | `canonicalize` fails; fall back to the stored original path |
| `removed` spells the worktree path differently than the `created` that staged the teardown | key the staged copy on the spelling the ledger recorded, never on the one this event carried, so it is reachable wherever §5.1's lookup reaches the entry (§5.6). Keyed on the event's own spelling it is not: the removal reports no `teardown` declared when one was, the repo's `docker compose down -v` never runs, and a `0600` copy of the resolved `[env]` is stranded with nothing left to run it, waiting on a later sweep for the deletion its own removal owed it |
| `removed` names a symlinked path whose `created` named the resolved one | unavoidable: nothing surviving the removal names the setup's spelling, so neither the entry nor the staged copy is found. The block goes back through `prune()`; the copy stays on disk unrun until a later removal's sweep collects it (§5.6) |
| A staged copy no worktree claims — the row above, or a reallocating open that stages under a new spelling | a `removed` that found state of paddock's own sweeps `$STATE/teardown` after its own work is done. A copy survives if the ledger still records its worktree under **either** spelling §5.1's lookup matches by — the key, which is what the copy holds as `PADDOCK_WORKTREE`, or the recorded `path_as_seen`, which is what its directory is named after — and equally if its checkout is still on disk, either worktree lock is held, or it cannot be identified. Neither spelling is resolved against the filesystem, since a live entry whose checkout is gone is exactly the case that stops resolving. An unreadable ledger sweeps nothing rather than everything (§5.6) |
| `worktree.removed` in a repo paddock was never set up in | no config, no entry and no staged copy under this key means no sweep either: the tree is machine-wide but stderr belongs to the repo that got the event, so a stray copy waits for a removal in a repo that has one (§3.1, §5.6) |
| Ledger entry from a paddock predating `path_as_seen` | §5.5's next claim writes this event's spelling into it, so the staged copy and `prune()` stop keying on whichever spelling an event happened to carry. A non-empty spelling is never rewritten on that path. An entry still blank when its own `removed` arrives is past that moment and no keying rule reaches it — the lookup answers for such an entry by its key alone, so the removal keys the copy on the key and misses a copy staged under any other spelling. It runs no teardown; §5.6's sweep collects the copy by `PADDOCK_WORKTREE` once the block is released |
| Repo edits `range` between opens | recorded block falls out of range, reallocate |
| Teardown fails | release the ledger entry anyway, report the failure |
| Teardown still running when a claim prunes | the entry's worktree lock is held, so `prune()` leaves it; the block is reclaimed once the removal finishes. Held is asked of **both** spellings the entry names — the recorded `path_as_seen` and the entry's own key — because §5.3 keys the lock on the path the event reported, and a removal under the resolved spelling of a symlinked `created` holds the other one (§5.5) |
| A hook still running when `removed` arrives | with a teardown staged, the removal waits behind it for that hook's own `timeout_ms` (§5.6), so `herdr worktree remove` blocks rather than releasing ports the hook is binding; with nothing staged there is no hook to wait for, so it gives up in a second and leaves the entry to `prune()` |
| Worktree lock unavailable at `removed` | release nothing, run nothing, report; the entry stays for `prune()`, and the staged copy is discarded unrun unless a configured worktree is back at the path |
| A worktree is created at the same path while a removal waits for the lock | the removal re-reads the checkout, the staged copy and the ledger entry under the lock; any of them changed and it tears down nothing, releases nothing, and leaves the staged copy to the worktree that holds the path now (§5.6) |
| The entry is pruned while a removal waits for the lock | release nothing — the ports are already back in circulation — and discard the staged copy unrun rather than strand a resolved `[env]` at `0600` |
| Release fails after teardown ran | report which half failed; clear the staged copy and the sidebar token regardless; exit non-zero |
| Removal completes with no teardown to run | no notification: §9's budget is one per completed hook, and a block going back is not news |
| Corrupt `ports.json` read without the ledger lock | report "could not be read"; never answer "no entry", and never quarantine from a read. At `removed`, report it only once an entry or a staged copy has bought the right to speak (§3.1) |
| Corrupt `ports.json` at `removed` | run nothing, release nothing, notify; discard the staged copy when the checkout is gone, keep it when a configured worktree is back at the path |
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
| `.paddock` is a symlink, or exists and is not a directory | do not write it; report. Nothing under `.paddock` is followed |
| Secrets in a resolved `[env]` | never on a command line (§7.2); mode `0600` on disk; `.paddock/.gitignore` keeps `git add -A` from staging them |
| A hook writes bytes that are not UTF-8 | `paddock.logs` decodes leniently: one odd byte costs one character, never the whole log (§9) |
| A hook redirects through `/dev/stdout` or `/dev/fd/1` | the log carries no write bit, so the re-open fails with `EACCES` rather than truncating everything written so far; the inherited descriptor keeps working (§6) |
| A backgrounded process keeps appending to a log | the next event for that worktree empties it past the cap and leaves a note; a log something is still writing to is never unlinked (§9) |
| A hand-run hook fails | the pane prints the end of that hook's log beside the exit status and names the file — the hook's output goes to the log, not through the pane (§6, §7.1) |
| A `[links]` url does not resolve | `paddock.status` prints the reason rather than an empty links section, and `paddock.open` refuses with the same one |
| Service never comes up | the §7.2 watcher times out and exits; no banner, no orphaned supervisor |
| Server has no GUI (remote Linux) | `[links] open = "auto"` prints instead of invoking an opener |
| `xdg-open` / `open` fails | report it; never swallow |
| `paddock.open` in a checkout with no block | offer the entries that refer to nothing and open the chosen one normally; list the rest as written and open none of them — a template is not a url |

---

## 11. Reference migration: a repo on Conductor

Worked through against the first repo to adopt paddock, which came from
Conductor. Its `.conductor/settings.toml` maps across cleanly.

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
adopting repo's changes land there.

---

## 12. Testing

The plugin must be testable without a live Herdr server, because CI has none.

- **Allocator (unit, the bulk of the value).** Inject the **port probe** — a fake
  over a set of busy ports lets exhaustion, reallocation, and overlap cases run
  without binding hundreds of real sockets. The injection point reaches the
  lifecycle path as well, because the real probe answers by binding `0.0.0.0:P`
  (§5.4) and a `created`/`opened` driven through it competes for host ports with
  whatever else is on the machine: a test of what that event *writes* — the
  spelling §5.6's copy is staged under, what lands in `.paddock/env.sh` — would
  otherwise pass or fail on whether a port in the configured range happened to be
  free twice, and answer nothing about paddock either way. Do **not** inject the filesystem: use
  a real temp directory. `mkdir` and `rename` atomicity is precisely what is
  under test, and a mock filesystem would only assert that the mock behaves like
  the mock. Cover: fast path; reallocation when the block is stolen;
  reallocation when `range` changed under a recorded block; overlapping blocks of
  differing `block_size`; exhaustion; `prune()` on a missing path, its refusal
  to prune on an unreadable one, and its refusal while the worktree lock is held
  under *either* spelling the entry names (§5.5); stale-lock breaking, including two
  breakers racing on one stale lock (§5.3) — the second must not carry off the
  first's fresh replacement; corrupt-ledger quarantine; torn-write recovery.
- **Lock contention (integration, real subprocesses).** Spawn N copies of the
  actual binary — `env!("CARGO_BIN_EXE_paddock")` — against one temp state dir and
  assert every block is distinct and non-overlapping. Threads will not do: they
  share a pid, which defeats the liveness check the worktree lock depends on.
  Assert the lock key too: a `removed` event fired with the worktree directory
  already deleted must derive the *same* `wt.<key>` as its `created` did (§5.3).
  Deriving it from `PADDOCK_ID` fails this, since `canonicalize` needs the path.
- **What a hook backgrounds (integration, real subprocess).** §6's promise that a
  backgrounded dev server outlives the plugin command only comes true once
  paddock has exited, and a test inside the library process never gets there. A
  fixed-argv helper binary opens a reporter, runs one hook and leaves; the test
  then asks whether the descendant is still alive and whether what it writes is
  still landing in that run's log. A pipe would fail both halves.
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
  Assert it for a `removed` as well, and assert it against machine-wide state:
  with a stray staged copy on disk, a removal in a repo with no config, no ledger
  entry and no copy of its own must leave that copy standing. It is the only
  visible evidence that such a repo ran no sweep, and therefore that it wrote
  nothing into its own command log about another repo's worktree (§5.6).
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
  known consumer; revisit if one appears. This is the *allocation* probe alone —
  §7.5's readiness `connect` already tries `[::1]` after `127.0.0.1`, because the
  trade there is a missing banner rather than a busy port handed out.
- **Clipboard.** Copying a link would be the remote-friendly complement to §7.6.
  `herdr-reviewr` does it by probing `pbcopy` / `wl-copy` / `xclip` / `xsel` on
  `PATH`, and lists OSC 52 as roadmap rather than shipped — so nobody has
  established whether Herdr passes that escape through. Both paths are open;
  neither is needed yet.
- **Clickable urls that run a script.** Measured working and still declined;
  §17.1 records what fired, what did not, and the three reasons a printed button
  is not the product. Revisit only if Herdr grows chrome a plugin can draw in.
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
src/            main.rs, lib.rs, config.rs, env.rs, event.rs, launcher.rs,
                report.rs, herdr.rs, action.rs, paneentry.rs, links.rs,
                picker.rs, ctx.rs, error.rs, util.rs
src/alloc/      lock.rs, ledger.rs, probe.rs, claim.rs
src/bin/        paddock-claim-probe.rs, paddock-hook-probe.rs — fixed-argv
                harnesses for the two §12 properties that only exist in a
                separate process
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
5. On any failure, fall back to `cargo build --release --locked --bin paddock`
   and install the result at `bin/paddock`. The `--bin` matters: a bare release
   build also produces the `paddock-claim-probe` and `paddock-hook-probe` helpers
   §12's out-of-process tests drive.

   **Install by staging a sibling and renaming — never `cp` over `bin/paddock`.**
   macOS caches an executable's code signature against its vnode, so
   overwriting one in place makes the kernel `SIGKILL` every later run of it. An
   upgrade would otherwise leave a plugin whose every command dies with signal 9
   and no message. The staging file has to live in `bin/` rather than `$TMPDIR`,
   since `mv` across filesystems degrades into exactly the in-place copy this
   avoids.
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

---

## 16. What the live server changed

Six of §2's "verified platform facts" did not survive contact with a running
`herdr 0.8.0`. Each is corrected in place above; they are gathered here because
the pattern is the point — every one of them was *plausible*, and the two
expensive ones were plausible enough to have shipped.

| # | The brief said | Measured | Cost if unfixed |
|---|---|---|---|
| 1 | `std::net::TcpListener::bind` sets no `SO_REUSEADDR` (§3.2) | It sets it on every listener on every non-Windows platform | §5.4's probe would sit in the matrix row the section exists to prevent: on macOS, a port Docker forwards on `0.0.0.0` reported free, handed out, and every connection to it hangs |
| 2 | Teardown runs on `worktree.removed` (§5.6) | The checkout is deleted *before* the event fires, config and hook script with it | A declared `[hooks] teardown` never runs, once, ever |
| 3 | Action ids may be `paddock.run` (§7.1) | A dot in an action id fails the whole link with `invalid_plugin_action_id` | The plugin does not install at all |
| 4 | `plugin.pane.open` takes `workspace_id` (§2.6) | Placement decides the target: overlay/popup take neither, split/zoomed require `target_pane_id`, only tab takes `workspace_id`. Overlay and popup answer without a pane id | Every picker, and `paddock.status`, fail with `invalid_params` |
| 5 | `agent start` "blocks until the agent is ready", so a new agent can be prompted (§2.8, §7.3) | It returns ~3 s before `agent.prompt` is accepted; the signal is `interactive_ready`, not the status | Every agent prompt is dropped with `agent_not_ready` |
| 6 | `agent.prompt`'s `wait` is a flag (§2.8) | It is an options object; a boolean makes the server drop the connection unanswered | Same |

Two more that no amount of reading would have caught, both found by running the
thing:

- **`interactive_ready` arrives as `null`** though the schema types it as a
  boolean. Deserializing strictly makes `agent.get` fail on a good reply, which
  does not look like a parse error — it looks like a readiness gate that never
  opens. Every optional-looking boolean in this API is worth reading leniently.
- **`cp` over a running binary is fatal on macOS.** The kernel caches an
  executable's code signature against its vnode, so overwriting `bin/paddock`
  in place makes every later invocation die with `SIGKILL` and no message.
  §15's build script and the `Makefile` stage to a sibling and `mv`. An upgrade
  would otherwise leave a plugin whose every command dies with signal 9 —
  precisely the "fails in a way that explains nothing" §15 warns about, arriving
  from a direction it did not anticipate.

The methodological lesson for §2: a schema tells you the *shape* of a request,
never which combinations are legal, never what a field means before it is known,
and never how long after a call its effect is observable. Everything in §2 that
came from `herdr api schema --json` alone needed a second source.

---

## 17. The board

A pane paddock owns, showing one worktree's block, scripts, links and hook state,
where the scripts can be run by clicking them. §7's action set reaches everything
paddock does, but only through a key the user has bound; the board is the surface
that shows what is there without being asked.

### 17.1 Why a pane, and not clickable text

Herdr's plugin API has one pointer affordance: `[[link_handlers]]`, which routes a
Ctrl+click on a terminal URL to an action. It was measured end to end against
`herdr 0.8.0` on macOS before this section was written, because a working button
printed into any pane would have been far cheaper than a TUI.

| Form clicked | Result |
|---|---|
| plain `https://…`, unclaimed by any handler | opens the browser — detection and the Ctrl modifier both work |
| plain `https://…`, claimed | **handler fires**, action runs, no browser |
| plain `paddock://run/dev` | nothing; a custom scheme is never detected |
| OSC 8 hyperlink over `paddock://run/dev` | nothing; wrapping does not rescue the scheme |
| OSC 8 hyperlink over `https://…`, claimed | **handler fires**, and the row renders as `▶ Run dev` with the url hidden |

So it works, and the label can be anything. Three things ruled it out as the
product anyway:

- **Nothing holds still.** Herdr gives a plugin no persistent chrome — no toolbar,
  no status bar, and §9's sidebar tokens are display-only. A button exists only
  in scrollback, so the first line a dev server logs pushes it out of view.
- **The pattern is a machine-wide claim.** A handler matches text in *any* pane,
  and agents print urls. Anything paddock claims, an agent can also emit.
- **Mouse-only, with no fallback.** There is no keybinding for "open the link
  under the cursor"; a terminal that eats Ctrl+click loses the feature outright.

A pane app has none of those problems, and gets the mouse anyway. Herdr's own
configuration says so, of `ui.mouse_capture`, which defaults to on:

> Capture mouse input for Herdr's mouse UI. […] Pane apps like lazygit and btop
> can still receive mouse when they request it.

That sentence is the whole reason this section exists. A pane that enables mouse
reporting is handed real clicks, and it stays where it was put.

**Unresolved, and to settle before any click runs a command:** one Ctrl+click on
the OSC 8 row produced *two* handler invocations bearing the same timestamp. It
may have been a double-click. If a single click can fire twice, every click path
in the board needs to be idempotent or debounced — two `dev` servers racing for
one port block is exactly the failure §5 exists to prevent.

### 17.2 The frame

```
┌ paddock · feature-a · 3100–3101 ────────────────────── setup ok · 2m ago ┐
│                                                                          │
│  ▶ dev          pnpm dev                                                 │
│  ▶ test         pnpm test                                                │
│  ▶ migrate      pnpm db:migrate                                          │
│                                                                          │
│  ◆ web          http://localhost:3100                          ready     │
│  ◆ api          http://localhost:3101                          waiting   │
│                                                                          │
│  ⚙ setup        ✕ teardown        ⟳ refresh        ≡ logs                │
└ ↑↓ select · enter run · click anything · q close ────────────────────────┘
```

- The header is identity, never guessed: the worktree label Herdr reported, the
  block from the ledger, and the outcome of the last hook run with its age.
- Scripts come from `[scripts]` in declaration order — the same order §7.1's
  positional accelerators use, so `▶` row three and `paddock.3` are the same
  thing. A board that ordered them differently would make the accelerators lie.
- Links carry §7.5's readiness, which the board polls rather than watches; a link
  with no declared port shows no state rather than a guess.
- The footer names the input map, because a pane with no chrome has nowhere else
  to put it.

### 17.3 Opening, closing, and where it lands

Modelled on `persiyanov/herdr-reviewr`, which solved this shape already:

- One `[[panes]]` entrypoint execing the board binary, as §7.2 does for scripts.
- Three actions — `paddock.board` (toggle), and open/close — with
  `contexts = ["pane", "workspace"]`, each shelling to `herdr/board.sh`.
- `[[events]] on = "worktree.created"` auto-opens it, gated by plugin config.
  §3.1 holds without extra work: a repo that declares no `.paddock.toml` never
  reaches the event body, so no board opens.
- Placement is configurable and defaults to a right `split`. §16's row 4 governs
  the call: `split` and `zoomed` require `target_pane_id`, only `tab` takes
  `workspace_id`, and overlay/popup take neither.

Two details taken from reviewr rather than rediscovered:

- **Toggle finds the existing board before opening one**, across any tab and any
  placement in that workspace, and focuses it. Otherwise a second toggle silently
  opens a second board.
- **Close uses plain `herdr pane close`, not `plugin pane close`**, and a `tab`
  placement is renamed after opening, because Herdr otherwise labels the new tab
  with a bare index.

### 17.4 Input

Keyboard is the contract; mouse is an accelerator over the same rows. Every mouse
action must have a keyboard equivalent, so the board still works in a terminal
that will not deliver clicks — the failure that killed §17.1's alternative.

| | |
|---|---|
| `↑` `↓` `k` `j` | move the selection |
| `enter` | activate the selected row |
| `1`…`9` | activate row N, matching §7.1's accelerators |
| `r` | re-read state now |
| `q`, `esc` | close the board |
| click | activate the row under the pointer |

Mouse reporting is requested at start and **released on every exit path**,
including panic. §17.7's binary does not unwind, so an `Drop` guard is not a
restoration path; the hook that restores the terminal has to be explicit.

### 17.5 Where the state comes from

The board is a **reader**. It never claims, never releases, never takes the ledger
lock, and never takes the worktree lock. This is not a simplification — a pane
that holds a lock blocks every lifecycle event for its worktree for as long as it
is open, which is a defect this project has already shipped once and fixed.

State is `alloc::lookup` for the entry, `config::load` for the declarations, and
§7.5's `connect` probe for link readiness. Nothing pushes: the board re-reads on
`r`, on activation of any row, and on a timer that stats the ledger's mtime and
does nothing when it has not moved.

A worktree with no entry yet — setup still running — renders as that, not as an
error. So does a `.paddock.toml` that fails to parse: `ctx.cfg_error` already
carries the message, and the board shows it in place of the script list.

### 17.6 Running something from the board

Activation does not run the command in the board's own pane. It calls the same
`herdr plugin pane open` path §7.2 already uses, so the script lands in its own
pane with §6's environment, and the board stays where it is.

The board therefore holds no port, spawns no long-lived child, and has nothing to
clean up when its pane closes. `setup` and `teardown` rows route through §7.1's
existing actions, which take the worktree lock around the hook and release it
before pausing — the board must not reimplement that.

### 17.7 A second binary

`bin/paddock` runs on every worktree event for **every repo on the machine**
(§3.1), which is why §3.2 builds it `opt-level = "z"` with six dependencies. The
board needs `ratatui` and a real terminal stack, and that does not belong on that
path. The board is a separate binary, built from the same crate behind a feature
so the hook binary never links it.

Adopting reviewr's stack has three consequences that are decisions, not details:

- **The toolchain floor moves.** reviewr is edition 2024, `rust-version` 1.97,
  with a pinned `rust-toolchain.toml`. paddock is edition 2021 / 1.74, which will
  not build it.
- **`panic = "abort"` and a TUI disagree.** A panic must leave raw mode and mouse
  tracking behind it or it strands the pane. `set_hook` still fires under `abort`,
  but nothing unwinds, so restoration cannot be a destructor.
- **`unsafe_code = "forbid"`** and clippy `pedantic`, as reviewr sets them.

### 17.8 Failure modes

| | |
|---|---|
| Board open when the worktree is removed | the entry and the checkout both go; the board says the worktree is gone and stops polling rather than showing a block that was reallocated |
| Two boards for one worktree | harmless — both are readers — but toggle focuses the existing one rather than opening the second |
| A script activated twice in quick succession | the second activation is refused while the first pane is still opening (§17.1's unresolved double-fire) |
| Panic in the render loop | the explicit hook restores the terminal, then aborts; the pane closes rather than becoming an unusable raw-mode surface |
| Terminal too small to draw the frame | render what fits, truncate on width, and never wrap a row into a click target that no longer matches its label |

### 17.9 Testing

§12's rules hold: no test may need a terminal, a mouse, or a human.

- **Rendering** is a pure function from a state struct to a buffer, asserted as
  text. `ratatui`'s `TestBackend` gives this directly.
- **Input** is a pure map from an event to an intent, tested without a screen —
  reviewr's `keymap.rs` is 331 lines against a 4,180-line `app.rs` for exactly
  this reason.
- **Hit-testing** is a pure function from a click position and a layout to a row,
  which is the only part of the mouse path worth testing and the only part that
  can be.
- The state reader is tested against a fixture state directory, as §12 already
  does for every other reader.

### 17.10 Not in the first board

- Editing anything. The board reads `.paddock.toml`; it does not write it.
- Streaming a script's output into the board. Scripts get their own pane (§17.6);
  a board that also multiplexes output is a terminal multiplexer, and Herdr is
  already that.
- Tabs. The frame above is one view. Conductor's Setup/Run/Terminal split is
  worth revisiting once there is something to put behind the tabs.
- Any push channel. There is no event paddock can subscribe to for "your block
  changed"; §17.5's mtime poll is the whole mechanism until there is.
