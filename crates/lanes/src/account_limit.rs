use anyhow::Error;
use shed_client::proto::ErrorCode;

/// Whether Shed refused the start of a lane because its account is at its limit. Then no lane runs.
#[must_use]
pub fn is_account_limit(err: &Error) -> bool {
    err.downcast_ref()
        .is_some_and(|e: &shed_client::Error| e.is(ErrorCode::AccountLimited))
}

#[cfg(test)]
mod tests {
    use super::is_account_limit;
    use crate::test_support::account_limit;
    use anyhow::{anyhow, Context};

    #[test]
    fn only_sheds_own_refusal_is_an_account_limit() {
        let refused = account_limit("codex/default is limited until 1798851433 (unix seconds)");
        assert!(refused.to_string().starts_with("ACCOUNT_LIMITED: "), "{refused:#}");
        assert!(is_account_limit(&refused));
        let told = Err::<(), _>(refused).context("spawning shed lane `drv-demo-1-review`");
        assert!(told.is_err_and(|err| is_account_limit(&err)));
        assert!(!is_account_limit(&anyhow!("ACCOUNT_LIMITED: only the same words")));
    }
}
