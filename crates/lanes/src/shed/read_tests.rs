use super::{LaneRunner, NotOurLane, ShedRunner, OWNER_LABEL_KEY};
use crate::test_support::{drover_labels, seed_terminal};
use anyhow::Result;
use shed_client::fake::Server;
use shed_client::proto::Method;
use std::collections::BTreeMap;

#[test]
fn bug_139_only_the_text_of_drovers_own_lanes_is_read() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let foreign = BTreeMap::from([(OWNER_LABEL_KEY.to_string(), "someone-else".to_string())]);
    for (name, labels) in [
        ("drv-demo-1-impl", drover_labels()),
        ("drv-demo-2-impl", BTreeMap::new()),
        ("user-shell", drover_labels()),
        ("drv-foreign-1-impl", foreign),
    ] {
        seed_terminal(&server, name, labels)?;
        server.with(|w| w.write(name, "on the screen"));
    }
    for own in ["drv-demo-1-impl", "drv-demo-2-impl"] {
        assert!(runner.read_lane(own, 10)?.contains("on the screen"), "{own}");
    }
    let before = server.seen().len();
    for (other, why) in [
        ("user-shell", "non-drover session"),
        ("drv-foreign-1-impl", "owned by `someone-else`"),
        ("drv-demo-9-impl", "no such lane"),
    ] {
        let said = runner.read_lane(other, 10).err();
        let refused = said.as_ref().and_then(|e| e.downcast_ref::<NotOurLane>());
        assert!(
            refused.is_some_and(|e| e.to_string().contains(why)),
            "{other}: {said:?}"
        );
    }
    let asked = server.seen();
    assert!(asked.iter().skip(before).all(|(m, _)| *m != Method::Read), "{asked:?}");
    Ok(())
}
