use crate::api::{ApiError, AppState};
use axum::extract::{Request, State};
use axum::http::uri::Authority;
use axum::http::{header, HeaderMap, HeaderName, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;
use std::net::IpAddr;
use std::sync::Arc;

const HOOKS: &str = "/api/v1/hooks/";
const MCP: &str = "/mcp";
const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");

pub(crate) fn guarded(routes: Router<AppState>, state: AppState) -> Router {
    let allowed: Arc<[String]> = state.service.config_snapshot().unwrap_or_default().allowed_hosts.into();
    routes
        .layer(axum::middleware::from_fn_with_state(allowed, guard))
        .with_state(state)
}

async fn guard(State(allowed): State<Arc<[String]>>, req: Request, next: Next) -> Result<Response, ApiError> {
    check(&allowed, req.method(), req.uri(), req.headers()).map_err(|why| ApiError(StatusCode::FORBIDDEN, why))?;
    Ok(next.run(req).await)
}

fn check(allowed: &[String], method: &Method, uri: &Uri, headers: &HeaderMap) -> Result<(), String> {
    let path = uri.path();
    if path == MCP {
        return Ok(());
    }
    if !path.starts_with(HOOKS) {
        let asked = uri.authority().map(Authority::as_str);
        if let Some(host) = values(headers, &header::HOST)
            .chain(asked)
            .find(|h| !is_own_host(allowed, h))
        {
            return Err(format!(
                "Drover does not answer to the host name `{host}`. If it is yours, add it to allowed_hosts in drover.toml and restart drover serve."
            ));
        }
    }
    if !method.is_safe() && is_from_another_site(allowed, headers) {
        return Err(
            "Drover takes no changes from a page of another site. If the page is yours, add its host to allowed_hosts in drover.toml and restart drover serve."
                .into(),
        );
    }
    Ok(())
}

fn values<'a>(headers: &'a HeaderMap, name: &HeaderName) -> impl Iterator<Item = &'a str> {
    headers.get_all(name).iter().map(|v| v.to_str().unwrap_or_default())
}

fn is_own_host(allowed: &[String], host: &str) -> bool {
    let Some(name) = host_name(host) else {
        return false;
    };
    let bare = name.trim_start_matches('[').trim_end_matches(']');
    name == "localhost"
        || bare.parse::<IpAddr>().is_ok()
        || allowed.iter().any(|a| host_name(a).is_some_and(|a| a == name))
}

fn host_name(authority: &str) -> Option<String> {
    let parsed: Authority = authority.parse().ok().filter(|_| !authority.contains('@'))?;
    let host = parsed.host().to_ascii_lowercase();
    Some(host.strip_suffix('.').map_or(host.clone(), str::to_string))
}

fn is_from_another_site(allowed: &[String], headers: &HeaderMap) -> bool {
    let mut sites = values(headers, &SEC_FETCH_SITE).peekable();
    if sites.peek().is_some() {
        return sites.any(|site| !matches!(site, "same-origin" | "none"));
    }
    values(headers, &header::ORIGIN).any(|origin| {
        let from = origin.split_once("://").map_or(origin, |(_, rest)| rest);
        let known = allowed.iter().map(String::as_str);
        !values(headers, &header::HOST)
            .chain(known)
            .any(|own| own.eq_ignore_ascii_case(from))
    })
}

#[cfg(test)]
mod tests;
