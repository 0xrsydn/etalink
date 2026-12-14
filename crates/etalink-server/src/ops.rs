//! `storage check`, `init`, `migrate`, and `credentials`.
//!
//! Every command works for people and for agents. On a terminal, missing values
//! are asked for; without one (or with `--non-interactive` / `--yes`), a missing
//! value fails at once and names the flags to pass, so a script never waits on a
//! prompt. `--json` prints one JSON object on stdout for a result and one on
//! stderr for an error. No output contains a secret.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::json;

use etalink_core::{CredentialId, Error, Limits, Timestamp};
use etalink_db::{CredentialRecord, SqliteMetadataStore};
use etalink_server::data_lock::DataDirectoryLock;
use etalink_server::settings::{
    self, ConfigFile, CredentialSourceKind, CredentialsSection, PublicSection, R2Jurisdiction,
    ServerSection, StorageDescription, StorageSection, StorageType,
};
use etalink_server::transfer::{self, Inventory, ProbeStep, SyncCounts, Verification};

use crate::{
    METADATA_FILE, acquire_data_directory, open_backend, read_secret_file, resolve_backend,
    resolve_data_dir,
};

/// `storage check` arguments.
#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Only list; do not write a probe object.
    #[arg(long)]
    read_only: bool,
}

/// `init` arguments. Every value can be given as a flag; on a terminal, the
/// missing ones are asked for.
#[derive(Debug, Args)]
pub struct InitArgs {
    /// Where to write the configuration. Default:
    /// ~/.config/etalink/config.toml.
    #[arg(long, value_name = "PATH")]
    output: Option<PathBuf>,
    /// Replace an existing configuration file.
    #[arg(long)]
    force: bool,
    /// Never prompt; fail and list the missing flags instead.
    #[arg(long)]
    non_interactive: bool,
    /// Skip the storage check after writing.
    #[arg(long)]
    no_check: bool,

    /// Storage backend.
    #[arg(long, value_enum)]
    storage: Option<StorageChoice>,
    /// filesystem: object root (default <data-dir>/objects).
    #[arg(long)]
    path: Option<String>,
    /// s3: endpoint URL, for example https://s3.eu-central-1.amazonaws.com.
    #[arg(long)]
    endpoint: Option<String>,
    /// s3: region, for example us-east-1 or garage.
    #[arg(long)]
    region: Option<String>,
    /// s3, r2: bucket name.
    #[arg(long)]
    bucket: Option<String>,
    /// r2: Cloudflare account ID.
    #[arg(long)]
    account_id: Option<String>,
    /// r2: jurisdiction (default, eu, fedramp).
    #[arg(long, value_enum)]
    jurisdiction: Option<JurisdictionChoice>,

    /// s3, r2: where the credentials come from.
    #[arg(long, value_enum)]
    credentials: Option<SourceChoice>,
    /// credentials=file: path of the credentials file (mode 0600).
    #[arg(long, value_name = "PATH")]
    credentials_file: Option<String>,
    /// credentials=env: variable holding the access key ID.
    #[arg(long, value_name = "NAME")]
    access_key_id_env: Option<String>,
    /// credentials=env: variable holding the secret access key.
    #[arg(long, value_name = "NAME")]
    secret_access_key_env: Option<String>,
    /// credentials=systemd: credential name of the access key ID.
    #[arg(long, value_name = "NAME")]
    access_key_id_name: Option<String>,
    /// credentials=systemd: credential name of the secret access key.
    #[arg(long, value_name = "NAME")]
    secret_access_key_name: Option<String>,
    /// credentials=command: program and arguments, separated by spaces (no
    /// shell, no quoting), for example "sops -d /path/r2.toml".
    #[arg(long, value_name = "COMMAND")]
    credentials_command: Option<String>,

    /// Data directory for metadata.sqlite.
    #[arg(long)]
    data_dir: Option<String>,
    /// Private listener address.
    #[arg(long)]
    bind: Option<std::net::SocketAddr>,
    /// Public listener address (loopback).
    #[arg(long, requires = "public_base_url")]
    public_bind: Option<std::net::SocketAddr>,
    /// Public origin, for example https://share.example.com.
    #[arg(long, requires = "public_bind")]
    public_base_url: Option<String>,
}

/// `migrate` arguments.
#[derive(Debug, Args)]
pub struct MigrateArgs {
    /// Configuration file whose [storage] is the target.
    #[arg(long, value_name = "PATH")]
    to: PathBuf,
    /// Configuration file whose [storage] is the source. Default: the active
    /// configuration. Useful after --switch, with the kept <file>.bak.
    #[arg(long, value_name = "PATH")]
    from: Option<PathBuf>,
    /// Do not ask for confirmation.
    #[arg(long)]
    yes: bool,
    /// After a verified copy, write the target [storage] into the active
    /// configuration file (the old file is kept as <file>.bak).
    #[arg(long)]
    switch: bool,
    /// Data directory; default from the active configuration.
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

/// `--storage` choices of `init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StorageChoice {
    /// Local directory.
    Filesystem,
    /// S3-compatible service (Garage, MinIO, AWS S3).
    S3,
    /// Cloudflare R2.
    R2,
}

/// `--jurisdiction` choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum JurisdictionChoice {
    /// Default.
    Default,
    /// EU.
    Eu,
    /// FedRAMP.
    Fedramp,
}

/// `--credentials` choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SourceChoice {
    /// A protected TOML file.
    File,
    /// Environment variables.
    Env,
    /// systemd LoadCredential=.
    Systemd,
    /// The output of a command.
    Command,
}

// ---------------------------------------------------------------- output

/// A failure with the flags that would fix it.
struct Failure {
    error: Error,
    missing: Vec<&'static str>,
    exit: u8,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self {
            error,
            missing: Vec::new(),
            exit: 1,
        }
    }
}

fn usage(message: impl Into<String>) -> Failure {
    Failure {
        error: Error::InvalidRequest(message.into()),
        missing: Vec::new(),
        exit: 2,
    }
}

fn finish<T: Serialize>(
    json: bool,
    result: Result<T, Failure>,
    human: impl Fn(&T) -> Vec<String>,
    ok: impl Fn(&T) -> bool,
) -> Result<(), ExitCode> {
    match result {
        Ok(report) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_owned())
                );
            } else {
                for line in human(&report) {
                    println!("{line}");
                }
            }
            if ok(&report) {
                Ok(())
            } else {
                Err(ExitCode::from(1))
            }
        }
        Err(failure) => {
            if json {
                let mut body = json!({
                    "error": {"code": failure.error.code(), "message": failure.error.to_string()}
                });
                if !failure.missing.is_empty() {
                    body["error"]["missing"] = json!(failure.missing);
                }
                eprintln!("{body}");
            } else {
                eprintln!("etalink-server: {}", failure.error);
                if !failure.missing.is_empty() {
                    eprintln!("missing: {}", failure.missing.join(" "));
                }
            }
            Err(ExitCode::from(failure.exit))
        }
    }
}

fn describe_lines(description: &StorageDescription) -> Vec<String> {
    let mut lines = vec![format!("storage: {}", description.kind)];
    for (label, value) in [
        ("path", &description.path),
        ("endpoint", &description.endpoint),
        ("bucket", &description.bucket),
    ] {
        if let Some(value) = value {
            lines.push(format!("  {label}: {value}"));
        }
    }
    if let (Some(source), Some(hint)) = (
        description.credentials_source,
        &description.access_key_id_hint,
    ) {
        lines.push(format!("  credentials: {source} (key {hint})"));
    }
    lines
}

// ---------------------------------------------------------------- check

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckReport {
    config: Option<String>,
    storage: StorageDescription,
    checks: Vec<ProbeStep>,
    ok: bool,
}

/// Runs `storage check`.
pub async fn check_command(
    args: &CheckArgs,
    config: Option<&Path>,
    json: bool,
) -> Result<(), ExitCode> {
    let result = check(config, None, args.read_only).await;
    finish(
        json,
        result,
        |report| {
            let mut lines = Vec::new();
            if let Some(path) = &report.config {
                lines.push(format!("config: {path}"));
            }
            lines.extend(describe_lines(&report.storage));
            for step in &report.checks {
                match &step.error {
                    None => lines.push(format!("  {:<6} ok", step.name)),
                    Some(error) => lines.push(format!("  {:<6} FAILED: {error}", step.name)),
                }
            }
            lines.push(if report.ok {
                "storage ok".to_owned()
            } else {
                "storage FAILED".to_owned()
            });
            lines
        },
        |report| report.ok,
    )
}

async fn check(
    config: Option<&Path>,
    data_dir: Option<&Path>,
    read_only: bool,
) -> Result<CheckReport, Failure> {
    let loaded = settings::load(config)?;
    // Startup refuses a bad link-preview table, so `check` does too.
    if let Some(section) = loaded
        .file
        .public
        .as_ref()
        .and_then(|public| public.link_preview.as_ref())
    {
        section.resolve()?;
    }
    // Likewise an unknown or repeated presentation profile.
    // And a site base that is malformed or not separate from the base URL.
    if let Some(public) = loaded.file.public.as_ref() {
        public.resolve_presentation_profiles()?;
        public.resolve_site_base()?;
    }
    // And an invalid or repeated allowed authority.
    if let Some(server) = loaded.file.server.as_ref() {
        server.resolve_allowed_authorities()?;
    }
    // And limits that startup would refuse: a bad `[limits]` table or limits
    // file, or a file that sets both.
    settings::resolve_limits(None, &loaded.file)?;
    let data_dir = resolve_data_dir(data_dir, &loaded)?;
    let (backend, root, storage) = resolve_backend(None, &loaded, &data_dir)?;
    let store = open_backend(&backend, &root)?;
    let checks = transfer::probe(store.as_ref(), read_only).await;
    let ok = checks.iter().all(|step| step.ok);
    Ok(CheckReport {
        config: loaded.path.map(|path| path.display().to_string()),
        storage,
        checks,
        ok,
    })
}

// ---------------------------------------------------------------- init

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitReport {
    config: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    check: Option<CheckReport>,
    ok: bool,
}

/// Asks for missing values on a terminal; otherwise records them as missing.
struct Asker {
    interactive: bool,
    missing: Vec<&'static str>,
}

impl Asker {
    fn text(
        &mut self,
        current: Option<String>,
        flag: &'static str,
        question: &str,
        default: Option<&str>,
    ) -> Result<Option<String>, Failure> {
        if current.is_some() {
            return Ok(current);
        }
        if !self.interactive {
            if default.is_none() {
                self.missing.push(flag);
            }
            return Ok(default.map(str::to_owned));
        }
        let prompt = match default {
            Some(value) => format!("{question} [{value}]: "),
            None => format!("{question}: "),
        };
        loop {
            let answer = read_line(&prompt)?;
            if !answer.is_empty() {
                return Ok(Some(answer));
            }
            if let Some(value) = default {
                return Ok(Some(value.to_owned()));
            }
        }
    }

    fn choice<T: ValueEnum + Clone>(
        &mut self,
        current: Option<T>,
        flag: &'static str,
        question: &str,
        default: T,
    ) -> Result<Option<T>, Failure> {
        if current.is_some() {
            return Ok(current);
        }
        let names: Vec<String> = T::value_variants()
            .iter()
            .filter_map(|value| {
                value
                    .to_possible_value()
                    .map(|value| value.get_name().to_owned())
            })
            .collect();
        let default_name = default
            .to_possible_value()
            .map(|value| value.get_name().to_owned())
            .unwrap_or_default();
        if !self.interactive {
            self.missing.push(flag);
            return Ok(None);
        }
        loop {
            let answer = read_line(&format!(
                "{question} ({}) [{default_name}]: ",
                names.join("/")
            ))?;
            if answer.is_empty() {
                return Ok(Some(default.clone()));
            }
            if let Ok(value) = T::from_str(&answer, true) {
                return Ok(Some(value));
            }
            eprintln!("choose one of: {}", names.join(", "));
        }
    }
}

fn read_line(prompt: &str) -> Result<String, Failure> {
    eprint!("{prompt}");
    std::io::stderr().flush().ok();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|error| {
            Failure::from(Error::Unavailable(format!(
                "cannot read the answer: {error}"
            )))
        })?;
    Ok(line.trim().to_owned())
}

/// Runs `init`.
pub async fn init_command(args: &InitArgs, json: bool) -> Result<(), ExitCode> {
    let result = init(args).await;
    finish(
        json,
        result,
        |report| {
            let mut lines = vec![format!("wrote {}", report.config)];
            if let Some(path) = &report.credentials_file {
                lines.push(format!("wrote credentials to {path} (mode 0600)"));
            }
            if let Some(check) = &report.check {
                lines.extend(describe_lines(&check.storage));
                for step in &check.checks {
                    match &step.error {
                        None => lines.push(format!("  {:<6} ok", step.name)),
                        Some(error) => lines.push(format!("  {:<6} FAILED: {error}", step.name)),
                    }
                }
            }
            lines
        },
        |report| report.ok,
    )
}

async fn init(args: &InitArgs) -> Result<InitReport, Failure> {
    let interactive = !args.non_interactive && std::io::stdin().is_terminal();
    let mut ask = Asker {
        interactive,
        missing: Vec::new(),
    };
    let output = match &args.output {
        Some(path) => path.clone(),
        None => settings::user_config_path()
            .ok_or_else(|| usage("cannot find a configuration directory; pass --output"))?,
    };
    if output.exists() && !args.force {
        return Err(usage(format!(
            "{} exists; pass --force to replace it",
            output.display()
        )));
    }

    let kind = ask.choice(
        args.storage,
        "--storage",
        "Storage backend",
        StorageChoice::Filesystem,
    )?;
    let mut credentials_file_written = None;
    let storage = match kind {
        None => None,
        Some(StorageChoice::Filesystem) => Some(StorageSection {
            kind: StorageType::Filesystem,
            path: args.path.clone(),
            endpoint: None,
            region: None,
            bucket: None,
            account_id: None,
            jurisdiction: None,
            credentials: None,
        }),
        Some(choice @ (StorageChoice::S3 | StorageChoice::R2)) => {
            let r2 = choice == StorageChoice::R2;
            let (endpoint, region, account_id, jurisdiction) = if r2 {
                let account = ask.text(
                    args.account_id.clone(),
                    "--account-id",
                    "Cloudflare account ID",
                    None,
                )?;
                let jurisdiction = args.jurisdiction.map(|value| match value {
                    JurisdictionChoice::Default => R2Jurisdiction::Default,
                    JurisdictionChoice::Eu => R2Jurisdiction::Eu,
                    JurisdictionChoice::Fedramp => R2Jurisdiction::Fedramp,
                });
                (
                    None,
                    None,
                    account,
                    jurisdiction.filter(|value| *value != R2Jurisdiction::Default),
                )
            } else {
                let endpoint =
                    ask.text(args.endpoint.clone(), "--endpoint", "S3 endpoint URL", None)?;
                let region =
                    ask.text(args.region.clone(), "--region", "Region", Some("us-east-1"))?;
                (endpoint, region, None, None)
            };
            let bucket = ask.text(args.bucket.clone(), "--bucket", "Bucket", None)?;
            let source = ask.choice(
                args.credentials,
                "--credentials",
                "Credentials source",
                SourceChoice::File,
            )?;
            let credentials = match source {
                None => None,
                Some(SourceChoice::File) => {
                    let default_path = output
                        .parent()
                        .map(|directory| {
                            directory
                                .join(format!("{}.credentials.toml", if r2 { "r2" } else { "s3" }))
                        })
                        .map(|path| path.display().to_string());
                    let path = match &args.credentials_file {
                        Some(path) => Some(path.clone()),
                        None if interactive => {
                            let path = ask.text(
                                None,
                                "--credentials-file",
                                "Credentials file",
                                default_path.as_deref(),
                            )?;
                            if let Some(path) = &path {
                                let expanded = settings::expand_home(path)?;
                                if !expanded.exists() {
                                    write_credentials_interactively(&expanded)?;
                                    credentials_file_written = Some(expanded.display().to_string());
                                }
                            }
                            path
                        }
                        None => {
                            ask.missing.push("--credentials-file");
                            None
                        }
                    };
                    path.map(|path| CredentialsSection {
                        source: CredentialSourceKind::File,
                        path: Some(path),
                        ..empty_credentials(CredentialSourceKind::File)
                    })
                }
                Some(SourceChoice::Env) => Some(CredentialsSection {
                    access_key_id_env: args.access_key_id_env.clone(),
                    secret_access_key_env: args.secret_access_key_env.clone(),
                    ..empty_credentials(CredentialSourceKind::Env)
                }),
                Some(SourceChoice::Systemd) => {
                    let id = ask.text(
                        args.access_key_id_name.clone(),
                        "--access-key-id-name",
                        "systemd credential name of the access key ID",
                        Some("s3-access-key"),
                    )?;
                    let secret = ask.text(
                        args.secret_access_key_name.clone(),
                        "--secret-access-key-name",
                        "systemd credential name of the secret key",
                        Some("s3-secret-key"),
                    )?;
                    Some(CredentialsSection {
                        access_key_id_name: id,
                        secret_access_key_name: secret,
                        ..empty_credentials(CredentialSourceKind::Systemd)
                    })
                }
                Some(SourceChoice::Command) => {
                    let command = ask.text(
                        args.credentials_command.clone(),
                        "--credentials-command",
                        "Command that prints the credentials TOML",
                        None,
                    )?;
                    command.map(|command| CredentialsSection {
                        command: Some(command.split_whitespace().map(str::to_owned).collect()),
                        ..empty_credentials(CredentialSourceKind::Command)
                    })
                }
            };
            Some(StorageSection {
                kind: if r2 { StorageType::R2 } else { StorageType::S3 },
                path: None,
                endpoint,
                region,
                bucket,
                account_id,
                jurisdiction,
                credentials,
            })
        }
    };

    if !ask.missing.is_empty() {
        let mut missing = ask.missing.clone();
        missing.dedup();
        return Err(Failure {
            error: Error::InvalidRequest(
                "missing values; pass them as flags, or run init on a terminal".to_owned(),
            ),
            missing,
            exit: 2,
        });
    }

    // `--force` replaces the file, but never drops an operator's link-preview
    // table, enabled presentation profiles, site base, view counts, allowed
    // authorities, or limits table silently:
    // they are carried over, or the command fails.
    let KeptSettings {
        link_preview: kept_link_preview,
        profiles: kept_profiles,
        authorities: kept_authorities,
        view_counts: kept_view_counts,
        site_base: kept_site_base,
        limits: kept_limits,
    } = existing_settings(&output, args.force)?;
    let server = (args.data_dir.is_some() || args.bind.is_some() || kept_authorities.is_some())
        .then(|| ServerSection {
            data_dir: args.data_dir.clone(),
            bind: args.bind,
            limits: None,
            allowed_authorities: kept_authorities,
        });
    let public = match (args.public_bind, &args.public_base_url) {
        (Some(bind), Some(base_url)) => Some(PublicSection {
            bind,
            base_url: base_url.clone(),
            site_base_url: kept_site_base,
            link_preview: kept_link_preview,
            presentation_profiles: kept_profiles,
            view_counts: kept_view_counts,
        }),
        _ if kept_link_preview.is_some() => {
            return Err(usage(format!(
                "{} has a [public.link_preview] table, which lives inside [public]; pass \
                 --public-bind and --public-base-url to keep it, or remove the table first",
                output.display()
            )));
        }
        _ if kept_view_counts.is_some() => {
            return Err(usage(format!(
                "{} has a [public.view_counts] table, which lives inside [public]; pass \
                 --public-bind and --public-base-url to keep it, or remove the table first",
                output.display()
            )));
        }
        _ if kept_site_base.is_some() => {
            return Err(usage(format!(
                "{} sets public.site_base_url, which lives inside [public]; pass \
                 --public-bind and --public-base-url to keep it, or remove the key first",
                output.display()
            )));
        }
        _ if kept_profiles.is_some() => {
            return Err(usage(format!(
                "{} sets public.presentation_profiles, which lives inside [public]; pass \
                 --public-bind and --public-base-url to keep it, or remove the key first",
                output.display()
            )));
        }
        _ => None,
    };
    let file = ConfigFile {
        server,
        limits: kept_limits,
        public,
        storage,
    };
    // Render, then parse back: what is written is exactly what the server
    // accepts, including the inline-secret and key checks.
    let text = settings::render(&file)?;
    settings::parse(&text)?;
    write_private(&output, text.as_bytes(), args.force)?;

    let check = if args.no_check {
        None
    } else {
        Some(check(Some(&output), None, false).await?)
    };
    let ok = check.as_ref().is_none_or(|report| report.ok);
    Ok(InitReport {
        config: output.display().to_string(),
        credentials_file: credentials_file_written,
        check,
        ok,
    })
}

/// The settings of an existing configuration file that `init --force`
/// carries over.
#[derive(Default)]
struct KeptSettings {
    /// `[public.link_preview]`.
    link_preview: Option<settings::LinkPreviewSection>,
    /// `public.presentation_profiles`.
    profiles: Option<Vec<String>>,
    /// `server.allowed_authorities`.
    authorities: Option<Vec<String>>,
    /// `[public.view_counts]`.
    view_counts: Option<settings::ViewCountsSection>,
    /// `public.site_base_url`.
    site_base: Option<String>,
    /// `[limits]`.
    limits: Option<settings::LimitsSection>,
}

/// The settings `init` keeps from the file it is about to replace.
///
/// Only a file that does not exist has none to keep. With `force`, an existing
/// file that cannot be read or parsed is an error, because replacing it would
/// drop settings the command cannot see. Without `force` the file is never
/// replaced, so the result does not matter and a failure means "none".
fn existing_settings(path: &Path, force: bool) -> Result<KeptSettings, Failure> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(KeptSettings::default());
        }
        Err(_) if !force => return Ok(KeptSettings::default()),
        Err(error) => return Err(unreadable_for_force(path, Some(error.kind()))),
    };
    match settings::parse(&text) {
        Ok(file) => {
            let (link_preview, profiles, view_counts, site_base) = file
                .public
                .map(|public| {
                    (
                        public.link_preview,
                        public.presentation_profiles,
                        public.view_counts,
                        public.site_base_url,
                    )
                })
                .unwrap_or_default();
            let authorities = file.server.and_then(|server| server.allowed_authorities);
            Ok(KeptSettings {
                link_preview,
                profiles,
                authorities,
                view_counts,
                site_base,
                limits: file.limits,
            })
        }
        Err(_) if !force => Ok(KeptSettings::default()),
        Err(_) => Err(unreadable_for_force(path, None)),
    }
}

/// The refusal to replace a configuration file that cannot be read. It names
/// the path and the kind of failure, never the file's contents.
fn unreadable_for_force(path: &Path, kind: Option<std::io::ErrorKind>) -> Failure {
    let reason = match kind {
        Some(kind) => format!("cannot be read ({kind})"),
        None => "is not a valid configuration".to_owned(),
    };
    usage(format!(
        "{} exists but {reason}; --force would replace it and could drop a \
         [public.link_preview] table, public.presentation_profiles, public.site_base_url, a \
         [public.view_counts] table, server.allowed_authorities, or a [limits] table. Nothing \
         was written. Fix the file \
         (`etalink-server storage check --config` reports the problem) or remove it, \
         then run init again",
        path.display()
    ))
}

fn empty_credentials(source: CredentialSourceKind) -> CredentialsSection {
    CredentialsSection {
        source,
        path: None,
        access_key_id_env: None,
        secret_access_key_env: None,
        session_token_env: None,
        access_key_id_name: None,
        secret_access_key_name: None,
        session_token_name: None,
        command: None,
    }
}

/// Asks for a key pair (the secret without echo) and writes a new credentials
/// file with mode 0600.
fn write_credentials_interactively(path: &Path) -> Result<(), Failure> {
    let access = read_line("Access key ID: ")?;
    let secret = rpassword::prompt_password("Secret access key (hidden): ").map_err(|error| {
        Failure::from(Error::Unavailable(format!(
            "cannot read the secret: {error}"
        )))
    })?;
    if access.is_empty() || secret.is_empty() {
        return Err(usage("the access key ID and the secret must not be empty"));
    }
    let document = toml::to_string(&toml::toml! {
        access_key_id = access
        secret_access_key = secret
    })
    .map_err(|error| Failure::from(Error::Internal(error.to_string())))?;
    write_private(path, document.as_bytes(), false)
}

/// Writes a file readable only by its owner, creating its directory with mode
/// 0700. Without `replace`, an existing file is never touched.
fn write_private(path: &Path, bytes: &[u8], replace: bool) -> Result<(), Failure> {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    if let Some(directory) = path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .map_err(|error| {
                Failure::from(Error::Unavailable(format!(
                    "cannot create {}: {error}",
                    directory.display()
                )))
            })?;
    }
    let temporary = path.with_extension("tmp");
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|error| {
            Failure::from(Error::Unavailable(format!(
                "cannot write {}: {error}",
                temporary.display()
            )))
        })?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| {
            Failure::from(Error::Unavailable(format!(
                "cannot write {}: {error}",
                temporary.display()
            )))
        })?;
    if !replace && path.exists() {
        let _ = std::fs::remove_file(&temporary);
        return Err(usage(format!("{} exists", path.display())));
    }
    std::fs::rename(&temporary, path).map_err(|error| {
        Failure::from(Error::Unavailable(format!(
            "cannot write {}: {error}",
            path.display()
        )))
    })
}

// ---------------------------------------------------------------- migrate

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MigrateReport {
    source: StorageDescription,
    target: StorageDescription,
    planned: Inventory,
    copied: SyncCounts,
    verification: Verification,
    switched: bool,
    next: String,
}

/// Runs `migrate`.
pub async fn migrate_command(
    args: &MigrateArgs,
    config: Option<&Path>,
    json: bool,
) -> Result<(), ExitCode> {
    let result = migrate(args, config, json).await;
    finish(
        json,
        result,
        |report| {
            vec![
                format!(
                    "from {} to {}",
                    report
                        .source
                        .bucket
                        .as_deref()
                        .or(report.source.path.as_deref())
                        .unwrap_or(report.source.kind),
                    report
                        .target
                        .bucket
                        .as_deref()
                        .or(report.target.path.as_deref())
                        .unwrap_or(report.target.kind)
                ),
                format!(
                    "copied {} objects ({} bytes), {} already present",
                    report.copied.copied, report.copied.bytes, report.copied.skipped
                ),
                format!(
                    "verified {} objects: {} missing, {} different",
                    report.verification.checked,
                    report.verification.missing,
                    report.verification.mismatched
                ),
                report.next.clone(),
            ]
        },
        |report| report.verification.complete(),
    )
}

async fn migrate(
    args: &MigrateArgs,
    config: Option<&Path>,
    json: bool,
) -> Result<MigrateReport, Failure> {
    let loaded = settings::load(config)?;
    let data_dir = resolve_data_dir(args.data_dir.as_deref(), &loaded)?;
    let source_loaded = match &args.from {
        Some(path) => settings::load(Some(path))?,
        None => loaded.clone(),
    };
    let (source_backend, source_root, source) = resolve_backend(None, &source_loaded, &data_dir)?;

    let target_loaded = settings::load(Some(&args.to))?;
    let target_section = target_loaded
        .file
        .storage
        .clone()
        .ok_or_else(|| usage(format!("{} has no [storage] section", args.to.display())))?;
    let (target_backend, target_root, target) = resolve_backend(None, &target_loaded, &data_dir)?;
    if source == target {
        return Err(usage("the source and the target are the same storage"));
    }

    let source_store = open_backend(&source_backend, &source_root)?;
    let planned = transfer::inventory(source_store.as_ref()).await?;

    if !args.yes {
        if json || !std::io::stdin().is_terminal() {
            return Err(Failure {
                error: Error::InvalidRequest(format!(
                    "migrating copies {} objects ({} bytes); confirm with --yes",
                    planned.objects, planned.bytes
                )),
                missing: vec!["--yes"],
                exit: 2,
            });
        }
        let answer = read_line(&format!(
            "Copy {} objects ({} bytes) from {} to {}? [y/N]: ",
            planned.objects,
            planned.bytes,
            source
                .bucket
                .as_deref()
                .or(source.path.as_deref())
                .unwrap_or(source.kind),
            target
                .bucket
                .as_deref()
                .or(target.path.as_deref())
                .unwrap_or(target.kind),
        ))?;
        if !matches!(answer.as_str(), "y" | "Y" | "yes") {
            return Err(usage("migration cancelled"));
        }
    }

    // Opened only after confirmation: opening a filesystem target creates its
    // directory, and a refused migration must change nothing.
    let target_store = open_backend(&target_backend, &target_root)?;
    let chunk = 16 << 20;
    let copied = transfer::sync_objects(
        std::sync::Arc::clone(&source_store),
        target_store.as_ref(),
        false,
        chunk,
    )
    .await?;
    let verification =
        transfer::verify(source_store.as_ref(), target_store.as_ref(), chunk).await?;
    if !verification.complete() {
        return Ok(MigrateReport {
            source,
            target,
            planned,
            copied,
            verification,
            switched: false,
            next: "the copy is incomplete; rerun migrate".to_owned(),
        });
    }

    let mut switched = false;
    let next = if args.switch {
        let path = loaded
            .path
            .clone()
            .ok_or_else(|| usage("--switch needs an active configuration file"))?;
        let mut file = loaded.file.clone();
        file.storage = Some(target_section);
        let text = settings::render(&file)?;
        settings::parse(&text)?;
        let backup = PathBuf::from(format!("{}.bak", path.display()));
        std::fs::copy(&path, &backup).map_err(|error| {
            Failure::from(Error::Unavailable(format!(
                "cannot back up {}: {error}",
                path.display()
            )))
        })?;
        write_private(&path, text.as_bytes(), true)?;
        switched = true;
        format!(
            "switched {} (old file kept as {}). Start or restart the server. If it served \
             requests during this copy, stop it first and run: etalink-server migrate --from {} \
             --to {} --yes",
            path.display(),
            backup.display(),
            backup.display(),
            args.to.display()
        )
    } else {
        format!(
            "copy verified. To finish: stop the server, run etalink-server migrate --to {} --yes \
             --switch (copies uploads made meanwhile, then switches), and start the server",
            args.to.display()
        )
    };
    Ok(MigrateReport {
        source,
        target,
        planned,
        copied,
        verification,
        switched,
        next,
    })
}

// ----------------------------------------------------------- credentials

/// Arguments of `credentials list`.
#[derive(Debug, Args)]
pub struct CredentialsListArgs {
    /// Data directory holding metadata.sqlite. Default: `[server] data_dir`
    /// of the configuration file.
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

/// Arguments of `credentials revoke`.
#[derive(Debug, Args)]
#[command(group(
    clap::ArgGroup::new("credential")
        .required(true)
        .args(["credential_id", "secret_from"])
))]
pub struct CredentialsRevokeArgs {
    /// Data directory holding metadata.sqlite. Default: `[server] data_dir`
    /// of the configuration file.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// The credential's identifier, as `credentials list` shows it.
    #[arg(long, value_name = "ID")]
    credential_id: Option<String>,
    /// A file that holds the credential's secret (one trailing newline is
    /// ignored). The secret is never printed.
    #[arg(long, value_name = "PATH")]
    secret_from: Option<PathBuf>,
    /// Succeed without a change when no credential matches, for example a
    /// secret that was never registered. Makes revocation from a deployment
    /// tool safe to repeat at every service start.
    #[arg(long)]
    if_present: bool,
}

/// One credential in the `credentials list` output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CredentialEntry {
    credential_id: String,
    namespace: String,
    scopes: Vec<String>,
    created_at: Timestamp,
    expires_at: Option<Timestamp>,
    revoked_at: Option<Timestamp>,
    max_total_bytes: Option<u64>,
}

impl From<CredentialRecord> for CredentialEntry {
    fn from(record: CredentialRecord) -> Self {
        Self {
            credential_id: record.credential_id.as_str().to_owned(),
            namespace: record.namespace.as_str().to_owned(),
            scopes: record
                .scopes
                .iter()
                .map(|scope| scope.as_str().to_owned())
                .collect(),
            created_at: record.created_at,
            expires_at: record.expires_at,
            revoked_at: record.revoked_at,
            max_total_bytes: record.max_total_bytes,
        }
    }
}

#[derive(Debug, Serialize)]
struct CredentialsReport {
    credentials: Vec<CredentialEntry>,
}

/// The result of `credentials revoke`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RevokeReport {
    /// The credential that matched; `None` when none did (`--if-present`).
    credential_id: Option<String>,
    /// When it was revoked: now, or the earlier revocation that is kept.
    revoked_at: Option<Timestamp>,
    /// Whether this command revoked it.
    changed: bool,
}

/// Opens the metadata database of an existing data directory while holding
/// its lock, so the listener, provisioning, and cleanup cannot run at the same
/// time. `None` when the directory has no database yet; nothing is created.
async fn open_credentials(
    data_dir: Option<&Path>,
    config: Option<&Path>,
) -> Result<Option<(DataDirectoryLock, SqliteMetadataStore)>, Failure> {
    let loaded = settings::load(config)?;
    let data_dir = resolve_data_dir(data_dir, &loaded)?;
    let database = data_dir.join(METADATA_FILE);
    if !database.is_file() {
        return Ok(None);
    }
    let lock = acquire_data_directory(&data_dir)?;
    let store = SqliteMetadataStore::open(database, Limits::conservative_defaults()).await?;
    Ok(Some((lock, store)))
}

pub async fn credentials_list_command(
    args: &CredentialsListArgs,
    config: Option<&Path>,
    json: bool,
) -> Result<(), ExitCode> {
    let result = async {
        let Some((_lock, store)) = open_credentials(args.data_dir.as_deref(), config).await? else {
            return Err(Failure::from(Error::NotFound));
        };
        let records = store.list_credentials().await;
        store.close().await;
        Ok(CredentialsReport {
            credentials: records?.into_iter().map(CredentialEntry::from).collect(),
        })
    }
    .await
    .map_err(|failure| match failure.error {
        Error::NotFound => usage("the data directory holds no metadata database"),
        _ => failure,
    });
    finish(
        json,
        result,
        |report| {
            if report.credentials.is_empty() {
                return vec!["no credentials".to_owned()];
            }
            report
                .credentials
                .iter()
                .map(|entry| {
                    let mut line = format!(
                        "{} {} {}",
                        entry.credential_id,
                        entry.namespace,
                        entry.scopes.join(",")
                    );
                    if let Some(at) = entry.revoked_at {
                        line.push_str(&format!(" revoked:{at}"));
                    } else if let Some(at) = entry.expires_at {
                        line.push_str(&format!(" expires:{at}"));
                    }
                    if let Some(quota) = entry.max_total_bytes {
                        line.push_str(&format!(" quota:{quota}"));
                    }
                    line
                })
                .collect()
        },
        |_| true,
    )
}

pub async fn credentials_revoke_command(
    args: &CredentialsRevokeArgs,
    config: Option<&Path>,
    json: bool,
) -> Result<(), ExitCode> {
    let result = revoke(args, config).await;
    finish(
        json,
        result,
        |report| match (&report.credential_id, report.changed, report.revoked_at) {
            (Some(id), true, _) => vec![format!("revoked {id}")],
            (Some(id), false, Some(at)) => vec![format!("{id} was already revoked at {at}")],
            _ => vec!["no credential matches; nothing changed".to_owned()],
        },
        |_| true,
    )
}

async fn revoke(
    args: &CredentialsRevokeArgs,
    config: Option<&Path>,
) -> Result<RevokeReport, Failure> {
    // Parse what names the credential before touching the database.
    let by_id = args
        .credential_id
        .as_deref()
        .map(CredentialId::parse)
        .transpose()
        .map_err(|_| usage("--credential-id is not a credential identifier"))?;
    let secret = args
        .secret_from
        .as_deref()
        .map(read_secret_file)
        .transpose()?;
    let nothing = || {
        if args.if_present {
            Ok(RevokeReport {
                credential_id: None,
                revoked_at: None,
                changed: false,
            })
        } else {
            Err(Failure {
                error: Error::NotFound,
                missing: Vec::new(),
                exit: 1,
            })
        }
    };
    let Some((_lock, store)) = open_credentials(args.data_dir.as_deref(), config).await? else {
        return nothing();
    };
    let result = async {
        let id = match (by_id, &secret) {
            (Some(id), _) => Some(id),
            (None, Some(secret)) => store.credential_for_secret(secret).await?,
            (None, None) => None,
        };
        let Some(id) = id else {
            return Ok(None);
        };
        let Some(before) = store
            .list_credentials()
            .await?
            .into_iter()
            .find(|record| record.credential_id == id)
        else {
            return Ok(None);
        };
        if let Some(at) = before.revoked_at {
            return Ok(Some((id, at, false)));
        }
        let now = Timestamp::now()?;
        store.revoke_credential(&id, now).await?;
        tracing::info!(credential_id = %id, "credential revoked");
        Ok::<_, Error>(Some((id, now, true)))
    }
    .await;
    store.close().await;
    match result? {
        Some((id, at, changed)) => Ok(RevokeReport {
            credential_id: Some(id.as_str().to_owned()),
            revoked_at: Some(at),
            changed,
        }),
        None => nothing(),
    }
}
