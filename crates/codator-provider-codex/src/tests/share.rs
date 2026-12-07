use super::*;
use crate::test_support::{backups, config_editor, fixture, read, set_mtime, write};
use std::io::sink;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn run(store: &Store, provider: Provider, home: &Path) -> Vec<u8> {
    let mut output = Vec::new();
    share_at(store, provider, home, &mut output, &Cancel::new(), || {
        Err("unexpected native config process".into())
    })
    .unwrap();
    output
}

#[test]
fn config_links_seed_newest_merge_missing_and_keep_conflicts() {
    let (dir, store, accounts) = fixture(Provider::Claude, &["alpha", "beta", "gamma"]);
    let shared = dir.path().join(".claude");
    let [alpha, beta, gamma] = std::array::from_fn(|i| &accounts[i].native_dir);
    let unchanged = [".credentials.json", ".claude.json"];
    for account in &accounts {
        for name in unchanged {
            write(&account.native_dir.join(name), &account.name);
        }
    }
    write(
        &alpha.join("settings.json"),
        r#"{"model":"opus","env":{"A":"&&"},"large":123456789012345678901234567890}"#,
    );
    write(&beta.join("settings.json"), r#"{"model":"sonnet"}"#);
    set_mtime(
        &alpha.join("settings.json"),
        SystemTime::now() - Duration::from_secs(3600),
    );
    for (profile, skill) in [(alpha, "a"), (beta, "b")] {
        write(&profile.join(format!("skills/{skill}/SKILL.md")), skill);
        write(&profile.join("skills/same/SKILL.md"), "same");
    }
    write(&shared.join("agents/x.md"), "shared");
    write(&alpha.join("agents/x.md"), "profile");
    write(&alpha.join("agents/y.md"), "only alpha");
    write(&shared.join("CLAUDE.md"), "rules");
    write(&gamma.join("CLAUDE.md"), "rules");
    let custom = dir.path().join("custom-keybindings.json");
    write(&custom, "[]");
    symlink(&custom, beta.join("keybindings.json")).unwrap();
    let output = String::from_utf8(run(&store, Provider::Claude, dir.path())).unwrap();
    for account in &accounts {
        for item in ["settings.json", "agents", "skills", "CLAUDE.md"] {
            assert_eq!(
                fs::read_link(account.native_dir.join(item)).unwrap(),
                shared.join(item)
            );
        }
        for item in unchanged {
            let path = account.native_dir.join(item);
            assert!(fs::symlink_metadata(&path).unwrap().is_file());
            assert_eq!(read(&path), account.name);
        }
    }
    let settings = read(&gamma.join("settings.json"));
    assert!(settings.contains(r#""A": "&&""#));
    assert!(settings.contains(r#""model": "sonnet""#));
    assert!(settings.contains("123456789012345678901234567890"));
    for skill in ["a", "b", "same"] {
        assert_eq!(
            read(&shared.join(format!("skills/{skill}/SKILL.md"))),
            skill
        );
    }
    assert_eq!(read(&shared.join("agents/y.md")), "only alpha");
    assert_eq!(read(&shared.join("agents/x.md")), "shared");
    let kept = backups(alpha, "agents");
    assert_eq!(kept.len(), 1);
    assert_eq!(read(&kept[0].join("x.md")), "profile");
    assert_eq!(backups(alpha, "settings.json").len(), 1);
    assert!(backups(beta, "settings.json").is_empty());
    assert_eq!(
        fs::read_link(beta.join("keybindings.json")).unwrap(),
        custom
    );
    assert!(output.contains("moved claude account beta's settings.json"));
    assert!(output.contains("merged claude account alpha's settings.json"));
    assert!(output.contains("claude account alpha now uses the shared"));
    write(&alpha.join("settings.json"), r#"{"model":"haiku"}"#);
    assert_eq!(read(&gamma.join("settings.json")), r#"{"model":"haiku"}"#);
    assert!(run(&store, Provider::Claude, dir.path()).is_empty());
    let delta = store.ensure_account(Provider::Claude, "delta").unwrap();
    run(&store, Provider::Claude, dir.path());
    assert_eq!(
        read(&delta.native_dir.join("settings.json")),
        r#"{"model":"haiku"}"#
    );
}

#[test]
fn native_merges_codex_hook_trust_and_refuses_account_restricting_config() {
    let (dir, store, accounts) = fixture(Provider::Codex, &["one", "two", "three"]);
    let native = config_editor(dir.path());
    let shared = dir.path().join(".codex/config.toml");
    let trust = |home: &Path| json!({"state":{format!("{}/hooks.json:stop:0:0", home.display()):{"trusted_hash":"sha256:same"}}});
    write(&shared, json!({"model":"plain","mcp_oauth_credentials_store":"keyring","hooks":trust(&dir.path().join(".codex"))}).to_string());
    for account in &accounts[..2] {
        write(
            &account.native_dir.join("config.toml"),
            json!({
                "model": account.name,
                "hooks": trust(&account.native_dir),
                "projects": {format!("/work/{}", account.name):{"trust_level":"trusted"}}
            })
            .to_string(),
        );
    }
    let restricted = r#"{"model":"three","forced_chatgpt_workspace_id":"workspace"}"#;
    let third = accounts[2].native_dir.join("config.toml");
    write(&third, restricted);
    let mut out = Vec::new();
    share_at(
        &store,
        Provider::Codex,
        dir.path(),
        &mut out,
        &Cancel::new(),
        || Ok(native.clone()),
    )
    .unwrap();
    let configuration: Value = serde_json::from_str(&read(&shared)).unwrap();
    assert_eq!(configuration["model"], "plain");
    assert_eq!(
        configuration["hooks"]["state"].as_object().unwrap().len(),
        3
    );
    assert_eq!(configuration["projects"].as_object().unwrap().len(), 2);
    let text = String::from_utf8(out).unwrap();
    for account in &accounts[..2] {
        assert_eq!(
            fs::read_link(account.native_dir.join("config.toml")).unwrap(),
            shared
        );
        let kept = backups(&account.native_dir, "config.toml");
        assert_eq!(kept.len(), 1);
        assert!(read(&kept[0]).contains(&format!(r#""model":"{}""#, account.name)));
        assert!(text.contains(&format!(
            "merged codex account {}'s config.toml",
            account.name
        )));
        fs::remove_file(account.native_dir.join("config.toml")).unwrap();
    }
    assert_eq!(read(&third), restricted);
    for setting in [restricted, r#"{"forced_login_method":"chatgpt"}"#] {
        write(&shared, setting);
        let outcome = share_at(
            &store,
            Provider::Codex,
            dir.path(),
            &mut sink(),
            &Cancel::new(),
            || Ok(native.clone()),
        );
        assert!(outcome.unwrap_err().contains("restricts login"));
        assert!(!accounts[0].native_dir.join("config.toml").exists());
    }
}

#[test]
fn codex_shares_bundled_components_without_touching_account_plugin_state() {
    let (dir, store, accounts) = fixture(Provider::Codex, &["alpha", "beta", "gamma"]);
    let shared = dir.path().join(".codex");
    let components = [
        (
            "plugins/cache/openai-bundled",
            "computer-use/1.0.0/.codex-plugin/plugin.json",
        ),
        (
            ".tmp/bundled-marketplaces",
            "openai-bundled/.agents/plugins/marketplace.json",
        ),
        ("computer-use", "config.json"),
    ];
    for (part, file) in components {
        write(&shared.join(part).join(file), file);
    }
    let private = [
        "plugins/cache/openai-curated-remote/gmail/.codex-remote-plugin-install.json",
        "plugins/data/computer-use-openai-bundled/state",
    ];
    for item in private {
        write(&accounts[0].native_dir.join(item), item);
    }
    symlink(
        shared.join("plugins"),
        accounts[1].native_dir.join("plugins"),
    )
    .unwrap();
    assert!(run(&store, Provider::Codex, dir.path()).is_empty());
    for account in &accounts {
        for (part, file) in components {
            if account.name != "beta" || !part.starts_with("plugins/") {
                assert_eq!(
                    fs::read_link(account.native_dir.join(part)).unwrap(),
                    shared.join(part)
                );
            }
            assert_eq!(read(&account.native_dir.join(part).join(file)), file);
        }
    }
    assert_eq!(
        fs::read_link(accounts[1].native_dir.join("plugins")).unwrap(),
        shared.join("plugins")
    );
    for item in private {
        assert_eq!(read(&accounts[0].native_dir.join(item)), item);
        assert!(!shared.join(item).exists());
    }
}

#[test]
fn session_transcripts_are_visible_across_profiles_and_conflicting_copies_are_backed_up() {
    let (dir, store, claude) = fixture(Provider::Claude, &["alpha", "beta"]);
    let shared = dir.path().join(".claude/projects");
    write(&shared.join("slug/existing.jsonl"), "existing");
    for account in &claude {
        let own = account.native_dir.join("projects");
        write(
            &own.join(format!("slug/{}.jsonl", account.name)),
            &account.name,
        );
        write(&own.join("slug/conflict.jsonl"), &account.name);
    }
    set_mtime(
        &claude[0].native_dir.join("projects"),
        SystemTime::now() - Duration::from_secs(7200),
    );
    run(&store, Provider::Claude, dir.path());
    for account in &claude {
        let own = account.native_dir.join("projects");
        assert_eq!(fs::read_link(&own).unwrap(), shared);
        for id in ["alpha", "beta", "existing"] {
            assert_eq!(read(&own.join(format!("slug/{id}.jsonl"))), id);
        }
        assert_eq!(read(&own.join("slug/conflict.jsonl")), "beta");
    }
    let alpha = backups(&claude[0].native_dir, "projects");
    assert_eq!(alpha.len(), 1);
    assert_eq!(read(&alpha[0].join("slug/conflict.jsonl")), "alpha");
    let codex: Vec<_> = ["alpha", "beta"]
        .map(|name| store.ensure_account(Provider::Codex, name).unwrap())
        .into();
    for account in &codex {
        write(
            &account
                .native_dir
                .join(format!("sessions/2026/09/30/{}.jsonl", account.name)),
            &account.name,
        );
    }
    write(
        &codex[0].native_dir.join("archived_sessions/archived.jsonl"),
        "archived",
    );
    run(&store, Provider::Codex, dir.path());
    for account in &codex {
        for item in ["sessions", "archived_sessions"] {
            assert_eq!(
                fs::read_link(account.native_dir.join(item)).unwrap(),
                dir.path().join(".codex").join(item)
            );
        }
        for id in ["alpha", "beta"] {
            assert_eq!(
                read(
                    &account
                        .native_dir
                        .join(format!("sessions/2026/09/30/{id}.jsonl"))
                ),
                id
            );
        }
        assert_eq!(
            read(&account.native_dir.join("archived_sessions/archived.jsonl")),
            "archived"
        );
    }
}

#[test]
fn transcript_appends_survive_the_profile_directory_swap() {
    for seed in [false, true] {
        let (dir, store, accounts) = fixture(Provider::Claude, &["alpha"]);
        let profile = accounts[0].native_dir.join("projects");
        let shared = dir.path().join(".claude/projects");
        if !seed {
            write(&shared.join("slug/other.jsonl"), "other");
        }
        for i in 0..1000 {
            write(&profile.join(format!("slug/z{i:04}.jsonl")), "existing");
        }
        let live = profile.join("slug/live.jsonl");
        write(&live, "0\n");
        let done = AtomicBool::new(false);
        let (ready, started) = std::sync::mpsc::channel();
        let wanted = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut lines = vec!["0".to_owned()];
                let mut ready = Some(ready);
                for i in 1.. {
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Ok(mut file) = OpenOptions::new().append(true).create(true).open(&live)
                        && writeln!(file, "{i}").is_ok()
                    {
                        lines.push(i.to_string());
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(());
                        }
                    }
                    std::thread::sleep(Duration::from_micros(100));
                }
                lines
            });
            started.recv_timeout(Duration::from_secs(2)).unwrap();
            let result = share_at(
                &store,
                Provider::Claude,
                dir.path(),
                &mut sink(),
                &Cancel::new(),
                || unreachable!(),
            );
            done.store(true, Ordering::Relaxed);
            result.unwrap();
            worker.join().unwrap()
        });
        run(&store, Provider::Claude, dir.path());
        assert_eq!(fs::read_link(&profile).unwrap(), shared);
        assert_eq!(
            read(&shared.join("slug/live.jsonl"))
                .lines()
                .collect::<Vec<_>>(),
            wanted
        );
        assert!(backups(&accounts[0].native_dir, "projects").is_empty());
    }
}

#[test]
fn memory_indexes_merge_unique_lines_and_keep_originals() {
    let (dir, store, accounts) = fixture(Provider::Claude, &["alpha", "beta"]);
    let shared = dir.path().join(".claude/projects/slug/memory");
    write(&shared.join("MEMORY.md"), "- [Common](common.md) — common");
    write(&shared.join("common.md"), "common");
    for account in &accounts {
        let memory = account.native_dir.join("projects/slug/memory");
        let name = &account.name;
        write(
            &memory.join("MEMORY.md"),
            format!("- [Common](common.md) — common\n- [{name}]({name}.md) — {name}\n"),
        );
        write(&memory.join(format!("{name}.md")), name);
    }
    run(&store, Provider::Claude, dir.path());
    let contents = read(&shared.join("MEMORY.md"));
    for name in ["Common", "alpha", "beta"] {
        assert_eq!(contents.matches(&format!("- [{name}]")).count(), 1);
    }
    for account in &accounts {
        assert_eq!(
            read(&shared.join(format!("{}.md", account.name))),
            account.name
        );
        let kept = backups(&account.native_dir, "projects");
        assert_eq!(kept.len(), 1);
        assert!(read(&kept[0].join("slug/memory/MEMORY.md")).contains(&account.name));
    }
}

#[test]
fn nested_items_never_write_through_linked_parents() {
    for (item, parent) in [
        ("plugins/cache/openai-bundled", "plugins"),
        ("plugins/cache/openai-bundled", "plugins/cache"),
        (".tmp/bundled-marketplaces", ".tmp"),
    ] {
        for (where_to, own, shared) in [
            ("shared", "", true),
            ("custom", "custom", true),
            ("custom", "shared", true),
            ("custom", "", true),
            ("custom", "custom", false),
            ("regular", "custom", true),
            ("regular", "", false),
        ] {
            let (dir, store, accounts) = fixture(Provider::Codex, &["alpha"]);
            let native = &accounts[0].native_dir;
            let target = dir.path().join(".codex").join(item);
            let custom = dir.path().join("custom");
            let child = custom.join(Path::new(item).strip_prefix(parent).unwrap());
            if shared {
                write(&target.join("manifest"), "shared");
            }
            match where_to {
                "regular" if !own.is_empty() => write(&native.join(item).join("manifest"), own),
                "regular" => {}
                _ => {
                    let destination = if where_to == "custom" {
                        custom.clone()
                    } else {
                        dir.path().join(".codex").join(parent)
                    };
                    fs::create_dir_all(&destination).unwrap();
                    if !own.is_empty() {
                        write(&child.join("manifest"), own);
                    }
                    link_item(&destination, &native.join(parent)).unwrap();
                }
            }
            for _ in 0..2 {
                run(&store, Provider::Codex, dir.path());
            }
            if shared {
                assert_eq!(read(&target.join("manifest")), "shared");
            } else {
                assert!(!target.exists());
            }
            if where_to == "custom" {
                if own.is_empty() {
                    assert!(!child.exists());
                } else {
                    assert_eq!(read(&child.join("manifest")), own);
                }
            }
            if where_to == "regular" {
                if own.is_empty() {
                    assert!(!native.join(item).exists());
                } else {
                    assert_eq!(fs::read_link(native.join(item)).unwrap(), target);
                    let kept = backups(
                        native.join(item).parent().unwrap(),
                        Path::new(item).file_name().unwrap().to_str().unwrap(),
                    );
                    assert_eq!(kept.len(), 1);
                    assert_eq!(read(&kept[0].join("manifest")), "custom");
                }
            }
        }
    }
}

#[test]
fn a_cross_filesystem_share_leaves_the_profile_folder_in_place() {
    let Ok(home) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    let (dir, store, accounts) = fixture(Provider::Claude, &["alpha"]);
    if home.path().metadata().unwrap().dev() == dir.path().metadata().unwrap().dev() {
        return;
    }
    let profile = &accounts[0].native_dir;
    let own = profile.join("skills/own/SKILL.md");
    write(&own, "own");
    for _ in 0..2 {
        assert!(
            share_at(
                &store,
                Provider::Claude,
                home.path(),
                &mut sink(),
                &Cancel::new(),
                || unreachable!()
            )
            .is_err()
        );
        assert_eq!(read(&own), "own");
        assert!(backups(profile, "skills").is_empty());
    }
}
