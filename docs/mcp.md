# MCP server

drover speaks the [Model Context Protocol](https://modelcontextprotocol.io) (JSON-RPC 2.0, protocol version
`2025-03-26`) so an orchestrating agent can run the fleet directly: queue issues, read lanes, answer owner asks,
pause repos and drive a tick. Each call goes through the same core as the CLI and the API, and is logged on the
event log under the caller's name.

## Two transports

**stdio**, for an agent on the same machine. The actor is `mcp:stdio`.

```json
{
  "mcpServers": {
    "drover": { "command": "drover", "args": ["mcp"] }
  }
}
```

Pass `--config` before `mcp` if the config file is not the default.

### stdio and a running server

Each `drover mcp` is its own process beside `drover serve`, with the same database and config file.

- **`drover_repo_pause` goes to the server.** While `drover serve` runs, it keeps its address in `.drover.toml.serve`
  next to the config file and holds a lock on it. A stdio call finds the server there and sends it the change. It
  succeeds only when the server confirms that the repo is paused or resumed. If the server does not answer, the call
  fails. Check the server's status before you try again, because a late answer can still mean the change was made.
- **Only the server of the same config file is asked.** A server refuses a pause that was meant for another file.
- **Without a server**, the call changes the file, and the next `drover serve` starts with it.
- **Every other tool runs in the stdio process.** Before each call it reads `paused` and the
  [check runners](configuration.md#check-runners) from the file again, so `drover_drive` and `drover_jobs_run` start
  nothing in a repo that was paused since the process started. If the file has a mistake, the tools that change
  something fail until it is fixed. Other settings are the ones from when the process started.

Restart `drover serve` and the agent sessions after an update to the first build that does this. A server from an older
build cannot be found, and an older `drover mcp` still saves its whole old copy of the config.

**Streamable HTTP**, for an agent anywhere `drover serve` is reachable. Every request needs a Bearer agent key;
the actor is `mcp:<key name>`.

```sh
drover key create my-agent        # prints the key once; only its sha256 is stored
drover key create watcher --read-only   # can list and read, cannot change anything
drover key create woken --answers merge-stuck,escalate   # can also answer asks of these kinds
drover key revoke my-agent        # the key stops working at once
```

```json
{
  "mcpServers": {
    "drover": {
      "type": "http",
      "url": "http://127.0.0.1:7780/mcp",
      "headers": { "Authorization": "Bearer <key>" }
    }
  }
}
```

The key is enough under any host name: [`allowed_hosts`](configuration.md#host-names-of-the-server) does not apply to `/mcp`.
A missing, unknown or revoked key gets `401`. Each `tools/call` over HTTP also ticks the event stream
(`/api/v1/stream`), unless the key is read-only.

### Read-only keys

A key made with `--read-only` can use the tools marked "yes" in the [table](#the-25-tools). The others are left out of
its `tools/list` and refused if called. Issues, diffs, asks and events are shown as they are. `drover key ls` shows which keys are read-only. Creating a
key under an existing name replaces the old key and its access.

The limit holds for `/mcp` only. The REST API under `/api/v1` asks for no key, so do not give a watcher on another
machine access to that.

### Keys that may answer some asks

A key made with `--answers <kind,…>` is a read-only key that can also call `drover_ask_answer`, for asks of the listed
kinds only. Any other ask is refused, so an agent that a [webhook](configuration.md#outgoing-webhooks) woke cannot approve
an owner decision. Use it like this:

1. The hook sends `ask.opened` with `ask_id` and `ask_kind`.
2. The agent reads the ask with `drover_asks_list`.
3. It answers with `drover_ask_answer`, or leaves the ask to the owner.

An older Drover treats such a key as read-only. As above, the limit holds for `/mcp` and not for the REST API.

## Watch Drover from any tool

Anything that can receive a webhook or call MCP can follow what needs the owner:

1. Make a key with `drover key create watcher --read-only`.
2. To be told of changes, add a [webhook](configuration.md#outgoing-webhooks) for `needs_you.opened` and
   `needs_you.cleared`. Without one, ask again every few minutes.
3. At the start and after each event, call `drover_needs_you`. Nothing needs the owner only when `ok` is `true`.

```sh
curl -sS http://127.0.0.1:7780/mcp \
  -H "Authorization: Bearer $DROVER_KEY" -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"drover_needs_you","arguments":{}}}'
```

The answer is JSON in `result.content[0].text`, described in [what needs you](api.md#what-needs-you). Use
`drover_lane_read` or `drover_asks_list` for the details of an item.

## Methods

`initialize`, `ping`, `tools/list` and `tools/call`. Notifications get no reply (`202` over HTTP). A tool that
fails returns its error as text with `isError: true`.

## The 25 tools

| Tool | Read-only key | Arguments (required in **bold**) | Does |
| --- | --- | --- | --- |
| `drover_status` | yes | | Fleet status: in-flight counts, effective caps, live lanes, open asks (fleet-wide ones too) and recent events |
| `drover_queue_list` | yes | `repo`, `all` | Queued and in-flight issues; `all` adds merged and failed ones |
| `drover_queue_add` | no | **`repo`**, **`issue`** | Queue an issue from the repo's host |
| `drover_queue_remove` | no | **`repo`**, **`issue`** | Take an issue off the queue |
| `drover_queue_reorder` | no | **`repo`**, **`order`** | Set the repo's queue order (an array of issue numbers, first first) |
| `drover_queue_set_blockers` | no | **`repo`**, **`issue`**, **`blockers`** | Set the issues that must merge before this one starts |
| `drover_queue_claim` | no | **`repo`**, **`issue`**, **`by`**, `ttl_secs`, `force` | Claim an issue with a lease TTL (default 4h) so Drover does not spawn an impl lane while an outside agent works on it |
| `drover_queue_unclaim` | no | **`repo`**, **`issue`**, `by`, `force` | Release a claimed issue back to `queued` so Drover can schedule it, or settle it as `closed` if the host issue is closed. Without `force` it refuses while a merged PR, or an open one Drover won't adopt by itself, exists for the open issue |
| `drover_lanes_list` | yes | `repo` | Live shed agent lanes |
| `drover_lane_read` | yes | **`name`**, `lines` | The last `lines` (default 120) of a live or exited lane's output |
| `drover_needs_you` | yes | | [Everything that needs the owner](api.md#what-needs-you): open asks, stuck lanes, failing mirrors and a failing backup |
| `drover_asks_list` | yes | `repo`, `open` | Owner asks, issue-level and fleet-wide; `open` defaults to `true` |
| `drover_ask_create` | no | **`repo`**, **`question`**, `issue`, `kind`, `options` | Open an ask on an issue, or repo-wide without `issue`; `kind` defaults to `owner` |
| `drover_ask_answer` | no | **`id`**, **`choice`** | Answer an open ask; `mirror-intake` asks are refused, only the owner answers those |
| `drover_events` | yes | `repo`, `limit` | Recent workflow events; `limit` defaults to 40, at most 500 |
| `drover_issues_list` | yes | **`repo`**, `open` | Issues on the repo's host; `open` defaults to `true` |
| `drover_issue_create` | no | **`repo`**, **`title`**, `body`, `labels`, `enqueue` | File an issue on the host, and queue it with `enqueue` |
| `drover_prs_list` | yes | **`repo`**, `open` | Pull requests on the host; `open` defaults to `true` |
| `drover_pr_diff` | yes | **`repo`**, **`pr`** | A pull request's unified diff |
| `drover_repo_pause` | no | **`repo`**, **`paused`** | Pause or resume scheduling for a repo. Over stdio, [the running server](#stdio-and-a-running-server) makes the change |
| `drover_mirror_sync` | no | `repo` | Push the configured external mirrors after a leak check |
| `drover_mirror_watch` | no | `repo` | Read GitHub Actions runs on mirrors, file a `nightly` bug for a red run, publish releases, raise [intake asks](configuration.md#issues-from-a-github-mirror) |
| `drover_housekeep` | no | | Prune finished or idle issue worktrees and keep them under `worktree_budget_gb` |
| `drover_jobs_run` | no | `repo`, `force` | Run the due jobs now; `force` runs them all, even in paused repos |
| `drover_drive` | no | `repo` | Run one drive tick now: sync checks, harvest reviews, spawn lanes, merge verified PRs |

Every tool's input schema is in its `tools/list` entry.

`drover_lane_read` reads any lane that Drover started, for every key and over stdio. It refuses other Shed sessions, and it
replaces the `private_names` of every repo by `***`.
