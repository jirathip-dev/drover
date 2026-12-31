# HTTP API

`drover serve` answers `/api/v1`. This page covers what needs the owner, the batch and bundle fields, the pets, the iOS push
endpoints and the relay they feed. Other endpoints are described with their feature: [configuration](configuration.md),
[jobs](jobs.md) and [operations](operations.md).

A request under a host name that is not in [`allowed_hosts`](configuration.md#host-names-of-the-server), or a change sent by
a page of another site, gets `403`. This holds for the `--hooks-bind` listener too.

`GET /api/v1/lanes/{name}/tail` answers `400` when `name` is not a lane of Drover, and `500` when Shed cannot be asked.

## What needs you

`GET /api/v1/needs-you` says whether anything waits for the owner. `drover needs-you --json` and the MCP tool
`drover_needs_you` give the same answer. Reading it changes nothing.

```json
{
  "ok": false,
  "items": [
    { "id": "ask:q123", "kind": "ask", "repo": "atlas", "issue": 12, "pr": null, "title": "Which color?", "since": 1766600000, "agent": "claude" }
  ],
  "unreadable": []
}
```

- `ok`: `true` only when `items` and `unreadable` are both empty.
- `id`: stays the same while the problem lasts. `since` is when it began, in Unix seconds.
- `issue`, `pr` and `agent` are `null` when they do not apply. `agent` is the agent that works on the issue or lane.
- `unreadable`: what could not be read, as `source` (`asks`, `queue`, `lanes`, `mirrors` or `backup`), `repo` (or `null`) and
  `detail`. A problem there may be missing from `items`.

| `kind` | Listed | Cleared |
| --- | --- | --- |
| `ask` | An open owner ask, except in a paused repo. `title` is the first line of the question. For an ask about issues from a GitHub mirror it is a fixed text, because that question quotes people from outside | The ask is answered |
| `stuck-lane` | A live lane without progress for [`stuck_lane_secs`](configuration.md#stuck-lanes), 8 hours by default. This includes job lanes and lanes of a paused repo | The lane shows new output or ends |
| `stuck-lane`, id `stuck-lane:disk` | A full disk keeps Drover from starting a lane. One item for the whole fleet, with `repo` set to `*` | There is room again, or no lane waits for it |
| `mirror` | Three failed pushes in a row for one repo, remote and branch, or one push refused by the leak scan. A paused repo counts too. Entries that push the same branch to the same place, such as `*` and `main` or an SSH and an HTTPS address, are one item | A push of that branch to that remote succeeds, for every address that failed |
| `backup` | Litestream could not sync a database at least three times, for `max_lag_secs` without a success ([the backup stream](configuration.md#the-backup-stream)). One item for each database, with `repo` set to `*` | The database syncs again |

Only pushes of the mirror pass count, not those right after a merge (#524). After a push without an answer Drover reads
the branch on the mirror. If the commit is there, the push is done, and if it
is not, the push failed. If the mirror cannot be read, the push may have landed, so it does not count as a failure. When
that leaves three or more pushes in a row without a success, and fewer than three of them are real failures, the mirror
is listed under `unreadable`.

To follow changes, read the event stream `GET /api/v1/stream` and ask again after each `update` event. The stream ends when
the server shuts down: connect again until the next server answers. Asks answered
over HTTP send one at once. Lanes, mirrors and changes made with the CLI show up with the next drive or mirror pass.
To be called instead, add a [webhook](configuration.md#watch-what-needs-you) for `needs_you.opened` and `needs_you.cleared`.

## The in-flight limit in the status

Each entry of `repos` in `GET /api/v1/status` says how full its repo is:

- `in_flight` counts the issues that take a place under `max_in_flight` (`configured_cap`). A claimed issue takes one only
  while a lane or a check of it runs. `effective_cap` is the limit in effect.
- `recovery_active` is true while `auto_recovery` holds new starts because two or more issues failed again and again.
  `recovery_issues` lists their numbers, and is left out while it is off.
- An issue that waits for this has the reason in `waiting`: `in-flight cap reached`, `auto_recovery holds new starts …`
  with the issues, or both. It is text for people and can change.

## Batches in the status

`GET /api/v1/status` adds two optional fields to an entry of `queue_items` in a repo that
[batches reviewed PRs](configuration.md#batches-of-reviewed-pull-requests). A field that does not apply is left out.

```json
{
  "batch": {
    "id": "0123456789ab",
    "state": "checking",
    "since": 1798000000,
    "members": [{ "issue": 7, "pr": 70 }, { "issue": 9, "pr": 90 }]
  }
}
```

- `batch`: the batch this PR is in. `members` lists every PR in it, this one included, in landing order.
- `batch.state`: `waiting` (for the check worker, the next step of a split or a pause after an error), `checking` or
  `landing`. `since` is when that state began, in Unix seconds.

```json
{ "checks_alone": { "code": "conflict", "reason": "it does not merge into the integration branch" } }
```

- `checks_alone`: why a reviewed PR is checked outside a batch at its current head. It is only set while batching is in
  effect. `code` is `conflict`, `law`, `ci_edit`, `ratchet`, `failed_check` or `error`
  ([what each means](configuration.md#batches-of-reviewed-pull-requests)). `reason` is text for people and can change.

## The server's own update

With [`[self_update] auto`](configuration.md#automatic-updates), `GET /api/v1/status` has `self_update` while there is
something to say about an update. Otherwise the field is left out.

```json
{
  "self_update": {
    "state": "waiting",
    "build": "build-0123456",
    "sha": "0123456789abcdef0123456789abcdef01234567",
    "since": 1798000000,
    "until": 1798007200,
    "checks": [{ "repo": "atlas", "issue": 12, "pr": 34, "head_sha": "89abcdef0123456789abcdef0123456789abcdef", "runner": "local" }],
    "detail": null
  }
}
```

| `state` | Meaning |
| --- | --- |
| `waiting` | No new check starts. The update goes in when `checks` is empty. `until` is when the wait ends |
| `installing` | The build is being swapped in, and the server restarts |
| `deferred` | Checks took too long and may start again. `until` is when the next wait begins |
| `failed` | The build was tried and is not running, `detail` says why. Drover waits for a newer one |
| `blocked` | Drover cannot look for or install an update, `detail` says why. It keeps looking. `build` and `sha` are `null` |

- `checks`: the checks that still run in the server. A batch gives its first issue and `null` as `pr`.
- `since` is when the state began. `since` and `until` are Unix seconds. `until` is `null` in the other states.
- `detail` is text for people and can change.

`drover status` reads the database and not the server, so it does not show this field.

## Where lanes and checks run

`GET /api/v1/status` and the MCP tool `drover_status` name the machine of each running lane and check, and count the
check slots of each machine:

```json
{
  "active_lanes": [{ "runs_on": { "place": "host", "name": "Host" } }],
  "queue_items": [{ "check": { "runs_on": { "place": "cloud", "name": "Nimbus" }, "since": 1798074063 } }],
  "check_slots": [
    { "runs_on": { "place": "host", "name": "Host" }, "active": 2, "max": 3, "waiting": 4 },
    { "runs_on": { "place": "cloud", "name": "Nimbus" }, "active": 1, "max": 3, "waiting": 0 }
  ]
}
```

- `place` is `host` (the machine Drover runs on) or `cloud` (any other). `name` is text to show, from `label` in the
  [check runner](configuration.md#check-runners) or [cloud lane](configuration.md#cloud-lanes) settings. Do not branch on it.
- `runs_on` of a lane is there only while the lane is live.
- `check` is there only while a check of this pull request at this commit runs. Each pull request of a batch has the
  check of its batch, until it gets a new commit or another pull request takes its place. A new commit that the host
  reports counts at once, before the next drive, while the old check keeps its slot until it ends. `since` is when it
  started, and is left out for a check that an older Drover started.
- `check_slots` has this host first, then each check runner that is on. `max` is `0` for a runner that was turned off
  while its last check still runs. `active` includes the checks of a manual drive. A pull request counts as `waiting`
  only while all slots it may use are full, also while it shows the error of its last check. It counts once, at the first
  runner it may use: one that could not finish this commit, or cannot run the repo's check command, is left out. A batch
  counts once. A draft, or a pull request that only lets a batch go first, does not count.

## Where a lane runs

A lane on a throwaway cloud VM has `"cloud": true` in `GET /api/v1/lanes`, `active_lanes` in the status and the MCP tool
`drover_lanes_list`. The field is left out for a lane on this host. The `spawn-impl` event of a cloud lane has it too, and
`cloud-fallback` (`lane`, `reason`) says why a lane that could have gone to a VM runs here. It has `waiting` too if the
lane first waits for a heavy build slot of this host. An issue that waits because all VMs are in use has the `waiting`
text `cloud VMs and heavy build slots busy`. If it waits with a fix, a `cloud-full` event (`pr`, `waiting`) says so
once. `cloud-unclosed` (`lane`,
`note`) says that a cloud lane's commits are not confirmed to be back yet. For a lane that no
queue entry has, in a paused repo, `note` holds none of Shed's words. `left_behind` in a `lane-ended` or `lane-killed`
event is Shed's note on what a closed cloud lane left behind. `cloud-late-closed` (`lane`, `note`) says that a VM came up
after Drover stopped waiting for it, and that its unused lane was closed. See
[cloud lanes](configuration.md#cloud-lanes).

A fix on a cloud VM has events of its own, and no `spawn-fix` or `lane-ended`:

| Event | Fields | Meaning |
|---|---|---|
| `cloud-fix-started` | `pr`, `head_sha`, `round`, `reason`, `lane`, `branch` | The lane is about to get its prompt. |
| `cloud-fix-ended` | `lane`, `pr`, `round`, `branch`, `head_sha`, `published`, `result`, `kept`, and also `reason`, `text`, `unsaved_lost` | The issue is free again. `published` says whether the result is on the PR, and `reason` why not. `result` is the VM's last commit, `kept` lists the refs of all commits, `text` is the ref of a text that was not published, and `unsaved_lost` says that changes the agent had not committed are gone. |
| `cloud-fix-kept` | `lane`, `folder`, `branch`, `reason` | The lane's folder and branch stay for good. |
| `cloud-machine-up` | `lane`, `machine`, `vm_ttl_mins`, `told` | The VM may still be up after its lane ended. |
| `cloud-fallback` | `pr`, `head_sha`, `reason`, and `lane` and `machine` if they are known | The fix runs on this host instead. There is one event for each failed start. `machine` is a VM that Shed could not delete. |

While a cloud fix is out, removing its issue from the queue fails with that reason.

`lane-closed` (`lane`, `temp_folder_until`, `still_running`) says what a lane left on this host when Drover closed it,
also when a new lane of the same name took its place or its first prompt failed.
`temp_folder_until` is the Unix time until which its temporary directory stays, unless disk space runs short.
`still_running` has the name and number of each process below the lane that still runs, such as `sh (4711)`, never its
arguments. A field with nothing to say is left out, and so is the event if both are. `lane-stopped` and `lane-killed`
have the same two fields. See [temporary directories](configuration.md#temporary-directories-of-agent-lanes).

`cloud-lane-seen` (`lane`, `stage`, `why`, `seen`) keeps what Drover saw of a cloud lane right before its first try to close
it, if the lane's last turn had not ended by itself or the agent was at its usage limit. It does not say how the lane ended:

- Drover looks once, before the first try, and writes the event right after that try, whatever came of it. Later tries
  write nothing.
- This also holds in a paused repo for a lane that no queue entry has any more, for example one that somebody stopped.
  `stage` is then the stage of its issue, or `null` if the issue left the queue.
- The look takes at most 10 seconds. If Drover could not see enough in that time, the event says so, and `seen` is `null`.
  Then the lane can also have ended normally.
- A lane that finishes between the look and the closing has an event too, though nothing was wrong. One that finished
  before the look and then begins a new turn has none.
- If the event cannot be saved, only the drive's report has the reason, and a paused repo shows no report. It is not
  tried again.
- If Drover stops while it closes the lane, or cannot save the queue entry, the event can be missing or be there twice.
  It can also be there twice if the issue left the queue and came back between two tries.

`why` is the reason in words. `seen` has:

- `exit`: the exit code of the lane's process on this host, or `null` if it still ran or Shed lost it. The agent on
  the VM can have ended another way.
- `state` and `reported`: the states in Shed. `note`: known phrases in the note of an error, such as `timed out`.
- `no_response`: whether Shed ended the turn because it heard nothing from the agent for too long.
- `transcript_grew`: when Shed's transcript file last changed, in unix seconds, or `null` if Drover could not see it. The
  agent can have been heard later, as its thoughts and its error output are not in the transcript. A message to the lane
  changes the file too. Shed does not pass on when it last heard the agent, so `last_heard` is `not told by Shed`.
- `open_calls`: the kinds of up to 12 tool calls of the last turn that never ended, the latest first. This is what the
  transcript shows; Shed itself can see such a call as ended.
- `commands`: always `not told by Shed`, as it does not see which commands still run on the VM.
- `last`: the last 12 steps, each with the state its call ended in, for example `execute in_progress`, `said` or `turn ended cancelled`.

The event holds no text of the agent, no command and no note of Shed, as those can hold a secret or a private name. A
value that Drover does not know is `unknown`. A lane that was gone from Shed at the look has no such event, nor one that
Drover could not look at and then found gone. So far neither has a lane that somebody kills by hand or removes with
`drover clean`, or one that Drover throws away itself because its issue changed while the lane was starting, or because
the lane started too late. If the first try to remove such a lane fails, a later one can still write the event. A lane
whose turn ends in the moment before the next lane of its issue starts under the same name is removed without one too.

## A turn that did not finish

A lane whose last turn did not finish has the reason in `turn_error`, in `GET /api/v1/lanes`, `active_lanes` in the status
and the MCP tool `drover_lanes_list`. Examples are a provider error, a refusal and a lane that ended in the middle of its
turn or while it waited for an approval. The field is left out otherwise, and also for a hibernated lane, because Shed no
longer reports the reason then. Reviews read it from the transcript instead. The text is for people and can change.

## The model of a lane

`GET /api/v1/lanes`, `active_lanes` in the status and the MCP tool `drover_lanes_list` give each lane's model twice:

```json
{ "model": "opus", "model_name": "Opus 5.6" }
```

- `model` is the id Shed reports. Use it to filter and compare.
- `model_name` is the name of that id on the agent's own model menu, exactly as Shed gives it. It is left out when the
  menu has no entry for the id, or an entry without a name.

A name is not always more exact than the id, so show whichever says more. It is not proof of which model answered.

## Bundles

`bundle` links a [bundle](operations.md#bundles) and its issues. It is left out when an issue has no link. It is on the
entries of `queue_items` in the status, `GET /api/v1/queue`, `GET /api/v1/issues` and the rows of `drover waiting --json`.

```json
{ "bundle": { "is": "of", "issues": [{ "issue": 7, "title": "Align the icons", "open": true }] } }
```

- `is: "of"`: this issue is a bundle. `issues[].open` is `true` while that issue waits for the bundle to merge.

```json
{ "bundle": { "is": "in", "bundle": 12, "open": true } }
```

- `is: "in"`: this issue is built by bundle `bundle`. It has no queue entry of its own, so this form appears only in
  `GET /api/v1/issues`.

## Pets

One pet for each agent, the same on every device. Drover keeps the files in `pets/` next to its `state_db`, and the
choices in the database.

| Call | Does |
| --- | --- |
| `GET /api/v1/pets` | Lists the pets, the pet each agent uses and the default for any other agent. |
| `GET /api/v1/pets/{id}/sheet` | The picture, PNG or WebP. |
| `PUT /api/v1/pets/agents/{agent}` | Body `{ "pet": "horse" }`. Answers with the new list. |
| `POST /api/v1/pets` | Adds a pet and answers with its entry. |
| `DELETE /api/v1/pets/{id}` | Removes an added pet and answers with the new list. Its agents go back to their default. |

```json
{
  "pets": [{ "id": "horse", "name": "Horse", "rows": 9, "sheet": "/api/v1/pets/horse/sheet?v=0123456789abcdef" }],
  "agents": { "antigravity": "drop", "claude": "horse", "codex": "horse" },
  "default": "horse"
}
```

- `sheet`: use it as it is. It changes when the picture changes, and can be cached for good.
- `agents`: the installed pet to show, with defaults filled in. For an agent that is not listed, show `default`. Drop
  `-acp` from a lane's `acp` value to get the agent name; `PUT` accepts both forms.
- Defaults: `claude` uses `clawd`, `codex` uses `codex`, `antigravity` uses `drop`, and any other agent uses `horse`. A
  default that is not installed becomes `horse`.
- Built in: `horse`, `sheepdog`, `drop` and `bunny`. They cannot be removed or replaced.

### Adding a pet

Send `{ "url": "..." }` as `application/json`, or the zip itself as `application/zip` (not a multipart form). The link is
a direct link to a zip, or a pet page on codex-pets.net. Drover downloads it once.

The zip holds exactly two files at its top level: `pet.json` and one still `.png` or `.webp` picture.

- `pet.json` needs `id`: 1 to 64 of `a-z`, `0-9`, `-` and `_`, but not `agents`, which is part of an API path.
  `displayName` and `spritesheetPath` are optional.
- The picture is 8 columns of 192 x 208 cells: 1536 x 1872 (9 rows) or 1536 x 2288 (11 rows).
- The zip and the picture may each be 16 MiB, and a download may take 30 seconds and 5 redirects.
- A link, and every redirect, must lead to a public address. Private, loopback and tailnet addresses are refused.

| Status | Why |
| --- | --- |
| 400 | The file or link was refused. `error` says why, and nothing is kept. |
| 404 | There is no such pet. |
| 409 | A pet with this id exists, or the pet is built in. |
| 413 | The upload is too large. |
| 415 | The body is neither JSON nor a zip. |
| 502 | The link did not answer with a file. |

### Placing a pet by hand

Make a folder in `pets/` named after the id (for example `pets/clawd/`) with `pet.json` and the picture in it. The same
size and type rules apply. It shows at the next `GET /api/v1/pets`, without a restart. `drover doctor` names each pet that
cannot be shown and says why.

## iOS pushes (APNs)

Turn sending on in [`[push.apns]`](configuration.md#ios-pushes-apns). Every endpoint takes a JSON body and an optional
`actor` for the event log.

| Endpoint | Body |
| --- | --- |
| `POST /api/v1/push/apns` | `token`, `env`, `device_id` |
| `DELETE /api/v1/push/apns` | `token` or `device_id`, optional `env` |
| `POST /api/v1/push/apns/activity` | `token`, `env`, `kind`; `activity_id` for `update`; optional `device_id`, `pinned` |
| `DELETE /api/v1/push/apns/activity` | `token`, `activity_id` or `device_id`; optional `env`, `kind` |

- `token`: the APNs token in hex, 32 to 512 digits.
- `env`: `production` (TestFlight, App Store) or `sandbox` (Xcode debug builds). A device can hold one token in each.
- `device_id`: the app's own stable id for the device, 1 to 128 printable ASCII characters without spaces. Send it with
  activity tokens too: it is how drover replaces an old start token and knows a device already shows an activity.
  Without it, a device can get a second activity.
- `kind`: `start` (the push-to-start token) or `update` (one running activity's token).
- `activity_id`: the activity an `update` token belongs to.
- `pinned`: `true` for an activity the owner started by hand. It is updated but never ended. Post the token again with
  `false` to hand it back.

`POST` answers `{"registered": true, "enabled": <bool>}`. `enabled` is `false` when `[push.apns]` is off or its key
does not load: the token is kept, but do not tell the owner that alerts are on. A new token replaces the device's
earlier one of that kind and environment (for `update`, the activity's earlier one). A malformed value answers 400, a
missing field or an unknown `env` or `kind` 422.

`DELETE` answers `{"removed": <bool>}` and removes what matches every field given. While a device has a registered
activity, drover does not start another. Removing a pinned one while an ask is open or a warning is active can
therefore start a new activity at once, unless you remove the start token too.

### What the app receives

An alert:

```json
{
  "aps": { "alert": { "title": "Drover", "body": "A question needs your answer." }, "sound": "default" },
  "kind": "ask",
  "ask_id": "q12",
  "url": "drover://asks/q12"
}
```

`kind` is `ask`, `disk`, `rate-limit`, `drive-error` or `recovery`. All but `ask` have no `ask_id` and open
`drover://status`.

A Live Activity push has the attributes type `DroverActivityAttributes` with empty attributes, and this content state,
always five whole numbers:

```json
{ "open_asks": 1, "active_lanes": 3, "checking": 1, "disk_free_gb": 120, "alerts": 0 }
```

`checking` counts issues in the checking stage. `alerts` counts active warnings. `disk_free_gb` is GiB free on the work
volume, and `0` when it cannot be read. `active_lanes` keeps its last value while Shed does not answer.

### The relay contract

Drover sends one `POST` to `relay_url` for each token:

```json
{
  "token": "<hex>",
  "env": "sandbox",
  "topic": "com.example.drover",
  "push_type": "alert",
  "priority": 10,
  "expiration": 1798000000,
  "collapse_id": "ask-q12",
  "payload": { "aps": {} }
}
```

`topic`, `push_type`, `priority`, `expiration` and `collapse_id` are Apple's `apns-*` headers, and `payload` is the body
to send as is. `expiration` and `collapse_id` are only set for alerts. A Live Activity push has the `push_type`
`liveactivity` and the topic `<bundle_id>.push-type.liveactivity`.

| Header | Value |
| --- | --- |
| `X-Relay-App` | drover's `bundle_id` |
| `X-Relay-Timestamp` | Unix seconds |
| `X-Relay-Signature` | ES256 over `<timestamp>.<raw body>`: the 64-byte `r` and `s`, base64url without padding |

The relay must check the signature against the public key it holds for that app, refuse a stale timestamp, and only
allow that app's own topics. It answers with Apple's status and Apple's `{"reason": "..."}` body:

- 2xx: delivered to Apple.
- 410, or 400 with the reason `BadDeviceToken` or `Unregistered`: drover forgets the token.
- Anything else: drover keeps the token and records the status and reason.

A request may take 5 seconds, and a round starts no new request after 10. A relay that delivers a push but answers too
late can cause a repeat, because drover sees it as failed.
