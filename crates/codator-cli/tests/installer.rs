//! install.sh and the README and SECURITY install recipes, run with /bin/sh against a fake
//! release, fake curl, gh, uname, systemctl and flock, and a logging mv. Nothing leaves the temp dir.

use std::cell::Cell;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REPO: &str = env!("CARGO_MANIFEST_DIR");
const TAG: &str = "v9.9.9";

const TARGETS: [(&str, &str, &str, Option<&str>); 4] = [
    (
        "Linux",
        "x86_64",
        "codator-v2-linux-amd64",
        Some("codatord-linux-amd64"),
    ),
    (
        "Linux",
        "aarch64",
        "codator-v2-linux-arm64",
        Some("codatord-linux-arm64"),
    ),
    ("Darwin", "amd64", "codator-v2-darwin-amd64", None),
    ("Darwin", "arm64", "codator-v2-darwin-arm64", None),
];

const CLI: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_BINARY_LOG"
case "${1:-}" in
--help|help) printf '%s\n' 'Usage:' '  codator doctor [codex|claude]'; exit 0 ;;
doctor)
  printf '%s\n' "$*" >> "$FAKE_DOCTOR_LOG"
  [ "${FAKE_DOCTOR_RESULT:-ok}" = fail ] && exit 1
  exit 0
  ;;
daemon)
  [ "${CODATOR_NO_DAEMON:-}" = 1 ] && exit 1
  [ "${FAKE_DAEMON:-running}" = unreachable ] && exit 1
  exit 0
  ;;
*) exit 99 ;;
esac
"#;

const CURL: &str = r#"#!/bin/sh
set -eu
out= write_out= url=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output|-o) out=$2; shift 2 ;;
    --write-out) write_out=$2; shift 2 ;;
    --location|--fail|--silent|--show-error|--tlsv1.2|-fsSL) shift ;;
    --proto) shift 2 ;;
    *) url=$1; shift ;;
  esac
done
printf '%s\n' "$url" >> "$FAKE_CURL_LOG"
if [ "$url" = "https://github.com/olafurns7/codator/releases/latest" ]; then
  [ "$out" = /dev/null ] && [ "$write_out" = '%{url_effective}' ] || exit 22
  case "${FAKE_CURL_MODE:-}" in
    malformed-latest) printf '%s' 'https://github.com/olafurns7/codator/releases/download/v9.9.9' ;;
    wronghost-latest) printf '%s' 'https://evil.example/releases/tag/v9.9.9' ;;
    *) printf '%s' 'https://github.com/olafurns7/codator/releases/tag/v9.9.9' ;;
  esac
  exit 0
fi
case "${FAKE_CURL_MODE:-}:$url" in
  network:*) exit 22 ;;
  partial:*) printf '%s\n' '#!/bin/sh' 'printf "%s\\n" executed > "$INSTALLER_MARKER"' > "$out"; exit 22 ;;
  corrupt-cli:*/codator-*) printf '%s\n' corrupt > "$out"; exit 0 ;;
  truncated-cli:*/codator-*) head -c 20 "$FAKE_RELEASE_FIXTURE/${url##*/}" > "$out"; exit 0 ;;
  tampered:*/SHA256SUMS) cp "$FAKE_TAMPERED_SUMS" "$out"; exit 0 ;;
  tampered:*/codator-*|tampered-asset:*/codator-*) cp "$FAKE_TAMPERED_ASSET" "$out"; exit 0 ;;
  missingbundle:*/attestations.jsonl|missing-daemon:*/codatord-*) exit 22 ;;
  tampered-daemon:*/codatord-*|tampered-shortcut:*/cdl) printf '%s\n' corrupt > "$out"; exit 0 ;;
esac
case "$url" in
  https://github.com/olafurns7/codator/releases/download/*) ;;
  *) exit 22 ;;
esac
asset=${url##*/}
[ -f "$FAKE_RELEASE_FIXTURE/$asset" ] || exit 22
cp "$FAKE_RELEASE_FIXTURE/$asset" "$out"
"#;

const GH: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$FAKE_GH_LOG"
if [ "${1:-}" = version ]; then
  printf 'gh version %s (fixture)\n' "${FAKE_GH_VERSION:-2.86.0}"
  exit 0
fi
tag=${FAKE_GH_EXPECTED_TAG:-v9.9.9}
[ "${FAKE_GH_MODE:-}" != reject ] || exit 42
[ "$#" -eq 14 ] || exit 43
[ "$1" = attestation ] && [ "$2" = verify ] || exit 44
case "$3" in */SHA256SUMS) ;; *) exit 45 ;; esac
[ "$4" = --bundle ] || exit 46
case "$5" in */attestations.jsonl) ;; *) exit 47 ;; esac
[ "$6" = --repo ] && [ "$7" = "${FAKE_GH_EXPECTED_REPO:-olafurns7/codator}" ] || exit 48
[ "$8" = --cert-identity ] || exit 50
[ "$9" = "${FAKE_GH_EXPECTED_CERT_IDENTITY:-https://github.com/olafurns7/codator/.github/workflows/release.yml@refs/tags/$tag}" ] || exit 51
[ "${10}" = --source-ref ] && [ "${11}" = "refs/tags/$tag" ] || exit 52
[ "${12}" = --deny-self-hosted-runners ] || exit 54
[ "${13}" = --hostname ] && [ "${14}" = github.com ] || exit 55
"#;

const UNAME: &str = r#"#!/bin/sh
case "$1" in
  -s) printf '%s\n' "${FAKE_UNAME_S:-Linux}" ;;
  -m) printf '%s\n' "${FAKE_UNAME_M:-x86_64}" ;;
  *) exit 1 ;;
esac
"#;

const FLOCK: &str = r#"#!/bin/sh
held=0
read -r held < "$FAKE_LOCK_HELD" || :
if [ "$held" -gt 0 ]; then
  echo $((held - 1)) > "$FAKE_LOCK_HELD"
  echo 'flock busy' >> "$FAKE_SYSTEMCTL_LOG"
  exit 1
fi
echo 'flock free' >> "$FAKE_SYSTEMCTL_LOG"
"#;

const MARKER_INSTALLER: &[u8] = b"#!/bin/sh\nprintf '%s\\n' executed > \"$INSTALLER_MARKER\"\n";
const OLD: &[u8] = b"old binary\n";

enum PathMode<'a> {
    Isolated,
    Full,
    Custom(&'a Path),
}

struct Run {
    ok: bool,
    output: String,
    logs: PathBuf,
}

impl Run {
    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.logs.join(name)).unwrap_or_default()
    }
    fn logged(&self, name: &str) -> bool {
        self.logs.join(name).exists()
    }
    fn assert_ok(&self) -> &Self {
        assert!(self.ok, "script failed:\n{}", self.output);
        self
    }
    fn assert_fails(&self, message: &str) -> &Self {
        assert!(!self.ok, "script unexpectedly succeeded:\n{}", self.output);
        assert!(
            self.output.contains(message),
            "missing {message:?}:\n{}",
            self.output
        );
        self
    }
    /// No release byte ran: nothing downloaded was executed before verification.
    fn assert_nothing_executed(&self) -> &Self {
        assert!(
            !self.logged("binary"),
            "a release binary ran:\n{}",
            self.log("binary")
        );
        self
    }
    fn assert_no_gh(&self) -> &Self {
        assert!(
            !self.logged("gh"),
            "default path called gh: {}",
            self.log("gh")
        );
        self
    }
    fn assert_attested(&self, tag: &str, verifies: usize) -> &Self {
        let log = self.log("gh");
        assert_eq!(log.matches("attestation verify").count(), verifies, "{log}");
        for want in [
            "/SHA256SUMS --bundle ".to_string(),
            "--repo olafurns7/codator".into(),
            format!(
                "--cert-identity https://github.com/olafurns7/codator/.github/workflows/release.yml@refs/tags/{tag}"
            ),
            format!("--source-ref refs/tags/{tag}"),
            "--deny-self-hosted-runners --hostname github.com".into(),
        ] {
            assert!(log.contains(&want), "gh log lacks {want:?}: {log}");
        }
        self
    }
}

struct Harness {
    _temp: tempfile::TempDir,
    root: PathBuf,
    fixture: PathBuf,
    fake_bin: PathBuf,
    isolated: PathBuf,
    runs: Cell<usize>,
}

impl Harness {
    fn new() -> Self {
        let temp = tempfile::tempdir_in(Path::new("/tmp").canonicalize().unwrap()).unwrap();
        let root = temp.path().to_path_buf();
        let fixture = root.join("fixture");
        let fake_bin = root.join("fake-bin");
        for dir in [&fixture, &fake_bin, &root.join("tmp"), &root.join("home")] {
            fs::create_dir(dir).unwrap();
        }
        let mut sums = String::new();
        for (_, _, cli, daemon) in TARGETS {
            sums += &payload(&fixture, cli, &cli_asset(cli));
            if let Some(daemon) = daemon {
                sums += &payload(&fixture, daemon, &daemon_asset(daemon));
            }
        }
        for shortcut in ["cdx", "cdl"] {
            let body = format!("#!/bin/sh\nexec codator {shortcut} \"$@\"\n");
            sums += &payload(&fixture, shortcut, body.as_bytes());
        }
        sums += &payload(&fixture, "install.sh", &installer());
        fs::write(fixture.join("SHA256SUMS"), sums).unwrap();
        fs::write(fixture.join("attestations.jsonl"), "signed bundle\n").unwrap();

        script(&fake_bin.join("curl"), CURL);
        script(&fake_bin.join("gh"), GH);
        script(&fake_bin.join("uname"), UNAME);
        for native in ["codex", "claude"] {
            script(&fake_bin.join(native), "#!/bin/sh\nexit 99\n");
        }
        let mv = which("mv");
        script(
            &fake_bin.join("mv"),
            &format!(
                "#!/bin/sh\nfor last; do :; done\nprintf 'mv %s\\n' \"${{last##*/}}\" >> \"$FAKE_MV_LOG\"\nexec {} \"$@\"\n",
                mv.display()
            ),
        );
        script(
            &fake_bin.join("systemctl"),
            "#!/bin/sh\nprintf 'systemctl %s\\n' \"$*\" >> \"$FAKE_SYSTEMCTL_LOG\"\n",
        );
        // The daemon's store lock stays held for the next $FAKE_LOCK_HELD checks.
        script(&fake_bin.join("flock"), FLOCK);
        let harness = Self {
            _temp: temp,
            isolated: root.join("isolated"),
            root,
            fixture,
            fake_bin,
            runs: Cell::new(0),
        };
        harness.isolated_path("isolated", &[], &[]);
        harness
    }

    /// A PATH holding only what install.sh needs, with shasum standing in for sha256sum.
    fn isolated_path(&self, name: &str, without: &[&str], natives: &[&str]) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir(&dir).unwrap();
        for command in [
            "awk", "chmod", "cp", "head", "ln", "mkdir", "mktemp", "rm", "sed", "seq", "sh",
        ] {
            symlink(which(command), dir.join(command)).unwrap();
        }
        script(&dir.join("sleep"), "#!/bin/sh\n");
        for command in ["curl", "gh", "uname", "mv", "systemctl", "flock"]
            .iter()
            .chain(natives)
        {
            if !without.contains(command) {
                symlink(self.fake_bin.join(command), dir.join(command)).unwrap();
            }
        }
        let shasum = match find("shasum") {
            Some(shasum) => format!("exec {} \"$@\"", shasum.display()),
            None => format!("shift 2\nexec {} \"$@\"", which("sha256sum").display()),
        };
        script(
            &dir.join("shasum"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$FAKE_SHASUM_LOG\"\n{shasum}\n"),
        );
        dir
    }

    fn fixture_variant(&self, name: &str, assets: &[(&str, &[u8])], sums: bool) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir(&dir).unwrap();
        let mut manifest = String::new();
        for (asset, body) in assets {
            manifest += &payload(&dir, asset, body);
        }
        if sums {
            fs::write(dir.join("SHA256SUMS"), manifest).unwrap();
        }
        dir
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn command(
        &self,
        mut command: Command,
        dir: &Path,
        env: &[(&str, &str)],
        path: PathMode,
    ) -> Run {
        let runs = self.runs.get() + 1;
        self.runs.set(runs);
        let logs = self.root.join(format!("logs-{runs}"));
        fs::create_dir(&logs).unwrap();
        let path = match path {
            PathMode::Isolated => self.isolated.display().to_string(),
            PathMode::Full => format!(
                "{}:{}",
                self.fake_bin.display(),
                std::env::var("PATH").unwrap()
            ),
            PathMode::Custom(path) => path.display().to_string(),
        };
        command.env_clear().current_dir(&self.root);
        for (key, value) in [
            ("CODATOR_INSTALL_DIR", dir.to_str().unwrap()),
            ("CODATOR_VERIFY_ATTESTATION", "0"),
            ("CODATOR_VERSION", TAG),
            ("FAKE_RELEASE_FIXTURE", self.fixture.to_str().unwrap()),
            ("HOME", self.root.join("home").to_str().unwrap()),
            ("TMPDIR", self.root.join("tmp").to_str().unwrap()),
            ("PATH", &path),
        ] {
            command.env(key, value);
        }
        for name in [
            "binary",
            "curl",
            "doctor",
            "gh",
            "mv",
            "shasum",
            "systemctl",
        ] {
            command.env(format!("FAKE_{}_LOG", name.to_uppercase()), logs.join(name));
        }
        for (key, value) in env {
            command.env(key, value);
        }
        let output = command.stdin(Stdio::null()).output().unwrap();
        Run {
            ok: output.status.success(),
            output: String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr),
            logs,
        }
    }

    fn install(&self, dir: &Path, env: &[(&str, &str)], path: PathMode) -> Run {
        let mut command = Command::new("/bin/sh");
        command.arg(Path::new(REPO).join("../../install.sh"));
        self.command(command, dir, env, path)
    }

    fn shell(&self, script: &str, dir: &Path, env: &[(&str, &str)], path: PathMode) -> Run {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        self.command(command, dir, env, path)
    }
}

fn installer() -> Vec<u8> {
    fs::read(Path::new(REPO).join("../../install.sh")).unwrap()
}

fn cli_asset(name: &str) -> Vec<u8> {
    format!("{CLI}# {name}\n").into_bytes()
}

fn daemon_asset(name: &str) -> Vec<u8> {
    format!("#!/bin/sh\nexit 99 # {name}\n").into_bytes()
}

fn script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn payload(dir: &Path, name: &str, body: &[u8]) -> String {
    fs::write(dir.join(name), body).unwrap();
    fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    format!("{}  {name}\n", sha256(body))
}

fn sha256(body: &[u8]) -> String {
    let (tool, args): (_, &[&str]) = match find("sha256sum") {
        Some(tool) => (tool, &[]),
        None => (which("shasum"), &["-a", "256"]),
    };
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(body).unwrap();
    let output = child.wait_with_output().unwrap();
    String::from_utf8(output.stdout).unwrap()[..64].to_string()
}

fn find(command: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(command))
        .find(|path| path.is_file())
}

fn which(command: &str) -> PathBuf {
    find(command).unwrap_or_else(|| panic!("{command} not found on PATH"))
}

fn seed(dir: &Path, files: &[&str]) {
    fs::create_dir_all(dir).unwrap();
    for file in files {
        script(&dir.join(file), std::str::from_utf8(OLD).unwrap());
    }
}

fn assert_file(path: &Path, expected: &[u8]) {
    let got = fs::read(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    assert_eq!(
        String::from_utf8_lossy(&got),
        String::from_utf8_lossy(expected),
        "{}",
        path.display()
    );
}

fn assert_installed(dir: &Path, name: &str, expected: &[u8]) {
    let meta = fs::symlink_metadata(dir.join(name)).unwrap();
    assert!(
        meta.is_file() && meta.permissions().mode() & 0o777 == 0o755,
        "{name}: {meta:?}"
    );
    assert_file(&dir.join(name), expected);
}

fn assert_absent(path: &Path) {
    assert!(
        fs::symlink_metadata(path).is_err(),
        "{} exists",
        path.display()
    );
}

/// The body of the first `~~~sh` block that starts with `prefix` after `heading` in `file`.
fn doc_block(file: &str, heading: &str, prefix: &str) -> String {
    let text = fs::read_to_string(Path::new(REPO).join("../..").join(file)).unwrap();
    let after = &text[text
        .find(heading)
        .unwrap_or_else(|| panic!("{file}: no {heading:?}"))..];
    let marker = format!("~~~sh\n{prefix}");
    let start = after
        .find(&marker)
        .unwrap_or_else(|| panic!("{file}: no block {prefix:?}"))
        + 6;
    let end = after[start..].find("\n~~~").unwrap();
    after[start..start + end].to_string()
}

#[test]
fn shortcuts_are_opt_in_verified_and_never_clobber_unrelated_commands() {
    let h = Harness::new();
    let dir = h.dir("shortcuts");
    h.install(&dir, &[], PathMode::Isolated).assert_ok();
    assert_absent(&dir.join("cdx"));
    assert_absent(&dir.join("cdl"));

    script(&dir.join("cdx"), "#!/bin/sh\nexec codator codex \"$@\"\n");
    let foreign = "#!/bin/sh\necho someone else's cdl\n";
    script(&dir.join("cdl"), foreign);
    let run = h.install(&dir, &[("CODATOR_SHORTCUTS", "1")], PathMode::Isolated);
    run.assert_ok();
    assert_file(&dir.join("cdx"), &fs::read(h.fixture.join("cdx")).unwrap());
    assert_file(&dir.join("cdl"), foreign.as_bytes());
    assert!(run.output.contains("Skipped cdl"), "{}", run.output);
    assert!(
        run.output
            .contains("bypass ALL sandboxing and approval prompts")
    );

    let fresh = h.dir("shortcuts tampered");
    let env = [
        ("CODATOR_SHORTCUTS", "1"),
        ("FAKE_CURL_MODE", "tampered-shortcut"),
    ];
    h.install(&fresh, &env, PathMode::Isolated)
        .assert_fails("checksum verification failed for cdl");
    assert_absent(&fresh.join("codator"));
    h.install(&fresh, &[("CODATOR_SHORTCUTS", "yes")], PathMode::Isolated)
        .assert_fails("CODATOR_SHORTCUTS must be 0 or 1");
}

#[test]
fn shims_are_opt_in_symlinks_that_preserve_unrelated_files() {
    let h = Harness::new();
    let default = h.dir("default shims");
    h.install(&default, &[], PathMode::Isolated).assert_ok();
    assert_absent(&default.join("codator-shims"));

    let dir = h.dir("shim install's space");
    let shims = dir.join("codator-shims");
    for _ in 0..2 {
        let run = h.install(&dir, &[("CODATOR_SHIMS", "1")], PathMode::Isolated);
        run.assert_ok();
        let quoted = format!("'{}'", shims.display()).replace("'s", "'\\''s");
        let hint = format!(
            "Put the shim directory first on PATH so that a bare codex or claude runs through Codator:\n  export PATH={quoted}:\"$PATH\""
        );
        let path_hint = run.output.find("Add this to your shell profile").unwrap();
        assert!(
            run.output.find(&hint).is_some_and(|at| at > path_hint),
            "{}",
            run.output
        );
        for shim in ["codex", "claude"] {
            assert_eq!(
                fs::read_link(shims.join(shim)).unwrap(),
                Path::new("../codator")
            );
        }
    }

    let preserve = h.dir("preserve shim");
    let claude = preserve.join("codator-shims/claude");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    fs::write(&claude, "keep this file").unwrap();
    let run = h.install(&preserve, &[("CODATOR_SHIMS", "1")], PathMode::Isolated);
    run.assert_ok();
    assert_file(&claude, b"keep this file");
    let notice = format!(
        "Skipped claude shim: {} exists and is not a symlink.",
        claude.display()
    );
    assert!(run.output.contains(&notice), "{}", run.output);

    let linked = h.dir("directory shim");
    let other = h.dir("shim directory target");
    fs::create_dir_all(linked.join("codator-shims")).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(other.join("codator"), "keep this file").unwrap();
    symlink(&other, linked.join("codator-shims/claude")).unwrap();
    h.install(&linked, &[("CODATOR_SHIMS", "1")], PathMode::Isolated)
        .assert_ok();
    assert_eq!(
        fs::read_link(linked.join("codator-shims/claude")).unwrap(),
        Path::new("../codator")
    );
    assert_file(&other.join("codator"), b"keep this file");

    let (symlinked, outside) = (h.dir("symlinked shim dir"), h.dir("outside shim dir"));
    let (dangling, missing) = (h.dir("dangling shim dir"), h.dir("missing shim target"));
    for dir in [&symlinked, &outside, &dangling] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(outside.join("codator"), "keep other codator").unwrap();
    fs::write(outside.join("claude"), "keep other claude").unwrap();
    for (install_dir, target) in [(&symlinked, &outside), (&dangling, &missing)] {
        let shims = install_dir.join("codator-shims");
        symlink(target, &shims).unwrap();
        let run = h.install(install_dir, &[("CODATOR_SHIMS", "1")], PathMode::Isolated);
        run.assert_ok();
        let notice = format!(
            "Skipped shims: {} is a symlink, not a directory.\n",
            shims.display()
        );
        assert!(run.output.ends_with(&notice), "{}", run.output);
        for s in ["shim directory first on PATH", "codex shim", "claude shim"] {
            assert!(!run.output.contains(s), "{}", run.output);
        }
        assert_eq!(fs::read_link(&shims).unwrap(), *target);
        assert_installed(install_dir, "codator", &cli_asset("codator-v2-linux-amd64"));
    }
    assert_file(&outside.join("codator"), b"keep other codator");
    assert_file(&outside.join("claude"), b"keep other claude");
    let claude_meta = fs::symlink_metadata(outside.join("claude")).unwrap();
    assert!(claude_meta.is_file());
    assert_absent(&outside.join("codex"));
    assert_absent(&missing);

    h.install(
        &h.dir("invalid shims"),
        &[("CODATOR_SHIMS", "2")],
        PathMode::Isolated,
    )
    .assert_fails("CODATOR_SHIMS must be 0 or 1");
}

#[test]
fn installs_a_pinned_release_into_a_path_with_spaces_and_runs_doctor() {
    let h = Harness::new();
    let dir = h.dir("install dir's space");
    let run = h.install(&dir, &[], PathMode::Full);
    run.assert_ok().assert_no_gh();
    assert_eq!(run.log("doctor"), "doctor codex\ndoctor claude\n");
    assert_installed(&dir, "codator", &cli_asset("codator-v2-linux-amd64"));
    assert_installed(&dir, "codatord", &daemon_asset("codatord-linux-amd64"));
    let curl = run.log("curl");
    for asset in [
        "SHA256SUMS",
        "codator-v2-linux-amd64",
        "codatord-linux-amd64",
    ] {
        assert!(
            curl.contains(&format!("/download/{TAG}/{asset}\n")),
            "{curl}"
        );
    }
    assert!(
        !curl.contains("attestations.jsonl") && !curl.contains("/cdx"),
        "{curl}"
    );

    let export = run
        .output
        .lines()
        .rfind(|line| line.starts_with("  export PATH="))
        .unwrap();
    let path = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("{export}; printf '%s' \"$PATH\""))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(path.stdout).unwrap(),
        format!("{}:/usr/bin:/bin", dir.display())
    );

    let piped = h.dir("piped install");
    let pipe = "cat \"$INSTALLER\" | CODATOR_INSTALL_DIR=\"$PIPED_DIR\" CODATOR_VERSION=v9.9.9 sh";
    let installer = Path::new(REPO).join("../../install.sh");
    let env = [
        ("INSTALLER", installer.to_str().unwrap()),
        ("PIPED_DIR", piped.to_str().unwrap()),
    ];
    let run = h.shell(pipe, &h.dir("unused"), &env, PathMode::Full);
    run.assert_ok().assert_no_gh();
    assert_eq!(run.log("doctor"), "doctor codex\ndoctor claude\n");
    assert_installed(&piped, "codator", &cli_asset("codator-v2-linux-amd64"));
}

#[test]
fn maps_every_supported_platform_to_its_assets() {
    let h = Harness::new();
    for (os, machine, cli, daemon) in TARGETS {
        let dir = h.dir(cli);
        let run = h.install(
            &dir,
            &[("FAKE_UNAME_S", os), ("FAKE_UNAME_M", machine)],
            PathMode::Full,
        );
        run.assert_ok();
        assert_installed(&dir, "codator", &cli_asset(cli));
        let curl = run.log("curl");
        assert!(curl.contains(&format!("/{cli}\n")), "{curl}");
        match daemon {
            Some(daemon) => assert_installed(&dir, "codatord", &daemon_asset(daemon)),
            None => {
                assert_absent(&dir.join("codatord"));
                assert!(!curl.contains("/codatord-"), "{curl}");
            }
        }
    }
    let dir = h.dir("unsupported");
    seed(&dir, &["codator"]);
    h.install(&dir, &[("FAKE_UNAME_M", "mips64")], PathMode::Full)
        .assert_fails("unsupported architecture");
    assert_file(&dir.join("codator"), OLD);
}

#[test]
fn installs_codatord_before_the_cli_that_relies_on_it() {
    let h = Harness::new();
    let dir = h.dir("order");
    seed(&dir, &["codator", "codatord"]);
    let run = h.install(&dir, &[], PathMode::Isolated);
    run.assert_ok();
    assert_eq!(run.log("mv"), "mv codatord\nmv codator\n");
    let daemon = run.output.find("Installed codatord").unwrap();
    assert!(
        run.output
            .find("Installed Codator")
            .is_some_and(|cli| cli > daemon)
    );
}

#[test]
fn a_corrupt_or_truncated_cli_replaces_neither_the_cli_nor_the_daemon() {
    let h = Harness::new();
    for mode in ["corrupt-cli", "truncated-cli"] {
        let dir = h.dir(mode);
        seed(&dir, &["codator", "codatord"]);
        h.install(&dir, &[("FAKE_CURL_MODE", mode)], PathMode::Isolated)
            .assert_fails("checksum verification failed for codator-v2-linux-amd64")
            .assert_nothing_executed();
        assert_file(&dir.join("codator"), OLD);
        assert_file(&dir.join("codatord"), OLD);
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            2,
            "staging left behind in {mode}"
        );
    }
}

#[test]
fn daemon_download_failures_leave_both_existing_binaries() {
    let h = Harness::new();
    for mode in ["missing-daemon", "tampered-daemon", "daemon-directory"] {
        let dir = h.dir(mode);
        seed(&dir, &["codator"]);
        if mode == "daemon-directory" {
            fs::create_dir(dir.join("codatord")).unwrap();
        } else {
            seed(&dir, &["codatord"]);
            assert_file(&dir.join("codatord"), OLD);
        }
        let run = h.install(&dir, &[("FAKE_CURL_MODE", mode)], PathMode::Full);
        run.assert_fails("codatord").assert_nothing_executed();
        assert_file(&dir.join("codator"), OLD);
        if mode != "daemon-directory" {
            assert_file(&dir.join("codatord"), OLD);
        }
    }
}

#[test]
fn download_failures_and_unsafe_destinations_preserve_the_existing_cli() {
    let h = Harness::new();
    for mode in ["network", "corrupt-cli"] {
        let dir = h.dir(mode);
        seed(&dir, &["codator"]);
        let run = h.install(&dir, &[("FAKE_CURL_MODE", mode)], PathMode::Full);
        assert!(!run.ok, "{}", run.output);
        run.assert_nothing_executed();
        assert_file(&dir.join("codator"), OLD);
    }
    let dir = h.dir("directory destination");
    fs::create_dir_all(dir.join("codator")).unwrap();
    h.install(&dir, &[], PathMode::Full)
        .assert_fails("is a directory");
    assert_eq!(fs::read_dir(dir.join("codator")).unwrap().count(), 0);

    for platform in ["Linux", "Darwin"] {
        let legacy = h.fixture_variant(
            &format!("legacy-{platform}"),
            &[
                ("codator-linux-amd64", b"#!/bin/sh\n"),
                ("codator-darwin-amd64", b"#!/bin/sh\n"),
            ],
            true,
        );
        let dir = h.dir(&format!("legacy install {platform}"));
        let env = [
            ("CODATOR_VERSION", "v0.10.2"),
            ("FAKE_RELEASE_FIXTURE", legacy.to_str().unwrap()),
            ("FAKE_UNAME_S", platform),
        ];
        h.install(&dir, &env, PathMode::Full)
            .assert_fails("a Rust v2 release is required")
            .assert_nothing_executed();
        assert_absent(&dir);
    }
}

#[test]
fn doctor_and_provider_hints_never_fail_an_install() {
    let h = Harness::new();
    let one = h.isolated_path("one-provider", &[], &["codex"]);
    let run = h.install(
        &h.dir("one"),
        &[("FAKE_DOCTOR_RESULT", "fail")],
        PathMode::Custom(&one),
    );
    run.assert_ok();
    assert_eq!(run.log("doctor"), "doctor codex\n");
    assert!(
        run.output.contains("codex prerequisites need attention"),
        "{}",
        run.output
    );
    assert!(!run.output.contains("Checking claude prerequisites"));

    let run = h.install(&h.dir("none"), &[], PathMode::Isolated);
    run.assert_ok();
    assert!(!run.logged("doctor"));
    assert!(
        run.output
            .contains("Install the Codex or Claude native CLI"),
        "{}",
        run.output
    );
    assert!(run.output.contains("codator doctor"));
}

#[test]
fn latest_resolves_once_and_every_download_uses_that_tag() {
    let h = Harness::new();
    let run = h.install(
        &h.dir("latest"),
        &[("CODATOR_VERSION", "latest")],
        PathMode::Full,
    );
    run.assert_ok().assert_no_gh();
    let curl = run.log("curl");
    assert_eq!(
        curl.matches("https://github.com/olafurns7/codator/releases/latest\n")
            .count(),
        1
    );
    assert!(
        curl.contains(&format!("/download/{TAG}/SHA256SUMS")),
        "{curl}"
    );
    assert!(!curl.contains("/releases/latest/download") && !curl.contains("attestations"));

    for mode in ["malformed-latest", "wronghost-latest"] {
        let dir = h.dir(mode);
        seed(&dir, &["codator"]);
        let env = [("CODATOR_VERSION", "latest"), ("FAKE_CURL_MODE", mode)];
        let run = h.install(&dir, &env, PathMode::Full);
        run.assert_fails("latest release redirect")
            .assert_nothing_executed();
        assert_file(&dir.join("codator"), OLD);
        assert!(
            !run.log("curl").contains("/download/"),
            "{}",
            run.log("curl")
        );
    }
}

#[test]
fn checksums_fall_back_to_shasum() {
    let h = Harness::new();
    let dir = h.dir("shasum fallback");
    let env = [("FAKE_UNAME_S", "Darwin"), ("FAKE_UNAME_M", "arm64")];
    let run = h.install(&dir, &env, PathMode::Isolated);
    run.assert_ok();
    assert_installed(&dir, "codator", &cli_asset("codator-v2-darwin-arm64"));
    assert!(
        run.log("shasum").contains("-a 256"),
        "{}",
        run.log("shasum")
    );
}

#[test]
fn attestation_is_opt_in_and_verifies_the_signed_manifest() {
    let h = Harness::new();
    let run = h.install(
        &h.dir("opt-in"),
        &[("CODATOR_VERIFY_ATTESTATION", "1")],
        PathMode::Full,
    );
    run.assert_ok().assert_attested(TAG, 1);
    assert!(
        run.log("curl")
            .contains(&format!("/download/{TAG}/attestations.jsonl"))
    );

    let no_gh = h.isolated_path("no-gh", &["gh"], &[]);
    let dir = h.dir("default without gh");
    h.install(&dir, &[], PathMode::Custom(&no_gh))
        .assert_ok()
        .assert_no_gh();
    assert!(dir.join("codator").is_file());

    let dir = h.dir("missing verifier");
    let env = [("CODATOR_VERIFY_ATTESTATION", "1")];
    let run = h.install(&dir, &env, PathMode::Custom(&no_gh));
    run.assert_fails("required command not found: gh");
    assert!(!run.logged("curl"));
    assert_absent(&dir);

    for value in ["", "2"] {
        let dir = h.dir(&format!("invalid attestation {value}"));
        h.install(
            &dir,
            &[("CODATOR_VERIFY_ATTESTATION", value)],
            PathMode::Full,
        )
        .assert_fails("CODATOR_VERIFY_ATTESTATION must be 0 or 1");
        assert_absent(&dir);
    }

    let pair = ["codator-v2-linux-amd64", "codatord-linux-amd64"];
    let assets: Vec<(&str, Vec<u8>)> = pair
        .iter()
        .map(|name| (*name, fs::read(h.fixture.join(name)).unwrap()))
        .collect();
    let refs: Vec<(&str, &[u8])> = assets
        .iter()
        .map(|(name, body)| (*name, body.as_slice()))
        .collect();
    let unsigned = h.fixture_variant("unsigned", &refs, true);
    let unsigned = unsigned.to_str().unwrap();
    let env = [
        ("CODATOR_VERSION", "v0.3.2"),
        ("FAKE_RELEASE_FIXTURE", unsigned),
    ];
    h.install(&h.dir("unsigned default"), &env, PathMode::Full)
        .assert_ok()
        .assert_no_gh();
    let dir = h.dir("unsigned opt-in");
    seed(&dir, &["codator"]);
    let env = [
        ("CODATOR_VERSION", "v0.3.2"),
        ("CODATOR_VERIFY_ATTESTATION", "1"),
        ("FAKE_GH_EXPECTED_TAG", "v0.3.2"),
        ("FAKE_RELEASE_FIXTURE", unsigned),
    ];
    h.install(&dir, &env, PathMode::Full)
        .assert_fails("attestations.jsonl")
        .assert_nothing_executed();
    assert_file(&dir.join("codator"), OLD);
}

#[test]
fn rejected_or_tampered_releases_never_replace_or_run_anything() {
    let h = Harness::new();
    let tampered = h.root.join("tampered-asset");
    script(
        &tampered,
        "#!/bin/sh\nprintf 'attacker ran\\n' >> \"$FAKE_BINARY_LOG\"\n",
    );
    let tampered_sums = h.root.join("tampered-SHA256SUMS");
    let sum = sha256(&fs::read(&tampered).unwrap());
    fs::write(&tampered_sums, format!("{sum}  codator-v2-linux-amd64\n")).unwrap();
    let (asset, sums) = (tampered.to_str().unwrap(), tampered_sums.to_str().unwrap());
    let cert = "https://github.com/olafurns7/codator/.github/workflows/other.yml@refs/tags/v9.9.9";
    let cases: [(&str, &[(&str, &str)]); 9] = [
        (
            "attacker manifest",
            &[
                ("FAKE_CURL_MODE", "tampered"),
                ("FAKE_GH_MODE", "reject"),
                ("FAKE_TAMPERED_ASSET", asset),
                ("FAKE_TAMPERED_SUMS", sums),
            ],
        ),
        (
            "signed checksum",
            &[
                ("FAKE_CURL_MODE", "tampered-asset"),
                ("FAKE_TAMPERED_ASSET", asset),
            ],
        ),
        ("missing bundle", &[("FAKE_CURL_MODE", "missingbundle")]),
        ("unsigned bundle", &[("FAKE_GH_MODE", "reject")]),
        ("old verifier", &[("FAKE_GH_VERSION", "2.85.0")]),
        (
            "wrong repository",
            &[("FAKE_GH_EXPECTED_REPO", "attacker/repo")],
        ),
        (
            "wrong workflow",
            &[("FAKE_GH_EXPECTED_CERT_IDENTITY", cert)],
        ),
        ("wrong tag", &[("FAKE_GH_EXPECTED_TAG", "v8.8.8")]),
        ("corrupt daemon", &[("FAKE_CURL_MODE", "tampered-daemon")]),
    ];
    for (name, extra) in cases {
        let dir = h.dir(name);
        seed(&dir, &["codator", "codatord"]);
        let mut env = vec![("CODATOR_VERIFY_ATTESTATION", "1")];
        env.extend_from_slice(extra);
        let run = h.install(&dir, &env, PathMode::Full);
        assert!(!run.ok, "{name} accepted:\n{}", run.output);
        run.assert_nothing_executed();
        assert_file(&dir.join("codator"), OLD);
        assert_file(&dir.join("codatord"), OLD);
    }
}

#[test]
fn readme_bootstrap_installs_from_one_tag_and_never_runs_a_partial_installer() {
    let h = Harness::new();
    let bootstrap = doc_block("README.md", "**2. Install Codator.**", "(\nset -eu\n");
    let readme_path = h.isolated_path("readme-path", &["gh"], &["codex", "claude"]);
    let dir = h.dir("README install");
    let run = h.shell(&bootstrap, &dir, &[], PathMode::Custom(&readme_path));
    run.assert_ok().assert_no_gh();
    assert_installed(&dir, "codator", &cli_asset("codator-v2-linux-amd64"));
    let curl = run.log("curl");
    for asset in ["install.sh", "SHA256SUMS", "codator-v2-linux-amd64"] {
        assert!(
            curl.contains(&format!("/download/{TAG}/{asset}\n")),
            "{curl}"
        );
    }
    assert!(
        !curl.contains("releases/latest") && !curl.contains("attestations"),
        "{curl}"
    );

    let marker = h.root.join("partial-installer-ran");
    let dir = h.dir("README partial");
    let env = [
        ("FAKE_CURL_MODE", "partial"),
        ("INSTALLER_MARKER", marker.to_str().unwrap()),
    ];
    let run = h.shell(&bootstrap, &dir, &env, PathMode::Custom(&readme_path));
    assert!(!run.ok, "{}", run.output);
    assert_absent(&marker);
    assert_absent(&dir);
}

#[test]
fn security_bootstrap_verifies_the_manifest_chain_before_running_the_installer() {
    let h = Harness::new();
    let bootstrap = doc_block(
        "SECURITY.md",
        "## Optional provenance bootstrap",
        "(\nset -eu\numask 077\n",
    );
    let dir = h.dir("secure install");
    h.shell(&bootstrap, &dir, &[], PathMode::Full)
        .assert_ok()
        .assert_attested(TAG, 2);
    assert!(dir.join("codator").is_file());

    let marker = h.root.join("secure-installer-ran");
    let marker_env = ("INSTALLER_MARKER", marker.to_str().unwrap());
    let sums = fs::read_to_string(h.fixture.join("SHA256SUMS")).unwrap();
    let marker_sums = sums.replace(&sha256(&installer()), &sha256(MARKER_INSTALLER));
    fs::write(h.fixture.join("install.sh"), MARKER_INSTALLER).unwrap();

    fs::write(h.fixture.join("SHA256SUMS"), &marker_sums).unwrap();
    let dir = h.dir("secure rejected");
    seed(&dir, &["codator"]);
    let run = h.shell(
        &bootstrap,
        &dir,
        &[("FAKE_GH_MODE", "reject"), marker_env],
        PathMode::Full,
    );
    run.assert_fails("attestation verification failed")
        .assert_attested(TAG, 1);
    assert_absent(&marker);
    assert_file(&dir.join("codator"), OLD);

    fs::write(h.fixture.join("SHA256SUMS"), &sums).unwrap();
    let dir = h.dir("secure mismatch");
    seed(&dir, &["codator"]);
    h.shell(&bootstrap, &dir, &[marker_env], PathMode::Full)
        .assert_fails("installer checksum verification failed");
    assert_absent(&marker);
    assert_file(&dir.join("codator"), OLD);
}

#[test]
fn readme_update_restarts_the_daemon_after_the_installer_replaces_it() {
    let h = Harness::new();
    let update = doc_block("README.md", "## Update and uninstall", "(\nset -eu\n");
    let units = h.root.join("home/.config/systemd/user");
    let lock = h.root.join("home/.local/share/codator/.codatord.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let restart = "systemctl --user restart codatord.service\n";
    // (case, systemd unit, lock file, checks the lock stays held, update succeeds, steps)
    let cases = [
        ("systemd", true, true, "1", true, restart),
        // The old daemon keeps its lock (and socket) for two checks after Stop: the block waits.
        (
            "spawned",
            false,
            true,
            "3",
            true,
            "flock busy\ndaemon stop\nflock busy\nflock busy\nflock free\n",
        ),
        ("exited", false, true, "0", true, "flock free\n"),
        ("never started", false, false, "0", true, ""),
        (
            "unreachable",
            false,
            true,
            "1",
            false,
            "flock busy\ndaemon stop\n",
        ),
        (
            "stuck",
            false,
            true,
            "1000",
            false,
            "flock busy\ndaemon stop\n",
        ),
    ];
    for (case, unit, has_lock, held, succeeds, expected) in cases {
        let _ = fs::remove_file(units.join("codatord.socket"));
        if unit {
            fs::create_dir_all(&units).unwrap();
            fs::write(units.join("codatord.socket"), "").unwrap();
        }
        let _ = fs::remove_file(&lock);
        if has_lock {
            fs::write(&lock, "").unwrap();
        }
        let dir = h.dir(&format!("update {case}"));
        seed(&dir, &["codator", "codatord"]);
        let order = h.root.join(format!("order {case}"));
        let held_file = h.root.join(format!("held {case}"));
        fs::write(&held_file, held).unwrap();
        let order = order.to_str().unwrap();
        let env = [
            (
                "FAKE_DAEMON",
                if case == "unreachable" {
                    case
                } else {
                    "running"
                },
            ),
            ("CODATOR_NO_DAEMON", "1"),
            ("FAKE_LOCK_HELD", held_file.to_str().unwrap()),
            ("FAKE_BINARY_LOG", order),
            ("FAKE_MV_LOG", order),
            ("FAKE_SYSTEMCTL_LOG", order),
        ];
        h.install(&dir, &env, PathMode::Isolated).assert_ok();
        let run = h.shell(&update, &dir, &env, PathMode::Isolated);
        assert_eq!(run.ok, succeeds, "{case}:\n{}", run.output);
        if case == "stuck" {
            assert!(
                run.output.contains("old codatord is still running"),
                "{}",
                run.output
            );
        }
        let log = fs::read_to_string(order).unwrap();
        let steps: Vec<&str> = log.lines().filter(|line| !line.contains("help")).collect();
        let steps = steps.join("\n") + "\n";
        let expected = format!("mv codatord\nmv codator\n{expected}");
        if case == "stuck" {
            assert!(
                steps.starts_with(&expected) && steps.ends_with("flock busy\n"),
                "{log}"
            );
        } else {
            assert_eq!(steps, expected, "{case}: {log}");
        }
    }
}
