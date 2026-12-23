# forge

Run many autonomous coding agents against one large repository, on one machine, without
paying for a full copy of it per agent.

Git worktrees are the usual way to do this, but every worktree is another full checkout,
often with its own dependencies and build output, and nothing stops one agent from touching another's
files. forge gives each agent a copy-on-write workspace in its own sandbox: they all share one
checkout and store only what they change.

Ten copies of a 20,000-file, 235 MB synthetic repo, git history excluded:

| | `git worktree` | forge |
|---|---|---|
| Disk | 2,348 MB | 256 MB (237 MB shared + 19 MB for all ten workspaces) |
| Time to create | 22.8 s | 3.3 s (2.9 s for the first, about 40 ms for each one after) |

Each agent gets what looks like its own machine: a checkout at `/workspace`, its own git
branch, index and objects, its own home and tmp. Finished work goes through a merge queue that
can run your tests on the merge result before `main` moves. Rootless: no daemon runs as root
and nothing needs sudo.

Status: 0.1, Linux only.

## Requirements

Linux with unprivileged user namespaces and overlayfs (kernel 5.11+), cgroup v2 with a systemd
user session, `bwrap` (bubblewrap 0.8+), `git` 2.38+, a Rust toolchain to build.

```
cargo install --path .         # installs `forge` into ~/.cargo/bin
cargo test                     # integration tests against real sandboxes
cargo test -- --ignored --nocapture hundred   # 100-workspace scale run
```

## Quick start

```
forge repo add engine ~/dev/engine            # import once; creates the shared hub
forge ws create agent-1 --repo engine         # instant; nothing is copied
forge ws exec agent-1 -- git status           # runs inside the sandbox
forge ws exec agent-1 -- sh -c 'echo hi > new.txt && git add new.txt && git commit -m "add file"'
forge submit agent-1 --wait                   # merge into the hub's main
git -C ~/dev/engine pull ~/.local/share/forge/repos/engine/hub.git main   # bring it back
forge status                                  # memory, disk, pids, cpu per workspace
forge daemon --install                        # monitor, recovery and merge queue, as a user service
```

**Set up `[[verify]]` before you rely on `submit`.** With no verify steps, anything that merges
cleanly lands. See [Policy](#policy-rootreposnamerepotoml).

Merges move `main` in forge's hub, never in your own repo; forge does not push. Pull from the
hub as above, and use `forge repo sync engine` to bring new upstream commits into it.

The store lives in `$FORGE_ROOT` (default `~/.local/share/forge`). `forge daemon --install` sets
up a systemd user service that starts at login and restarts if it dies. To keep it running while
you are logged out, run `loginctl enable-linger`. `forge daemon` runs it in the foreground.

Workspaces do not depend on the daemon to keep running; it enforces disk quotas, repairs
state after crashes, stops idle sandboxes, answers agents that ask for jobs and drains the merge
queue.

### Heavy jobs

Fifty agents that each start a 1 GB typecheck at the same moment need 50 GB. Give workspaces a
limit that fits an agent and its light tools, and let agents ask for the heavy work instead:

```toml
[limits]                 # repo.toml: what a workspace gets
memory_max = "800M"
swap_max = "0"           # with swap, a job that is too big gets slow instead of stopping

[action.typecheck]
run = "npx tsc --noEmit"
agents = true            # agents may ask for this one
limits = { memory_max = "1536M" }
```

Inside a workspace, `/forge/bin/forge job typecheck` runs it on the current files, uncommitted
changes included, prints the end of its output and exits with its code. `forge job` alone lists what
may be asked for. An agent sends a name and nothing else. The job runs in a clean sandbox of its
own, and agents with the same files share one run. This needs the daemon.

`max_parallel_jobs` limits how many run at once. If other programs on the machine need the same
memory, let your own queue decide (`config.toml`):

```toml
job_command = ["/path/to/queue", "{memory_gb}"]   # forge appends the job's command
job_wait_secs = 900                               # then the job is reported as never started
```

The queue starts the command it was given when there is room, and exits with its code. The job
runs in forge's own unit, not below the queue: `{cgroup}` is where the queue can see its memory.

Agents spend much of their time waiting. `sleep_after_secs = 20` (`config.toml`) moves the memory of
a workspace that has gone quiet to swap. Nothing is paused; what it touches comes back.

### Shared caches that fill themselves

```toml
[[cache]]
name = "node_modules"
path = "/workspace/node_modules"
fill = "npm ci"
when = ["package-lock.json"]     # refill when this changes on the default branch
net = "host"

[[cache]]
name = "typecheck"
path = "/home/agent/.typecheck"
fill = "npx tsc --noEmit --incremental --tsBuildInfoFile ~/.typecheck/info"
every_secs = 900                 # no `when`: follows the branch, at most this often
hint = true                      # only saves time: earlier job results stay valid
```

The daemon fills them; a merge first refills those whose `when` files changed. Running workspaces
keep the generation they started with, and a job gets the newest. With `branches = true`, work that
changes the `when` files is checked against a copy filled from its own versions of them, shared by
whoever has the same ones. That runs an install script an agent may have chosen, with the cache's
`net`: leave it off if your workspaces must not reach the network.

### Reach a server in a workspace

```
forge link agent-1 8000          # prints 127.0.0.1:<port>, serves until stopped
```

This works without giving the workspace a network. Two workspaces can use the same port, and the
link ends when its workspace is destroyed. TCP only, so HTTP and WebSocket but not WebTransport.

### When something else merges

By default forge owns the merge: `submit` moves `main` in its hub. If your own repository should
stay the only place where `main` moves (you review first, or have a merge queue already), put this
in the repo's `repo.toml`:

```toml
merge = "external"
```

forge then follows your repository: every new workspace and every submission starts by fetching its
branches, so there is nothing to sync. `submit` merges with your newest `main`, runs the verify
steps on the result and leaves the finished merge commit in the hub without moving a branch:

```
forge --json submit agent-1 --wait            # state "ready", with merge_commit and onto
git fetch ~/.local/share/forge/repos/engine/hub.git refs/forge/ready/<id>
git update-ref refs/heads/main <merge_commit> <onto>     # or: git merge --ff-only FETCH_HEAD
```

`onto` is the commit the merge was verified on. If `main` has moved since, the last line refuses;
submit again. Once forge sees the merge in your branch, the submission becomes `merged`.

## Running an agent

Sandboxes start with no network, no credentials and none of your home directory, so an agent
needs three things: its binary, network access and an API key. With Claude Code as the example,
add the binary to the repo's `repo.toml`:

```toml
ro_binds = ["~/.local/bin/claude:/opt/agent/claude"]
```

```
forge ws create agent-2 --repo engine --net host
forge ws exec agent-2 -e ANTHROPIC_API_KEY="$ANTHROPIC_API_KEY" -- \
    /opt/agent/claude -p "fix the failing test and commit" --dangerously-skip-permissions
forge submit agent-2 --wait
```

The agent, and any code it runs, can read that key and send it anywhere, so use one with a
spending limit. `--net host` also exposes services listening on the host's localhost.

## Policy: `<root>/repos/<name>/repo.toml`

Agents cannot read or change this file.

```toml
net = "none"                       # or "host"
ro_binds = ["~/.rustup:/opt/rustup", "~/.cargo/bin:/opt/cargo/bin"]   # may point into /workspace, for ignored files
merge = "internal"                 # or "external": forge never moves a branch
protected_paths = ["ci/", "Makefile"]   # submissions touching these are rejected

[env]
RUSTUP_HOME = "/opt/rustup"

[limits]                           # per-workspace defaults; flags on `ws create` override
memory_max = "8G"
cpu_quota = "400%"
tasks_max = 4096
disk = "20G"

[[cache]]
name = "cargo-registry"
path = "/home/agent/.cargo/registry"
[[cache]]
name = "target"
path = "/workspace/target"         # must be git-ignored

[[verify]]                         # all must pass on the merge result before main moves
name = "tests"
run = "ci/test.sh"

[action.build]
run = "make -j8"
outputs = ["build"]                # untracked output directories kept as artifacts
agents = true                      # agents may ask for it with `forge job build`
timeout_secs = 3600
```

Host-wide settings go in `<root>/config.toml`: `total_memory_max`, `total_cpu_quota`,
`disk_reserve`, `max_parallel_jobs`, `job_command`, `job_wait_secs`, `idle_stop_secs`, `sleep_after_secs`, `monitor_interval_secs`, `[limits]`,
`[sandbox]` (`ro_binds`, `env`, `path`, `allow_userns`).

## Commands

```
forge repo add|sync|list|prune-bases
forge ws create|exec|start|stop|freeze|thaw|clear|destroy|list|show
forge ws checkpoint <ws> <name> | checkpoints <ws> | restore <ws> <name> [--discard]
forge ws checkpoint-rm <ws> <name> | fork <ws> <name> <new>
forge ws exec <ws> [-t] [-e K=V] [--cwd DIR] [--timeout SECS] -- <cmd>      -t gives it a terminal
forge submit <ws> [--into branch] [--wait]      forge merge run|list|show
forge action run <repo> <name> [--rev R | --ws W] [--force]     forge action link <key> <ws> --as <name>
forge link <ws> <port> [--listen ADDR]   reach a server inside a workspace
forge job [<name>]                 inside a workspace: ask for a job
forge cache warm <repo> [--net] [--fresh] -- <script>
forge status | events | metrics | doctor | gc | down
forge daemon [--install | --uninstall]
```

`--json` gives machine-readable output. `metrics` (also written to `<root>/metrics.prom` by
the daemon) is Prometheus text.

## How it works

| Concern | Mechanism |
|---|---|
| Files | `/workspace` is an overlayfs mount: shared read-only layers below, a private directory above. |
| Base images | One full checkout per repo, then a delta layer per new commit (git moves an overlay from the old commit to the new one), so a new base costs what the diff costs. |
| Git | `.git` is inside the overlay, so index, refs, HEAD, config and new objects are private. History comes from the hub through `objects/info/alternates`, mounted read-only. |
| Sandbox | bubblewrap: new user, mount, pid, ipc, uts, cgroup and network namespaces; no capabilities; no-new-privs; nested user namespaces off; seccomp deny-list; the root contains only `/usr`, a few `/etc` files and forge's mounts. No host home, no credentials, no environment. |
| Limits | One systemd transient unit per workspace: memory, swap, CPU, task count, file size, open files. All units sit in one slice that can carry a total ceiling. |
| Memory vs. count | A sandbox exists only while started (about 3 MB idle). `stop` or the idle timeout frees it; files stay. |
| Checkpoints | Idle workspace: the private layer is renamed into the layer store (O(1)). Busy workspace: frozen, private layer copied, thawed. `restore` and `fork` just select a layer stack. |
| Integration | The agent's repo is never read by the host. git inside the sandbox writes a bundle; the host imports it with full object checking into a quarantine repo, merges with `git merge-tree` (no working tree, no hooks), runs the verify steps in a clean sandbox, then moves the branch by compare-and-swap. |
| Builds | `action run` keys a build by the git tree id, the action and sandbox definition and the shared caches, and runs it in a clean sandbox built from exactly that tree. Identical requests wait for one execution. Agents cannot write results. |
| Caches | Shared caches are generations of read-only layers produced by a cache's `fill` or by `cache warm`; each workspace mounts them under a private writable layer. |
| Upkeep | The daemon drops base images nothing uses, packs the hub's loose objects, and trims old events and logs hourly; `forge gc` does the same on demand. Layers a running job has mounted are never collected. |
| Recovery | Every multi-step operation records intent in SQLite before touching disk; `doctor` (and the daemon) finish or undo interrupted ones, adopt or stop stray units and collect orphans. |

## Limits of the design

- **Not a VM.** Sandboxes share the host kernel. The boundary is namespaces, no capabilities
  and seccomp; a kernel exploit crosses it.
- **Per-workspace disk quota is enforced by polling.** The daemon measures each running
  workspace every few seconds and freezes one that is over; a fast writer can overshoot its own
  quota in between. The host reserve (`disk_reserve`, default 5G) is the hard backstop: the
  daemon checks free space five times a second and freezes everything forge runs the moment it
  is crossed, then resumes when space is back. Both need the daemon running. A hard per-workspace
  quota needs a filesystem with project quotas.
- **A blocked workspace fails commands instead of hanging them.** `ws exec` returns an error
  naming the reason (quota, host disk low) when its workspace is frozen for one; fix the cause
  and run `forge ws clear`. `ws exec` otherwise waits as long as the command runs: pass
  `--timeout` when an agent might start something that never ends.
- **Output of processes left behind is dropped.** `ws exec` returns when the command exits; a
  background process it started keeps running in the workspace but no longer reaches the
  caller's terminal or pipe. Redirect to a file inside the workspace to keep its output.
- **Do not run tools inside the store.** Directories under `<root>/ws` hold files written by
  agents, including git configuration; running `git` or a build tool there on the host would
  execute what an agent put there. Use `forge ws exec`.
- **`config.toml` is read when the daemon starts**; restart it after editing. `repo.toml` is
  read on every use.
- **Network is all or nothing** (`none` or `host`). `host` also exposes host-local services,
  including ones on abstract unix sockets (an X11 display, for example). There is no allow-list
  proxy yet.
- **No disk I/O throttling**: the `io` cgroup controller is not delegated to user sessions.
- **Suspend keeps memory.** `freeze` pauses processes in RAM; `stop` frees RAM and loses
  processes. There is no process checkpoint to disk.
- **Each workspace copies the git index once** (about 4 MB per 60k tracked files).
- **A shared job result covers the files, not the outside world.** A job that reads something else
  (the hub's newest `main`, the network) can be answered with an older result. Do not set `agents`
  on those.
- **The verify gate is as strong as what it runs.** Put test and build definitions under
  `protected_paths`. Code merged to a protected branch defines later cache generations.
- **A link is open to every program on this computer** that can reach the address it listens on.
- Git LFS and submodules are not handled.
- Agents cannot submit from inside a sandbox; the orchestrator calls `forge submit` on the host.

## License

[MIT](LICENSE)
