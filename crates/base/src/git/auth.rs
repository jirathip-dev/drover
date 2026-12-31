use crate::config::{ProviderKind, RepoConfig};
use anyhow::Result;
use std::process::Command;

const USES_HOST: [&str; 8] = [
    "clone",
    "fetch",
    "push",
    "ls-remote",
    "worktree",
    "checkout",
    "reset",
    "merge",
];

/// Git with `args`. A Forgejo repo's token goes along in the environment, only for the server of its clone URL.
pub fn git_command(cfg: &RepoConfig, args: &[&str]) -> Result<Command> {
    let mut cmd = super::real_git();
    cmd.args(args);
    if cfg.provider != ProviderKind::Forgejo || !args.iter().any(|arg| USES_HOST.contains(arg)) {
        return Ok(cmd);
    }
    let Some(origin) = http_origin(&cfg.resolved_clone_url()) else {
        return Ok(cmd);
    };
    if let Some(token) = cfg.load_token()? {
        let inherited = std::env::var("GIT_CONFIG_COUNT").ok();
        cmd.envs(login_env(&origin, &token, inherited.as_deref()));
    }
    Ok(cmd)
}

fn login_env(origin: &str, token: &str, inherited: Option<&str>) -> Vec<(String, String)> {
    let first: usize = inherited.and_then(|count| count.trim().parse().ok()).unwrap_or(0);
    let settings = [
        (
            format!("http.{origin}.extraHeader"),
            format!("Authorization: token {token}"),
        ),
        (format!("http.{origin}.followRedirects"), "false".to_string()),
    ];
    let mut env = vec![(
        "GIT_CONFIG_COUNT".to_string(),
        first.saturating_add(settings.len()).to_string(),
    )];
    for (at, (key, value)) in (first..).zip(settings) {
        env.push((format!("GIT_CONFIG_KEY_{at}"), key));
        env.push((format!("GIT_CONFIG_VALUE_{at}"), value));
    }
    env
}

fn http_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next().filter(|host| !host.is_empty())?;
    matches!(scheme.as_str(), "http" | "https").then(|| format!("{scheme}://{host}"))
}

/// Whether the server answered a Git command with a redirect, which Drover does not follow with a token.
#[must_use]
pub fn is_redirect(said: &str) -> bool {
    said.contains("returned error: 30")
}

/// What a failed Git command said, with a hint when the server answered with a redirect.
pub fn refusal(stderr: &[u8]) -> String {
    let said = String::from_utf8_lossy(stderr).trim().to_string();
    if is_redirect(&said) {
        return format!(
            "{said} (the server redirects to another address, and Drover does not send the token there: set the final address as `clone_url` or `api_url`)"
        );
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::git_with_auth;
    use crate::scratch::ScratchDir;
    use anyhow::Context;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex, PoisonError};

    const TOKEN: &str = "test-token";
    const LOGIN: &str = "authorization: token test-token";
    const REFS: &str = "001e# service=git-upload-pack\n0000000eversion 2\n0013ls-refs=unborn\n0000";

    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<bool>>>);

    impl Seen {
        fn requests(&self) -> (usize, usize) {
            let seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            (seen.len(), seen.iter().filter(|with_token| **with_token).count())
        }
    }

    fn server(redirect: Option<String>) -> Result<(String, Seen)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let seen = Seen::default();
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let lines = BufReader::new(&stream).lines().map_while(std::io::Result::ok);
                let head: Vec<String> = lines.take_while(|line| !line.is_empty()).collect();
                let path = head.first().and_then(|l| l.split(' ').nth(1)).unwrap_or("/");
                let answer = redirect.as_ref().map_or_else(
                    || {
                        let kind = "application/x-git-upload-pack-advertisement";
                        format!(
                            "200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{REFS}",
                            REFS.len()
                        )
                    },
                    |to| format!("302 Found\r\nLocation: {to}{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                );
                let has_token = head.iter().any(|line| line.to_ascii_lowercase() == LOGIN);
                log.0.lock().unwrap_or_else(PoisonError::into_inner).push(has_token);
                drop(stream.write_all(format!("HTTP/1.1 {answer}").as_bytes()));
            }
        });
        Ok((base, seen))
    }

    fn forgejo(dir: &ScratchDir, base: &str) -> Result<RepoConfig> {
        let file = dir.join("token");
        std::fs::write(&file, TOKEN)?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
        Ok(RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "o/r".into(),
            api_url: Some(base.into()),
            token_file: Some(file),
            ..RepoConfig::default()
        })
    }

    fn refused(cfg: &RepoConfig, url: &str) -> Result<String> {
        let why = git_with_auth(cfg, &["ls-remote", url], None);
        let why = why.err().context("the stub serves no refs")?;
        Ok(format!("{why:#}"))
    }

    #[test]
    fn bug_141_the_token_is_never_an_argument_and_only_goes_to_commands_that_use_the_host() -> Result<()> {
        let dir = ScratchDir::new("git-login")?;
        let cfg = forgejo(&dir, "https://git.example.com/forge")?;
        for (args, wanted) in [
            (&["fetch", "origin"][..], true),
            (&["--git-dir=.", "clone", "--bare"][..], true),
            (&["-c", "user.name=x", "merge", "--no-ff"][..], true),
            (&["rev-parse", "HEAD"][..], false),
            (&["config", "--get", "user.name"][..], false),
        ] {
            let cmd = git_command(&cfg, args)?;
            let given: Vec<_> = cmd.get_args().collect();
            assert_eq!(given, args);
            let has_token = cmd
                .get_envs()
                .any(|(_, v)| v.is_some_and(|v| v.to_string_lossy().contains(TOKEN)));
            assert_eq!(has_token, wanted, "{args:?}");
            let real = ("GIT_NO_REPLACE_OBJECTS".as_ref(), Some("1".as_ref()));
            assert!(cmd.get_envs().any(|set| set == real), "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn bug_141_the_token_goes_only_to_the_server_of_the_repo() -> Result<()> {
        let dir = ScratchDir::new("git-login")?;
        let (own, own_seen) = server(None)?;
        let (other, other_seen) = server(None)?;
        let cfg = forgejo(&dir, &own)?;
        for (url, seen, with_token) in [(&own, &own_seen, true), (&other, &other_seen, false)] {
            let why = refused(&cfg, &format!("{url}/o/r.git"))?;
            assert!(!why.contains(TOKEN), "{why}");
            let (all, logged_in) = seen.requests();
            assert!(all > 0, "{why}");
            assert_eq!(logged_in, if with_token { all } else { 0 }, "{why}");
        }
        Ok(())
    }

    #[test]
    fn bug_141_a_redirect_does_not_take_the_token_along() -> Result<()> {
        let dir = ScratchDir::new("git-login")?;
        let (other, other_seen) = server(None)?;
        let (own, own_seen) = server(Some(other))?;
        let why = refused(&forgejo(&dir, &own)?, &format!("{own}/o/r.git"))?;
        assert_eq!((own_seen.requests(), other_seen.requests()), ((1, 1), (0, 0)), "{why}");
        assert!(why.contains("`clone_url`") && !why.contains(TOKEN), "{why}");
        Ok(())
    }

    #[test]
    fn git_settings_from_the_environment_are_kept() {
        for (inherited, count, first) in [(None, "2", 0), (Some("2"), "4", 2)] {
            let env = login_env("https://git.example.com", TOKEN, inherited);
            let value = |name: &str| env.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
            assert_eq!(value("GIT_CONFIG_COUNT"), Some(count));
            let key = value(&format!("GIT_CONFIG_KEY_{first}"));
            assert_eq!(key, Some("http.https://git.example.com.extraHeader"));
            assert_eq!(env.len(), 5, "no inherited setting is replaced");
        }
    }

    #[test]
    fn only_a_web_address_has_an_origin_and_a_login_in_it_is_left_out() {
        for (url, want) in [
            ("https://git.example.com/o/r.git", Some("https://git.example.com")),
            ("HTTP://127.0.0.1:3300/o/r.git", Some("http://127.0.0.1:3300")),
            (
                "https://me:secret@git.example.com:8443/r",
                Some("https://git.example.com:8443"),
            ),
            ("ssh://git@git.example.com/o/r.git", None),
            ("git@git.example.com:o/r.git", None),
            ("/srv/git/r.git", None),
            ("https:///r.git", None),
        ] {
            assert_eq!(http_origin(url).as_deref(), want, "{url}");
        }
    }
}
