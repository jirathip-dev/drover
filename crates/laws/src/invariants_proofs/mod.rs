mod flow_guard;
mod heavy;
mod issue_complete;
mod liveness;
mod overlap;
mod public_guard;
mod queue;
mod ratchet;
mod stage;

pub(super) fn prefix<T>(all: &[T]) -> &[T] {
    all.get(..kani::any_where(|n| *n <= all.len())).unwrap_or(all)
}
