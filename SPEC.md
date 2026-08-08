# pastr — build brief

**Status:** design, not yet implemented. This document is the contract to build against.
**Date:** 2026-08-08
**Target:** Herdr `>= 0.8.0`

---

## 1. What pastr is

Herdr creates git worktrees and opens each as a workspace, but ships no port
allocator and no per-repo run scripts. On a machine running several worktrees of
the same repo that gap bites immediately: two dev servers race for `:3000`, two
Docker stacks collide on the same volumes, and nothing runs when a worktree is
created.

pastr fills exactly that gap and nothing more:

1. **Port allocation** — each worktree gets a contiguous, exclusive block of ports.
2. **Lifecycle hooks** — `worktree.created` / `.opened` / `.removed` dispatch to
   setup and teardown scripts the *repo* owns.
3. **Run scripts** — commands declared in the repo open in their own Herdr pane,
   bindable to keys and invocable from the CLI.

All three are declared in one repo-owned file, `.pastr.toml`.

### Non-goals

- pastr does not know what a dev server, a database, or a `.env` file is. It
  computes ports and hands them to repo-owned scripts as environment variables.
  Every project-specific decision lives in the repo, never in pastr.
- pastr does not manage worktree creation. `herdr worktree create` already does
  that; pastr reacts to it.
- pastr does not supervise processes. A pane's command is the pane's business.

### Prior art

`qdentity/herdr-worktree-lifecycle` solves item 2 alone and is worth reading —
its repo-owned-wrapper ABI and its rule that *identity derives from the worktree
path, not the branch* are both correct and are adopted here. Nothing in the
Herdr marketplace (536 plugins as of 2026-08-08) does item 1; the plugin docs
state plainly that there is no port allocation API. That is why pastr exists.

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

pastr subscribes to exactly three.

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
  tokens: { [A-Za-z0-9_-]{1,32}: string },      // sidebar badges, max 32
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

```toml
id = "ai.artu.pastr"          # ASCII letters, digits, dot, colon, underscore, hyphen
name = "pastr"
version = "0.1.0"
min_herdr_version = "0.8.0"
description = "..."
platforms = ["macos", "linux"]

[[build]]                      # runs at `herdr plugin install` only; no runtime context
command = ["npm", "ci", "--omit=dev"]

[[startup]]                    # once per enabled plugin, after session restore; async
command = ["node", "dist/startup.js"]

[[events]]
on = "worktree.created"
command = ["node", "dist/hook.js"]

[[actions]]
id = "dev"
title = "Run dev"
contexts = ["workspace"]
command = ["node", "dist/action.js"]

[[panes]]
id = "runner"
title = "pastr"
placement = "split"            # overlay | popup | split | tab | zoomed
command = ["node", "dist/pane.js"]
width  = "80%"                 # cells (number) or percent (string)
height = "80%"
```

Every section also accepts an optional `platforms` override.

### 2.4 The constraint that shapes the design

> "Runtime action registration and native non-terminal plugin UI are not part of
> plugin v1."

Actions are **fixed in the manifest**. A plugin cannot register one action per
script found in a `.pastr.toml` it has not read yet. And the CLI is
`herdr plugin action invoke <action_id> [--plugin ID]` — **no argument passing**.

So the run-script surface cannot be "one action per script." Section 7 resolves
this with fixed conventional slots plus a picker. Do not fight this; v1 of the
plugin API will not bend.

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

### 2.6 CLI surface pastr calls

```
herdr plugin pane open --plugin ID --entrypoint ID
                       [--placement overlay|popup|split|tab|zoomed]
                       [--width SIZE] [--height SIZE] [--workspace ID]
                       [--target-pane PANE] [--direction right|down]
                       [--cwd PATH] [--env KEY=VALUE] [--focus|--no-focus]
herdr pane split  [--pane ID|--current] --direction right|down [--cwd PATH] [--env KEY=VALUE]
herdr pane run    <pane_id> <command>
herdr workspace report-metadata <id> --source ID [--token NAME=VALUE] [--ttl-ms N]
herdr notification show ...
```

`--env KEY=VALUE` on `plugin pane open` is the mechanism that lets one static
pane entrypoint run many different commands. It is load-bearing.

---

## 3. Architecture

Five modules, each independently testable, none aware of any specific project.

```
                 herdr server
                      │
    ┌─────────────────┼──────────────────┐
    │ [[events]]      │ [[actions]]      │ [[panes]]
    ▼                 ▼                  ▼
  hook.js          action.js           pane.js
    │                 │                  │
    └────────┬────────┴──────────────────┘
             ▼
      ┌──────────────┐
      │  config      │  find + parse .pastr.toml, or exit 0
      ├──────────────┤
      │  allocator   │  ledger + lock + probe → port block
      ├──────────────┤
      │  runner      │  build env, spawn hook / open pane
      ├──────────────┤
      │  report      │  logs, notifications, sidebar tokens
      └──────────────┘
```

- **config** — locates `.pastr.toml` at the worktree root, parses, validates,
  applies defaults. **Absent file ⇒ exit 0 silently.**
- **allocator** — owns the ledger. The only module that touches the lock. Pure
  functions over an injected filesystem and port-probe, so it can be tested
  without binding real sockets.
- **runner** — assembles the environment contract (§5.3) and spawns.
- **report** — structured logs to `$HERDR_PLUGIN_STATE_DIR/logs/`, Herdr
  notifications, and workspace tokens.
- **hook / action / pane** — thin entrypoints. Parse env, delegate, exit.

### 3.1 The global-plugin rule

Installed and linked plugins are **global to the user**, not per-repo. pastr
will receive `worktree.created` for every repo on the machine.

> **Every entrypoint must exit 0, silently, when the worktree has no
> `.pastr.toml`.** No log, no notification, no state written.

This is the single most important behavioural requirement. A plugin that is
noisy or slow in unrelated repos will be uninstalled.

### 3.2 Language

**TypeScript on Node 24**, compiled to `dist/`, zero runtime dependencies.

Rationale: Herdr spawns a fresh process per event, so startup cost matters more
than throughput — Node is fine at ~40 ms. The allocator needs JSON, atomic file
ops, and socket binding; Node's stdlib covers all three, where Bash would need
`jq` plus `flock` (absent on stock macOS) plus fragile quoting. `[[build]]` runs
`npm ci` at install. A TOML parser is the only real dependency question — either
vendor a small one or use `node:util`'s parser if available at the target
version; do not add a runtime `node_modules` if avoidable.

---

## 4. `.pastr.toml`

Repo-owned, committed, at the repo root.

```toml
version = 1

# ── Ports ────────────────────────────────────────────────────────────────
[ports]
block_size = 10                  # ports reserved per worktree
range = { start = 3100, end = 3990 }   # optional; plugin-level default otherwise

# Named offsets within the block. Exported to every hook and script.
# Unnamed offsets are still reserved — declare them in `reserved` for documentation.
[ports.names]
DASHBOARD_PORT    = 0
API_PORT          = 1
BACKOFFICE_PORT   = 8
WORKFLOW_WEB_PORT = 9

reserved = { "2-7" = "supabase stack: db, kong, studio, shadow, analytics, pooler" }

# ── Lifecycle ────────────────────────────────────────────────────────────
[hooks]
setup    = "scripts/pastr/setup.sh"     # worktree.created
reopen   = "scripts/pastr/setup.sh"     # worktree.opened  (optional; defaults to setup)
teardown = "scripts/pastr/teardown.sh"  # worktree.removed
timeout_ms = 900000                      # optional, default 15 min

# ── Scripts ──────────────────────────────────────────────────────────────
[scripts.dev]
command   = "pnpm dev"
slot      = "dev"          # binds to the fixed `pastr.dev` action; see §7
placement = "tab"
title     = "dev"

[scripts.test]
command   = "pnpm test"
slot      = "test"
placement = "split"

[scripts.build]
command = "pnpm build"
slot    = "build"

[scripts.lint]
command = "pnpm lint"
slot    = "lint"

[scripts."test:integration"]
command = "pnpm test:integration"
# no slot — reachable only through the picker
```

Validation rules:

- `version` must be `1`; anything else is a hard error with a clear message.
- `block_size >= 1`; every `[ports.names]` offset must be `>= 0` and `< block_size`.
- Two names may not share an offset.
- `range.end - range.start` must admit at least one block.
- `slot` must be one of the fixed slots in §7, and unique across scripts.
- Hook paths are resolved relative to the worktree root and must be executable;
  a declared-but-missing hook is an error, not a silent skip.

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
PASTR_ID = <sanitized repo_name>_<sha256(realpath(worktree))[0..8]>
```

Stable across port reallocation, across branch rename, across server restart.
Two paths that sanitize to the same name still differ by hash.

Use the **lexical realpath** of the worktree, resolved once and stored, so a
symlinked home directory does not produce two identities for one worktree.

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
      "repo_key": "/Users/alex/Projects/artu-ai/reporting-platform/.git",
      "repo_root": "/Users/alex/Projects/artu-ai/reporting-platform",
      "branch": "art-902-human-review-gate",
      "claimed_at": "2026-08-08T11:48:00Z"
    }
  }
}
```

Keyed by realpath'd worktree path. `branch` is recorded for display only — never
read it back for logic.

### 5.3 Locking

**Herdr runs plugin hooks asynchronously and concurrently.** Two
`herdr worktree create` calls in flight will race. The allocator must therefore:

- Hold an exclusive lock across the entire read-modify-write of the ledger.
  Use atomic `mkdir` of `$HERDR_PLUGIN_STATE_DIR/ports.lock.d` — portable, works
  on macOS without `flock`, and self-evidently atomic. Record the holder's pid
  and an ISO timestamp inside it.
- Break a lock older than 60 s (a crashed hook must not wedge every future
  worktree), logging loudly when it does.
- Write the ledger via write-temp-then-`rename`, so a crash mid-write cannot
  leave a truncated JSON file.
- Serialize *per worktree path* around the whole hook, not just the ledger, so a
  `created` and an `opened` for the same worktree cannot interleave.

### 5.4 Probing a port

A ledger entry is not proof a port is free — something outside Herdr may have
taken it while the worktree was closed. Before confirming a block, probe it.

> **Probe by binding `0.0.0.0`, not `127.0.0.1`.**

On macOS, binding `127.0.0.1:P` **succeeds** even when Docker is already
forwarding `0.0.0.0:P`. The loopback bind then shadows the Docker forward and
every connection to that port hangs — a failure that presents as an
unexplained timeout, far from its cause. A `127.0.0.1` probe would report such a
port free. Bind `0.0.0.0` with `SO_REUSEADDR` **off** and treat `EADDRINUSE` as
busy. Probe TCP; UDP is out of scope.

### 5.5 Claim algorithm

```
claim(worktreePath, cfg) -> Block
  lock:
    prune()                                  # drop entries whose path no longer exists
    existing = ledger[worktreePath]
    if existing and existing.size == cfg.block_size and free(existing.base):
        return existing                      # fast path, the common case
    if existing:
        log("reallocating: block N is no longer free")
    taken = { every base in ledger except worktreePath }
    for base in range(cfg.start, cfg.end, cfg.block_size):
        if base in taken: continue
        if not free(base): continue          # every port in [base, base+size)
        ledger[worktreePath] = { base, size, id, repo_key, repo_root, branch, claimed_at }
        commit()
        return block
    fail("no free port block in <start>-<end>")
```

`free(base)` probes **every** port in the block, not just the first.

`prune()` handles worktrees removed outside Herdr (`git worktree remove` in a
plain shell), which never fire `worktree.removed`. Without it the ledger leaks
blocks until the range is exhausted.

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

The contract between pastr and any repo. Keep it stable; version it if it must change.

**Invocation:** the hook path from `.pastr.toml`, no positional arguments.
**cwd:** the worktree root. (`qdentity/herdr-worktree-lifecycle` inherits the
plugin root instead and passes paths positionally; setting cwd is friendlier and
removes a class of bug. Hooks may still rely on the env vars rather than cwd.)
**stdin:** closed. **stdout/stderr:** captured to the log, streamed to the pane
when one is attached.

| Variable | Notes |
|---|---|
| `PASTR_EVENT` | `created` \| `opened` \| `removed` |
| `PASTR_WORKTREE` | realpath of this worktree — also cwd |
| `PASTR_PRIMARY` | realpath of the primary checkout (`repo_root`) |
| `PASTR_BRANCH` | may be **empty** (detached HEAD) |
| `PASTR_REPO_KEY` | Herdr's repo key |
| `PASTR_ID` | stable identity, §5.1 |
| `PASTR_WORKSPACE_ID` | may be empty on `removed` |
| `PASTR_PORT_BASE` | first port of the block |
| `PASTR_PORT_COUNT` | `block_size` |
| `PASTR_PORTS` | comma-separated full block, e.g. `3110,3111,…,3119` |
| *each `[ports.names]` key* | resolved absolute port, e.g. `DASHBOARD_PORT=3110` |
| `PASTR_FORCED` | `1` on a forced removal |

Exit non-zero to fail the hook. Failure surfaces as a notification plus a
`setup failed` sidebar token; it never blocks Herdr.

**Where ports get persisted is the repo's decision, not pastr's.** A repo whose
apps read `.env` writes the values there in its setup hook. pastr also injects
the same variables into every script it launches (§7), so a correctly written
`[scripts.dev]` works even before the hook has written anything.

---

## 7. Scripts as actions and panes

### 7.1 Fixed slots

Because actions cannot be registered at runtime (§2.4), the manifest declares a
fixed set, and `.pastr.toml` binds scripts to them via `slot`:

| Action id | Purpose |
|---|---|
| `pastr.dev` `pastr.test` `pastr.build` `pastr.lint` `pastr.typecheck` | conventional slots |
| `pastr.run` | **picker** — lists every `[scripts.*]`, runs the choice |
| `pastr.setup` `pastr.teardown` | re-run lifecycle hooks by hand |
| `pastr.status` | port block, ledger entry, what is listening |
| `pastr.logs` | tail the current worktree's setup log |

An unbound slot notifies "no script bound to `dev` in .pastr.toml" and exits 0.

`pastr.run` is what makes arbitrary script names usable. Prefer `fzf` when
present, falling back to a numbered prompt — the picker runs inside a Herdr
pane, so a plain TTY menu is perfectly serviceable and drops the dependency.

### 7.2 Launching

One static `[[panes]]` entrypoint, parameterised by env:

```
herdr plugin pane open --plugin ai.artu.pastr --entrypoint runner \
  --placement <from .pastr.toml, default split> \
  --cwd <worktree> \
  --env PASTR_SCRIPT=<name> --env PASTR_PORT_BASE=… --env DASHBOARD_PORT=… …
```

`pane.js` reads `PASTR_SCRIPT`, resolves the command from `.pastr.toml`, and
`exec`s it so the pane *is* the process — signals, exit codes, and Ctrl-C behave
as the user expects, and Herdr's own pane lifecycle applies.

Keybindings are user config, documented in the README, not shipped:

```toml
[[keys.command]]
key  = "prefix+alt+d"
type = "plugin_action"
command = "pastr.dev"
```

### 7.3 Long-running vs one-shot

`dev` should default to `placement = "tab"` (persistent, own tab).
`test` / `lint` / `build` suit `"split"`. Respect `.pastr.toml` over these
defaults; never close a pane whose process is still running.

---

## 8. Remote

Herdr supports `herdr --remote <ssh-target>`. Plugin hooks execute **on the
machine running the server**, which is exactly right: ports are allocated where
the services actually bind, and the ledger sits beside them in
`HERDR_PLUGIN_STATE_DIR`. This is the strongest argument for pastr being a
plugin rather than a wrapper script — a local wrapper would allocate against the
wrong machine's port space.

Requirements that follow:

- **No assumption of a local GUI or a human TTY** outside pane commands. No
  `open`, no clipboard, no desktop notifications — use `herdr notification show`.
- **Invoke Herdr via `$HERDR_BIN_PATH`**, never a bare `herdr` from `PATH`; the
  server's binary may not be on the remote shell's path.
- **Paths are server-side.** Never resolve a worktree path against local state.
- Port *reachability* from the client is out of scope. Point users at
  `go-min/herdr-fwd` for loopback forwarding; do not reimplement it.
- Declare `platforms = ["macos", "linux"]` and mean it — do not silently break
  on Linux servers because development happened on macOS. `flock` availability
  differs; §5.3's `mkdir` lock avoids the question entirely.

---

## 9. Observability

Failures happen inside an async hook with no attached terminal, so reporting is
not optional.

- **Logs** — `$HERDR_PLUGIN_STATE_DIR/logs/<PASTR_ID>/<event>-<ts>.log`, keeping
  the most recent 20 per worktree. Never log in a repo without `.pastr.toml`.
- **Notification** — one per completed hook: result, duration, allocated block.
- **Sidebar token** — `herdr workspace report-metadata --token pastr=…` showing
  `setup…` while running, the port block on success, `setup failed` on failure.
  `WorkspaceInfo.tokens` caps at 32 entries with keys matching
  `^[A-Za-z0-9_-]{1,32}$`.
- **`pastr.status`** — for a human: the block, the ledger entry, and a live probe
  of what is actually listening on each port.

Never write logs or state into `HERDR_PLUGIN_ROOT`; it is a managed checkout
that `herdr plugin install` will overwrite.

---

## 10. Failure modes to handle explicitly

| Situation | Required behaviour |
|---|---|
| No `.pastr.toml` | exit 0, silently, no state written |
| Malformed `.pastr.toml` | notify with file, line, and reason; exit non-zero; do **not** fall back to defaults |
| Range exhausted | notify with the range and the count of live blocks; exit non-zero |
| Recorded block stolen while closed | reallocate, log the change, run `reopen` |
| Worktree removed outside Herdr | `prune()` reclaims on next claim |
| Hook exceeds `timeout_ms` | kill the process group, notify, mark failed |
| Concurrent creates | lock serialises; both get distinct blocks |
| Stale lock (crashed hook) | broken after 60 s, logged loudly |
| Teardown fails | release the ledger entry anyway, report the failure |
| `branch` is null | proceed; identity does not depend on it |
| `already_open: true` on `opened` | skip the hook |

---

## 11. Reference migration: `artu-ai/reporting-platform`

The first consumer, currently on Conductor. Its `.conductor/settings.toml` maps
across cleanly.

| Conductor | pastr |
|---|---|
| `[scripts] setup` | `[hooks] setup` on `worktree.created` |
| `reconcile`, wedged into the `dev` command because setup runs only at creation | `[hooks] reopen` on `worktree.opened` — **the hack disappears** |
| `[scripts] archive` | `[hooks] teardown` on `worktree.removed` |
| `[scripts.run.*]` with `icon` | `[scripts.*]` with `slot` |
| `$CONDUCTOR_PORT + N` | `PASTR_PORT_BASE + N`, identical offsets |
| `CONDUCTOR_IS_LOCAL` guard | not needed; there is no cloud variant |
| `CONDUCTOR_WORKSPACE_PATH` → `sha256[0..8]` identity | `PASTR_ID`, same derivation |

Its port map carries over unchanged — `+0` dashboard, `+1` api, `+2..+7`
Supabase (db, kong, studio, shadow, analytics, pooler), `+8` backoffice, `+9`
workflows UI — and is expressed in `[ports.names]` exactly as in §4.

The repo already has the right seam: every app reads its port from an env var
with a fallback (`next dev -p ${DASHBOARD_PORT:-3000}`, `PORT=${API_PORT:-4000}`,
`-p ${BACKOFFICE_PORT:-3001}`, `WORKFLOW_WEB_PORT`), loading `.env` via
`dotenv-cli`. Conductor's long inline env prefix on the `dev` command exists only
because Conductor injects `$CONDUCTOR_PORT` at runtime and never persists it.
Under pastr the setup hook writes the block into the worktree's `.env` once, and
plain `pnpm dev` works with no wrapper.

`scripts/conductor/supabase-workspace.sh` — 20 lines of port-and-identity policy
over the Conductor-agnostic `scripts/supabase-stack.sh` — becomes
`scripts/pastr/setup.sh` with only the *source* of the ports changed, from
`$CONDUCTOR_PORT` to `$PASTR_PORT_BASE`. `supabase-stack.sh` itself is untouched;
it already takes `--ports`, `--id`, `--label`, `--state-dir`, `--root`.

One migration decision to make deliberately: that script passes
`--state-dir .conductor`. Renaming it to `.pastr` is tidier but re-homes every
existing workspace's generated config and port signature. Either keep
`.conductor` for continuity or plan the cutover; do not change it by accident.

This migration is **not** part of pastr's repo. pastr ships generic; the
reporting-platform changes land there.

---

## 12. Testing

The plugin must be testable without a live Herdr server, because CI has none.

- **Allocator (unit, the bulk of the value).** Inject the filesystem and the port
  probe. Cover: fast path; reallocation when the block is stolen; exhaustion;
  `prune()`; lock contention between two concurrent claims; stale-lock breaking;
  torn-write recovery.
- **Probe (unit, real sockets).** Bind `0.0.0.0:P`, assert the probe reports
  busy. **Then bind `127.0.0.1:P` and assert the probe still reports busy** —
  this is the macOS Docker-shadowing case from §5.4 and the regression most
  likely to slip back in.
- **Config (unit).** Every validation rule in §4, each with its own message.
- **Hook dispatch (integration, no server).** Run `hook.js` with a synthetic
  `HERDR_PLUGIN_EVENT_JSON` against a temp worktree and a temp state dir; assert
  the environment handed to the hook matches §6 exactly.
- **No-op guarantee.** A worktree with no `.pastr.toml` produces zero output,
  zero files, and exit 0. Assert on all three.
- **End-to-end (manual, documented).** `herdr --session pastr-test` gives an
  isolated server; `herdr plugin link .` the working copy. Never experiment
  against the user's main session.

---

## 13. Deferred

Recorded so they are not silently re-litigated:

- **Reserving a block without a worktree** (a bare `pnpm dev` at the primary
  checkout). Probably a `pastr claim` CLI later.
- **Cross-machine ledger.** Out of scope; each server owns its own port space.
- **UDP ports.** Nothing in the first consumer needs one.
- **Publishing to the marketplace** — tag the repo `herdr-plugin` when it works.
- **Per-user overrides** in `HERDR_PLUGIN_CONFIG_DIR` (e.g. a personal `range`).
  Design the config loader so this can be layered under `.pastr.toml` later
  without a breaking change.

---

## 14. Build order

Each step ends somewhere useful.

1. **Skeleton** — manifest, `herdr plugin link`, an event hook that logs and
   exits. Proves the plumbing end to end.
2. **Config** — parse and validate `.pastr.toml`; the §3.1 no-op rule; full
   validation tests.
3. **Allocator** — ledger, lock, probe, claim, prune. The `0.0.0.0` probe test
   lands here. Largest and most valuable step.
4. **Hooks** — created / opened / removed, the §6 ABI, timeouts, logs.
5. **Reporting** — notifications and sidebar tokens.
6. **Scripts** — the pane entrypoint, fixed slots, `pastr.run` picker.
7. **`pastr.status` and `pastr.logs`.**
8. **README** — install, `.pastr.toml` reference, keybinding examples, the ABI.

Steps 1–4 are the product. 5–8 make it pleasant.
