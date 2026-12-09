use codator_core::account::{Provider, valid_label};
use codator_core::quota::ModelFamily;
use codator_provider_codex::{McpInvocation, parse_mcp_invocation};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const USAGE: &str = "Usage:
  codator login codex NAME [-- native-login-options]
  codator login claude NAME [-- native-login-options]
  codator mcp login SERVER [--account NAME] [--timeout 30m] [--scopes SCOPE,...]
  codator mcp share
  codator doctor [codex|claude]
  codator status [--json] [--refresh] [--model MODEL] [codex|claude]
  codator status [--json] [--refresh] agy
  codator status --watch [codex|claude|agy]
  codator daemon status|stop
  codator snapshot export | import FILE [--hold SECONDS]
  codator codex [--account NAME] [native arguments]
  codator claude [--account NAME] [native arguments]
  codator --help

For launch, Codator consumes only a leading --account NAME pair. Every
remaining argument, including --, is passed unchanged to the native CLI.
Status accepts --json, --refresh and --model MODEL before or after its provider.
Snapshots match Claude by email and organization UUID, and Codex by email.
MCP login uses the current profile, --account NAME, or any shared profile.
It waits 30 minutes and accepts a pasted browser callback URL on stdin.
Use mcp share to share MCP settings and keyring logins across Codex accounts.

Examples:
  codator login codex personal
  codator doctor codex
  codator mcp login posthog --account personal
  codator status
  codator status --json --model sonnet claude
  codator claude --account work --model sonnet";

pub enum Invocation {
    Help,
    Doctor(Option<Provider>),
    Login {
        provider: Provider,
        name: String,
        args: Vec<OsString>,
    },
    Launch {
        provider: Provider,
        name: Option<String>,
        args: Vec<OsString>,
    },
    Status(StatusOptions),
    SnapshotExport,
    SnapshotImport {
        file: PathBuf,
        hold: Option<Duration>,
    },
    Daemon {
        stop: bool,
    },
    McpShare,
    McpLogin(McpInvocation),
}

#[derive(Default)]
pub struct StatusOptions {
    pub provider: Option<Provider>,
    /// The read-only agy panel from codatord (COD-12).
    pub agy: bool,
    pub json: bool,
    pub refresh: bool,
    pub model: Option<ModelFamily>,
    pub watch: bool,
}

pub fn invocation_args(argv: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args = argv.into_iter();
    let mut invocation = Vec::new();
    if let Some(argv0) = args.next()
        && let Some(provider) = Path::new(&argv0).file_name().and_then(provider)
    {
        invocation.push(provider.as_str().into());
    }
    invocation.extend(args);
    invocation
}

pub fn parse(args: &[OsString]) -> Result<Invocation, String> {
    let Some((command, args)) = args.split_first() else {
        return Ok(Invocation::Help);
    };
    match command.to_str() {
        Some("--help" | "help") => Ok(Invocation::Help),
        Some("login") => {
            let provider = args
                .first()
                .and_then(|arg| provider(arg))
                .ok_or("login requires a provider and valid account name")?;
            let name =
                label(args.get(1)).ok_or("login requires a provider and valid account name")?;
            if args.get(2).is_some_and(|separator| separator != "--") {
                return Err("native login options must follow --".into());
            }
            Ok(Invocation::Login {
                provider,
                name,
                args: args.get(3..).unwrap_or_default().to_vec(),
            })
        }
        Some("status") => parse_status(args).map(Invocation::Status),
        Some("doctor") => match args {
            [] => Ok(Invocation::Doctor(None)),
            [name] => provider(name)
                .map(|provider| Invocation::Doctor(Some(provider)))
                .ok_or_else(|| "doctor accepts only codex or claude".into()),
            _ => Err("doctor accepts only codex or claude".into()),
        },
        Some("mcp") => parse_mcp(args),
        Some("daemon") => match args {
            [mode] if mode == "status" => Ok(Invocation::Daemon { stop: false }),
            [mode] if mode == "stop" => Ok(Invocation::Daemon { stop: true }),
            _ => Err("daemon accepts only status or stop".into()),
        },
        Some("snapshot") => parse_snapshot(args),
        Some(name) if Provider::parse(name).is_some() => {
            let provider = Provider::parse(name).unwrap();
            let (name, args) = if args.first().is_some_and(|arg| arg == "--account") {
                let name = label(args.get(1)).ok_or("--account needs one valid name")?;
                (Some(name), &args[2..])
            } else {
                (None, args)
            };
            Ok(Invocation::Launch {
                provider,
                name,
                args: args.to_vec(),
            })
        }
        _ => Err(format!("unknown command {command:?}")),
    }
}

fn provider(arg: &std::ffi::OsStr) -> Option<Provider> {
    Provider::parse(arg.to_str()?)
}

fn label(arg: Option<&OsString>) -> Option<String> {
    arg?.to_str()
        .filter(|name| valid_label(name))
        .map(str::to_owned)
}

fn parse_status(args: &[OsString]) -> Result<StatusOptions, String> {
    let mut options = StatusOptions::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--json") if !options.json => options.json = true,
            Some("--refresh") if !options.refresh => options.refresh = true,
            Some("--model") if options.model.is_none() => {
                let model = args
                    .next()
                    .and_then(|arg| arg.to_str())
                    .and_then(ModelFamily::for_name)
                    .ok_or("--model needs one recognized model family or model id")?;
                options.model = Some(model);
            }
            Some("--watch") if !options.watch => options.watch = true,
            Some(name) if options.provider.is_none() && Provider::parse(name).is_some() => {
                options.provider = Provider::parse(name);
            }
            Some("agy") if options.provider.is_none() && !options.agy => options.agy = true,
            _ => {
                return Err(
                    "status accepts only --json, --refresh, --model MODEL, --watch, codex, claude or agy"
                        .into(),
                );
            }
        }
    }
    if options.agy && (options.provider.is_some() || options.model.is_some()) {
        return Err("agy cannot be combined with --model or another provider".into());
    }
    if options.watch && (options.json || options.refresh || options.model.is_some()) {
        return Err("--watch cannot be combined with --json, --refresh or --model".into());
    }
    Ok(options)
}

fn parse_snapshot(args: &[OsString]) -> Result<Invocation, String> {
    let (file, hold) = match args {
        [mode] if mode == "export" => return Ok(Invocation::SnapshotExport),
        [mode, file] if mode == "import" => (file, None),
        [mode, file, flag, secs] if mode == "import" && flag == "--hold" => {
            let secs = secs
                .to_str()
                .and_then(|secs| secs.parse::<u64>().ok())
                .ok_or("--hold needs a nonnegative integer number of seconds")?;
            (file, Some(Duration::from_secs(secs)))
        }
        _ => return Err("snapshot requires export or import FILE [--hold SECONDS]".into()),
    };
    if file.is_empty() || file == "--hold" {
        return Err("snapshot import requires a file".into());
    }
    Ok(Invocation::SnapshotImport {
        file: file.into(),
        hold,
    })
}

fn parse_mcp(args: &[OsString]) -> Result<Invocation, String> {
    let args: Vec<String> = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or("MCP arguments must be valid UTF-8")
        })
        .collect::<Result<_, _>>()?;
    Ok(match parse_mcp_invocation(&args)? {
        McpInvocation::Help => Invocation::Help,
        McpInvocation::Share => Invocation::McpShare,
        login @ McpInvocation::Login { .. } => Invocation::McpLogin(login),
    })
}
