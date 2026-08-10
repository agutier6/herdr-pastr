# paddock

Per-worktree ports, lifecycle hooks, and run scripts for [Herdr](https://github.com/qdentity/herdr).

> **Status: implemented, and verified against a live `herdr 0.8.0`.** See
> [SPEC.md](SPEC.md) for the implementation contract, including the platform
> facts that were measured rather than assumed.

---

## The problem

Herdr creates git worktrees and opens each as a workspace, but ships no port
allocator and no per-repo run scripts. Run two worktrees of the same repo and
they race for `:3000`, their Docker stacks collide on the same volumes, and
nothing runs when a worktree is created.

paddock fills that gap and nothing more:

- **Ports** — each worktree gets a contiguous, exclusive block, allocated on the
  machine where the services actually bind.
- **Environment** — those ports, plus whatever else you declare, are injected
  into everything paddock launches. No `.env` file required.
- **Lifecycle** — `created` / `opened` / `removed` dispatch to scripts your repo
  owns, for the cases that need real work (Docker, Supabase, migrations).
- **Scripts** — commands and agent prompts declared in your repo, opened in
  their own Herdr pane with the right ports already set, reachable from a picker
  or a hotkey.
- **Links** — where your services live, declared rather than guessed at, and
  announced when the port actually answers.

All of it lives in one committed file, `.paddock.toml`.

---

## Install

```
herdr plugin install agutier6/herdr-paddock
```

Once per machine. Plugins are global to your user, so you never repeat this per
repo. In repos with neither `.paddock.toml` nor `.paddock.local.toml`, paddock
does nothing at all — no logs, no notifications, no state.

---

## Quickstart

Add `.paddock.toml` to your repo root and commit it:

```toml
version = 1

[ports]
names = ["WEB_PORT", "API_PORT"]

[env]
WEB_URL = "http://localhost:$WEB_PORT"

[scripts]
dev = "pnpm dev"
```

That's the whole adoption cost. No scripts directory, no `.env`, no `chmod`.

```
herdr worktree create --branch feature-a
```

The worktree gets ports `3100`–`3101`. Create another and it gets `3102`–`3103`.
Run `pnpm dev` through paddock and `WEB_PORT`, `API_PORT`, and `WEB_URL` are
already in its environment.

Your app needs to read those variables, which most already do:

```jsonc
"dev": "next dev -p ${WEB_PORT:-3000}"
```

The `:-3000` fallback means the same command still works outside Herdr.

---

## How the environment reaches your commands

Herdr sets environment per launched process; there is no workspace-wide env that
new panes inherit. So paddock reaches your commands three ways, in descending
order of how automatic they are.

**1. Anything paddock launches — automatic, nothing to configure.**
Every `[scripts.*]` command, the `paddock.run` picker, and every lifecycle hook is
spawned by paddock with the full environment already set. This covers most of what
you do.

**2. `paddock.shell` — a terminal with the environment, on demand.**
Opens a new pane with everything injected. Nothing to install, nothing to
gitignore.

**3. The shell shim — every terminal, always.**
paddock writes `<worktree>/.paddock/env.sh` on every setup and reopen. Add this to
your `~/.zshrc` or `~/.bashrc`, once, ever:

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

Herdr opens worktree panes with `cwd` at the worktree root, so from then on any
terminal you open in a paddock worktree has the ports.

**Why the git check.** This runs in whatever directory your shell starts in,
including repositories you cloned from strangers — and sourcing a file means
running whatever is in it, as you. paddock's own `env.sh` is never tracked, so
the shim sources the file only when git positively reports it untracked. A repo
that ships a committed `.paddock/env.sh` is tracked by definition, and gets
ignored. Don't shorten this to `[ -r .paddock/env.sh ] && . .paddock/env.sh`;
that version runs a stranger's code the first time you open a pane in their repo.

The `-L` tests are there for the same reason. `git ls-files` answers about
paths in the index, so a repo that commits `.paddock` as a symlink into a
tracked directory gets "untracked" for a file git is tracking, and the git
check alone would source it. paddock only ever writes a real directory with a
real file in it, so the guards never reject its own.

You don't need a `.gitignore` entry for it: paddock writes `.paddock/.gitignore`
containing `*`, so the directory ignores itself and a `git add -A` can't sweep up
the resolved values — including any secret — that paddock writes into
`.paddock/env.sh`.

That covers paddock's own file and nothing else. `.paddock.local.toml` sits at
the repo root, outside that directory, so **it still needs a `.gitignore` line
of yours**; paddock warns rather than silently accepting it if it finds the file
tracked.

The shim is optional. Without it, routes 1 and 2 still work.

---

## `.paddock.toml`

### `[ports]`

```toml
[ports]
names = ["WEB_PORT", "API_PORT"]     # offsets by position; block_size inferred as 2
```

For sparse layouts, use the map form with an explicit `block_size`:

```toml
[ports]
block_size = 10
range = { start = 3100, end = 3990 }    # optional; plugin default otherwise
reserved = { "2-7" = "supabase: db, kong, studio, shadow, analytics, pooler" }

[ports.names]
DASHBOARD_PORT    = 0
API_PORT          = 1
BACKOFFICE_PORT   = 8
WORKFLOW_WEB_PORT = 9
```

`reserved` has to come *before* `[ports.names]` — in TOML a bare key written
after a table header belongs to that table, so putting it below makes it a
`[ports.names]` entry. paddock rejects that outright rather than inventing a port
called `reserved`: `[ports.names] reserved must be an integer; got a table`.

Unnamed offsets inside the block are still reserved for you; `reserved` is
documentation for humans and has no effect.

Every port in a block is probed before it is handed out, so a block is never
allocated over something already listening — including things Herdr knows
nothing about.

### `[env]`

Static, non-sensitive values, committed with the repo:

```toml
[env]
NODE_ENV             = "development"
WEB_URL              = "http://localhost:$WEB_PORT"
API_URL              = "http://localhost:$API_PORT"
COMPOSE_PROJECT_NAME = "$PADDOCK_ID"
```

Values may interpolate **port names**, the `PADDOCK_*` variables below, and **other
`[env]` keys**. Use `$VAR` or `${VAR}`; write `$$` for a literal dollar sign.

- Resolution follows dependencies, not file order — declare in any order.
- A reference cycle is an error that names the cycle.
- An **undefined reference is an error**, never an empty string. `WEB_URL` will
  not silently become `http://localhost:`.
- The ambient environment is deliberately *not* in scope. A committed
  `.paddock.toml` resolves identically on every machine, or fails loudly.

`COMPOSE_PROJECT_NAME = "$PADDOCK_ID"` is worth knowing: `PADDOCK_ID` is stable per
worktree and never changes when ports are reallocated, so it namespaces Docker
volumes and container names correctly with no script.

### `[scripts]`

Scripts are entirely yours — names, labels, icons, commands, and where each one
opens. paddock ships no vocabulary of its own and knows nothing about what `dev`
or `test` mean.

```toml
[scripts]
dev   = { command = "pnpm dev", label = "Dev server", icon = "🚀", placement = "tab" }
test  = { command = "pnpm test", icon = "🧪" }
db    = { command = "pnpm db:studio", label = "Supabase Studio", icon = "🗄" }
lint  = "pnpm lint"
"test:integration" = "pnpm test:integration"
```

A bare string is shorthand for `{ command = "..." }`. Everything sits under one
`[scripts]` header, in any order you like.

| Key | Default |
|---|---|
| `command` | required, unless `prompt` is set |
| `label` | the script's name |
| `icon` | none |
| `placement` | `"split"` — use `"tab"` for long-running things like a dev server |
| `slot` | the first free slot — explicit `slot`s are claimed first, then the rest fill in declaration order |

paddock never closes a pane whose process is still running.

#### Agent prompts

A script may carry a `prompt` instead of a `command`. paddock opens a pane with
your environment, starts the agent in it, waits for it to become ready, and
submits the prompt:

```toml
[agent]
kind = "claude"                     # any of Herdr's supported harnesses
args = ["--model", "opus"]          # passed through to the agent binary

[scripts]
dev   = { command = "pnpm dev", placement = "tab" }
merge = { prompt = "Merge main into this branch and resolve any conflicts.", icon = "🔀" }
pr    = { icon = "🚀", prompt = """
Open a pull request for this branch.
Title from the branch name; body summarizing the diff against main.
""" }
```

An entry has `command` or `prompt`, never both. Both kinds sit in the same
table, appear in the same picker, and take the same positional hotkeys — you
shouldn't have to decide whether the thing you want is a script or a prompt.

| Key | Default |
|---|---|
| `prompt` | the prompt text; `"""…"""` for multi-line. **Interpolated** |
| `prompt_file` | a file to read the prompt from instead, relative to the repo root. **Verbatim** |
| `agent` | `[agent] kind` |
| `args` | `[agent] args` — this is where `--model` goes |
| `target` | `"new"` — a fresh agent in its own pane. `"focused"` submits to the agent you're already looking at |
| `send` | `"when-idle"` — hold the prompt until the target agent settles. `"now"` submits immediately |
| `send_timeout_ms` | `300000` — how long `"when-idle"` waits before giving up |

Exactly one of `prompt` or `prompt_file` is required. A missing `prompt_file` is
an error at load, not a silent skip.

A prompt entry may not set `placement = "popup"` or `"overlay"`. Herdr opens
those against the active pane and answers without naming the pane it made, and
starting an agent needs that name — so paddock rejects the combination when it
loads the file rather than failing the first time you press the key. `"split"`,
`"tab"`, and `"zoomed"` all work.

**Referring to files.** The agent starts with `cwd` at the worktree root, so
relative paths in a prompt resolve the way you'd expect — `@docs/conventions.md`,
"read `src/db/schema.ts` first", and so on all work, and they point at *this*
worktree rather than another checkout.

**Keeping prompts as files.** Long prompts are happier as markdown than as TOML
strings, and `prompt_file` lets them live where they can be reviewed and reused:

```toml
[scripts]
merge = { prompt_file = ".claude/commands/merge.md", icon = "🔀" }
```

That points at a slash command the repo already maintains, so there's one copy
rather than a drifting duplicate. Such files are read verbatim — see the
interpolation table below, which is the one place the two forms differ.

**Interpolation differs between the two, deliberately.**

| | Interpolation |
|---|---|
| `prompt` | **Yes** — like `[env]` and `[links]`. `$WEB_PORT` becomes the real port, `$$` is a literal dollar, and an undefined reference is an error |
| `prompt_file` | **No** — passed through byte for byte |

Inline prompts are yours alone, so substituting into them is safe and useful:
you can tell an agent which ports this worktree actually holds. Prompt *files*
usually belong to another tool, and Claude Code's own `$ARGUMENTS` and `$1`
would be mangled by substitution or rejected outright by the undefined-reference
rule. Passing them through untouched is what makes `.claude/commands/*.md`
reusable here at all.

If a file-based prompt needs this worktree's values, it doesn't need
interpolation — an agent paddock started already has them in its environment.
Write "the dashboard is on the port in `$WEB_PORT`" and let the agent read its
own env. (This holds for the default `target = "new"`, where paddock opened the
pane. With `target = "focused"` the agent is one you started, so it has whatever
environment its pane was given — the shell shim is what covers that case.)

**Waiting for the agent to be free.** By default paddock holds a prompt until the
target agent has settled, then submits. Set `send = "now"` to submit regardless:

```toml
[agent]
kind = "claude"
send = "when-idle"                  # the default; set once here, override per script

[scripts]
review = { prompt = "Review the diff against main.", target = "focused" }
nudge  = { prompt = "stop and summarize what you have so far",
           target = "focused", send = "now" }
```

Waiting is the default because submitting to an agent mid-turn is rarely what
you meant — the text lands in whatever the agent is doing, and Herdr's own
prompt-wait explicitly does not track turn boundaries. `"now"` is there for when
interrupting *is* the point, as in that `nudge` example.

This only bites for `target = "focused"`. A `"new"` agent is idle by
construction, since paddock has just waited for it to become interactive before it
can prompt it at all.

If the agent is still busy after `send_timeout_ms`, paddock reports it and does
**not** send. Silently interleaving after a long wait would be the worst of both
behaviors.

**What paddock won't wait for.** There is no option to block until the agent
*finishes* responding. paddock launches and steps out of the way: nothing
downstream would consume the result, and Herdr's own prompt-wait can match the
completion of a turn that was already running when you submitted, which makes it
an unreliable signal. If a prompt needs to gate further work, have the agent do
that work itself.

Put `[agent]` in `.paddock.local.toml` to pick your own harness, model, and send
policy without touching the committed file — these are personal preferences, not
properties of the repo.

Because the agent inherits paddock's environment, it gets this worktree's ports.
An agent that runs `pnpm dev` will bind the right one rather than colliding with
your other worktree.

Two things follow from how Herdr starts agents. The pane keeps a shell running
underneath, so it survives the agent exiting. And startup waits for the agent to
become interactive, which takes a few seconds.

**Reaching them.** `paddock.run` opens a picker listing every script with its icon
and label — one keybinding, any number of scripts, no naming rules. For the ones
you run constantly, `paddock.1` through `paddock.9` map to scripts in declaration
order, or to whatever you pin explicitly with `slot`.

Herdr fixes plugin actions at install time and cannot register one per script,
which is why hotkeys are positional rather than named. The picker is the general
answer; the numbered slots are the accelerator.

### `[links]`

Where your services live, once they're up. Declared, never detected — you named
the ports, so nothing has to guess which one is the dashboard.

```toml
[links]
dashboard = { url = "http://localhost:$WEB_PORT", label = "Dashboard", icon = "🖥", primary = true }
api       = { url = "http://localhost:$API_PORT/docs", label = "API docs", icon = "📖" }
studio    = "http://localhost:$STUDIO_PORT"
```

A bare string is shorthand for `{ url = "..." }`, and the key becomes the label.
URLs interpolate exactly like `[env]` values, so `$WEB_PORT`, `$PADDOCK_*`, and any
`[env]` key you've already defined all work.

Mark one link `primary = true` and it appears as a sidebar badge on the
workspace, visible without focusing anything.

**The banner appears when the port is actually listening.** paddock connects to
the port until something answers, then prints the banner — so it appears the
moment the service accepts a connection, not at launch, when a cold Next.js
start would still be twenty seconds from serving anything. Watching for
readiness never holds the port itself, so it can't get in the way of the server
binding it.

You'll see links in four places. Only the banner waits; the other three are
declarations, and they show the port you named as soon as there is one, whether
or not anything is serving it yet:

| Where | What | Waits for the port? |
|---|---|---|
| The script's pane | a banner, one line per link, each printed once **its own** port responds | **yes** |
| The pane's tab | `dev · :3110`, from the moment the pane opens | no |
| The workspace sidebar | the `primary` link's port, from setup onward | no |
| `paddock.open` | a picker of all links, which opens the one you choose | no |

A link whose port never answers simply gets no line, so the banner is a record
of what is actually up rather than a list of intentions. What paddock waits on
is a connection to loopback, so the *host* decides which links wait at all:
`http://localhost` is waited on at `:80` even though it names no port, and
`https://status.example.com:3000` is not waited on at all even though it names
one — there is nothing on this machine to ask. A link with nothing here to wait
for appears as soon as the first link that *does* answer comes up, or straight
away if no link in the repo names a local port.

The tab title and the sidebar badge answer a different question, so they show
only a port you actually wrote: `http://localhost` gives a plain `dev` and a
badge with no number, even though the banner waited on `:80` to print it, and a
link pointing at another machine contributes neither. A port in those two places
is one of this worktree's, or it is nothing.

The banner prints **full URLs** as plain text. Herdr doesn't render terminal
hyperlink escapes, but most terminals spot a bare `http://localhost:3110` on
screen and make it clickable themselves — which is why the banner spells the URL
out rather than abbreviating it to a port.

**Opening a link.** `paddock.open` lists your links and opens the one you choose.
Since a Herdr server may be running on a machine with no GUI at all, what
"opens" means is configurable:

```toml
[links]
open = "auto"        # the default
```

(Which means `open` is reserved — you can't have a link named `open`, since it
would sit in the same table as the setting.)

| | |
|---|---|
| `"auto"` | `open` on macOS; `xdg-open` on Linux if a display is present; otherwise print the URL |
| `"system"` | always shell out to the opener, and report it if that fails |
| `"print"` | print the URL into the pane |
| `"off"` | still list links; selecting one does nothing |

`"auto"` gets the common cases right without configuration. If you do need to
override it, `.paddock.local.toml` is the place — whether your server has a screen
is a fact about the machine, not about the repo.

Link urls must be `http://` or `https://`, and may not contain control or
bidirectional-override characters. `.paddock.toml` is a committed file that travels
with a repo you might have cloned from anywhere, so paddock will not hand an
arbitrary string to your operating system's URL handler.

### `[hooks]`

Only needed when ports alone aren't enough — bringing up Docker, seeding a
database, running migrations.

```toml
[hooks]
setup      = "scripts/paddock/setup.sh"     # on worktree.created
reopen     = "scripts/paddock/setup.sh"     # on worktree.opened; defaults to setup
teardown   = "scripts/paddock/teardown.sh"  # on worktree.removed
timeout_ms = 900000                        # default 15 min
```

Hooks run with `cwd` at the worktree root and the full environment below. Exit
non-zero to fail; failure surfaces as a notification and a `setup failed`
sidebar token, and never blocks Herdr. A hook that overruns `timeout_ms` has its
whole process group killed, so a `docker compose up` cannot outlive it.

A hook's stdout and stderr *are* paddock's log file for that event, opened for
append and handed straight to the hook, so `paddock.logs` shows what your script
printed with no pipe in between. Two things follow. Redirecting to the file by
name — `echo x > /dev/stdout`, `… | tee /dev/stdout` — is refused on Linux with a
permission error rather than quietly truncating the log back to nothing; write to
stdout normally and it just works. And whatever the hook leaves running keeps
those descriptors — see *My setup hook backgrounds a dev server* under **When
things look wrong**.

`reopen` fires on **every** open, so make it idempotent and cheap when nothing
has changed.

**`teardown` is special, and it is worth knowing why.** Herdr deletes the
worktree checkout *before* it announces the removal — so by the time paddock
hears about it, both `.paddock.toml` and `scripts/paddock/teardown.sh` have gone
with the directory they lived in. A teardown hook would therefore never run
once.

So paddock keeps a copy. On every `created` and `opened` it stages the teardown
script and this worktree's resolved environment inside its own state directory,
and on removal it runs that copy. Two consequences to design your script around:

- **`cwd` is the primary checkout**, not the worktree — the worktree is the one
  thing guaranteed not to exist. `PADDOCK_WORKTREE` still names the old path.
- **The script that runs is the one that was there at the last open**, not
  whatever HEAD says now. Edit a teardown hook and reopen the worktree to stage
  it.

The copy holds this worktree's resolved environment, secrets and all, so it is
written mode `0600` in paddock's own state directory and deleted along with the
ledger entry once the removal that runs it is done. A copy nothing ever consumes
— a worktree whose removal spells its path differently than the `created` that
staged it, which is what a symlinked home can produce — is collected rather than
left for the life of the machine: the next time a worktree paddock has state for
is removed, that removal discards the staged copies belonging to no worktree
paddock still records, and names each one in the plugin's command output. Removing a worktree
in a repo that never used paddock collects nothing and says nothing, so a stray
copy waits for a removal in a repo that does.

The collector errs entirely towards keeping, because discarding a copy that was
still going to run is worse than leaving one that never will — the teardown
would silently not happen and the ports would go back with your services still
bound to them. So it keeps every copy whose worktree paddock still has a ledger
entry for, under either spelling of the path; every copy whose checkout is still
on disk; every copy for a worktree a removal is running right now; and every
directory it cannot identify — a copy whose own record of which worktree it
belongs to is unreadable is the one thing it will never reclaim. If the ledger
cannot be read it collects nothing at all rather than treating an unreadable
file as an empty one.

Everything else holds: the ports are still in the environment, so the hook can
stop what is bound to them, and the block is released afterwards either way.
The removal takes the same per-worktree lock every other lifecycle event takes,
so it never tears down underneath a running hook: if another paddock process is
mid-hook on that worktree, the removal **queues behind it**, and a
`herdr worktree remove` issued in the middle of a long setup will sit there
rather than come straight back. It waits out `timeout_ms` — the same budget the
hook it is queued behind is running on — before giving up. Waiting is the point:
releasing the block while a hook is still binding those ports would hand them to
the next worktree that asks. If the wait runs out, paddock reports it and leaves
the block recorded, and a later allocation reclaims it once that process is
gone. The queueing is the staged teardown's, so it is repos with a `teardown`
that see it — with nothing staged there is no hook to run and nothing to wait
for, and a removal that finds the lock held gives up at once, leaving the block
to that same later allocation.
`docker compose -p "$COMPOSE_PROJECT_NAME" down -v` needs none of this context
and is the case worth optimising for.

---

## `.paddock.local.toml`

An untracked file beside `.paddock.toml`, merged over it. Add it to `.gitignore` —
paddock warns if it finds the file tracked in git.

```toml
[ports]
range = { start = 4200, end = 4600 }    # this machine only

[env]
OPENAI_API_KEY = "sk-..."               # secrets belong here, not in the committed file
```

Merge rules: tables merge key by key, scalars replace, arrays replace whole.

This gives `[env]` a clean split — the committed file holds shared,
non-sensitive values; the local file holds anything machine-specific or secret.

Secrets stay off command lines: paddock hands resolved values to the processes it
launches as environment, never as arguments, so an API key never shows up in
`ps`. The copy it writes for the shell shim is mode `0600` in a directory that
ignores itself in git.

**Either file activates paddock.** A repo with only `.paddock.local.toml` works
fine, which lets you adopt paddock without committing anything.

---

## Cookbook: agent workflows

paddock ships no prompts of its own. Prompts encode your team's conventions — PR
templates, ticket linking, commit style — and a prompt baked into a released
binary is one that can't follow yours. These are starting points to copy and
make your own.

```toml
[scripts]
commit = { icon = "📦", prompt = """
Stage and commit the current changes, then push.
Write the message from the diff, not from the branch name.
""" }

merge = { icon = "🔀", prompt = """
Merge the default branch into this one.
Resolve any conflicts, favoring this branch's intent over a mechanical merge,
and explain each resolution you make.
""" }

pr = { icon = "🚀", prompt = """
Open a pull request for this branch with `gh`.
Title from the branch name; body summarizing the diff against the default
branch and calling out anything a reviewer should look at first.
""" }

review = { icon = "🔍", prompt = """
Review the diff against the default branch.
Report only issues you can point at a line for. No style commentary.
""" }

fix-tests = { icon = "🧪", prompt = """
Run the test suite and fix what fails.
Diagnose each failure before changing anything, and don't weaken assertions
to make a test pass.
""" }
```

If your repo already has slash commands or skills for this work, point at them
with `prompt_file` rather than restating them here, where the copy will drift:

```toml
[scripts]
merge = { prompt_file = ".claude/commands/merge.md", icon = "🔀" }
```

---

## Actions and keybindings

| Action | What it does |
|---|---|
| `paddock.run` | picker — every script, with its icon and label |
| `paddock.1` … `paddock.9` | run the script in that position |
| `paddock.open` | picker — every link, opens your choice |
| `paddock.forward` | the `ssh -L` command to reach this worktree's ports from your laptop |
| `paddock.shell` | a terminal with the environment injected |
| `paddock.status` | port block, ledger entry, and a live probe of what is listening |
| `paddock.logs` | tail this worktree's most recent hook log |
| `paddock.setup` `paddock.teardown` | re-run lifecycle hooks by hand |

From a shell:

```
herdr plugin action invoke paddock.run
```

Keybindings are yours to set, in your Herdr config. The picker is the only one
you really need:

```toml
[[keys.command]]
key = "prefix+alt+r"
type = "plugin_action"
command = "paddock.run"

[[keys.command]]
key = "prefix+alt+1"
type = "plugin_action"
command = "paddock.1"
```

Because the bindings are positional, one set works across every repo — `alt+1`
is always "the first script this repo declares," whatever that happens to be.

---

## What your hooks and scripts receive

Beyond your own `[ports.names]` and `[env]` entries:

| Variable | Notes |
|---|---|
| `PADDOCK_EVENT` | `created` \| `opened` \| `removed` when the worktree event ran the hook; **empty** in anything you started yourself — a script, `paddock.shell`, an agent, and a hook re-run from `paddock.setup` or `paddock.teardown` |
| `PADDOCK_WORKTREE` | this worktree's real path — also `cwd` |
| `PADDOCK_PRIMARY` | the primary checkout's real path |
| `PADDOCK_BRANCH` | may be **empty** — detached HEAD has no branch |
| `PADDOCK_REPO_KEY` | Herdr's repo key |
| `PADDOCK_ID` | stable identity — survives port reallocation and branch renames |
| `PADDOCK_WORKSPACE_ID` | may be empty on `removed`, and empty in a shell the shim set up — that file outlives the workspace that wrote it |
| `PADDOCK_PORT_BASE` | first port of the block |
| `PADDOCK_PORT_COUNT` | block size |
| `PADDOCK_PORTS` | the full block, comma-separated |
| `PADDOCK_FORCED` | `1` on a forced removal |

**Don't hang work off `PADDOCK_EVENT` that you'd mind skipping.** It says which
event ran the hook, and pressing `paddock.setup` to re-run that same hook by
hand is not an event — so `case "$PADDOCK_EVENT" in created) seed_db ;; esac`
falls through and the hook exits 0 having done nothing, at the moment you are
sitting there watching it. Give the empty value an arm, or decide from the
worktree itself: `[ -d node_modules ] || pnpm install`.

**Namespace durable resources by `PADDOCK_ID`, never by a port.** Ports can be
reallocated; the identity never changes. Deriving a Docker volume name from a
port means losing that volume the first time the block moves.

---

## When things look wrong

`paddock.status` is the first stop. It reports the plugin version, which config
files it found and where it looked, the allocated block, the ledger entry, a
live probe of what is actually listening on each port, and the reason if a
`[links]` url would not resolve.

A few behaviors worth knowing before they surprise you:

**Nothing happened when I created a worktree.** paddock is silent by design in
repos with no config. Run `paddock.status` — unlike event hooks, explicitly
invoked actions always answer, and it will tell you where it looked.

**My ports changed.** Something outside Herdr took a port while the worktree was
closed. paddock reallocates rather than handing you a block that will fail, and
re-runs `reopen`. This is the intended behavior, not a fault.

**A restored pane has old ports.** Herdr persists each pane's environment for
session restore. If a block was reallocated while the session was down, a
restored long-running pane still holds the values it launched with. Restart that
pane.

**paddock says the ledger could not be read.** `ports.json` in the plugin's
state directory — `paddock.status` prints the path — is damaged, usually by a
write that ran out of disk. Anything that only reads it reports that rather than
answering "no ports here", because the two are not the same and treating them
alike skips the teardown of a worktree whose services are still running. The
next worktree paddock opens moves the file aside as
`ports.json.corrupt.<timestamp>` and rebuilds from empty, which costs at most a
reallocation, since every port is probed before it is handed out. So: open a
worktree, or move the file out of the way yourself.

**My prompt never arrived.** The target agent was still working when
`send_timeout_ms` ran out, so paddock reported it rather than interrupting a turn
in progress. Either wait and run it again, or set `send = "now"` on that entry
if interrupting is what you actually want.

**`$WEB_PORT` wasn't substituted in my prompt.** It came from `prompt_file`,
which is passed through verbatim so that another tool's `$ARGUMENTS` survives.
Move the prompt inline — that works whatever the entry targets — or have the
agent read the variable from its own environment, which is already there in any
agent paddock started. A `target = "focused"` agent has whatever its pane was
given, so that route needs the shell shim.

**A link never appeared.** Each link waits for **its own** port to accept a
connection and gives up after two minutes, so one missing line usually means
that service never came up or took longer than that — check the pane's output.
Readiness is a connection to loopback on this machine, so a link naming a host
somewhere else has nothing here to wait for: it prints alongside the first link
that does come up, and if no link names a local port the whole banner prints at
once.
`paddock.open` lists every configured link regardless of whether it's live.
Prompt entries get no banner: that pane belongs to the agent.

**The primary checkout has no ports.** Worktree events only fire for worktrees.
In your main checkout, commands fall back to their own defaults — the `:-3000`
in `${WEB_PORT:-3000}`. `paddock.open` there still opens any link that refers to
nothing, like `https://docs.example.com/guide` — it reads the same in every
checkout, and refusing it because some *other* entry needs a port would say
something untrue about this one. A link that does refer to something is shown as
you wrote it, `$WEB_PORT` and all, and is not opened: there is no port to
substitute in, and a browser tab pointed at a literal
`http://localhost:$WEB_PORT` would tell you less than the message does.

**Removing a worktree didn't come back straight away.** A removal with a
teardown to run waits for any hook still running against that worktree before it
tears anything down, so a `herdr worktree remove` aimed at a worktree whose
setup is mid-flight sits there until that setup finishes, waiting out that
hook's own `timeout_ms` before it gives up. It is waiting on purpose: the block
cannot be released while a hook is still binding its ports. If it waits too long
it says so and leaves the block recorded for a later allocation to reclaim. A
repo that declares no `teardown` has nothing to run there and does not wait at
all.

**A removal said it was stale and tore nothing down.** A removal that waited for
a hook can have waited a long time, so before it destroys anything it re-checks
what is under that worktree's path: the checkout, the copy of your teardown
script, and the ledger entry. If a worktree has been created at that same path in
the meantime — removing `feature-a` and creating it again at the same path is
enough — everything keyed on the path now describes the *new* one, and running
the old teardown would stop the stack that just came up and hand its ports away.
So it stops, says so, and leaves the staged copy for the worktree that holds the
path now. The old block goes back on its own the next time paddock allocates.

**Setup is still running.** Setup can take minutes. Launching a script — or
`paddock.shell`, or an agent — while it is in flight tells you so and waits for
it, rather than silently starting a dev server against a database that isn't up
yet. Ctrl-C if you would rather not wait.

**My setup hook backgrounds a dev server.** That works, and it keeps running
after the hook returns. Its stdout and stderr are the log file itself rather
than a pipe that dies with paddock, so nothing kills it and its output keeps
arriving in that log — for as long as the process lives, which for a watcher or
a crash-restart loop can be a lot of output. paddock bounds that at the next
lifecycle event for the worktree: a log past a few megabytes is emptied then,
with a line saying so, and it keeps the descriptor your server is writing
through rather than deleting the file out from under it. Redirect with
`>/dev/null 2>&1 &` if you want it silent, and `paddock.logs` shows the end of
the file rather than all of it.

---

## Remote sessions

Under `herdr --remote`, hooks run on the machine hosting the server — which is
correct: ports are allocated where the services actually bind, and the ledger
sits beside them.

Reaching those ports from your laptop is a separate problem. paddock can't open
the tunnel for you — plugin commands run on the server, and an `ssh -L` forward
has to be started from your end — but it does know exactly which ports this
worktree holds, which is the annoying part to assemble by hand.

`paddock.forward` prints the command:

```
ssh -N -L 3110:localhost:3110 -L 3111:localhost:3111 you@server
```

Tell it where to point, in `.paddock.local.toml` since the target is a fact
about your machine:

```toml
[remote]
host = "you@server"
```

Without it you still get the command, with a placeholder where the target goes.

---

## What paddock does not do

It does not know what a dev server, a database, or a `.env` file is. It computes
ports, resolves your declared environment, and hands both to commands your repo
owns. Every project-specific decision lives in your repo.

It does not create worktrees — `herdr worktree create` already does that, and
paddock reacts to it. It does not supervise processes; a pane's command is the
pane's business.

It ships no prompts, no port conventions, and no opinion about what `dev` means.
What it owns is narrow: allocating a worktree's ports, resolving the environment
that follows from them, and launching things — commands, agents, links — with
that environment already in place.

---

## License

MIT
