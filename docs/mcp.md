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

**Streamable HTTP**, for an agent anywhere `drover serve` is reachable. Every request needs a Bearer agent key;
the actor is `mcp:<key name>`.

```sh
drover key create my-agent        # prints the key once; only its sha256 is stored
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

A missing, unknown or revoked key gets `401`. Each `tools/call` over HTTP also ticks the event stream
(`/api/v1/stream`).

## Methods

`initialize`, `ping`, `tools/list` and `tools/call`. Notifications get no reply (`202` over HTTP). A tool that
fails returns its error as text with `isError: true`.

## The 25 tools

| Tool | Arguments (required in **bold**) | Does |
| --- | --- | --- |
| `drover_status` | | Fleet status: in-flight counts, effective caps, live lanes, open asks (fleet-wide ones too) and recent events |
| `drover_queue_list` | `repo`, `all` | Queued and in-flight issues; `all` adds merged and failed ones |
| `drover_queue_add` | **`repo`**, **`issue`** | Queue an issue from the repo's host |
| `drover_queue_remove` | **`repo`**, **`issue`** | Take an issue off the queue |
| `drover_queue_reorder` | **`repo`**, **`order`** | Set the repo's queue order (an array of issue numbers, first first) |
| `drover_queue_set_blockers` | **`repo`**, **`issue`**, **`blockers`** | Set the issues that must merge before this one starts |
| `drover_queue_claim` | **`repo`**, **`issue`**, **`by`**, `ttl_secs`, `force` | Claim an issue with a lease TTL (default 4h) so Drover does not spawn an impl lane while an outside agent works on it |
| `drover_queue_unclaim` | **`repo`**, **`issue`**, `by`, `force` | Release a claimed issue back to `queued` so Drover can schedule it, or settle it as `closed` if the host issue is closed. Without `force` it refuses while a merged PR, or an open one Drover won't adopt by itself, exists for the open issue |
| `drover_lanes_list` | `repo` | Live shed agent lanes |
| `drover_lane_read` | **`name`**, `lines` | The last `lines` (default 120) of a live or exited lane's output |
| `drover_needs_you` | | [Everything that needs the owner](api.md#what-needs-you): open asks, stuck lanes and failing mirrors |
| `drover_asks_list` | `repo`, `open` | Owner asks, issue-level and fleet-wide; `open` defaults to `true` |
| `drover_ask_create` | **`repo`**, **`question`**, `issue`, `kind`, `options` | Open an ask on an issue, or repo-wide without `issue`; `kind` defaults to `owner` |
| `drover_ask_answer` | **`id`**, **`choice`** | Answer an open ask; `mirror-intake` asks are refused, only the owner answers those |
| `drover_events` | `repo`, `limit` | Recent workflow events; `limit` defaults to 40, at most 500 |
| `drover_issues_list` | **`repo`**, `open` | Issues on the repo's host; `open` defaults to `true` |
| `drover_issue_create` | **`repo`**, **`title`**, `body`, `labels`, `enqueue` | File an issue on the host, and queue it with `enqueue` |
| `drover_prs_list` | **`repo`**, `open` | Pull requests on the host; `open` defaults to `true` |
| `drover_pr_diff` | **`repo`**, **`pr`** | A pull request's unified diff |
| `drover_repo_pause` | **`repo`**, **`paused`** | Pause or resume scheduling for a repo |
| `drover_mirror_sync` | `repo` | Push the configured external mirrors after a leak check |
| `drover_mirror_watch` | `repo` | Read GitHub Actions runs on mirrors, file a `nightly` bug for a red run, publish releases, raise [intake asks](configuration.md#issues-from-a-github-mirror) |
| `drover_housekeep` | | Prune finished or idle issue worktrees and keep them under `worktree_budget_gb` |
| `drover_jobs_run` | `repo`, `force` | Run the due jobs now; `force` runs them all, even in paused repos |
| `drover_drive` | `repo` | Run one drive tick now: sync checks, harvest reviews, spawn lanes, merge verified PRs |

Every tool's input schema is in its `tools/list` entry.
