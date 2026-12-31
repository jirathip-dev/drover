use super::auth::now;
use super::AzureHost;
use crate::http::cached_get_with;
use crate::login::keyed;
use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AzIdentity {
    id: Option<String>,
    unique_name: Option<String>,
    display_name: Option<String>,
}

impl AzIdentity {
    pub(super) fn name(self) -> Option<String> {
        self.unique_name.or(self.display_name).filter(|s| !s.is_empty())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzConnection {
    authenticated_user: AzIdentity,
}

impl AzureHost {
    pub(super) fn is_own(&self, branch: &str, author: Option<&AzIdentity>) -> bool {
        let id = author.and_then(|a| a.id.as_deref());
        let used = self.auth.header(now());
        let used = used.as_deref();
        self.own.opened(branch, id, used, || self.own_id(used))
    }

    fn own_id(&self, used: Option<&str>) -> Result<String> {
        const PATH: &str = "/_apis/connectionData";
        let req = self.build_request("GET", format!("{}/{}{PATH}", self.api_base, self.org), None, None);
        let raw = cached_get_with(&self.cache, &keyed(PATH, used), req, self.poll_ttl, |req| {
            self.send(req)
        })?;
        let connection: AzConnection = serde_json::from_str(&raw)?;
        connection.authenticated_user.id.context("Azure DevOps names no login")
    }
}
