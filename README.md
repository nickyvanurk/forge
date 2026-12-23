# Forge

Run a fleet of AI coding agents on one machine. Each gets its own sandboxed copy-on-write
workspace, without the cost of a git worktree.

A worktree is a full checkout per agent, and nothing stops one agent from touching another's
files. Forge workspaces share one checkout and store only what each agent changes. Ten copies of
a synthetic 20,000-file, 235 MB repo, git history excluded:

| | `git worktree` | Forge |
|---|---|---|
| Disk | 2,348 MB | 256 MB (237 MB shared, 19 MB for all ten) |
| Time to create | 22.8 s | 3.3 s (2.9 s for the first, then about 40 ms each) |

- **Isolated.** Each agent has its own files, git state, home and processes, with limits on
  memory, CPU and disk. By default it has no network and sees nothing of your home directory.
- **Checked merges.** Finished work is merged with the newest `main` and your checks run on the
  result before anything moves.
- **Shared work.** Dependencies are installed once, and agents with the same files share one
  typecheck or build.
- **Rootless.** Nothing needs sudo.

Status: 0.1, Linux only.

## Install

You need Linux 5.11+ with unprivileged user namespaces, cgroup v2 with a systemd user session,
`bwrap` (bubblewrap) 0.8+, `git` 2.38+ and a Rust toolchain.

```
git clone https://github.com/nickyvanurk/forge && cd forge
cargo install --path .
```

## Quick start

```
forge repo add engine ~/dev/engine        # import a repository once
forge ws create agent-1 --repo engine     # a workspace, on its own branch
forge ws exec agent-1 -- sh -c 'echo hi > new.txt && git add new.txt && git commit -m "add file"'
forge submit agent-1 --wait               # merge into main of Forge's copy, the hub
git -C ~/dev/engine pull ~/.local/share/forge/repos/engine/hub.git main
forge daemon --install                    # background service, recommended
```

Forge never touches your own repository. `submit` moves `main` in the hub, you pull from there, and
`forge repo sync engine` brings new upstream commits in. To have your repository stay in charge
of `main`, see [Merging elsewhere](#merging-elsewhere).

**Add `[[verify]]` steps before you rely on `submit`.** Without them, anything that merges cleanly
lands.

The daemon enforces disk quotas, repairs state after a crash, works through the merge queue, fills
caches and answers agents that ask for jobs. It starts at login; to keep it running while you are
logged out, run `loginctl enable-linger`.

## Running an agent

An agent needs its binary, a network and a login. With Claude Code as the example, add the binary to
the repo's `repo.toml`:

```toml
ro_binds = ["~/.local/bin/claude:/opt/agent/claude"]
```

```
forge ws create agent-2 --repo engine --net host
forge ws exec agent-2 --timeout 3600 -e ANTHROPIC_API_KEY="$ANTHROPIC_API_KEY" -- \
    /opt/agent/claude -p "fix the failing test and commit" --dangerously-skip-permissions
forge submit agent-2 --wait
```

The agent and any code it runs can read that key and send it anywhere, so use one with a spending
limit. A value passed with `-e` also shows in the host's process list while the command starts.
`--net host` lets the agent reach services on your machine's localhost.

## Policy

Each repository has a `repo.toml` in `~/.local/share/forge/repos/<name>/`. Agents cannot read or change it.

```toml
net = "none"                             # or "host"
ro_binds = ["~/.cargo/bin:/opt/cargo/bin"]   # host files to show, read-only
protected_paths = ["ci/", "Makefile"]    # submissions that touch these are rejected

[env]
PATH = "/opt/cargo/bin:/usr/local/bin:/usr/bin"

[limits]                                 # per workspace; flags on `ws create` override
memory_max = "8G"
cpu_quota = "400%"
disk = "20G"

[[verify]]                               # all must pass on the merge result
name = "tests"
run = "ci/test.sh"

[verify_limits]                          # where verify steps need more than a workspace
memory_max = "16G"
```

Settings for the whole machine go in `~/.local/share/forge/config.toml`: `total_memory_max`,
`total_cpu_quota`, `disk_reserve`, `max_parallel_jobs`, `idle_stop_secs` and defaults for `[limits]` and
`[sandbox]`. Restart the daemon after changing it. [`src/config.rs`](src/config.rs) documents every
setting.

## Running many agents

### Heavy jobs

Fifty agents that each start a 1 GB typecheck at once need 50 GB. Give workspaces a small limit,
and let agents ask for heavy work instead:

```toml
[limits]
memory_max = "800M"
swap_max = "0"             # with swap, a job that is too big slows down instead of stopping

[action.typecheck]
run = "npx tsc --noEmit"
agents = true              # agents may ask for this one
limits = { memory_max = "1536M" }
```

Inside a workspace, `/forge/bin/forge job typecheck` runs it on the current files, uncommitted
changes included, in a clean sandbox. It prints the end of the output and exits with the job's code.
An agent can only name a job, never pass options. `forge job` alone lists what it may ask for.

`max_parallel_jobs` limits how many run at once. If other programs need the same memory, let your
own queue decide instead, in `config.toml`:

```toml
job_command = ["/path/to/queue", "{memory_gb}"]   # Forge appends the command to start
job_wait_secs = 900                               # give up on a turn after this long
```

`{cgroup}` is also filled in: the job's memory is counted there, not under the queue's own process.

### Waiting agents

`sleep_after_secs = 20` in `config.toml` moves the memory of a workspace that has gone quiet to swap.
Its processes keep running and get back what they touch. `idle_stop_secs` stops workspaces with no
processes left; their files stay.

### Shared caches

```toml
[[cache]]
name = "node_modules"
path = "/workspace/node_modules"             # must be ignored by git
fill = "npm ci"
when = ["package.json", "package-lock.json"] # refill when these change on the default branch
net = "host"
```

Every workspace sees the same copy and writes to a private layer on top. The daemon refills it, and a
merge does so first if needed. A cache without `when` follows the branch, at most once per
`every_secs`. Mark one `hint = true` if it only saves time, such as a compiler's incremental state, so
that refilling it keeps earlier job results valid.

With `branches = true`, work that changes the `when` files is checked against a copy made from its own
versions. That runs an install script an agent may have written, with the cache's `net`, so leave it
off if agents must not reach the network.

## Reaching a server in a workspace

```
forge link agent-1 8000      # prints 127.0.0.1:<port>, serves until stopped
```

This works without giving the workspace a network, and several workspaces can use the same port. HTTP
and WebSocket work; anything over UDP does not. Every program that can reach the address can use it.

## Merging elsewhere

If `main` should move only in your own repository, because you review first or already have a merge
queue, set `merge = "external"` in `repo.toml`. Forge then follows your branches by itself. `submit` merges with
your newest `main`, runs the checks and leaves a finished merge commit without moving any branch:

```
forge --json submit agent-1 --wait        # state "ready", with id, merge_commit and onto
git fetch ~/.local/share/forge/repos/engine/hub.git refs/forge/ready/<id>
git merge --ff-only FETCH_HEAD
```

`onto` is the commit it was checked on. If `main` has moved since, the last line refuses: submit again.

## Commands

```
forge repo add | sync | list | prune-bases
forge ws create | exec | start | stop | freeze | thaw | clear | destroy | list | show
forge ws checkpoint | checkpoints | checkpoint-rm | restore | fork
forge submit <ws> [--into <branch>] [--wait]
forge merge run | list | show
forge action run | link                   shared builds and their output
forge job [<name>]                        inside a workspace: ask for a job
forge link <ws> <port>                    reach a server in a workspace
forge cache warm <repo> -- <script>       fill the caches by hand
forge status | events | metrics | doctor | gc | down
forge daemon [--install | --uninstall]
```

`--help` explains each, and `--json` gives machine-readable output.

## How it works

| | |
|---|---|
| Files | `/workspace` is an overlayfs mount: shared read-only layers below, a private directory on top. A new commit adds a layer the size of its diff. |
| Git | Index, refs and new objects are private. History comes from the hub, mounted read-only. |
| Sandbox | bubblewrap with its own user, mount, pid, ipc, uts, cgroup and network namespaces, no capabilities, no-new-privs and a seccomp filter. It contains `/usr`, a few files from `/etc` and what you add. |
| Limits | One systemd unit per workspace, all in one slice that can have a total limit. An idle sandbox takes a few MB, a stopped one none. |
| Merging | Git inside the sandbox writes a bundle. The host imports it into a quarantine repository with full object checking, merges without a working tree or hooks, and runs the checks in a clean sandbox. The host never runs git in an agent's repository. |
| Jobs | A result is stored under a hash of the exact files, the job, the sandbox and the caches. Agents cannot write one. |
| Checkpoints | `checkpoint` saves a workspace's files, `restore` goes back to them and `fork` starts a new workspace from them. |
| Recovery | Every multi-step operation is recorded before it touches the disk. The daemon or `forge doctor` finishes or undoes what was interrupted. |

## Limitations

- **Not a VM.** Sandboxes share the host's kernel, so a kernel exploit gets out.
- **Network is all or nothing.** There is no list of allowed sites yet.
- **Disk quotas are checked every few seconds**, so a fast writer can overshoot its own. When the whole
  disk falls below `disk_reserve` (5 GB by default), everything is frozen until space is back. Both need
  the daemon.
- **Checks are only as strong as what they run.** Put test and build definitions under
  `protected_paths`.
- **Job results cover files, not the outside world.** Do not let agents ask for a job that depends on the
  network or the newest `main`: they can get an older answer.
- **Never run tools on files inside the store** (`~/.local/share/forge`). They were written by agents,
  git configuration included. Use `forge ws exec`.
- **`ws exec` waits as long as its command runs.** Pass `--timeout` for anything that might not end.
- Agents cannot submit their own work: whatever starts them calls `forge submit`.
- Git LFS, submodules and disk I/O limits are not supported.

## Development

```
cargo test                                    # against real sandboxes
cargo test -- --ignored --nocapture hundred   # 100 workspaces at once
```

## License

[MIT](LICENSE)
