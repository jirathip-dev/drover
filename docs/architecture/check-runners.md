# ADR: Check runners

Status: **accepted** for `local` and `runners` (drover#295), and for runners of the owner's own (drover#335).

## In short

Drover can run a repo's PR check on another machine and use this host when that machine cannot. The choice is an
ordered list in the Drover config. Agent lanes do not move. How to use it: [Configuration](../configuration.md#check-runners).

## Decisions

1. **One slot set per runner.** Each slot is a lock file beside the state database. A remote check holds a remote slot,
   so it never blocks the local worker. The remote process inherits its slot lock. If Drover dies, the slot stays taken
   until that process ends, and a restarted Drover does not start the same check twice. A new `drover serve` first asks
   such a check to stop, and starts it again once it has ended, because nobody reads its result (drover#473). A manual `drover drive` holds a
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
   add: file contents, file names, messages and authors. A name anywhere in them, also inside a longer word, or anything
   else the scan of a push refuses, keeps the check here. The integration
   branch's own history is sent unscanned.
6. **Gates the machine cannot run finish here.** A Linux machine reports macOS gates as `cannot-run-here`. Drover keeps
   the remote pass on the queue entry and runs only those gates, and any ratchet measuring, on the local worker. That
   work waits for a local slot only, never for a remote one. The kept pass is tied to the head, base, PR body and the
   plain Gatekeeper command. If any of them has changed, it does not count. A manual drive reads the PR from the host
   again before each following runner, so a body published or edited during the run is the one that gets checked.
7. **A runner of the owner's own is a program, not code in Drover.** `[check_runner.<name>]` names an adapter that follows
   the contract below. Slots, scan, report rules and fallback are the same as for `runners`, so a new provider needs no
   change here, and no provider name belongs in this repo. The gate `local/provider-names` refuses one in the code, test
   files aside. A new adapter adds the name of its provider to the list in `.gatekeeper/gates/provider-names.toml`.
8. **Where a check belongs is asked before it takes a slot.** The adapter answers in seconds from what this host knows.
   Only a clear "here" keeps the check, for that commit. It is a choice, not a failure of the runner: the check then waits
   for this host and goes to no other runner. It ends when `local` or that runner leaves the list, or the runner is turned
   off. A runner is asked when its turn in the list comes and it has a free slot. No answer in 10 seconds or an error
   counts as "there", so a broken adapter shows up as a normal fallback, and a slow host does not get the extra work.
   An edit of the settings ends the saved choices it no longer allows when Drover takes it over, also in a paused repo, so
   putting the old settings back asks the adapter again. An edit made while Drover was stopped does the same at the next
   start, because the saved choices are first compared with the settings Drover starts with. A daemon check and a manual one both record the choice in
   `checks-started`.
9. **Two owner decisions, apart from the choice.** A remote runner needs `enabled = true` and the repo's name in its
   `repos`. A repo's list alone cannot send code anywhere.

10. **Batches stay on this host.** A batch check (`batch_max`) takes a local slot and the local time limit. A repo whose
   first runner is remote does not batch, because that would move its checks back here.

## The adapter contract

`bin` is a full path or starts with `~/`. The two calls run in different folders, both with files of the PR in them, so any
other path could start another program, or one from the PR. Drover refuses it, at the start and in a live edit.

`bin` is started on this host with two kinds of arguments. It gets the variables of `[repo.<name>.env]`, never the private
names. What it prints is for people, except where noted.

**`fits --repo <repo> --dir <checkout> --base <ref>`** asks if the checked-out commit belongs on the runner. It must not
change the checkout or start a machine. Exit code 75 keeps the check on this host, and the last line on stderr is the reason
that Drover shows. Any other exit code, or no answer within 10 seconds, means the runner gets it. Drover keeps only the last
16 KiB of stderr and nothing of stdout.

**`run --repo <repo> --status <file> --dir <checkout> --env <NAME> --out <file>... -- <command> <argument>...`** runs one
command elsewhere:

1. Put the commit at `HEAD` of `--dir` on one machine, with its `refs/remotes/origin/*`, and nothing else. The checkout is
   temporary, clean, already scanned for private names, and has no other branch.
2. Run the command there, unchanged, in the root of that checkout, with each `--env` variable set to the value it has here.
   Its output goes to this process's output. If the repo runs `core/hygiene` there, its result is ignored.
3. Copy each `--out` file, a path relative to the checkout, back to the same place in `--dir`. Leave out what is missing.
4. Delete the machine, also after a failure. On `SIGTERM`, stop, delete the machine and end within 30 seconds. After that
   the whole process group is killed.
5. Write one line to `--status`:
   - `outcome=ran machine=<id> exit=<code>` if the command ended. A failed command is a run too. Drover saves and shows the
     id with private names replaced by `***`.
   - `outcome=not-run why=<text to the end of the line>` if there is no result: no machine, no credit, an outage, or too
     little memory. Drover frees the slot, records `checks-fallback` with the text, and gives the check to the next runner.
     It uses no fix round.

`--repo` is the name in the Drover config, so that the adapter can pick a prepared machine. Drover calls `run` again for a
repeat of failed gates. It holds the slot by an open file that `run` inherits, so do not leave a process behind.

## Why this does not bring back remote lanes

v1 ran agent lanes on other hosts and later sent lane builds to build machines. Both were removed (v1 #1691, #2043).
The first needed about 4,800 lines: a token proxy, an outbox for lane commands, remote hook rules, placement and offline
hosts. The host was a parameter in 31 files, and a fault on a second host could block the main one.

A check needs none of that. It takes a commit and returns a report. It holds no agent, credential, conversation or
Drover state, and nothing depends on the machine afterwards: if it is lost, the check runs here. The `runners` tool owns
the machines, transport and spend. Drover starts one process and reads three files, and a fourth with the names
of failed tests if the repo has [`whole_suite_gates`](../configuration.md#light-checks-in-fix-lanes) in force.

Keep it that way. A change that gives a remote machine an agent, a Drover command or a token needs a new decision.
[Cloud lanes](cloud-lanes.md) are that decision for agents. Check runners themselves are unchanged.
