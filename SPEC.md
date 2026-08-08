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
command = ["./scripts/build.sh"]     # see §15

[[startup]]                    # once per enabled plugin, after session restore; async
command = ["bin/pastr", "startup"]

[[events]]
on = "worktree.created"
command = ["bin/pastr", "hook"]

[[actions]]
id = "dev"
title = "Run dev"
contexts = ["workspace"]
command = ["bin/pastr", "action"]    # which action arrives in HERDR_PLUGIN_ACTION_ID

[[panes]]
id = "runner"
title = "pastr"
placement = "split"            # overlay | popup | split | tab | zoomed
command = ["bin/pastr", "pane"]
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
 pastr hook       pastr action        pastr pane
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

**Rust** — one binary with subcommands, no interpreter, no runtime dependencies.

Rationale: Herdr spawns a fresh process per event, and §3.1 means the
overwhelming majority of those spawns are `stat(".pastr.toml") → ENOENT →
exit 0` for repos that have nothing to do with pastr. A compiled binary makes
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
- `range.start >= 1024`. A privileged port fails the §5.4 probe with `EACCES`,
  which is conservatively read as busy — so without this rule an unprivileged
  server would report "range exhausted" for what is really a permissions
  problem.
- `range.end <= 65535`.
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
`herdr worktree create` calls in flight will race.

There are **two locks**, at two scopes, and they need different staleness rules.
Both are atomic `mkdir` of a directory — portable, works on macOS without
`flock`, and self-evidently atomic. Both record the holder's pid, an ISO
timestamp, and a unique token in an `owner.json` inside.

| | Ledger lock | Worktree lock |
|---|---|---|
| Path | `$STATE/ports.lock.d` | `$STATE/wt.<id>.lock.d` |
| Held across | the read-modify-write of `ports.json` | the entire hook |
| Duration | milliseconds | up to `timeout_ms` (default 15 min) |
| Considered stale | after 60 s | when the holder pid is dead; `timeout_ms` + margin as backstop |

The 60-second break **must not** apply to the worktree lock: a legitimate setup
hook bringing up a Docker stack for four minutes would have its lock broken out
from under it. That lock checks holder liveness with `kill(pid, 0)` → `ESRCH`
instead, and falls back to a time bound only as a backstop.

Lock ordering is invariant — **worktree lock first, ledger lock inside**, never
the reverse.

Three details that the bare `mkdir` sketch leaves open, each of which is a real
bug if unhandled:

- **Breaking a stale lock races.** Two processes both judge a lock stale, both
  remove the directory, one creates its own, and the other's removal deletes the
  *winner's* fresh lock. Break by **renaming** the stale directory to a unique
  name instead: `rename` is atomic, so exactly one racer wins, and the loser's
  rename fails with `ENOENT` and simply retries `create_dir`. The winner then
  deletes what it renamed away. Log loudly either way.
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
difference decides the implementation. Measured on macOS 25.5 (Darwin), holding
a listener on `0.0.0.0` and then probing:

| Probe address | Probe `SO_REUSEADDR` | Result |
|---|---|---|
| `127.0.0.1` | **on** | **reports free** ← the bug |
| `127.0.0.1` | off | busy |
| `0.0.0.0` | on | busy |
| `0.0.0.0` | off | busy |

Loopback shadowing requires `SO_REUSEADDR` **on the probing socket**. This is
BSD semantics: macOS permits `SO_REUSEADDR` to bind a specific address beneath a
held wildcard, where Linux does not. Either half of the rule above is therefore
sufficient on its own; both together are deliberate redundancy, because the flag
is set by default in some runtimes (libuv, hence Node) and not others
(`std::net::TcpListener::bind`).

The reverse case also holds: a listener on a *specific* address makes a
subsequent `0.0.0.0` bind fail. That is what makes the wildcard probe strictly
more conservative than a loopback one, and it is the property §12 tests.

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
        ledger[worktreePath] = { base, size, id, repo_key, repo_root, branch, claimed_at }
        commit()
        return block
    fail("no free port block in <start>-<end>; <n> live blocks")
```

**Compare intervals, not bases.** `block_size` comes from each repo's own
committed `.pastr.toml`, and one ledger holds entries from every repo on the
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

`pastr pane` reads `PASTR_SCRIPT`, resolves the command from `.pastr.toml`, and
**replaces itself** via `CommandExt::exec` so the pane *is* the process — signals,
exit codes, and Ctrl-C behave as the user expects, and Herdr's own pane lifecycle
applies. No supervising parent is left behind.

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
| Concurrent creates | lock serialises; both get distinct, non-overlapping blocks |
| Stale ledger lock (crashed hook) | broken after 60 s by atomic rename, logged loudly |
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

- **Allocator (unit, the bulk of the value).** Inject the **port probe** — a fake
  over a set of busy ports lets exhaustion, reallocation, and overlap cases run
  without binding hundreds of real sockets. Do **not** inject the filesystem: use
  a real temp directory. `mkdir` and `rename` atomicity is precisely what is
  under test, and a mock filesystem would only assert that the mock behaves like
  the mock. Cover: fast path; reallocation when the block is stolen;
  reallocation when `range` changed under a recorded block; overlapping blocks of
  differing `block_size`; exhaustion; `prune()` on a missing path *and* its
  refusal to prune on an unreadable one; stale-lock breaking; corrupt-ledger
  quarantine; torn-write recovery.
- **Lock contention (integration, real subprocesses).** Spawn N copies of the
  actual binary — `env!("CARGO_BIN_EXE_pastr")` — against one temp state dir and
  assert every block is distinct and non-overlapping. Threads will not do: they
  share a pid, which defeats the liveness check the worktree lock depends on.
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
- **Config (unit).** Every validation rule in §4, each with its own message.
- **Hook dispatch (integration, no server).** Run `pastr hook` with a synthetic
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
   exits. Proves the plumbing end to end. Two platform unknowns to settle here,
   before anything depends on the answers: how Herdr resolves a **relative**
   `command` path in the manifest (against `HERDR_PLUGIN_ROOT`, or cwd), and
   whether `herdr plugin link` runs `[[build]]` at all or expects the artifact to
   exist already.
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

---

## 15. Producing and distributing the binary

§3.2's one real cost: `[[build]]` cannot assume a Rust toolchain on the
installing machine. `herdr plugin install OWNER/REPO` clones the repo and then
runs `[[build]]`, so the build step has to be able to *acquire* a binary, not
only compile one.

```
src/            main.rs, config.rs, event.rs, runner.rs, report.rs, herdr.rs
src/alloc/      lock.rs, ledger.rs, probe.rs, claim.rs
scripts/build.sh
bin/pastr       produced by build.sh; gitignored
tests/          integration tests, incl. the real-subprocess contention test
.github/workflows/release.yml
```

**`scripts/build.sh`**, the `[[build]]` command:

1. Detect the host target triple.
2. Download the release asset matching the manifest `version` for that triple,
   and verify its checksum.
3. On any failure, fall back to `cargo build --release --locked` and copy the
   result to `bin/pastr`.
4. If neither path succeeds, fail loudly with an actionable message naming both
   what it tried to download and what toolchain it looked for. Never
   half-install.

**`release.yml`** builds four targets on tag: `aarch64-apple-darwin`,
`x86_64-apple-darwin`, `aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl`.
Linux targets are musl deliberately — static linking sidesteps glibc-version
mismatches across whatever distributions a server happens to run, which §8's
remote scenario makes a real concern rather than a hypothetical one.

Note that §2.5's "never write to `HERDR_PLUGIN_ROOT`" is a **runtime** rule.
`[[build]]` writing `bin/pastr` into the checkout is exactly what that step
exists for — it is where `npm ci` would have put `node_modules`. The rule that
still binds: no logs, no ledger, no runtime state there, ever.

For development, `cargo build --release` and `herdr plugin link .` — subject to
the §14 step-1 question of whether `link` runs `[[build]]` at all.
