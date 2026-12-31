use crate::process::SAVED_ANSWERS;
use crate::scratch::ScratchDir;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

type Env = BTreeMap<String, String>;

#[cfg(unix)]
const CACHE: &str = "sccache";
#[cfg(unix)]
const WRAPPER_VARS: [&str; 2] = ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"];

pub struct CheckDirs {
    tmp: ScratchDir,
    tools: Option<ScratchDir>,
}

impl CheckDirs {
    pub fn paths(&self) -> Vec<PathBuf> {
        let all = std::iter::once(&self.tmp).chain(&self.tools);
        all.map(|dir| dir.to_path_buf()).collect()
    }

    /// Leaves the folders in place, for a check that goes on without Drover.
    pub fn keep(self) {
        drop(self.tmp.keep());
        drop(self.tools.map(ScratchDir::keep));
    }
}

pub fn prepare(env: &mut Env, cwd: &Path) -> io::Result<Option<CheckDirs>> {
    prepare_with(env, cwd, &|key| std::env::var(key).ok())
}

fn prepare_with(env: &mut Env, cwd: &Path, ambient: &dyn Fn(&str) -> Option<String>) -> io::Result<Option<CheckDirs>> {
    if env.contains_key("TMPDIR") {
        return Ok(None);
    }
    let tmp = ScratchDir::for_check()?;
    #[cfg(unix)]
    let tools = intercept_cache(env, cwd, ambient, &std::env::temp_dir(), || ScratchDir::new("ci-tools"))?;
    #[cfg(not(unix))]
    let (tools, _, _) = (None, cwd, ambient);
    env.insert("TMPDIR".into(), tmp.display().to_string());
    Ok(Some(CheckDirs { tmp, tools }))
}

#[cfg(unix)]
pub(crate) fn intercept_cache<T: AsRef<Path>>(
    env: &mut Env,
    cwd: &Path,
    ambient: &dyn Fn(&str) -> Option<String>,
    parent_tmp: &Path,
    make_tools: impl FnOnce() -> io::Result<T>,
) -> io::Result<Option<T>> {
    let lookup = |key: &str| env.get(key).cloned().or_else(|| ambient(key));
    let search = lookup("PATH").filter(|p| !p.is_empty());
    let mut dirs: Vec<PathBuf> = search.iter().flat_map(std::env::split_paths).collect();
    let found = dirs.iter().any(|d| may_execute(&cwd.join(d).join(CACHE)));
    let on_path = dirs
        .iter()
        .position(|d| !d.is_absolute() || may_execute(&d.join(CACHE)))
        .filter(|_| found);
    let named = WRAPPER_VARS
        .into_iter()
        .find_map(|key| Some((key, PathBuf::from(lookup(key)?))))
        .filter(|(_, program)| {
            let by_name = on_path.is_some() && program == Path::new(CACHE);
            by_name || (program.is_absolute() && program.file_name().is_some_and(|n| n == CACHE))
        });
    if on_path.is_none() && named.is_none() {
        return Ok(None);
    }
    let tools = make_tools()?;
    if let Some(at) = on_path {
        let bin = tools.as_ref().join("bin");
        dirs.insert(at, bin.clone());
        let joined = std::env::join_paths(dirs);
        if let Ok(path) = joined.map(|p| p.to_string_lossy().into_owned()) {
            std::fs::create_dir(&bin)?;
            write_shim(&bin.join(CACHE), &format!("{DROP_SHIM_DIR}exec {CACHE}"), parent_tmp)?;
            env.insert("PATH".into(), path);
        }
    }
    if let Some((key, program)) = named {
        let shim = tools.as_ref().join("wrapper").join(CACHE);
        std::fs::create_dir(tools.as_ref().join("wrapper"))?;
        write_shim(
            &shim,
            &format!("exec {}", quote(&program.display().to_string())),
            parent_tmp,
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
    std::fs::write(
        at,
        format!("#!/bin/sh\nTMPDIR={tmp}\nexport TMPDIR\nunset {SAVED_ANSWERS}\n{exec} \"$@\"\n"),
    )?;
    std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
impl CheckDirs {
    fn tmp(&self) -> &Path {
        &self.tmp
    }

    fn tools(&self) -> Option<&Path> {
        self.tools.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{login_shell, LOGIN};
    use crate::shed::lane_tmp::LaneTmp;
    use crate::test_support::script;
    use anyhow::Result;
    use std::fs;
    use std::process::Command;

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

    #[test]
    fn bug_568_a_wrapper_that_failed_once_in_a_lane_does_not_fail_the_next_check() -> Result<()> {
        let root = ScratchDir::new("saved-answers")?;
        let (down, saved) = (root.join("down"), root.join("target/.rustc_info.json"));
        for dir in [root.join("src"), root.join("target")] {
            fs::create_dir_all(dir)?;
        }
        fs::write(root.join("src/lib.rs"), "")?;
        let manifest = "[package]\nname = \"saved\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n";
        fs::write(root.join("Cargo.toml"), manifest)?;
        script(&root.join("wrapper"), "[ -e down ] && exit 2\nexec \"$@\"")?;
        let cargo = "CARGO_TARGET_DIR=$PWD/target RUSTC_WRAPPER=$PWD/wrapper cargo build --offline --quiet";
        let builds = |mut sh: Command| Ok::<_, io::Error>(sh.current_dir(&root).output()?.status.success());
        let agent = |env: &Env| {
            let mut sh = Command::new("sh");
            sh.args(["-c", cargo]).env_remove(SAVED_ANSWERS).envs(env);
            sh
        };
        let own_tmp = Env::from([("TMPDIR".into(), root.display().to_string())]);
        for given in [Env::new(), own_tmp] {
            fs::write(&down, "")?;
            let mut lane = given.clone();
            let tmp = LaneTmp::in_base(&root.join("shed.sock"), root.to_path_buf(), root.to_path_buf());
            let _held = tmp.create("lane", &root, &mut lane)?;
            assert!(!builds(agent(&lane))? && !saved.exists(), "{lane:?}");
            assert!(!builds(agent(&Env::new()))? && saved.exists());
            fs::remove_file(&down)?;
            assert!(!builds(agent(&Env::new()))?, "Cargo no longer keeps a failed answer");
            let mut check = given;
            let _dirs = prepare_with(&mut check, &root, &|_| None)?;
            assert!(builds(login_shell(LOGIN, cargo, &check))?, "{check:?}");
            fs::remove_file(&saved)?;
        }
        Ok(())
    }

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
        assert_eq!(shim, tools.map(|t| t.join("wrapper/sccache")));
        assert!(fs::read_to_string(shim.unwrap_or_default())?.contains("exec '/opt/cache/sccache' \"$@\""));
        let mut env = Env::new();
        let ambient = |key: &str| (key == "RUSTC_WRAPPER").then(|| "/opt/cache/sccache".to_string());
        let _scratch = prepare_with(&mut env, Path::new("/"), &ambient)?;
        assert!(env.get("RUSTC_WRAPPER").is_some_and(|w| w.ends_with("wrapper/sccache")));
        let original = Env::from([
            ("TMPDIR".into(), "/explicit".into()),
            ("RUSTC_WRAPPER".into(), "/a/sccache".into()),
        ]);
        let mut env = original.clone();
        assert!(prepare_with(&mut env, Path::new("/"), &none)?.is_none());
        assert_eq!(env, original);
        Ok(())
    }

    #[test]
    fn check_tools_live_outside_the_scratch_and_go_with_it() -> Result<()> {
        let owner = ScratchDir::new("free-scratch")?;
        fs::create_dir(owner.join("cache-bin"))?;
        script(&owner.join("cache-bin").join(CACHE), "echo cache")?;
        let path = format!("{}:/usr/bin:/bin", owner.join("cache-bin").display());
        let mut env = Env::from([
            ("PATH".into(), path),
            (
                "RUSTC_WRAPPER".into(),
                owner.join("cache-bin").join(CACHE).display().to_string(),
            ),
        ]);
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

    #[test]
    fn the_shim_goes_before_every_path_entry() -> Result<()> {
        let owner = ScratchDir::new("path-shim")?;
        let cache_bin = owner.join("cache-bin");
        fs::create_dir(&cache_bin)?;
        script(&cache_bin.join(CACHE), "echo host-cache")?;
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
        Ok(())
    }
}
