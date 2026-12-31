use super::{GithubHost, RestUser};
use crate::login::keyed;

impl GithubHost {
    pub(super) fn cache_key(&self, name: &str) -> String {
        keyed(name, self.token.as_deref())
    }

    pub(super) fn is_own(&self, branch: &str, author: Option<&str>) -> bool {
        let read = || Ok(self.rest_json::<RestUser>("GET", "/user", None)?.login);
        self.own.opened(branch, author, self.token.as_deref(), read)
    }
}
