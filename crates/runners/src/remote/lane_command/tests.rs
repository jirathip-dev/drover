use super::outcome;

#[test]
fn only_a_command_that_never_ran_may_run_on_this_host() {
    for (said, code) in [
        ("outcome=ran machine=m1 exit=0", Some(0)),
        ("outcome=ran machine=m1 exit=75", Some(75)),
        ("outcome=lost exit=76 machine=m1 why=no result", Some(76)),
        ("", Some(76)),
        ("outcome=ran exit=0", Some(76)),
        ("outcome=ran machine=m1 exit=none", Some(76)),
        ("outcome=not-run exit=143", Some(143)),
        ("outcome=ran machine=local exit=75 why=no VM", None),
        ("outcome=not-run exit=75 why=exit=0", None),
        ("outcome=needs exit=69 machine=local why=lacks cmake", None),
        ("outcome=config exit=78", None),
    ] {
        assert_eq!(outcome(said, || Ok(())).ok(), code, "{said}");
    }
    let torn = outcome("outcome=ran machine=m1 exit=0", || anyhow::bail!("no room"));
    assert_eq!(torn.ok(), Some(76), "files that did not come back");
}
