use super::*;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

fn sh(script: &str, group: i32) -> Result<Child> {
    let mut sh = Command::new("sh");
    let sh = sh.args(["-c", script]).process_group(group);
    Ok(sh.stdin(Stdio::null()).stdout(Stdio::piped()).spawn()?)
}

fn ready(child: &mut Child) -> Result<()> {
    let out = child.stdout.as_mut().context("no output")?;
    Ok(out.read_exact(&mut [0])?)
}

fn is_at_work(group: Pid) -> bool {
    look_at(group) == Seen::Work
}

fn collected(child: &mut Child) -> Result<Option<()>> {
    Ok(child.try_wait()?.map(drop))
}

#[test]
fn a_group_that_is_still_there_after_the_kill_is_an_error() -> Result<()> {
    let mut unreaped = sh("exit 0", 0)?;
    let group = Pid::from_child(&unreaped);
    let left = kill(group).err();
    let left = left.context("it was not waited for, so it is still listed")?;
    assert!(left.to_string().contains("still runs"), "{left:#}");
    unreaped.wait()?;
    assert!(is_gone(group)?);
    Ok(())
}

#[test]
fn the_whole_group_is_killed_before_its_first_process_is_waited_for() -> Result<()> {
    let mut first = sh("(sleep 20; echo late) & echo; wait", 0)?;
    ready(&mut first)?;
    let mut held = first.stdout.take().context("no output")?;
    let mut said = Vec::new();
    end_own(Pid::from_child(&first), || {
        held.read_to_end(&mut said)?;
        collected(&mut first)
    })?;
    assert!(said.is_empty(), "the worker ended by itself");
    Ok(())
}

#[test]
fn a_process_that_a_signal_missed_gets_the_next_one() -> Result<()> {
    let mut first = sh("(sleep 20) & echo; exit 0", 0)?;
    ready(&mut first)?;
    let group = Pid::from_child(&first);
    let mut sent = 0;
    let missed = || {
        sent += 1;
        if sent > 2 {
            return kill_process_group(group, Signal::KILL);
        }
        Ok(())
    };
    end_own_by(group, missed, || collected(&mut first))?;
    assert!(sent > 2, "it ended without the signal that counts");
    Ok(())
}

#[test]
fn a_process_that_gets_the_number_after_the_first_one_was_collected_is_left_alone() -> Result<()> {
    let mut first = sh("echo; exit 0", 0)?;
    ready(&mut first)?;
    let group = Pid::from_child(&first);
    let mut holds_the_group = sh("exit 0", group.as_raw_nonzero().get())?;
    let mut stranger = None;
    let ended = end_own(group, || {
        first.wait()?;
        stranger = Some(sh("echo; exec sleep 20", group.as_raw_nonzero().get())?);
        stranger.as_mut().map_or(Ok(()), ready).map(Some)
    });
    let mut stranger = stranger.context("no stranger")?;
    let spared = stranger.try_wait()?.is_none();
    stranger.kill()?;
    stranger.wait()?;
    holds_the_group.wait()?;
    assert!(spared, "the stranger was killed");
    let left = ended.err().context("the group is still there")?;
    assert!(left.to_string().contains("still runs"), "{left:#}");
    Ok(())
}

#[test]
fn a_number_that_is_no_longer_drovers_own_gets_no_signal() -> Result<()> {
    let mut first = sh("exit 0", 0)?;
    let group = Pid::from_child(&first);
    first.wait()?;
    let mut sent = 0;
    let kill = || {
        sent += 1;
        Ok(())
    };
    let ended = end_own_by(group, kill, || has_ended(group).map(|ended| ended.then_some(())));
    assert!(ended.is_err() && sent == 0, "{sent} signals");
    Ok(())
}

fn moves(to: &Child, before: &str) -> Result<Child> {
    let script = format!(
        "exec perl -e '$|=1; {before} setpgrp(0,{}) or die; print 1; sleep 20'",
        to.id()
    );
    let mut first = sh(&script, 0)?;
    ready(&mut first)?;
    Ok(first)
}

#[test]
fn a_first_process_that_moved_and_left_a_worker_behind_is_ended_at_once() -> Result<()> {
    let mut other = sh("echo; exec sleep 20", 0)?;
    ready(&mut other)?;
    let mut first = moves(&other, "if (!fork) { sleep 20; exit }")?;
    let mut asked = 0;
    let ended = end_own(Pid::from_child(&first), || {
        asked += 1;
        collected(&mut first)
    });
    other.kill()?;
    other.wait()?;
    assert_eq!(asked, 1, "it still ran when it was to be collected");
    ended
}

#[test]
fn a_first_process_that_moved_to_another_group_is_ended_without_an_error() -> Result<()> {
    let mut other = sh("echo; exec sleep 20", 0)?;
    ready(&mut other)?;
    let mut first = moves(&other, "")?;
    let group = Pid::from_child(&first);
    let mut sent = 0;
    let kill = || {
        sent += 1;
        kill_process_group(group, Signal::KILL)
    };
    let ended = end_own_by(group, kill, || {
        first.kill()?;
        collected(&mut first)
    });
    let spared = other.try_wait()?.is_none();
    other.kill()?;
    other.wait()?;
    assert!(spared, "the other group was killed");
    assert_eq!(sent, 1, "the group was empty");
    ended
}

#[test]
fn a_process_whose_name_is_not_text_is_at_work() -> Result<()> {
    let mut first = sh("perl -e '$|=1; $0=\"\\xff\\xfe\"; print 1; sleep 20' & exit 0", 0)?;
    ready(&mut first)?;
    let group = Pid::from_child(&first);
    wait_within(KILL_GRACE, || has_ended(group).map(|ended| ended.then_some(())))?.context("it did not end")?;
    let works = is_at_work(group);
    end_own(group, || collected(&mut first))?;
    assert!(works, "the scan did not see it");
    Ok(())
}

#[test]
fn a_process_whose_first_thread_ended_is_at_work_while_another_one_runs() {
    let stat = |name: &str, state: &str, threads: u32| {
        format!("41 ({name}) {state} 1 77 77 0 -1 4228172 0 0 0 0 0 0 0 0 20 0 {threads} 0 9 0 0")
    };
    for (state, threads, want) in [
        ("Z", 2, Seen::Work),
        ("Z", 1, Seen::EndedMeanwhile),
        ("X", 0, Seen::EndedMeanwhile),
        ("S", 1, Seen::Work),
        ("R", 3, Seen::Work),
    ] {
        for name in ["sh", "a) Z 1 5 (b"] {
            let stat = stat(name, state, threads);
            assert_eq!(seen(&stat, "77"), want, "{stat}");
            assert_eq!([seen(&stat, "7"), seen(&stat, "41")], [Seen::Nothing; 2], "{stat}");
            let first = stat.replacen("41", "77", 1);
            let ended = want == Seen::EndedMeanwhile;
            assert_eq!(seen(&first, "77"), if ended { Seen::Nothing } else { want }, "{first}");
        }
    }
    assert_eq!(seen("", "77"), Seen::Nothing);
}

#[test]
fn a_process_that_can_not_be_read_counts_as_at_work_unless_it_is_gone() {
    let failed = |errors: &[Errno]| {
        let stats = errors.iter().map(|err| Err(err.raw_os_error()));
        seen_in(stats.map(|stat| stat.map_err(std::io::Error::from_raw_os_error)), "77")
    };
    for gone in [Errno::NOENT, Errno::SRCH] {
        assert_eq!(failed(&[gone]), Seen::EndedMeanwhile, "{gone}");
    }
    for unread in [
        Errno::ACCESS,
        Errno::PERM,
        Errno::MFILE,
        Errno::NFILE,
        Errno::NOMEM,
        Errno::IO,
    ] {
        assert_eq!(failed(&[Errno::NOENT, unread]), Seen::Work, "{unread}");
    }
}

const GONE: &str = "";
const WORKS: &str = "9 (sh) S 1 77 77 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 9 0 0";
const OTHER: &str = "9 (sh) S 1 5 5 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 9 0 0";

fn look_at_passes(passes: &[&[(&str, &str)]]) -> (Seen, usize, Vec<String>) {
    let (mut listed, mut read) = (0, Vec::new());
    let now = std::cell::Cell::new(passes.first().copied().unwrap_or_default());
    let list = || {
        now.set(passes.get(listed).or(passes.last()).copied().unwrap_or_default());
        listed += 1;
        Ok(now.get().iter().map(|(name, _)| Ok(OsString::from(name))))
    };
    let stat = |name: &OsStr| {
        read.push(name.to_string_lossy().into_owned());
        let found = now.get().iter().find(|(one, stat)| name == *one && *stat != GONE);
        let (_, stat) = found.ok_or(ErrorKind::NotFound)?;
        Ok(stat.as_bytes().to_vec())
    };
    let seen = look_through(list, stat, "77");
    (seen, listed, read)
}

#[test]
fn issue_549_an_end_elsewhere_makes_a_look_read_only_what_it_does_not_know_yet() {
    let (seen, listed, read) = look_at_passes(&[
        &[("1", OTHER), ("self", WORKS), ("20", GONE), ("30", OTHER)],
        &[("1", OTHER), ("self", WORKS), ("30", OTHER), ("31", OTHER)],
    ]);
    assert_eq!((seen, listed), (Seen::Nothing, 2));
    assert_eq!(read, ["1", "20", "30", "31"]);
}

#[test]
fn issue_549_a_worker_that_took_over_from_an_ended_one_is_seen_in_the_same_look() {
    let (seen, listed, _) = look_at_passes(&[
        &[("1", OTHER), ("20", GONE)],
        &[("1", OTHER), ("21", GONE)],
        &[("1", OTHER), ("22", WORKS)],
    ]);
    assert_eq!((seen, listed), (Seen::Work, 3));
}

#[test]
fn issue_549_a_look_in_which_processes_keep_ending_has_an_end_and_is_not_sure() {
    let (seen, listed, _) = look_at_passes(&[&[("1", OTHER), ("20", GONE)]]);
    assert_eq!((seen, listed), (Seen::EndedMeanwhile, PASSES));
    let fails = || Err::<std::iter::Empty<_>, _>(ErrorKind::PermissionDenied.into());
    assert_eq!(look_through(fails, |_| Ok(Vec::new()), "77"), Seen::Work);
}

#[test]
fn only_two_quiet_looks_in_a_row_are_sure() {
    let mut quiet = Quiet::default();
    let looks = [true, false, true, false, false, true, true, true];
    let sure = looks.map(|look| quiet.is_sure(look));
    assert_eq!(sure, [false, false, false, false, false, false, true, true]);
}

#[test]
fn an_end_during_the_look_counts_as_quiet_only_after_the_kill() {
    for (seen, in_grace, after_kill) in [
        (Seen::Work, false, false),
        (Seen::EndedMeanwhile, false, true),
        (Seen::Nothing, true, true),
    ] {
        assert_eq!(
            (seen.nothing_works(), seen.nothing_is_left()),
            (in_grace, after_kill),
            "{seen:?}"
        );
    }
}

#[test]
fn the_grace_time_goes_on_until_two_looks_in_a_row_saw_nothing_work_or_end() -> Result<()> {
    let mut first = sh("exit 0", 0)?;
    let group = Pid::from_child(&first);
    wait_within(KILL_GRACE, || has_ended(group).map(|ended| ended.then_some(())))?.context("it did not end")?;
    let (nothing, ended) = (Seen::Nothing, Seen::EndedMeanwhile);
    let mut looks = [
        ended,
        ended,
        nothing,
        ended,
        nothing,
        Seen::Work,
        nothing,
        nothing,
        ended,
    ]
    .into_iter();
    let done = wait_until_quiet(group, KILL_GRACE, || looks.next().unwrap_or(ended));
    first.wait()?;
    done?;
    assert_eq!(looks.len(), 1);
    Ok(())
}

#[test]
fn a_process_list_of_another_number_space_or_one_that_hides_processes_is_not_used() {
    let us = getpid();
    let status = |numbers: &str| format!("Name:\tdrover\nNSpid:\t7\nNStgid:\t{numbers}\nThreads:\t1\n");
    let mount = |at: &str, how: &str| format!("22 28 0:21 / {at} rw,nosuid shared:5 - proc proc rw{how}\n");
    let open = mount("/", "") + &mount("/proc", "");
    assert!(shows_all(&status(&us.to_string()), &open, us));
    for numbers in [
        format!("{us}\t{us}"),
        format!("{us}\t1"),
        format!("1{us}"),
        String::new(),
    ] {
        assert!(!shows_all(&status(&numbers), &open, us), "{numbers}");
    }
    assert!(!shows_all("Name:\tdrover\n", &open, us), "an old system does not tell");
    for how in [",hidepid=1", ",hidepid=invisible", ",gid=4,hidepid=ptraceable"] {
        assert!(
            !shows_all(&status(&us.to_string()), &(open.clone() + &mount("/proc", how)), us),
            "{how}"
        );
        assert!(
            shows_all(
                &status(&us.to_string()),
                &(open.clone() + &mount("/jail/proc", how)),
                us
            ),
            "{how}"
        );
    }
    assert_eq!(
        can_look(),
        cfg!(target_os = "linux"),
        "on Linux these tests need a /proc that shows every process of this number space"
    );
}

#[test]
fn a_worker_that_keeps_handing_over_to_a_new_process_has_its_grace_time() -> Result<()> {
    let hand_over = "if (fork) { exit } select(undef, undef, undef, 0.001)";
    let script = format!(
        "exec perl -e '$SIG{{TERM}} = q(IGNORE); $| = 1; print 1; for (1..400) {{ {hand_over} }} print q(done)'"
    );
    let mut first = sh(&script, 0)?;
    ready(&mut first)?;
    let group = Pid::from_child(&first);
    let stopped = wind_down(group);
    end_own(group, || collected(&mut first))?;
    let mut said = String::new();
    first.stdout.take().context("no output")?.read_to_string(&mut said)?;
    stopped?;
    assert_eq!(said, "done", "it was cut short");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_that_only_stopped_for_its_tracer_has_not_ended() -> Result<()> {
    let ptrace = if cfg!(target_arch = "x86_64") { 101 } else { 117 };
    let script = format!("exec perl -e '$|=1; print syscall({ptrace}, 0, 0, 0, 0) ? 0 : 1; kill STOP => $$; sleep 20'");
    let mut first = sh(&script, 0)?;
    let mut traced = [0];
    let told = first.stdout.as_mut().context("no output")?.read_exact(&mut traced);
    let group = Pid::from_child(&first);
    let stopped = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    let may = &traced == b"1";
    let wait = if may { KILL_GRACE } else { Duration::ZERO };
    let seen = wait_within(wait, || waitid(WaitId::Pid(group), stopped));
    let over = has_ended(group);
    end_own(group, || collected(&mut first))?;
    told?;
    assert!(!over?, "it still ran");
    if may {
        assert!(seen?.context("it did not stop")?.trapped());
    } else {
        eprintln!("this machine does not allow tracing, so nothing stopped for a tracer");
    }
    Ok(())
}

#[test]
fn a_first_process_that_is_no_longer_drovers_own_ends_the_stop_without_a_signal() -> Result<()> {
    let mut first = sh("echo; exit 0", 0)?;
    ready(&mut first)?;
    let group = Pid::from_child(&first);
    let mut other = sh("echo; exec sleep 20", group.as_raw_nonzero().get())?;
    ready(&mut other)?;
    first.wait()?;
    let stopped = wind_down(group);
    let spared = wait_within(Duration::from_millis(200), || collected(&mut other))?.is_none();
    other.kill()?;
    other.wait()?;
    assert!(spared && stopped.is_err());
    Ok(())
}

#[test]
fn a_look_that_fails_during_the_grace_time_is_an_error_and_not_the_end_of_it() -> Result<()> {
    let mut first = sh("exit 0", 0)?;
    let group = Pid::from_child(&first);
    wait_within(KILL_GRACE, || has_ended(group).map(|ended| ended.then_some(())))?.context("it did not end")?;
    let mut looks = 0;
    let stopped = wait_until_quiet(group, KILL_GRACE, || {
        looks += 1;
        assert!(first.wait().is_ok_and(|ended| ended.success()));
        Seen::Nothing
    });
    assert!(stopped.is_err(), "the look after that finds nobody");
    assert_eq!(looks, 1);
    Ok(())
}

#[test]
fn an_ended_process_is_not_at_work_and_keeps_its_number_until_it_is_collected() -> Result<()> {
    let mut first = sh("(read -r _; exec sleep 20) <&0 & echo; exit 0", 0)?;
    let group = Pid::from_child(&first);
    ready(&mut first)?;
    let ends = |look: &dyn Fn() -> Result<bool>| wait_within(KILL_GRACE, || look().map(|yes| yes.then_some(())));
    ends(&|| has_ended(group))?.context("it did not end")?;
    kill_process_group(group, Signal::KILL).unwrap_or_default();
    ends(&|| Ok(!is_at_work(group)))?.context("the rest did not end")?;
    assert!(has_ended(group)? && !is_gone(group)?);
    assert!(first.wait()?.success() && has_ended(group).is_err());
    Ok(())
}

#[test]
fn a_first_process_that_does_not_end_is_not_waited_for_without_an_end() {
    let stuck = reap(Pid::INIT, || Ok(None::<()>));
    assert!(stuck.is_err_and(|err| err.to_string().contains("still runs")));
}
