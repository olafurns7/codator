use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::env::current_env;
use codator_core::quota::ModelFamily;
use rustix::fs::OFlags;
use serde_json::Value;

use crate::native::collect_output;
use crate::usage::MAX_FRAME;

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

pub fn launch_model(
    args: &[OsString],
    account: &Account,
    runtime_default: &dyn Fn() -> Option<ModelFamily>,
) -> Option<ModelFamily> {
    if account.provider != Provider::Claude {
        return None;
    }
    let base = current_env();
    if remapped(&base) {
        return None;
    }
    match hint(args) {
        Hint::Explicit(model) => return Some(model),
        Hint::Unknown => return None,
        Hint::Implicit => {}
    }
    let cwd = std::env::current_dir().ok()?;
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(std::path::PathBuf::from);
    if project_settings(&cwd, home.as_deref())
        || [
            "/etc/claude-code/managed-settings.json",
            "/Library/Application Support/ClaudeCode/managed-settings.json",
        ]
        .iter()
        .any(|path| settings_override(Path::new(path)))
    {
        return None;
    }
    let saved = saved_model(&account.native_dir)?;
    let get = |name| {
        base.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_os_str())
            .filter(|value| !value.is_empty())
    };
    let name = get("ANTHROPIC_MODEL").or_else(|| {
        saved
            .as_deref()
            .map(std::ffi::OsStr::new)
            .or_else(|| get("ANTHROPIC_DEFAULT_MODEL"))
    });
    match name {
        Some(name) => ModelFamily::for_name(name.to_str()?),
        None => runtime_default(),
    }
}

pub fn runtime_default(native: &Path, cancel: &Cancel) -> Option<ModelFamily> {
    let output = collect_output(
        native,
        &["--version"],
        &std::env::temp_dir(),
        None,
        128,
        VERSION_TIMEOUT,
        cancel,
    )
    .ok()?;
    version_default(std::str::from_utf8(&output).ok()?)
}

fn version_default(output: &str) -> Option<ModelFamily> {
    let version = output.trim();
    let version = version.strip_suffix(" (Claude Code)").unwrap_or(version);
    let patch = version.strip_prefix("2.1.")?;
    // Claude Code 2.1.280 switched the first-party implicit default to Opus.
    if !patch.is_empty()
        && patch.bytes().all(|byte| byte.is_ascii_digit())
        && patch.parse::<i64>().ok()? >= 280
    {
        Some(ModelFamily::Opus)
    } else {
        None
    }
}

fn remapped(base: &[(OsString, OsString)]) -> bool {
    base.iter().any(|(key, _)| {
        let key = key.to_string_lossy();
        (key.starts_with("ANTHROPIC_") || key.starts_with("CLAUDE_CODE_"))
            && key.contains("MODEL")
            && key != "ANTHROPIC_MODEL"
            && key != "ANTHROPIC_DEFAULT_MODEL"
    })
}

type Settings = BTreeMap<String, Value>;

fn saved_model(profile: &Path) -> Option<Option<String>> {
    let Some(mut settings) = read_settings(&profile.join("settings.json")).ok()? else {
        return Some(None);
    };
    let model = settings.remove("model");
    if settings_change_model(&settings) {
        return None;
    }
    match model {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(name)) if name.is_empty() => Some(None),
        Some(Value::String(name)) => Some(Some(name)),
        _ => None,
    }
}

fn project_settings(cwd: &Path, home: Option<&Path>) -> bool {
    let git = Command::new("git")
        .args(["rev-parse", "--show-toplevel", "--git-common-dir"])
        .current_dir(cwd)
        .output();
    if let Ok(output) = git
        && output.status.success()
    {
        let Ok(value) = std::str::from_utf8(&output.stdout) else {
            return true;
        };
        let mut lines = value.trim().split('\n');
        let (Some(root), Some(git_dir), None) = (lines.next(), lines.next(), lines.next()) else {
            return true;
        };
        let root = Path::new(root);
        if !root.is_absolute() || settings_at(root) {
            return true;
        }
        let git_dir = cwd.join(git_dir);
        return git_dir.parent().is_some_and(settings_at);
    }
    for dir in cwd.ancestors().take_while(|&dir| Some(dir) != home) {
        if settings_at(dir) || dir.join(".git").symlink_metadata().is_ok() {
            return true;
        }
    }
    false
}

fn settings_at(dir: &Path) -> bool {
    ["settings.json", "settings.local.json"]
        .iter()
        .any(|name| settings_override(&dir.join(".claude").join(name)))
}

fn settings_override(path: &Path) -> bool {
    match read_settings(path) {
        Ok(Some(settings)) => settings_change_model(&settings),
        Ok(None) => false,
        Err(_) => true,
    }
}

fn settings_change_model(settings: &Settings) -> bool {
    settings.iter().any(|(key, value)| {
        if matches!(
            key.as_str(),
            "advisorModel" | "modelSettings" | "switchModelsOnFlag"
        ) {
            return false;
        }
        if key.to_ascii_lowercase().contains("model") {
            return true;
        }
        key == "env"
            && !value.is_null()
            && value.as_object().is_none_or(|env| {
                env.keys()
                    .any(|name| name.to_ascii_uppercase().contains("MODEL"))
            })
    })
}

fn read_settings(path: &Path) -> Result<Option<Settings>, ()> {
    // These are caller and shared files. Claude follows profile settings symlinks.
    let metadata = match path.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return match path.symlink_metadata() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                _ => Err(()),
            };
        }
        Err(_) => return Err(()),
    };
    if !metadata.is_file() || metadata.len() > MAX_FRAME as u64 {
        return Err(());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .map_err(|_| ())?;
    if !file.metadata().map_err(|_| ())?.is_file() {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FRAME as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() > MAX_FRAME {
        return Err(());
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|_| ())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Hint {
    Explicit(ModelFamily),
    Implicit,
    Unknown,
}

fn hint(args: &[OsString]) -> Hint {
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let mut rest = args.iter().map(|arg| arg.as_ref()).peekable();
    let mut model = None;
    let mut implicit = true;
    while let Some(arg) = rest.next() {
        if arg == "--" || !arg.starts_with('-') {
            if let Some(model) = model {
                return if rest.any(model_option) {
                    Hint::Unknown
                } else {
                    Hint::Explicit(model)
                };
            }
            return if implicit
                && !matches!(arg, "resume" | "continue" | "agents")
                && !rest.any(|arg| arg.starts_with('-'))
            {
                Hint::Implicit
            } else {
                Hint::Unknown
            };
        }
        let (option, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(option, value)| (option, Some(value)));
        match (option, attached) {
            ("--model", value) => {
                if model.is_some() {
                    return Hint::Unknown;
                }
                model = value
                    .or_else(|| rest.next())
                    .and_then(ModelFamily::for_name);
                if model.is_none() {
                    return Hint::Unknown;
                }
            }
            ("--resume" | "-r", None) => {
                implicit = false;
                rest.next_if(|next| !next.starts_with('-'));
            }
            ("--continue" | "-c", None) => implicit = false,
            ("--add-dir" | "--tools", None) | ("--disallowedTools" | "--disallowed-tools", _) => {
                if let Some(value) = attached {
                    if value.is_empty() || value.starts_with('-') {
                        return Hint::Unknown;
                    }
                } else if rest.next_if(|next| !next.starts_with('-')).is_none() {
                    return Hint::Unknown;
                }
                while rest.next_if(|next| !next.starts_with('-')).is_some() {}
            }
            ("--mcp-config" | "--dangerously-load-development-channels", None) => {
                if rest.next_if(|next| !next.starts_with('-')).is_none() {
                    return Hint::Unknown;
                }
            }
            ("--settings" | "--cwd" | "--plugin-dir" | "--plugin-dir-no-mcp", None) => {
                implicit = false;
                if rest.next_if(|next| *next != "--").is_none() {
                    return Hint::Unknown;
                }
            }
            ("--permission-mode" | "--effort" | "--output-format", value) => {
                if value.is_none() && rest.next_if(|next| *next != "--").is_none() {
                    return Hint::Unknown;
                }
            }
            (
                "--print"
                | "-p"
                | "--verbose"
                | "--safe-mode"
                | "--no-session-persistence"
                | "--dangerously-skip-permissions"
                | "--strict-mcp-config",
                None,
            ) => {}
            _ => return Hint::Unknown,
        }
    }
    model.map_or(
        if implicit {
            Hint::Implicit
        } else {
            Hint::Unknown
        },
        Hint::Explicit,
    )
}

fn model_option(arg: &str) -> bool {
    let option = arg.split_once('=').map_or(arg, |(option, _)| option);
    matches!(
        option,
        "--model"
            | "--fallback-model"
            | "--agent"
            | "--agents"
            | "--resume"
            | "-r"
            | "--continue"
            | "-c"
            | "--from-pr"
            | "--teleport"
    )
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::time::Instant;

    use codator_core::quota::ModelFamily::*;

    use crate::tests::{account, assert_stopped, executable, tempdir, write};

    use super::*;

    fn args(raw: &[&str]) -> Vec<OsString> {
        raw.iter().map(OsString::from).collect()
    }

    #[test]
    fn model_hints_accept_family_and_current_ids_and_preserve_ambiguity() {
        for (alias, model) in [
            ("opus", Opus),
            ("claude-opus-5", Opus),
            ("claude-opus-5-5[1m]", Opus),
            ("sonnet", Sonnet),
            ("claude-sonnet-5", Sonnet),
            ("claude-sonnet-5-5[1m]", Sonnet),
            ("haiku", Haiku),
            ("claude-haiku-5-5", Haiku),
            ("fable", Fable),
            ("claude-fable-5-1", Fable),
            ("claude-fable-5-2", Fable),
        ] {
            assert_eq!(hint(&args(&["--model", alias])), Hint::Explicit(model));
            assert_eq!(
                hint(&args(&[&format!("--model={alias}"), "prompt"])),
                Hint::Explicit(model)
            );
        }
        for raw in [
            vec!["--model"],
            vec!["--model", "--"],
            vec!["--model="],
            vec!["--model=unknown"],
            vec!["--model=opus", "--model=opus"],
            vec!["--model=opus", "--", "--model=sonnet"],
            vec!["prompt", "--model", "opus"],
            vec!["--model=opus", "prompt", "--fallback-model=sonnet"],
            vec!["--resume", "session"],
            vec!["--continue"],
            vec!["agents"],
            vec!["--agent", "a"],
            vec!["--settings", "overlay.json"],
            vec!["--cwd", "dir"],
            vec!["--plugin-dir", "x"],
            vec!["--plugin-dir-no-mcp", "x"],
            vec!["--add-dir"],
            vec!["--mcp-config", "--model=opus"],
            vec!["--disallowedTools="],
            vec!["--from-pr", "1"],
            vec!["--teleport"],
            vec!["--unrecognized"],
        ] {
            assert_eq!(hint(&args(&raw)), Hint::Unknown, "{raw:?}");
        }
        for raw in [
            vec![],
            vec!["prompt"],
            vec!["--", "prompt"],
            vec!["-p", "--verbose", "prompt"],
            vec!["--tools", "Read", "Write"],
            vec!["--disallowed-tools=Read", "Write"],
            vec!["--add-dir", "a", "b"],
            vec!["--mcp-config", "a.json"],
            vec![
                "--permission-mode=default",
                "--effort",
                "high",
                "--output-format=text",
            ],
        ] {
            assert_eq!(hint(&args(&raw)), Hint::Implicit, "{raw:?}");
        }
        assert_eq!(
            hint(&args(&["--resume", "session", "--model=opus"])),
            Hint::Explicit(Opus)
        );
        assert_eq!(
            hint(&args(&["--model=opus", "--settings", "overlay.json"])),
            Hint::Explicit(Opus)
        );
    }

    #[test]
    fn kit_launcher_flags_keep_explicit_family_unless_ambiguous() {
        for (alias, strict, push, future, weekly, eligible) in [
            ("claude-opus-5-5", true, false, false, 43.0, true),
            ("claude-opus-5-5", true, true, false, 43.0, true),
            ("claude-fable-5-2", true, true, false, 43.0, false),
            ("claude-opus-5-5", false, false, false, 77.0, true),
            ("claude-fable-5-2", false, false, false, 77.0, false),
            ("claude-opus-5-5", true, false, true, 43.0, false),
            ("claude-opus-5-5", true, true, false, 100.0, false),
        ] {
            let mut input = vec![
                "--model",
                alias,
                "--effort",
                "medium",
                "--dangerously-skip-permissions",
                "--tools",
                "Bash,Read,Edit,Write,Grep,Glob,ToolSearch,Skill,WebFetch,WebSearch",
            ];
            if strict {
                input.push("--strict-mcp-config");
            } else {
                input.extend([
                    "--disallowedTools",
                    "mcp__example__create_item",
                    "--disallowedTools",
                    "mcp__example__delete_item",
                ]);
            }
            input.extend([
                "--settings",
                r#"{"agentPushNotifEnabled":false,"disableBundledSkills":true}"#,
            ]);
            if push {
                input.extend([
                    "--mcp-config",
                    "/fixture/push.json",
                    "--dangerously-load-development-channels",
                    "server:fixture",
                ]);
            }
            if future {
                input.push("--future-flag");
            }
            let model = match hint(&args(&input)) {
                Hint::Explicit(model) => Some(model),
                Hint::Unknown => None,
                Hint::Implicit => panic!("kit launcher lost the explicit model flag"),
            };
            let payload = crate::tests::complete(weekly, 100.0);
            let quota = crate::usage::parse_quota(&payload, crate::tests::now(), model).unwrap();
            assert!(quota.known);
            assert_eq!(quota.eligible, eligible, "{input:?}");
        }
    }

    #[test]
    fn version_gate_is_conservative_and_native_invocation_is_bounded() {
        for supported in ["2.1.280 (Claude Code)\n", "2.1.281", "  2.1.900  "] {
            assert_eq!(version_default(supported), Some(Opus));
        }
        for unknown in [
            "2.1.279 (Claude Code)",
            "2.2.0 (Claude Code)",
            "2.1.+280",
            "Claude Code 2.1.280",
            "2.1.280-extra",
            "2.1.",
            "",
            "2.1.9999999999999999999999",
            "2.1.280\nnoise",
        ] {
            assert_eq!(version_default(unknown), None);
        }
        let dir = tempdir();
        let fixture = |name, script| {
            let path = dir.path().join(name);
            executable(&path, script);
            path
        };
        let supported = fixture(
            "supported",
            r#"#!/bin/sh
set -eu
[ "$#" -eq 1 ] && [ "$1" = --version ]
[ -z "${CLAUDE_CONFIG_DIR-}" ] && [ -z "${CLAUDE_SECURESTORAGE_CONFIG_DIR-}" ]
printf '%s\n' '2.1.280 (Claude Code)'
"#,
        );
        assert_eq!(runtime_default(&supported, &Cancel::new()), Some(Opus));
        let oversized = fixture(
            "oversized",
            "#!/bin/sh\nprintf '2.1.280 (Claude Code)'; printf '%0256d' 0\n",
        );
        assert_eq!(runtime_default(&oversized, &Cancel::new()), None);
        let failed = fixture("failed", "#!/bin/sh\nexit 9\n");
        assert_eq!(runtime_default(&failed, &Cancel::new()), None);
        let sleeping = fixture(
            "sleeping",
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$0.pid\"\nexec /bin/sleep 30\n",
        );
        let ready = dir.path().join("sleeping.pid");
        let cancel = Cancel::new();
        std::thread::scope(|scope| {
            let attempt = scope.spawn(|| runtime_default(&sleeping, &cancel));
            let deadline = Instant::now() + VERSION_TIMEOUT;
            let started = || ready.metadata().is_ok_and(|info| info.len() > 0);
            while !started() && !attempt.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let cancelled_at = Instant::now();
            cancel.cancel();
            assert!(started(), "the native version probe never started");
            assert_eq!(attempt.join().unwrap(), None);
            assert!(
                cancelled_at.elapsed() < Duration::from_secs(2),
                "cancellation must stop the version probe before its timeout"
            );
        });
        assert_stopped(&ready);
    }

    #[test]
    fn settings_reader_follows_profile_symlinks_and_refuses_unsafe_or_remapped_values() {
        let dir = tempdir();
        let profile = dir.path().join("profile");
        fs::create_dir(&profile).unwrap();
        let settings = profile.join("settings.json");
        assert_eq!(saved_model(&profile), Some(None));
        let target = dir.path().join("shared.json");
        symlink(&target, &settings).unwrap();
        assert_eq!(saved_model(&profile), None);
        write(
            &target,
            r#"{"model":"opus[1m]","advisorModel":"fable","modelSettings":{"opus":{}},"switchModelsOnFlag":false}"#,
            0o600,
        );
        assert_eq!(saved_model(&profile), Some(Some("opus[1m]".into())));
        for invalid in [
            r#"{"model":"opus""#,
            r#"{"model":false}"#,
            r#"{"model":"opus","env":{"ANTHROPIC_DEFAULT_OPUS_MODEL":"fable"}}"#,
            r#"{"allowedModels":["fable"]}"#,
            r#"{"env":[]}"#,
        ] {
            write(&target, invalid, 0o600);
            assert_eq!(saved_model(&profile), None, "{invalid}");
        }
        write(&target, vec![b' '; MAX_FRAME + 1], 0o600);
        assert_eq!(saved_model(&profile), None);
        fs::remove_file(&settings).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg("-m")
                .arg("600")
                .arg(&settings)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(saved_model(&profile), None);
    }

    fn git(directory: &Path, args: &[&str]) {
        let command = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(directory)
            .args(args)
            .output()
            .unwrap();
        assert!(
            command.status.success(),
            "{}",
            String::from_utf8_lossy(&command.stderr)
        );
    }

    fn scoped_model(
        dir: &Path,
        home: &Path,
        profile: &Path,
        input: &[&str],
        extra: &[(&str, &str)],
        want: &str,
        calls: &str,
    ) {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "model::tests::model_subprocess"])
            .current_dir(dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env("MODEL_FIXTURE_PROFILE", profile)
            .env("MODEL_FIXTURE_ARGS", serde_json::to_string(input).unwrap())
            .env("MODEL_FIXTURE_WANT", want)
            .env("MODEL_FIXTURE_CALLS", calls)
            .envs(extra.iter().copied())
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stdout)
        );
    }

    #[test]
    fn model_subprocess() {
        let Some(profile) = std::env::var_os("MODEL_FIXTURE_PROFILE") else {
            return;
        };
        let fixture_args: Vec<String> =
            serde_json::from_str(&std::env::var("MODEL_FIXTURE_ARGS").unwrap()).unwrap();
        let fixture_args: Vec<_> = fixture_args.into_iter().map(OsString::from).collect();
        let a = Account {
            provider: Provider::Claude,
            name: "work".into(),
            account_dir: PathBuf::from(&profile).parent().unwrap().into(),
            native_dir: profile.into(),
        };
        let count = Cell::new(0);
        let model = launch_model(&fixture_args, &a, &|| {
            count.set(count.get() + 1);
            Some(Opus)
        });
        assert_eq!(
            model.map_or("", ModelFamily::as_str),
            std::env::var("MODEL_FIXTURE_WANT").unwrap()
        );
        assert_eq!(
            count.get().to_string(),
            std::env::var("MODEL_FIXTURE_CALLS").unwrap()
        );
    }

    #[test]
    fn caller_environment_precedence_and_no_unneeded_version_checks() {
        let dir = tempdir();
        let (_, a) = account(dir.path());
        let settings = a.native_dir.join("settings.json");
        write(&settings, r#"{"model":"sonnet[1m]"}"#, 0o600);
        let check = |input: &[&str], env: &[(&str, &str)], model, calls| {
            scoped_model(
                dir.path(),
                dir.path(),
                &a.native_dir,
                input,
                env,
                model,
                calls,
            );
        };
        check(&[], &[], "sonnet", "0");
        check(&[], &[("ANTHROPIC_DEFAULT_MODEL", "fable")], "sonnet", "0");
        check(&[], &[("ANTHROPIC_MODEL", "fable")], "fable", "0");
        check(
            &["--model", "haiku"],
            &[("ANTHROPIC_MODEL", "fable")],
            "haiku",
            "0",
        );
        check(
            &["--model", "haiku"],
            &[("ANTHROPIC_DEFAULT_HAIKU_MODEL", "fable")],
            "",
            "0",
        );
        check(&["--continue"], &[], "", "0");
        fs::remove_file(&settings).unwrap();
        check(
            &[],
            &[("ANTHROPIC_DEFAULT_MODEL", "sonnet[1m]")],
            "sonnet",
            "0",
        );
        check(&[], &[("ANTHROPIC_MODEL", "unfamiliar")], "", "0");
        check(&[], &[], "opus", "1");
        for empty in ["{}", r#"{"model":null}"#] {
            write(&settings, empty, 0o600);
            check(&[], &[], "opus", "1");
        }
    }

    #[test]
    fn caller_project_settings_and_main_checkout_of_linked_worktree() {
        let home = tempdir();
        let (_, a) = account(home.path());
        let global = home.path().join(".claude");
        fs::create_dir(&global).unwrap();
        let saved = global.join("settings.json");
        write(&saved, r#"{"model":"opus[1m]"}"#, 0o600);
        symlink(&saved, a.native_dir.join("settings.json")).unwrap();
        let repo = home.path().join("project");
        fs::create_dir_all(repo.join(".claude")).unwrap();
        fs::create_dir_all(repo.join("nested/path")).unwrap();
        git(&repo, &["init", "-q"]);
        let project_file = repo.join(".claude/settings.json");
        let project_local = repo.join(".claude/settings.local.json");
        let check = |input: &[&str], model| {
            scoped_model(
                &repo.join("nested/path"),
                home.path(),
                &a.native_dir,
                input,
                &[],
                model,
                "0",
            );
        };
        write(
            &project_file,
            r#"{"permissions":{"allow":["Read"]},"hooks":{}}"#,
            0o600,
        );
        check(&[], "opus");
        write(&project_file, r#"{"model":"fable"}"#, 0o600);
        check(&[], "");
        check(&["--model", "opus"], "opus");
        write(&project_file, r#"{"permissions":{}}"#, 0o600);
        write(
            &project_local,
            r#"{"env":{"ANTHROPIC_DEFAULT_OPUS_MODEL":"fable"}}"#,
            0o600,
        );
        check(&[], "");
        let linked = home.path().join("linked");
        git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        );
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                linked.to_str().unwrap(),
            ],
        );
        scoped_model(&linked, home.path(), &a.native_dir, &[], &[], "", "0");
        let non_repo = home.path().join("without-git/deep");
        fs::create_dir_all(&non_repo).unwrap();
        scoped_model(&non_repo, home.path(), &a.native_dir, &[], &[], "opus", "0");
    }
}
