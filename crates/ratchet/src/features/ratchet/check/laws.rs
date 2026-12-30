use super::{Lab, Outcome, Pr};
use crate::db::StoreAccess;
use crate::model::notes::short_digest;
use crate::ratchet::store::{self, LawApproval};
use crate::ratchet::verdict::Refusal;
use anyhow::Result;

pub(super) fn assess_law_change(
    store: StoreAccess<'_>,
    pr: &Pr<'_>,
    lab: &mut dyn Lab,
    out: &mut Outcome,
) -> Result<()> {
    let change = match lab.law_list_change() {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(()),
        Err(e) => {
            out.errors.push(format!("the PR's `[law]` gate list: {e:#}"));
            return Ok(());
        }
    };
    match store.with(|s| store::law_approval(s, pr.repo, pr.issue, &change.head_digest))? {
        LawApproval::Approved => {}
        LawApproval::Rejected(note) => out.refusals.push(Refusal::OwnerApprove(format!(
            "owner rejected the `[law]` gate list change (digest {}): {note}",
            short_digest(&change.head_digest)
        ))),
        LawApproval::None => out.needs_law_ask = true,
    }
    out.law_change = Some(change);
    Ok(())
}
