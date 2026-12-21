mod flow_guard;
mod heavy;
mod issue_complete;
mod liveness;
mod ratchet;

pub(super) fn prefix<T>(all: &[T]) -> &[T] {
    all.get(..kani::any_where(|n| *n <= all.len())).unwrap_or(all)
}
