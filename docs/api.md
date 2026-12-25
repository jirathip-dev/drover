# HTTP API

`drover serve` answers `/api/v1`. This page covers what needs the owner, the batch and bundle fields, the iOS push endpoints
and the relay they feed. Other endpoints are described with their feature: [configuration](configuration.md), [jobs](jobs.md) and
[operations](operations.md).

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
- `unreadable`: what could not be read, as `source` (`asks`, `queue`, `lanes` or `mirrors`), `repo` (or `null`) and
  `detail`. A problem there may be missing from `items`.

| `kind` | Listed | Cleared |
| --- | --- | --- |
| `ask` | An open owner ask, except in a paused repo. `title` is the first line of the question. For an ask about issues from a GitHub mirror it is a fixed text, because that question quotes people from outside | The ask is answered |
| `stuck-lane` | A live lane without progress for [`stuck_lane_secs`](configuration.md#stuck-lanes), 8 hours by default. This includes job lanes and lanes of a paused repo | The lane shows new output or ends |
| `stuck-lane`, id `stuck-lane:disk` | A full disk keeps Drover from starting a lane. One item for the whole fleet, with `repo` set to `*` | There is room again, or no lane waits for it |
| `mirror` | Three failed pushes in a row for one repo, remote and branch, or one push refused by the leak scan. A paused repo counts too | A push of that branch to that remote succeeds |

A push that timed out may still have landed, so it does not count as a failure. When it leaves three or more pushes in a
row without a success, and fewer than three of them are real failures, the mirror is listed under `unreadable`.

To follow changes, read the event stream `GET /api/v1/stream` and ask again after each `update` event. Asks answered
over HTTP send one at once. Lanes, mirrors and changes made with the CLI show up with the next drive or mirror pass.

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
