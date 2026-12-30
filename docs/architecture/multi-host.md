# ADR: Host-agnostic repos (`anvil`, `github`, `azure`, `forgejo`)

Status: **implemented** (pre-merge).

## In short

Every repo chooses its primary forge in `drover.toml` (`provider = "anvil" | "github" | "azure" | "forgejo"`).
Issues, PRs, and code live in one home with no ongoing two-way sync. Anvil becomes optional; `drover move` performs
one-time scanned migrations in either direction.

## Crate boundaries

- `crates/hosts` (`drover-hosts`): forge clients (`AnvilHost`, `GithubHost`, `AzureHost`, `ForgejoHost`, `FakeHost`),
  pooled HTTP/2 transport (`HttpPool`), shared per-repo `HostCache` (ETag/304, adaptive TTL, rate-limit backoff,
  circuit breaker), and `RepoHost` trait.
- `crates/leakscan` (`drover-leakscan`): pre-push and pre-migration scanner for secret tokens, private keys, URL
  credentials, configured `private_names`, and sensitive filenames. File names are scanned like text, also those of
  empty files, and a NUL byte does not end the scan of a file. Findings never include raw secret values: the leaked
  part of a file name is shown as `[hidden]`. Authors are checked for `private_names` only, see
  [private names in authors](#private-names-in-authors).
- `crates/core`: orchestration, host-CI/law/CI-edit guards (`ci_guard`), stranger quarantine (`trust`), Drover-owned
  git push (`git_push`), and one-time migration (`migrate`).

## Private names in authors

The scan reads the name and email of the author and the committer of every commit it covers (#357). `drover move` also
reads who made each annotated tag, issue, pull request and comment. Only `private_names` decide: any other author is
meant to be public. A hit is one `private-identity` finding for each place, such as
`commit-author (3 found, 1 different)`, and never shows the identity.

- **A push by Drover** scans only commits that are not on `origin/<integration>`. Old commits with such an author stop no
  push. A new one does: the owner gets the usual ask, sets another `user.name` and `user.email` in Git, and the commit is
  made again. An open branch that already has such a commit is stopped at its next push.
- **`drover move`** reads the whole history, so it refuses while one such author is left. Rewrite the history first, or
  take the name off `private_names` if it may be public. Nobody can change who wrote an issue or a comment. A move to
  GitHub also stops when the old slug holds a private name, because each moved issue names it (#555).

## Latency and rate-limit architecture

1. **Direct pooled HTTP/2.** Remote hosts talk over a shared `reqwest` HTTP/2 pool on a dedicated background Tokio IO
   thread instead of spawning `gh`/`az` subprocesses per call.
2. **Batched reads.**
   - GitHub `list_open_prs` uses a single GraphQL query that fetches open PRs and `statusCheckRollup` together,
     attaching `checks` directly to `HostPr` so check inspection needs zero extra round trips. A PR with more than 100
     checks is read again page by page, and a list shorter than its reported total is an error, never a pass.
   - Azure DevOps batches work items via WIQL + `workitemsbatch` (up to 200 per request) and prefetches PR iterations,
     statuses and descriptions in parallel over the pool. The PR list cuts a description at 400 characters, so each open
     PR and each PR `drover move` exports is also read on its own. Only a status posted for the iteration at the PR's head commit counts, so
     a status service must send `iterationId`. Results of an Azure Pipelines build validation policy count only if they
     appear as such statuses. Microsoft's docs do not say whether they do, and it is not checked on a live project yet;
     without them the PR waits as pending and is never merged unchecked.
3. **Conditional caching & circuit breaking.** `HostCache` stores ETags (`If-None-Match` -> `304 Not Modified` costs
   zero GitHub quota), enforces per-repo TTLs (`poll_ttl_secs`, default 15s, the same with or without webhooks),
   keeps entries across reads sent as `POST` (GraphQL, WIQL, `workitemsbatch`), honors `Retry-After` and
   `X-RateLimit-*` headers, opens a circuit breaker after 3 consecutive failures (30s–120s backoff), and serves cached
   snapshots up to 120s old during transient outages. This covers the `POST` reads and the batched status reads too:
   while a host is backed off, no read is sent. Writes such as a merge are still tried.
4. **Parallel prefetch.** `drive_selected` prefetches all non-paused remote repos concurrently before entering the
   serial drive loop so slow remote networks never stall local Anvil repos.
5. **Azure CLI login.** Without a token, requests to `dev.azure.com` use `az account get-access-token`. The token is kept until
   shortly before it expires and replaced early if Azure answers 401 or 203. A failed lookup is tried again after a
   minute, so a later `az login` needs no restart.
6. **Optional webhooks.** `POST /api/v1/hooks/{repo}` verifies GitHub HMAC (`X-Hub-Signature-256`) or Azure shared
   secrets (`X-Drover-Webhook-Secret`), invalidates that repo's `HostCache`, and queues a wakeup. Remote providers
   refuse unauthenticated hooks (missing `hook_secret` fails closed). `--hooks-bind <addr>` exposes a dedicated
   hooks-only listener (`POST /api/v1/hooks/{repo}` and `GET /api/v1/health`) without exposing `/api/v1/*`.

## Safety controls on remote hosts

- **Logins stay with their server.** `crates/hosts/src/login.rs` compares the parsed host of `api_url`, never a string
  prefix. Logins from the environment, `gh`'s github.com account and `az` go only to `api.github.com` and
  `dev.azure.com`. See [host logins](../configuration.md#host-logins).
- **Host CI & `[law]`.** On `github` and `azure`, host CI is authoritative by default (`check_cmd` is skipped). Every
  check in `required_checks` must pass, and without that setting no PR merges, because the checks reported so far do not
  prove that the real CI ran (see [required checks](../configuration.md#required-checks-on-github-and-azure)). Local
  `.gatekeeper` `[law]` invariants are still evaluated before merge; and any PR modifying CI/policy files
  (`.github/workflows/**`, `azure-pipelines*.yml` and `.yaml` in any directory, `.gatekeeper/**`, `.drover/**`, plus
  `protected_ci_paths`) requires owner approval at that exact head SHA (`ci-edit` ask). Both names of a renamed file
  count, a failed file lookup holds the merge, and a batch never lands such a PR.
- **Drover push.** `drover_push` defaults to `true` on `github` and `azure`. Impl, fix and spike agents commit locally
  without pushing. When a lane ends, Drover scans every commit that is not on the integration branch, plus the title and
  body of a new PR, with `drover-leakscan`, pushes only if clean, and opens the PR. Commits a lane pushed itself are
  scanned too: a leak there asks the owner and holds checks, review and merge until a lane has rewritten the branch. If
  the host fails to create the PR, a later pass opens it. Every later PR title or body edit is scanned too. After a leak
  block, the next lane is told what leaked and that it must rewrite the commits. Drover pushes a rebased or rewritten
  branch with `--force-with-lease` pinned to the head on the host, and only if the lane's checkout once had that head,
  so commits someone else pushed are never replaced. After a push to an existing PR, Drover reads that PR again before
  it decides anything; if the host still shows the old head, the PR waits for the next tick. The PR body a lane wrote is
  scanned and published when the lane ends, just before the push, so host CI for the new head sees it.
- **Azure issue types.** A new work item is an `Issue`. A project without that type (Scrum) gets the default type of its
  requirement backlog, such as `Product Backlog Item`.
- **Closing Azure issues.** A work item gets the `Completed` state of its own type (`Done` on Basic and Scrum, `Closed`
  on Agile and CMMI), read from Azure.
- **Confirmed merges.** A merge counts only when the host says it landed: Azure must report the PR `completed` at the
  granted head, because it completes PRs in the background. A timeout, rate limit, server error or unfinished merge is
  unconfirmed: Drover keeps the merge intent, reads the PR again later and starts no fix lane.
- **Move.** `drover move` scans all history of every branch and tag, plus issues, PRs and comments, and stops on a leak
  or a scan error. It pushes exactly the scanned commits, never deletes or overwrites a target branch, and a rerun
  continues where a failed run stopped. Only Anvil can import PRs, numbers, dates and authors. GitHub review summaries
  and inline comments are exported as PR comments. The report lists what was not moved, including dates the source does
  not give and reviews Drover cannot read from Forgejo or Azure.
- **Stranger quarantine.** Untrusted PRs on remote hosts are quarantined by default until
  explicitly adopted or the author is added via `trusted_authors` / `drover trust add <repo> <author>`. The names
  `drover` and `owner` are trusted on Anvil only, because anyone could register them elsewhere. Beside trusted authors,
  only these PRs pass (#359). That holds for Forgejo too: without any `trusted_authors`, only the repo owner and the
  configured `agent` are trusted there. Only Anvil trusts every author when no list is set, and a PR without an author:
  - A PR the queue entry already tracks, because Drover opened it or the owner adopted it.
  - A PR on the issue's own branch (`drover/issue-<N>`) whose author is the login Drover's own token belongs to. Drover
    asks the host for that login: `GET /user` on GitHub and Forgejo, `connectionData` on Azure DevOps. The branch name
    alone proves nothing, since anyone who may push can choose it. The answer, like every cached answer from GitHub and
    Forgejo, is kept per token, so another token never gets the login of the one before it.
  - On Anvil, any PR on the issue's own branch, because an author name there is not checked by a login.

  An untrusted PR on the issue's own branch holds the issue: no lane starts, a finished lane pushes nothing to it, and
  the waiting reason names the PR, its author and the ways out. What counts for a push is the branch it goes to: a
  stranger's PR on `drover/issue-<N>` does not stop a push to the branch of an adopted PR. If Drover cannot read its own
  login, for example with a GitHub App token, a PR that a lane opened by itself waits the same way until its author is
  trusted.

  Only the author of a PR is checked, not who pushed to it. Someone with push rights can still add commits to a PR that
  Drover opened, and later lanes work on them. Give push rights only to people you trust with that, or protect
  `drover/*` on the host.
- **Protected branches.** `main`, `master`, `cfg.integration`, and `promote/*` are rejected as PR head branches. Drover never
  adopts such a PR, drops one it already tracks, and never pushes to or deletes these branches (#203).
