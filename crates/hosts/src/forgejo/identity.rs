use super::{FjPr, FjUser, ForgejoHost};
use crate::http::HttpPool;
use crate::login::keyed;

impl ForgejoHost {
    pub(super) fn cache_key(&self, path: &str) -> String {
        keyed(path, self.token.as_deref())
    }

    pub(super) fn is_own(&self, pr: &FjPr) -> bool {
        let read = || {
            let req = self.request_to("GET", "/user", None)?;
            let raw = HttpPool::shared()?.cached_get(&self.cache, &self.cache_key("/user"), req, self.poll_ttl)?;
            Ok(serde_json::from_str::<FjUser>(&raw)?.login)
        };
        let author = pr.user.as_ref().map(|u| u.login.as_str());
        self.own.opened(&pr.head.ref_name, author, self.token.as_deref(), read)
    }
}
