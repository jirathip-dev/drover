pub mod bugs;
pub mod check;
pub mod evidence;
pub mod file;
pub mod fixed_bugs;
pub mod invariants;
pub mod job;
pub mod lab;
pub(crate) mod link;
pub mod lower_counts;
pub mod measure;
pub(crate) mod prompt;
pub mod recipe;
pub(crate) mod share;
#[cfg(test)]
mod stop_tests;
pub mod store;
pub mod verdict;

use crate::model::AskRecord;
use crate::service_api::ServiceApi;

/// Applies the owner's answer to an ask of the ratchet. Asks of other kinds are left alone.
pub fn apply_answer(svc: &impl ServiceApi, ask: &AskRecord, actor: &str) {
    match ask.kind.as_str() {
        invariants::LAW_ASK_KIND => invariants::apply_law_ask_answer(svc, ask, actor),
        lower_counts::COUNTS_ASK_KIND => lower_counts::apply_answer(svc, ask, actor),
        file::REMOVAL_ASK_KIND => file::apply_removal_ask_answer(svc, ask, actor),
        _ => {}
    }
}
