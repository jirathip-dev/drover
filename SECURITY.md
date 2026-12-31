# Security

Please report a vulnerability privately through
[GitHub's private vulnerability reporting](https://github.com/jirathip-dev/drover/security/advisories/new), not in
a public issue. Include what you found, how to reproduce it and the version (`drover --version`).

You get an answer within a week. Only the latest release gets fixes.

## The security model

drover is an orchestrator for one owner and their agents on machines they control. It starts agent lanes that
run with the owner's shell, credentials and git identity. Know what it does and does not guard.

### Network: localhost or a private network only

- `drover serve` binds `127.0.0.1:7780` by default. The REST API (`/api/v1`) and its event stream have **no
  authentication**: anyone who can reach the port can read the queue, lanes and events, queue issues, answer
  owner asks and run drive ticks.
- Expose it only on loopback or on a private network you trust, such as a tailnet or a VPN, restricted to your own
  devices. Never bind it to a public interface or put it behind a public reverse proxy.
- The server answers only to `localhost`, IP addresses and the names in
  [`allowed_hosts`](docs/configuration.md#host-names-of-the-server), and refuses changes from a page of another site. This
  protects against web pages in your browser. It does not stop a program that can reach the port.
- MCP over HTTP (`/mcp`) needs a Bearer agent key (`drover key create`). Only the key's sha256 is stored, a key is
  shown once, and `drover key revoke` ends it at once. Every change made over MCP is logged under the key's name. Give an
  agent that only watches a `--read-only` key, and one that may answer routine asks an `--answers` key.
- Inbound webhooks (`/api/v1/hooks/{repo}`) are checked against `X-Anvil-Signature-256` (HMAC-SHA256 over the
  raw body) when the repo sets `hook_secret`; set one whenever the port is reachable by anything but the forge.

### Merges and branch protection

- drover only merges into a repo's integration branch (`staging` by default). The `drover-laws` crate refuses a
  `main` or `master` target and demands a passing check run and review at the exact head sha being merged; its
  invariants are proved with Kani. Promotion to `main` is the owner's job.
- The separate [owner CLI](docs/operations.md#one-time-owner-review-waiver) can explicitly waive a missing
  review for one fully checked Anvil staging head. No scheduler, HTTP or MCP operation invokes it. Lane
  markers guard against accidental use. Owners and delegates share a shell identity, so the logged actor
  describes who requested the action and cannot authenticate a human.
- drover's rules are a second line. Protect the branches on the forge too: on
  [anvil](https://github.com/jirathip-dev/anvil), a `pre-receive` hook refuses force-pushes, deletions and direct
  pushes to `main`, `master` and `staging`, and a merge needs every required check to pass on the PR's live head.
  On GitHub or Forgejo, use their branch protection and required checks.
- Neither guards against someone with a shell as the owner's user: they can edit the config, the database or the
  repos directly.

### Agent lanes and secrets

- Lanes are agents with a shell in a per-issue worktree. Treat an issue body, a PR comment and a repo's
  `.drover/` files as instructions to an agent, and attach only repos you trust.
- With `issue_intake`, text from public GitHub issues reaches a lane only after the owner approved a copy, and the
  copy marks it as quoted from outside. Until then agents see the ask without its text over MCP and in a lane's
  CLI. The local HTTP API has no caller identity, so a lane that calls it directly is not stopped.
- Lane output read through the API, MCP or the CLI comes from Drover's own lanes only, with the `private_names` of every
  repo masked. Other Shed sessions are refused.
- Claude lanes get only the MCP servers listed in the repo's `mcp`, never the owner's global ones.
- Host tokens are read from `token_file` paths, not stored in `drover.toml`. A token file that other users of the
  machine can read or change is refused. Git gets a Forgejo token through its environment and only for the server of
  that repo, never on its command line. Without a token file, a GitHub or Azure repo uses only a login that belongs to
  its server ([host logins](docs/configuration.md#host-logins)). A webhook's address and secret can be read from files
  too, with `url_file` and `secret_file`. Words in a repo's `private_names` and in the files of its
  `private_names_files` are passed to its checks as `$DROVER_PRIVATE_NAMES` and scrubbed from stored lane logs.
- `drover mirror-sync` runs a leak check before pushing a branch to a public remote. It is a safety net, not a
  secret scanner: keep secrets out of the repo.
- Backups (`drover backup stream`) are encrypted with SSE-C; keep the key outside the backed-up files.
