//! A check owns its scratch space. The compiler cache server can outlive many checks.
//!
//! Drover never changes which compiler wrapper Cargo selects, so a nested project keeps its own. It only intercepts
//! `sccache` where Cargo already runs it: by name through `PATH`, or as an absolute path in a wrapper variable, which
//! Cargo applies over every project's configuration anyway.
use crate::scratch::ScratchDir;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

type Env = BTreeMap<String, String>;

#[cfg(unix)]
const CACHE: &str = "sccache";
/// In Cargo's order: the first one set decides, and an empty value turns the wrapper off.
#[cfg(unix)]
const WRAPPER_VARS: [&str; 2] = ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"];

/// Directories a check owns for its lifetime. `TMPDIR` is the check's alone: generated executables live in `tools`,
/// so a check may create or clean anything under its temporary directory without touching them.
pub(super) struct CheckDirs {
    _tmp: ScratchDir,
    _tools: Option<ScratchDir>,
}

#[cfg(test)]
#[allow(
    clippy::used_underscore_binding,
    reason = "production only holds these to drop them with the check"
)]
impl CheckDirs {
    fn tmp(&self) -> &Path {
        &self._tmp
    }

    fn tools(&self) -> Option<&Path> {
        self._tools.as_deref()
    }
}

/// Restore the launcher's temporary directory on every cache invocation. Merely warming the
/// server before the check leaves a race when it times out or restarts during a long build.
/// `cwd` is where the check starts, which is what a relative `PATH` entry resolves against.
pub(super) fn prepare(env: &mut Env, cwd: &Path) -> io::Result<Option<CheckDirs>> {
    prepare_with(env, cwd, &|key| std::env::var(key).ok())
}

fn prepare_with(env: &mut Env, cwd: &Path, ambient: &dyn Fn(&str) -> Option<String>) -> io::Result<Option<CheckDirs>> {
    if env.contains_key("TMPDIR") {
        return Ok(None);
    }
    let tmp = ScratchDir::for_check()?;
    #[cfg(unix)]
    let tools = intercept_cache(env, cwd, ambient)?;
    #[cfg(not(unix))]
    let (tools, _, _) = (None, cwd, ambient);
    env.insert("TMPDIR".into(), tmp.display().to_string());
    Ok(Some(CheckDirs {
        _tmp: tmp,
        _tools: tools,
    }))
}

#[cfg(unix)]
fn intercept_cache(
    env: &mut Env,
    cwd: &Path,
    ambient: &dyn Fn(&str) -> Option<String>,
) -> io::Result<Option<ScratchDir>> {
    let lookup = |key: &str| env.get(key).cloned().or_else(|| ambient(key));
    let parent_tmp = std::env::temp_dir();
    // An unset or empty `PATH` leaves the shell's own default search, which has nothing to shadow.
    let search = lookup("PATH").filter(|p| !p.is_empty());
    let mut dirs: Vec<PathBuf> = search.iter().flat_map(std::env::split_paths).collect();
    // Mode bits cannot tell whether this user may run a candidate, so this only finds the earliest one that might run.
    // A relative or empty entry resolves against whatever directory the check is in when it runs the cache, so the
    // shim must come before it too. The shim drops only itself from the `PATH` it is called with and lets the shell
    // search the rest, which skips any candidate the kernel refuses and keeps directories the check added since.
    // Without any candidate there is no shim, so a check probing for an optional cache still sees it missing.
    let found = dirs.iter().any(|d| may_execute(&cwd.join(d).join(CACHE)));
    let on_path = dirs
        .iter()
        .position(|d| !d.is_absolute() || may_execute(&d.join(CACHE)))
        .filter(|_| found);
    let named = WRAPPER_VARS
        .into_iter()
        .find_map(|key| Some((key, PathBuf::from(lookup(key)?))))
        .filter(|(_, program)| program.is_absolute() && program.file_name().is_some_and(|n| n == CACHE));
    if on_path.is_none() && named.is_none() {
        return Ok(None);
    }
    let tools = ScratchDir::new("ci-tools")?;
    if let Some(at) = on_path {
        // Every other entry, relative or empty, keeps its place, so earlier entries still win and later tools stay
        // reachable.
        let bin = tools.join("bin");
        dirs.insert(at, bin.clone());
        let joined = std::env::join_paths(dirs);
        if let Ok(path) = joined.map(|p| p.to_string_lossy().into_owned()) {
            std::fs::create_dir(&bin)?;
            write_shim(&bin.join(CACHE), &format!("{DROP_SHIM_DIR}exec {CACHE}"), &parent_tmp)?;
            env.insert("PATH".into(), path);
        }
    }
    if let Some((key, program)) = named {
        let shim = tools.join("compiler-cache");
        write_shim(
            &shim,
            &format!("exec {}", quote(&program.display().to_string())),
            &parent_tmp,
        )?;
        env.insert(key.into(), shim.display().to_string());
    }
    Ok(Some(tools))
}

#[cfg(unix)]
fn may_execute(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Shell that removes every entry whose `sccache` is this shim (`$0`) from the current `PATH`, keeping the others,
/// empty ones included, in order. It compares files, not spellings, so an entry that reaches the shim through a
/// directory alias, a canonicalized path (macOS `/tmp` is `/private/tmp`), a direct symlink, or an empty entry while
/// in the shim's directory cannot make the shim run itself forever. Its own names are unset again so the cache sees
/// the caller's environment.
#[cfg(unix)]
const DROP_SHIM_DIR: &str = r#"_drover_rest="$PATH:"
_drover_kept=
_drover_first=1
while [ -n "$_drover_rest" ]; do
  _drover_entry=${_drover_rest%%:*}
  _drover_rest=${_drover_rest#*:}
  [ "${_drover_entry:-.}/sccache" -ef "$0" ] && continue
  if [ -n "$_drover_first" ]; then _drover_kept=$_drover_entry; _drover_first=
  else _drover_kept=$_drover_kept:$_drover_entry; fi
done
PATH=$_drover_kept
export PATH
unset _drover_rest _drover_kept _drover_first _drover_entry
"#;

#[cfg(unix)]
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(unix)]
fn write_shim(at: &Path, exec: &str, tmp: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = quote(&tmp.display().to_string());
    std::fs::write(at, format!("#!/bin/sh\nTMPDIR={tmp}\nexport TMPDIR\n{exec} \"$@\"\n"))?;
    std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::{run_check_command, run_shell_command};
    use anyhow::Result;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn script(at: &Path, body: &str) -> Result<()> {
        fs::write(at, format!("#!/bin/sh\n{body}\n"))?;
        fs::set_permissions(at, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    /// Every variable the check reads is set here, so the launcher's own wrapper cannot change the outcome.
    #[test]
    fn cache_restarts_keep_a_live_temp_root_after_failed_and_successful_checks() -> Result<()> {
        let owner = ScratchDir::new("cache-owner")?;
        let bin = owner.join("bin with spaces");
        fs::create_dir(&bin)?;
        let cache = bin.join(CACHE);
        script(
            &cache,
            "[ \"$1\" = 'one argument' ] || exit 4\n(printf '%s' \"$TMPDIR\" > server-root) & wait",
        )?;
        let by_name = Env::from([
            ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
            ("RUSTC_WRAPPER".into(), CACHE.into()),
        ]);
        let by_path = Env::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("RUSTC_WRAPPER".into(), cache.display().to_string()),
        ]);
        for (code, env) in [(0, by_name), (1, by_path)] {
            let cmd = format!(r#"echo "$TMPDIR"; $RUSTC_WRAPPER 'one argument' || exit 4; exit {code}"#);
            let (ok, out) = run_check_command(&owner, &cmd, &env)?;
            assert_eq!(ok, code == 0, "{out}");
            let server = PathBuf::from(fs::read_to_string(owner.join("server-root"))?);
            assert_eq!(server, std::env::temp_dir());
            assert!(server.is_dir());
            assert!(!Path::new(out.trim()).exists());
            fs::remove_file(owner.join("server-root"))?;
        }
        Ok(())
    }

    /// The host configures `sccache` for every project, and a nested project picks its own wrapper.
    #[test]
    fn nested_project_keeps_its_own_cargo_wrapper() -> Result<()> {
        let root = ScratchDir::new("nested-wrapper")?;
        let host_bin = root.join("host");
        let home = root.join("cargo-home");
        let project = root.join("project");
        for dir in [&host_bin, &home, &project.join("src"), &project.join(".cargo")] {
            fs::create_dir_all(dir)?;
        }
        let record = |name: &str| format!("echo {name} >> '{}'\nexec \"$@\"", root.join("used").display());
        script(&host_bin.join(CACHE), &record("host"))?;
        script(&root.join("own-wrapper"), &record("nested"))?;
        let wrapper = |path: &Path| format!("[build]\nrustc-wrapper = '{}'\n", path.display());
        fs::write(home.join("config.toml"), wrapper(&host_bin.join(CACHE)))?;
        fs::write(project.join(".cargo/config.toml"), wrapper(&root.join("own-wrapper")))?;
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"nested\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        fs::write(project.join("src/lib.rs"), "")?;
        let path = format!("{}:{}", host_bin.display(), std::env::var("PATH").unwrap_or_default());
        let mut env = Env::from([
            ("CARGO_HOME".into(), home.display().to_string()),
            ("CARGO_TARGET_DIR".into(), root.join("target").display().to_string()),
            ("PATH".into(), path),
        ]);
        let _scratch = prepare_with(&mut env, &root, &|_| None)?;
        assert!(WRAPPER_VARS.iter().all(|key| !env.contains_key(*key)), "{env:?}");
        let out = Command::new("cargo")
            .args(["build", "--offline", "--quiet"])
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .envs(&env)
            .current_dir(&project)
            .output()?;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let used = fs::read_to_string(root.join("used"))?;
        assert!(used.lines().all(|line| line == "nested") && !used.is_empty(), "{used}");
        Ok(())
    }

    /// A cache found through a relative entry still gets the launcher's temporary directory, and a directory the check
    /// prepends after preparation stays on the `PATH` the cache passes to the compiler.
    #[test]
    fn shim_covers_relative_entries_and_keeps_runtime_path_changes() -> Result<()> {
        let owner = ScratchDir::new("runtime-path")?;
        for dir in ["bin", "extra"] {
            fs::create_dir(owner.join(dir))?;
        }
        script(&owner.join("bin").join(CACHE), "echo \"cache $TMPDIR\"\nexec \"$@\"")?;
        script(&owner.join("extra/review-compiler"), "echo compiler-ok")?;
        let parent = std::env::temp_dir().display().to_string();
        for path in [
            format!("{}:/usr/bin:/bin", owner.join("bin").display()),
            "bin:/usr/bin:/bin".into(),
        ] {
            let env = Env::from([("PATH".into(), path)]);
            let cmd = r#"export PATH="$PWD/extra:$PATH"; sccache review-compiler"#;
            let (ok, out) = run_check_command(&owner, cmd, &env)?;
            assert!(ok, "{out}");
            assert_eq!(
                out.lines().collect::<Vec<_>>(),
                [format!("cache {parent}").as_str(), "compiler-ok"]
            );
        }
        Ok(())
    }

    /// Relative and empty `PATH` entries keep their place, and an earlier `sccache` still wins over the shim.
    #[test]
    fn shim_keeps_every_path_entry_and_its_precedence() -> Result<()> {
        let owner = ScratchDir::new("path-order")?;
        let cache_bin = owner.join("cache-bin");
        for dir in ["tools", "local", "cache-bin"] {
            fs::create_dir(owner.join(dir))?;
        }
        script(&owner.join("tools/local-command"), "echo tool")?;
        script(&owner.join("local").join(CACHE), "echo local-cache")?;
        script(&cache_bin.join(CACHE), "echo host-cache")?;
        script(&owner.join("cwd-command"), "echo cwd")?;
        let tail = format!("{}:/usr/bin:/bin", cache_bin.display());
        let original = Env::from([("PATH".into(), format!("tools::{tail}"))]);
        let mut env = original.clone();
        let scratch = prepare_with(&mut env, &owner, &|_| None)?;
        let shim = scratch
            .as_ref()
            .and_then(CheckDirs::tools)
            .map_or_else(String::new, |t| t.join("bin").display().to_string());
        assert_eq!(env.get("PATH"), Some(&format!("{shim}:tools::{tail}")));
        drop(scratch);
        let cmd = "local-command && cwd-command && sccache";
        let (ok, out) = run_check_command(&owner, cmd, &original)?;
        assert!(ok, "{out}");
        assert_eq!(
            out.split_whitespace().collect::<Vec<_>>(),
            ["tool", "cwd", "host-cache"]
        );
        let earlier = Env::from([("PATH".into(), format!("local:{tail}"))]);
        let (ok, out) = run_check_command(&owner, "sccache", &earlier)?;
        assert!(ok && out.trim() == "local-cache", "{out}");
        Ok(())
    }

    /// The shell skips a candidate this user cannot run, even when another user's execute bit is set. So does the shim.
    #[test]
    fn shim_skips_a_cache_this_user_cannot_execute() -> Result<()> {
        let owner = ScratchDir::new("unrunnable")?;
        for dir in ["first", "second"] {
            fs::create_dir(owner.join(dir))?;
        }
        script(&owner.join("first").join(CACHE), "echo first")?;
        fs::set_permissions(owner.join("first").join(CACHE), fs::Permissions::from_mode(0o601))?;
        script(&owner.join("second").join(CACHE), "echo second")?;
        let path = format!("{0}/first:{0}/second:/usr/bin:/bin", owner.display());
        let env = Env::from([("PATH".into(), path)]);
        let (ok, plain, _) = run_shell_command(&owner, CACHE, &env, None)?;
        assert!(ok && plain.trim() == "second", "{plain}");
        let (ok, out) = run_check_command(&owner, CACHE, &env)?;
        assert!(ok && out.trim() == "second", "{out}");
        Ok(())
    }

    /// Generated executables live outside the check's temporary directory, which the check may fill or wipe.
    #[test]
    fn check_scratch_stays_free_for_the_check() -> Result<()> {
        let owner = ScratchDir::new("free-scratch")?;
        fs::create_dir(owner.join("cache-bin"))?;
        script(&owner.join("cache-bin").join(CACHE), "echo cache")?;
        let path = format!("{}:/usr/bin:/bin", owner.join("cache-bin").display());
        let env = Env::from([
            ("PATH".into(), path),
            (
                "RUSTC_WRAPPER".into(),
                owner.join("cache-bin").join(CACHE).display().to_string(),
            ),
        ]);
        let cmd = r#"[ -z "$(ls -A "$TMPDIR")" ] || exit 3
            mkdir "$TMPDIR/bin" && : > "$TMPDIR/compiler-cache" || exit 4
            rm -rf "$TMPDIR"/* && sccache && "$RUSTC_WRAPPER""#;
        let (ok, out) = run_check_command(&owner, cmd, &env)?;
        assert!(ok, "{out}");
        assert_eq!(out.split_whitespace().collect::<Vec<_>>(), ["cache", "cache"]);
        let mut env = env;
        let dirs = prepare_with(&mut env, &owner, &|_| None)?;
        let tmp = dirs.as_ref().map(|d| d.tmp().to_path_buf());
        let tools = dirs.as_ref().and_then(CheckDirs::tools).map(Path::to_path_buf);
        assert!(
            tmp.is_some_and(|tmp| tools.as_ref().is_some_and(|t| !t.starts_with(&tmp))),
            "{tools:?}"
        );
        drop(dirs);
        assert!(tools.is_none_or(|t| !t.exists()));
        Ok(())
    }

    /// A tool that rewrites `PATH` entries, as canonicalizing does to macOS `/tmp`, or links to the shim directly,
    /// still lets the shim find the real cache instead of running itself forever.
    #[test]
    fn shim_drops_itself_when_reached_through_another_path() -> Result<()> {
        let owner = ScratchDir::new("alias-path")?;
        fs::create_dir(owner.join("cache-bin"))?;
        script(&owner.join("cache-bin").join(CACHE), "echo real-cache")?;
        let mut env = Env::from([(
            "PATH".into(),
            format!("{}:/usr/bin:/bin", owner.join("cache-bin").display()),
        )]);
        let dirs = prepare_with(&mut env, &owner, &|_| None)?;
        let tools = dirs.as_ref().and_then(CheckDirs::tools).map(Path::to_path_buf);
        let tools = tools.ok_or_else(|| anyhow::anyhow!("no shim for {env:?}"))?;
        let alias = owner.join("alias");
        std::os::unix::fs::symlink(&tools, &alias)?;
        let shim = tools.join("bin").display().to_string();
        let path = env.get("PATH").cloned().unwrap_or_default();
        let linked = owner.join("linked");
        fs::create_dir(&linked)?;
        std::os::unix::fs::symlink(tools.join("bin").join(CACHE), linked.join(CACHE))?;
        let aliased = path.replacen(&shim, &alias.join("bin").display().to_string(), 1);
        assert_ne!(aliased, path);
        let aliased = format!("{}:{aliased}", linked.display());
        let child = Command::new("/bin/sh")
            .args(["-c", CACHE])
            .env("PATH", &aliased)
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        // `exec` keeps the process id, so a looping shim is still this child.
        let pid = child.id().to_string();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(child.wait_with_output()));
        let Ok(out) = finished.recv_timeout(std::time::Duration::from_secs(10)) else {
            Command::new("kill").args(["-9", &pid]).status()?;
            anyhow::bail!("shim kept running itself through {aliased}");
        };
        let out = out?;
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "real-cache");
        Ok(())
    }

    /// With no cache anywhere on `PATH`, a relative entry does not add a shim, so an optional-tool probe still falls
    /// back. A cache the relative entry does reach from the check's directory still gets one.
    #[test]
    fn relative_entry_without_a_cache_adds_no_shim() -> Result<()> {
        let owner = ScratchDir::new("absent-cache")?;
        fs::create_dir(owner.join("empty"))?;
        let original = Env::from([("PATH".into(), format!("bin:{}", owner.join("empty").display()))]);
        let mut env = original.clone();
        let dirs = prepare_with(&mut env, &owner, &|_| None)?;
        assert!(dirs.as_ref().and_then(CheckDirs::tools).is_none());
        env.remove("TMPDIR");
        assert_eq!(env, original);
        let probe = "if command -v sccache >/dev/null; then echo found; else echo fallback; fi";
        let out = Command::new("/bin/sh")
            .args(["-c", probe])
            .env("PATH", &original["PATH"])
            .current_dir(&owner)
            .output()?;
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "fallback");
        fs::create_dir(owner.join("bin"))?;
        script(&owner.join("bin").join(CACHE), "echo cache")?;
        let mut env = original;
        let dirs = prepare_with(&mut env, &owner, &|_| None)?;
        assert!(dirs.as_ref().and_then(CheckDirs::tools).is_some(), "{env:?}");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn nested_test_server_can_bind_its_socket() -> Result<()> {
        let scratch = ScratchDir::for_check()?;
        let nested = scratch.canonicalize()?.join("shed-machines-12345/remote");
        fs::create_dir_all(&nested)?;
        let _server = std::os::unix::net::UnixListener::bind(nested.join("shed.sock"))?;
        Ok(())
    }

    #[test]
    fn only_an_effective_absolute_cache_variable_is_replaced() -> Result<()> {
        let none = |_: &str| None;
        let untouched = [
            Env::from([("RUSTC_WRAPPER".into(), "custom".into())]),
            Env::from([("RUSTC_WRAPPER".into(), "./sccache".into())]),
            Env::from([
                ("RUSTC_WRAPPER".into(), String::new()),
                ("CARGO_BUILD_RUSTC_WRAPPER".into(), "/opt/cache/sccache".into()),
            ]),
        ];
        for original in untouched {
            let mut env = original.clone();
            assert!(prepare_with(&mut env, Path::new("/"), &none)?.is_some());
            env.remove("TMPDIR");
            assert_eq!(env, original);
        }
        let mut env = Env::from([("CARGO_BUILD_RUSTC_WRAPPER".into(), "/opt/cache/sccache".into())]);
        let scratch = prepare_with(&mut env, Path::new("/"), &none)?;
        let shim = env.get("CARGO_BUILD_RUSTC_WRAPPER").map(PathBuf::from);
        let tools = scratch.as_ref().and_then(CheckDirs::tools);
        assert_eq!(shim, tools.map(|t| t.join("compiler-cache")));
        assert!(fs::read_to_string(shim.unwrap_or_default())?.contains("exec '/opt/cache/sccache' \"$@\""));
        let mut env = Env::new();
        let ambient = |key: &str| (key == "RUSTC_WRAPPER").then(|| "/opt/cache/sccache".to_string());
        let _scratch = prepare_with(&mut env, Path::new("/"), &ambient)?;
        assert!(env.get("RUSTC_WRAPPER").is_some_and(|w| w.ends_with("compiler-cache")));
        let original = Env::from([
            ("TMPDIR".into(), "/explicit".into()),
            ("RUSTC_WRAPPER".into(), "/a/sccache".into()),
        ]);
        let mut env = original.clone();
        assert!(prepare_with(&mut env, Path::new("/"), &none)?.is_none());
        assert_eq!(env, original);
        Ok(())
    }
}
