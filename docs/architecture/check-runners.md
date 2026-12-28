# ADR: Check runners

Status: **accepted** for `local` and `runners` (drover#295). `github` and `azure` are the next slice.

## In short

Drover can run a repo's PR check on another machine and use this host when that machine cannot. The choice is an
ordered list in the Drover config. Agent lanes do not move. How to use it: [Configuration](../configuration.md#check-runners).

## Decisions

1. **One slot set per runner.** Each slot is a lock file beside the state database. A remote check holds a remote slot,
   so it never blocks the local worker. The remote process inherits its slot lock. If Drover dies, the slot stays taken
   until that process ends, and a restarted Drover does not start the same check twice. A manual `drover drive` holds a
   slot for its remote check in the same way.
2. **Fallback goes through the drive.** A runner that gives no verdict releases its slot and is left out for that head
   for 15 minutes. The next drive offers the check to the next runner in the list, with the usual heavy slot and disk
   rules. The first run is over by then, so one check never runs in two places. A PR that is owed a recheck after a
   fix keeps it through a fallback.
3. **The report decides, not the exit code.** A pass needs a receipt for this run and commit, a report from the pinned
   Gatekeeper version, and a row for every shard of every gate that `gatekeeper list` plans. Anything else is an
   infrastructure error: no pass, no failure, no fix round. A repeat after a failure runs only the failed gates, on one
   machine and with a new time limit (drover#440). If a failed gate is in a leg with `after`, or in a leg that another
   one runs after, the whole check runs again, so no gate keeps a pass against old output. A repeat has a receipt of its
   own. Each of its gates runs alone and needs its own report with one verdict per planned shard, from the planned leg,
   that agrees with its own exit code. Gatekeeper names the only shard of a gate that runs alone `1/1`, also when its
   leg has more shards; every other report must have exactly the planned legs and shards. One failed shard fails the
   gate, and a missing shard is no verdict. The other gates keep their pass from the first report, which was for the
   same commit, base and PR body. A row with more than one outcome, or whose outcome lacks the details that Gatekeeper
   writes with it (such as `slow` for a pass), is no verdict. Gates that a remote run left for this host are repeated
   here as those gates only, never as the whole check. If this host cannot plan them, none of them runs, since their
   order is unknown; that counts as a failed run. If no gate is left, only the ratchet part runs here, without a call to
   Gatekeeper.
4. **`core/hygiene` runs here, first.** It needs the private names, so it cannot run remotely. Its remote row always
   fails for want of the names and is ignored.
5. **Only the PR and its base are sent, after a scan.** `runners` pushes `HEAD` and every `origin/*` branch it finds,
   with their history. So Drover hands it a temporary checkout that knows only the PR head and the integration branch.
   Hygiene reads the final files, not the commits before them. Drover therefore also scans everything the PR's commits
   add: file contents, file names, messages and authors. A name anywhere in them keeps the check here. The integration
   branch's own history is sent unscanned.
6. **Gates the machine cannot run finish here.** A Linux machine reports macOS gates as `cannot-run-here`. Drover keeps
   the remote pass on the queue entry and runs only those gates, and any ratchet measuring, on the local worker. That
   work waits for a local slot only, never for a remote one. The kept pass is tied to the head, base, PR body and the
   plain Gatekeeper command. If any of them has changed, it does not count. A manual drive reads the PR from the host
   again before each following runner, so a body published or edited during the run is the one that gets checked.
7. **Two owner decisions, apart from the choice.** A remote runner needs `enabled = true` and the repo's name in its
   `repos`. A repo's list alone cannot send code anywhere.

8. **Batches stay on this host.** A batch check (`batch_max`) takes a local slot and the local time limit. A repo whose
   first runner is remote does not batch, because that would move its checks back here.

## Why this does not bring back remote lanes

v1 ran agent lanes on other hosts and later sent lane builds to build machines. Both were removed (v1 #1691, #2043).
The first needed about 4,800 lines: a token proxy, an outbox for lane commands, remote hook rules, placement and offline
hosts. The host was a parameter in 31 files, and a fault on a second host could block the main one.

A check needs none of that. It takes a commit and returns a report. It holds no agent, credential, conversation or
Drover state, and nothing depends on the machine afterwards: if it is lost, the check runs here. The `runners` tool owns
the machines, transport and spend. Drover starts one process and reads three files.

Keep it that way. A change that gives a remote machine an agent, a Drover command or a token needs a new decision.
[Cloud lanes](cloud-lanes.md) are that decision for agents. Check runners themselves are unchanged.

## Next slice: hosted runners

`github` and `azure` are reserved names that the config refuses today. They still need a generic workflow that takes the
commit and machine label, daily start limits per repo and for the fleet, and a way to hand over a PR commit without
pushing its branch to a public mirror. The report rules above apply to them unchanged.
