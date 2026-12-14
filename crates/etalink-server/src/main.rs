//! Binary entrypoint for the private Etalink server.
//!
//! The default command runs the private listener. `provision` registers a
//! publisher credential, and `cleanup` performs one bounded offline cleanup
//! pass on the disposable filesystem backend. All three state-using commands
//! acquire the same non-blocking exclusive advisory data-directory lock before
//! opening SQLite or object storage. The persistent lock file contains no PID
//! or secret; process exit releases the kernel lock.
//!
//! The private listener binds loopback or a tailnet address. With
//! `--public-bind` and `--public-base-url`, a second, loopback-only listener
//! serves published versions to a TLS reverse proxy. Cleanup relies on metadata-selected upload/tombstone candidates,
//! never client paths or an incomplete global object-reference snapshot. Objects
//! live on local disk or in an S3-compatible bucket (`--storage s3`), and
//! `copy-objects` migrates from disk to S3. There is no built-in scheduler.
//!
//! Settings come from a TOML file (see `settings`): `--config`, then
//! `ETALINK_CONFIG`, then `~/.config/etalink/config.toml`,
//! then `/etc/etalink/config.toml`. Flags override the file.
//! `storage check`, `init`, and `migrate` manage storage; every command that
//! reports accepts `--json`.
mod ops;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args as ClapArgs, Parser, Subcommand, ValueEnum};
use etalink_core::{CredentialSecret, Error, Limits, Namespace, Scope, Timestamp};
use etalink_db::{
    MAX_CLEANUP_BATCH, MetadataStore, SqliteMetadataStore, generate_credential_secret,
};
use etalink_server::data_lock::DataDirectoryLock;
use etalink_server::serve;
use etalink_server::settings::{self, LoadedConfig, ResolvedStorage, StorageDescription};
use etalink_server::transfer::sync_objects;
use etalink_server::{
    DEFAULT_BIND_ADDR, PublicConfig, ServerConfig, StorageBackend, app, public_app,
};
use etalink_store::{
    FilesystemObjectStore, ObjectKey, ObjectStore, S3Config, S3ObjectStore, StoreLimits,
};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

/// Directory created inside the working directory when `--data-dir` is omitted.
const DEFAULT_DATA_DIR: &str = "artifact-data";

/// File holding the metadata database inside the data directory.
pub(crate) const METADATA_FILE: &str = "metadata.sqlite";

/// Directory holding the objects inside the data directory.
const OBJECTS_DIR: &str = "objects";

/// Private Etalink server (local prototype).
#[derive(Debug, Parser)]
#[command(name = "etalink-server", version, about)]
struct Args {
    /// Configuration file. Default lookup: ETALINK_CONFIG, then
    /// ~/.config/etalink/config.toml, then
    /// /etc/etalink/config.toml.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Print results and errors as JSON (storage, init, migrate).
    #[arg(long, global = true)]
    json: bool,

    /// Out-of-band credential provisioning. Without a subcommand the private
    /// listener runs.
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    serve: ServeArgs,
}

/// Subcommands other than the default listener.
#[derive(Debug, Subcommand)]
enum Command {
    /// Registers a publisher credential in the metadata database.
    ///
    /// Only a digest of the secret is stored; provisioning is out of band and
    /// never available over HTTP.
    Provision(ProvisionArgs),
    /// Performs one bounded offline cleanup pass on the configured backend.
    Cleanup(CleanupArgs),
    /// Copies every stored object from the local filesystem backend to the
    /// S3 backend (`ETALINK_S3_*`). Idempotent; run with the listener stopped.
    CopyObjects(CopyObjectsArgs),
    /// Mirrors every stored object from the S3 backend (`ETALINK_S3_*`) into a
    /// local directory, for backups. Needs only read access to the bucket and
    /// may run while the listener is serving.
    ExportObjects(ExportObjectsArgs),
    /// Checks the configured storage backend.
    #[command(subcommand)]
    Storage(StorageCommand),
    /// Writes a configuration file: interactively on a terminal, or from
    /// flags (non-interactive, for scripts and agents).
    Init(Box<ops::InitArgs>),
    /// Copies every stored object to the storage backend of another
    /// configuration file, verifies the copy, and optionally switches to it.
    Migrate(ops::MigrateArgs),
    /// Lists and revokes publisher credentials. Like `provision`, these run
    /// with the listener stopped.
    #[command(subcommand)]
    Credentials(CredentialsCommand),
}

/// `credentials` subcommands.
#[derive(Debug, Subcommand)]
enum CredentialsCommand {
    /// Lists every registered credential: identifier, namespace, scopes,
    /// quota, and when it was created, expires, or was revoked. Never a
    /// secret or its digest.
    List(ops::CredentialsListArgs),
    /// Revokes one credential, named by its identifier or by the file that
    /// holds its secret. The next request with it is refused.
    Revoke(ops::CredentialsRevokeArgs),
}

/// `storage` subcommands.
#[derive(Debug, Subcommand)]
enum StorageCommand {
    /// Lists, and unless --read-only writes, reads back, and deletes a probe
    /// object. Reports the backend without secrets.
    Check(ops::CheckArgs),
}

/// `--storage` values. Without the flag, `[storage]` of the configuration
/// file applies, and without that, the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum StorageArg {
    /// `<data-dir>/objects` on local disk.
    Filesystem,
    /// The S3-compatible bucket named by the `ETALINK_S3_*` variables.
    S3,
}

/// Arguments of the listener.
#[derive(Debug, ClapArgs)]
struct ServeArgs {
    /// Address for the private listener: a loopback address, or a literal
    /// tailnet address (100.64.0.0/10 or fd7a:115c:a1e0::/48).
    /// Default: `[server] bind` of the configuration file, else 127.0.0.1:8787.
    #[arg(long)]
    bind: Option<SocketAddr>,
    /// Loopback address for the public read-only listener. Requires
    /// --public-base-url. Without both, publishing is refused.
    #[arg(long, requires = "public_base_url")]
    public_bind: Option<SocketAddr>,
    /// Origin viewers use to reach the public listener through the reverse
    /// proxy, for example https://share.example.com.
    #[arg(long, requires = "public_bind")]
    public_base_url: Option<String>,
    /// Object storage backend; overrides `[storage]` of the configuration.
    #[arg(long, value_enum)]
    storage: Option<StorageArg>,
    /// Data directory holding `metadata.sqlite` and `objects/`. Created when
    /// missing. Default: `[server] data_dir`, else `artifact-data` inside the
    /// working directory.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// JSON file with the limits configuration. Defaults to the conservative
    /// built-in limits.
    #[arg(long)]
    limits: Option<PathBuf>,
}

/// Arguments of `provision`.
#[derive(Debug, ClapArgs)]
struct ProvisionArgs {
    /// Data directory of the server the credential is for. Defaults to
    /// `artifact-data` inside the working directory.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Namespace the credential acts in, for example `owner`.
    #[arg(long)]
    namespace: String,
    /// Scope to grant; repeat for several. Accepted here: `upload`,
    /// `read_private`, `delete`, `publish_public`.
    #[arg(long = "scope", value_name = "SCOPE", required = true)]
    scopes: Vec<String>,
    /// Seconds until the credential expires. Omit for a credential that does
    /// not expire.
    #[arg(long)]
    expires_in_seconds: Option<u64>,
    /// Cumulative byte quota for the credential's pending and committed
    /// content. Omit for no quota.
    #[arg(long)]
    max_total_bytes: Option<u64>,
    /// File to write the secret to, created with mode 0600 and only when it does
    /// not exist. The file holds exactly the secret and no trailing newline, so a
    /// reader that does not trim cannot fail authentication. Without this flag the
    /// secret is the only thing written to stdout.
    #[arg(long, conflicts_with = "secret_from")]
    secret_file: Option<PathBuf>,
    /// Register the existing secret in this file instead of generating one, for
    /// example a secret a deployment tool generated and also hands to the
    /// client. One trailing newline is ignored. The secret is never printed.
    #[arg(long, value_name = "PATH")]
    secret_from: Option<PathBuf>,
    /// Succeed without a change when the secret is already registered. Makes
    /// provisioning from --secret-from safe to repeat at every service start.
    /// The existing credential keeps its namespace, scopes, and quota; rotate
    /// the secret to change them.
    #[arg(long, requires = "secret_from")]
    if_missing: bool,
}

/// Arguments of one offline cleanup pass.
#[derive(Debug, ClapArgs)]
struct CleanupArgs {
    /// Absolute data directory holding metadata.sqlite and objects/. Default:
    /// `[server] data_dir` of the configuration file.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Maximum metadata candidates of each class to process (default: 100).
    #[arg(long, default_value_t = 100)]
    limit: u32,
    /// Object storage backend to clean; overrides `[storage]`.
    #[arg(long, value_enum)]
    storage: Option<StorageArg>,
}

/// Arguments of `copy-objects`.
#[derive(Debug, ClapArgs)]
struct CopyObjectsArgs {
    /// Absolute data directory whose `objects/` holds the filesystem backend.
    #[arg(long, required = true)]
    data_dir: PathBuf,
    /// Copy from this filesystem object root instead of `<data-dir>/objects`,
    /// for example a backup made by `export-objects`.
    #[arg(long)]
    source_dir: Option<PathBuf>,
}

/// Arguments of `export-objects`.
#[derive(Debug, ClapArgs)]
struct ExportObjectsArgs {
    /// Absolute directory that receives the mirror. Created when missing.
    /// Objects that no longer exist in the bucket are removed from it.
    #[arg(long, required = true)]
    target_dir: PathBuf,
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let args = Args::parse();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(code) => code,
    }
}

async fn run(args: Args) -> Result<(), ExitCode> {
    let config = args.config.as_deref();
    match args.command {
        Some(Command::Provision(provision)) => provision_credential(&provision).await,
        Some(Command::Cleanup(cleanup)) => cleanup_command(&cleanup, config).await,
        Some(Command::CopyObjects(copy)) => copy_objects_command(&copy).await,
        Some(Command::ExportObjects(export)) => export_objects_command(&export).await,
        Some(Command::Storage(StorageCommand::Check(check))) => {
            ops::check_command(&check, config, args.json).await
        }
        Some(Command::Init(init)) => ops::init_command(&init, args.json).await,
        Some(Command::Migrate(migrate)) => ops::migrate_command(&migrate, config, args.json).await,
        Some(Command::Credentials(CredentialsCommand::List(list))) => {
            ops::credentials_list_command(&list, config, args.json).await
        }
        Some(Command::Credentials(CredentialsCommand::Revoke(revoke))) => {
            ops::credentials_revoke_command(&revoke, config, args.json).await
        }
        None => serve(&args.serve, config).await,
    }
}

/// Runs the private listener until it is asked to shut down.
async fn serve(args: &ServeArgs, config_path: Option<&Path>) -> Result<(), ExitCode> {
    let config = match configure(args, config_path) {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(%error, "refusing to start");
            return Err(ExitCode::from(1));
        }
    };

    if let Err(error) = config.validate() {
        tracing::error!(%error, bind = %config.bind_addr, "refusing to start");
        return Err(ExitCode::from(1));
    }
    let data_dir = config
        .metadata_path
        .parent()
        .ok_or_else(|| ExitCode::from(1))?;
    let _ownership = acquire_data_directory(data_dir).map_err(|error| {
        tracing::error!(%error, "refusing to start");
        ExitCode::from(1)
    })?;
    let state = match config.build_state().await {
        Ok(state) => state,
        Err(error) => {
            tracing::error!(%error, "refusing to start");
            return Err(ExitCode::from(1));
        }
    };

    let listener = bind_listener(config.bind_addr, "private").await?;
    // The bound address, not the configured one: a configured port 0 is
    // replaced by the one the system chose.
    let local_addr = listener.local_addr().map_err(|error| {
        tracing::error!(%error, listener = "private", "cannot read listener address");
        ExitCode::from(1)
    })?;
    let public_listener = match &config.public {
        Some(public) => Some(bind_listener(public.bind_addr, "public").await?),
        None => None,
    };
    tracing::warn!("prototype: no browser sessions and no share grants");

    let (shutdown_sender, shutdown_receiver) = tokio::sync::watch::channel(false);
    let limits = state.limits();
    let private = serve::serve(
        listener,
        app(state
            .clone()
            .with_allowed_authorities(config.private_authorities(local_addr))),
        limits,
        wait_for(shutdown_receiver.clone()),
    );
    let counts = state.clone();
    let public = async {
        match public_listener {
            Some(listener) => {
                serve::serve(
                    listener,
                    public_app(state),
                    limits,
                    wait_for(shutdown_receiver),
                )
                .await
            }
            None => Ok(()),
        }
    };
    let signal = async {
        shutdown_signal().await;
        let _ = shutdown_sender.send(true);
    };
    let (private, public, ()) = tokio::join!(private, public, signal);
    // The listeners are closed: write the counts of their last requests.
    counts.flush_view_counts().await;
    for result in [private, public] {
        if let Err(error) = result {
            tracing::error!(%error, "server stopped with an error");
            return Err(ExitCode::from(1));
        }
    }
    Ok(())
}

/// Binds one listener and logs its address.
async fn bind_listener(address: SocketAddr, name: &'static str) -> Result<TcpListener, ExitCode> {
    let listener = TcpListener::bind(address).await.map_err(|error| {
        tracing::error!(%error, bind = %address, listener = name, "cannot bind listener");
        ExitCode::from(1)
    })?;
    let local_addr = listener.local_addr().map_err(|error| {
        tracing::error!(%error, listener = name, "cannot read listener address");
        ExitCode::from(1)
    })?;
    tracing::info!(%local_addr, listener = name, "listener started");
    Ok(listener)
}

/// Resolves once the shutdown flag is set.
async fn wait_for(mut receiver: tokio::sync::watch::Receiver<bool>) {
    let _ = receiver.wait_for(|stop| *stop).await;
}

/// Builds the server configuration: flags over the configuration file over
/// built-in defaults.
fn configure(args: &ServeArgs, config_path: Option<&Path>) -> Result<ServerConfig, Error> {
    let loaded = settings::load(config_path)?;
    let server = loaded.file.server.clone().unwrap_or_default();
    let limits = settings::resolve_limits(args.limits.as_deref(), &loaded.file)?;
    let data_dir = resolve_data_dir(args.data_dir.as_deref(), &loaded)?;
    // Like the preview table, the file's site base applies even when flags
    // override its bind and base URL.
    let site_base_url = loaded
        .file
        .public
        .as_ref()
        .and_then(|section| section.site_base_url.clone());
    let public = match (args.public_bind, &args.public_base_url, &loaded.file.public) {
        (Some(bind_addr), Some(base_url), _) => Some(PublicConfig {
            bind_addr,
            base_url: base_url.clone(),
            site_base_url,
        }),
        (None, None, Some(section)) => Some(PublicConfig {
            bind_addr: section.bind,
            base_url: section.base_url.clone(),
            site_base_url,
        }),
        _ => None,
    };
    // The file's table applies even when flags override its bind and base URL.
    let link_preview = match loaded
        .file
        .public
        .as_ref()
        .and_then(|section| section.link_preview.as_ref())
    {
        Some(section) => Some(section.resolve()?),
        None => None,
    };
    // Like the preview table, the file's profiles apply even when flags
    // override its bind and base URL.
    let presentation_profiles = match &loaded.file.public {
        Some(section) => section.resolve_presentation_profiles()?,
        None => Vec::new(),
    };
    // Like the preview table, the file's view counts apply even when flags
    // override its bind and base URL.
    let view_counts = match loaded
        .file
        .public
        .as_ref()
        .and_then(|section| section.view_counts.as_ref())
    {
        Some(section) => Some(section.resolve()?),
        None => None,
    };
    let (storage, storage_root, description) = resolve_backend(args.storage, &loaded, &data_dir)?;
    tracing::info!(
        config = %loaded.path.as_ref().map_or_else(|| "none".to_owned(), |path| path.display().to_string()),
        storage = description.kind,
        "configuration loaded"
    );
    Ok(ServerConfig {
        bind_addr: args.bind.or(server.bind).unwrap_or(DEFAULT_BIND_ADDR),
        allowed_authorities: server.resolve_allowed_authorities()?,
        public,
        link_preview,
        presentation_profiles,
        view_counts,
        limits,
        metadata_path: data_dir.join(METADATA_FILE),
        storage_root,
        storage,
    })
}

/// The data directory: the flag, else `[server] data_dir`, else
/// `artifact-data` inside the working directory.
pub(crate) fn resolve_data_dir(
    explicit: Option<&Path>,
    loaded: &LoadedConfig,
) -> Result<PathBuf, Error> {
    if let Some(directory) = explicit {
        return Ok(directory.to_path_buf());
    }
    if let Some(text) = loaded
        .file
        .server
        .as_ref()
        .and_then(|server| server.data_dir.as_deref())
    {
        return settings::expand_home(text);
    }
    data_directory(None)
}

/// The storage backend: the `--storage` flag (filesystem, or S3 from
/// `ETALINK_S3_*`), else `[storage]` of the configuration, else the
/// filesystem under the data directory.
pub(crate) fn resolve_backend(
    flag: Option<StorageArg>,
    loaded: &LoadedConfig,
    data_dir: &Path,
) -> Result<(StorageBackend, PathBuf, StorageDescription), Error> {
    let filesystem = |root: PathBuf| {
        let description = ResolvedStorage::Filesystem(root.clone()).describe();
        (StorageBackend::Filesystem, root, description)
    };
    match (flag, &loaded.file.storage) {
        (Some(StorageArg::Filesystem), _) | (None, None) => {
            Ok(filesystem(data_dir.join(OBJECTS_DIR)))
        }
        (Some(StorageArg::S3), _) => {
            let config = S3Config::from_env()?;
            let description = ResolvedStorage::S3 {
                config: config.clone(),
                kind: settings::StorageType::S3,
                credentials: settings::CredentialSourceKind::Env,
            }
            .describe();
            Ok((
                StorageBackend::S3(Box::new(config)),
                data_dir.join(OBJECTS_DIR),
                description,
            ))
        }
        (None, Some(section)) => match settings::resolve_storage(section, data_dir)? {
            ResolvedStorage::Filesystem(root) => Ok(filesystem(root)),
            resolved @ ResolvedStorage::S3 { .. } => {
                let description = resolved.describe();
                let ResolvedStorage::S3 { config, .. } = resolved else {
                    unreachable!("matched S3 above");
                };
                Ok((
                    StorageBackend::S3(Box::new(config)),
                    data_dir.join(OBJECTS_DIR),
                    description,
                ))
            }
        },
    }
}

/// Opens a resolved backend.
pub(crate) fn open_backend(
    storage: &StorageBackend,
    root: &Path,
) -> Result<Arc<dyn ObjectStore>, Error> {
    let limits = StoreLimits::from_limits(&Limits::conservative_defaults())?;
    match storage {
        StorageBackend::Filesystem => Ok(Arc::new(FilesystemObjectStore::new(root, limits)?)),
        StorageBackend::S3(config) => Ok(Arc::new(S3ObjectStore::new(
            config.as_ref().clone(),
            limits,
        )?)),
    }
}

/// Resolves the data directory, defaulting to one inside the working directory.
///
/// The result is always absolute: the configuration rejects a relative path, so
/// the service never depends on the directory it happened to start in.
fn data_directory(explicit: Option<&Path>) -> Result<PathBuf, Error> {
    if let Some(directory) = explicit {
        return Ok(directory.to_path_buf());
    }
    let working_directory = std::env::current_dir().map_err(|error| {
        Error::Unavailable(format!(
            "invalid configuration: cannot read the working directory: {error}"
        ))
    })?;
    Ok(working_directory.join(DEFAULT_DATA_DIR))
}

/// Registers a credential and hands its secret to the operator.
///
/// The secret leaves this process exactly once: through the file given by
/// `--secret-file`, or as the only line on stdout. It is never passed to
/// `tracing`, so no log level, filter, or diagnostic can print it.
async fn provision_credential(args: &ProvisionArgs) -> Result<(), ExitCode> {
    match provision(args).await {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::error!(%error, "provisioning failed");
            Err(ExitCode::from(1))
        }
    }
}

async fn provision(args: &ProvisionArgs) -> Result<(), Error> {
    let data_dir = data_directory(args.data_dir.as_deref())?;
    if !data_dir.is_absolute() {
        return Err(Error::Unavailable(
            "invalid configuration: the data directory must be an absolute path".to_owned(),
        ));
    }
    std::fs::create_dir_all(&data_dir).map_err(|error| {
        Error::Unavailable(format!(
            "invalid configuration: cannot create the data directory: {error}"
        ))
    })?;
    let _ownership = acquire_data_directory(&data_dir)?;

    let namespace = Namespace::parse(&args.namespace)?;
    let scopes = parse_scopes(&args.scopes)?;
    let expires_at = expiry(args.expires_in_seconds)?;

    let store = SqliteMetadataStore::open(
        data_dir.join(METADATA_FILE),
        Limits::conservative_defaults(),
    )
    .await?;
    let secret = match &args.secret_from {
        Some(path) => read_secret_file(path)?,
        None => generate_credential_secret()?,
    };
    let inserted = store
        .insert_credential(
            &namespace,
            &scopes,
            expires_at,
            args.max_total_bytes,
            &secret,
        )
        .await;
    store.close().await;
    let credential_id = match inserted {
        Ok(credential_id) => credential_id,
        Err(Error::Conflict(_)) if args.if_missing => {
            tracing::info!("credential already registered; nothing changed");
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    let scopes: Vec<&str> = scopes.iter().map(|scope| scope.as_str()).collect();
    if args.secret_from.is_some() {
        tracing::info!(
            %credential_id,
            namespace = %namespace,
            scopes = scopes.join(","),
            "credential registered from the supplied secret file"
        );
        return Ok(());
    }
    match &args.secret_file {
        Some(path) => {
            write_secret_file(path, &secret)?;
            tracing::info!(
                %credential_id,
                namespace = %namespace,
                scopes = scopes.join(","),
                secret_file = %path.display(),
                "credential registered; hand the secret to the client"
            );
        }
        None => {
            // The secret is the only thing on stdout, so an operator can capture
            // it without parsing; every diagnostic goes to stderr.
            println!("{}", secret.expose_secret());
            tracing::info!(
                %credential_id,
                namespace = %namespace,
                scopes = scopes.join(","),
                "credential registered; stdout holds the secret"
            );
        }
    }
    Ok(())
}
/// Creates the directory and acquires its non-blocking process-lifetime lock.
pub(crate) fn acquire_data_directory(path: &Path) -> Result<DataDirectoryLock, Error> {
    std::fs::create_dir_all(path)
        .map_err(|_| Error::Unavailable("cannot prepare data directory".to_owned()))?;
    DataDirectoryLock::acquire(path)
}

/// Executes one bounded cleanup pass against the local filesystem backend.
async fn cleanup_command(args: &CleanupArgs, config_path: Option<&Path>) -> Result<(), ExitCode> {
    let resolved = settings::load(config_path).and_then(|loaded| {
        let data_dir = match &args.data_dir {
            Some(directory) => directory.clone(),
            None => resolve_data_dir(None, &loaded)?,
        };
        let (storage, root, _) = resolve_backend(args.storage, &loaded, &data_dir)?;
        Ok((data_dir, storage, root))
    });
    let (data_dir, storage, root) = match resolved {
        Ok(resolved) => resolved,
        Err(error) => {
            tracing::error!(%error, "cleanup could not start");
            return Err(ExitCode::from(2));
        }
    };
    if !data_dir.is_absolute() || args.limit == 0 || args.limit > MAX_CLEANUP_BATCH {
        tracing::error!("cleanup requires an absolute data directory and limit in 1..=1000");
        return Err(ExitCode::from(2));
    }
    if cleanup(&data_dir, args.limit, &storage, &root)
        .await
        .is_err()
    {
        tracing::error!("cleanup could not complete");
        return Err(ExitCode::from(1));
    }
    Ok(())
}

async fn cleanup(
    data_dir: &Path,
    limit: u32,
    storage: &StorageBackend,
    root: &Path,
) -> Result<(), Error> {
    let _ownership = acquire_data_directory(data_dir)?;
    let metadata = SqliteMetadataStore::open(
        data_dir.join(METADATA_FILE),
        Limits::conservative_defaults(),
    )
    .await?;
    let objects = open_backend(storage, root)?;
    let now = Timestamp::now()?;
    // Artifacts past their scheduled deletion are already denied to every
    // reader; recording their tombstones first lets this same pass remove
    // their objects below.
    let retention_tombstoned = metadata.tombstone_overdue_artifacts(now, limit).await?;
    let uploads = metadata.cleanup_eligible(now, limit).await?;
    let tombstones = metadata.tombstone_cleanup_eligible(limit).await?;
    let uploads_seen = uploads.len();
    let tombstones_seen = tombstones.len();
    let mut uploads_completed = 0usize;
    let mut tombstones_completed = 0usize;
    let mut failures = 0usize;

    for candidate in uploads {
        let mut candidate_failed = false;
        for file_id in &candidate.file_ids {
            let key = ObjectKey::for_version_file(&candidate.version_id, file_id);
            if objects.delete(&key).await.is_err() {
                candidate_failed = true;
            }
        }
        if !candidate_failed
            && metadata
                .mark_upload_aborted(&candidate.upload_id, now)
                .await
                .is_ok()
        {
            uploads_completed += 1;
        } else {
            failures += 1;
        }
    }

    for candidate in tombstones {
        let mut candidate_failed = false;
        for (version_id, file_id) in &candidate.version_files {
            let key = ObjectKey::for_version_file(version_id, file_id);
            if objects.delete(&key).await.is_err() {
                candidate_failed = true;
            }
        }
        if !candidate_failed
            && metadata
                .mark_tombstone_cleanup_complete(&candidate.artifact_id, now)
                .await
                .is_ok()
        {
            tombstones_completed += 1;
        } else {
            failures += 1;
        }
    }

    metadata.close().await;
    println!(
        "cleanup retention_tombstoned={retention_tombstoned} uploads_seen={uploads_seen} \
         uploads_completed={uploads_completed} tombstones_seen={tombstones_seen} \
         tombstones_completed={tombstones_completed} failures={failures}"
    );
    if failures == 0 {
        Ok(())
    } else {
        Err(Error::Unavailable(
            "one or more cleanup candidates failed".to_owned(),
        ))
    }
}

/// Runs `copy-objects`.
async fn copy_objects_command(args: &CopyObjectsArgs) -> Result<(), ExitCode> {
    if !args.data_dir.is_absolute()
        || args
            .source_dir
            .as_ref()
            .is_some_and(|dir| !dir.is_absolute())
    {
        tracing::error!("copy-objects requires absolute directories");
        return Err(ExitCode::from(2));
    }
    match copy_objects(&args.data_dir, args.source_dir.as_deref()).await {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::error!(%error, "copy-objects could not complete");
            Err(ExitCode::from(1))
        }
    }
}

/// Copies every object under `versions/` from the filesystem backend to S3.
///
/// An existing object is skipped only when its length and SHA-256 digest match,
/// so reruns also repair same-length corruption. Each copy streams the source
/// in bounded ranges, and the S3 write checks the exact length.
async fn copy_objects(data_dir: &Path, source_dir: Option<&Path>) -> Result<(), Error> {
    let _ownership = acquire_data_directory(data_dir)?;
    let limits = StoreLimits::from_limits(&Limits::conservative_defaults())?;
    let source_root = source_dir.map_or_else(|| data_dir.join(OBJECTS_DIR), Path::to_path_buf);
    let source: Arc<dyn ObjectStore> = Arc::new(FilesystemObjectStore::new(source_root, limits)?);
    let target = S3ObjectStore::new(S3Config::from_env()?, limits)?;
    let counts = sync_objects(source, &target, false, limits.max_range_bytes()).await?;
    println!(
        "copy-objects copied={} skipped={} bytes={}",
        counts.copied, counts.skipped, counts.bytes
    );
    Ok(())
}

/// Runs `export-objects`.
async fn export_objects_command(args: &ExportObjectsArgs) -> Result<(), ExitCode> {
    if !args.target_dir.is_absolute() {
        tracing::error!("export-objects requires an absolute target directory");
        return Err(ExitCode::from(2));
    }
    match export_objects(&args.target_dir).await {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::error!(%error, "export-objects could not complete");
            Err(ExitCode::from(1))
        }
    }
}

/// Mirrors every object under `versions/` from S3 into `target_dir`.
///
/// Unchanged objects (same key, length, and SHA-256 digest) are skipped, and
/// objects gone from the bucket are removed from the mirror. Existing copies
/// are compared through bounded reads rather than trusting their length alone.
async fn export_objects(target_dir: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(target_dir)
        .map_err(|_| Error::Unavailable("cannot prepare the export directory".to_owned()))?;
    let limits = StoreLimits::from_limits(&Limits::conservative_defaults())?;
    let source: Arc<dyn ObjectStore> = Arc::new(S3ObjectStore::new(S3Config::from_env()?, limits)?);
    let target = FilesystemObjectStore::new(target_dir, limits)?;
    let counts = sync_objects(source, &target, true, limits.max_range_bytes()).await?;
    println!(
        "export-objects copied={} skipped={} removed={} bytes={}",
        counts.copied, counts.skipped, counts.removed, counts.bytes
    );
    Ok(())
}

/// Maps `--scope` values onto the scopes this build implements.
///
/// The reserved scopes are refused rather than recorded: a credential that
/// appears to hold `share` or `revoke` would suggest an authority no route in
/// this build can exercise.
fn parse_scopes(values: &[String]) -> Result<Vec<Scope>, Error> {
    let mut scopes = Vec::with_capacity(values.len());
    for value in values {
        let scope = match value.as_str() {
            "upload" => Scope::Upload,
            "read_private" => Scope::ReadPrivate,
            "delete" => Scope::Delete,
            "publish_public" => Scope::PublishPublic,
            "share" | "revoke" => {
                return Err(Error::unsupported("a scope reserved for a later wave"));
            }
            other => {
                return Err(Error::InvalidRequest(format!(
                    "unknown scope {other:?}: upload, read_private, delete, and publish_public are \
                     grantable"
                )));
            }
        };
        scopes.push(scope);
    }
    Ok(scopes)
}

/// Converts `--expires-in-seconds` into an absolute expiry.
fn expiry(seconds: Option<u64>) -> Result<Option<Timestamp>, Error> {
    let Some(seconds) = seconds else {
        return Ok(None);
    };
    let too_large = || Error::InvalidRequest("the expiry is too far in the future".to_owned());
    let seconds = i64::try_from(seconds).map_err(|_| too_large())?;
    let expires_at = Timestamp::now()?
        .unix_seconds()
        .checked_add(seconds)
        .ok_or_else(too_large)?;
    Timestamp::from_unix_seconds(expires_at).map(Some)
}

/// Reads an operator-supplied secret without following symlinks. The content
/// is never echoed: a failure names the path only.
pub(crate) fn read_secret_file(path: &Path) -> Result<CredentialSecret, Error> {
    use rustix::fs::{FileType, Mode, OFlags};
    use std::io::Read as _;

    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        if error == rustix::io::Errno::LOOP {
            Error::InvalidRequest(format!(
                "the secret file {} must not be a symbolic link",
                path.display()
            ))
        } else {
            unreadable(path, std::io::Error::from(error))
        }
    })?;
    let stat =
        rustix::fs::fstat(&fd).map_err(|error| unreadable(path, std::io::Error::from(error)))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(Error::InvalidRequest(format!(
            "the secret file {} is not a regular file",
            path.display()
        )));
    }
    if stat.st_size < 0 || stat.st_size > 1024 {
        return Err(Error::InvalidRequest(format!(
            "the secret file {} is too large",
            path.display()
        )));
    }
    let mut file = std::fs::File::from(fd);
    let mut bytes = Vec::with_capacity(usize::try_from(stat.st_size).unwrap_or(0));
    file.by_ref()
        .take(1025)
        .read_to_end(&mut bytes)
        .map_err(|error| unreadable(path, error))?;
    if bytes.len() > 1024 {
        return Err(Error::InvalidRequest(format!(
            "the secret file {} is too large",
            path.display()
        )));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        Error::InvalidRequest(format!(
            "the secret file {} does not hold a valid secret",
            path.display()
        ))
    })?;
    let text = text.strip_suffix('\n').unwrap_or(&text);
    CredentialSecret::new(text.to_owned()).map_err(|_| {
        Error::InvalidRequest(format!(
            "the secret file {} does not hold a valid secret",
            path.display()
        ))
    })
}

fn unreadable(path: &Path, error: std::io::Error) -> Error {
    Error::Unavailable(format!(
        "cannot read the secret file {}: {error}",
        path.display()
    ))
}

/// Writes a secret to a new file that only its owner can read.
#[cfg(unix)]
fn write_secret_file(path: &Path, secret: &CredentialSecret) -> Result<(), Error> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| refusal(path, error))?;
    // No trailing newline: the file is the credential, not a line of text.
    write!(file, "{}", secret.expose_secret()).map_err(|error| refusal(path, error))
}

/// Writes a secret to a new file; this platform cannot restrict its mode.
#[cfg(not(unix))]
fn write_secret_file(path: &Path, secret: &CredentialSecret) -> Result<(), Error> {
    use std::io::Write as _;

    tracing::warn!(
        "this platform cannot create the secret file with an owner-only mode; \
         protect it yourself"
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| refusal(path, error))?;
    write!(file, "{}", secret.expose_secret()).map_err(|error| refusal(path, error))
}

/// A secret file that cannot be written; the message names the path, never the
/// secret.
fn refusal(path: &Path, error: std::io::Error) -> Error {
    Error::Unavailable(format!(
        "cannot write the secret file {}: {error}",
        path.display()
    ))
}

/// Reads and validates a limits document.
///
/// A missing, unreadable, malformed, or out-of-range document stops startup;
/// there is no fallback to the built-in limits.
/// Resolves when the process receives `Ctrl-C` or `SIGTERM`.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = ctrl_c => {},
            _ = terminate => {},
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // Diagnostics go to stderr, never stdout: `provision` reserves stdout for the
    // credential alone, so a caller capturing stdout with command substitution
    // must not have to strip a log line. `fmt()` defaults to stdout.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

#[cfg(all(test, unix))]
mod tests {
    use super::read_secret_file;

    #[test]
    fn read_secret_file_refuses_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("real-secret");
        std::fs::write(&target, "a".repeat(64)).expect("write target");
        let link = dir.path().join("link-secret");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        let err = read_secret_file(&link).expect_err("symlink secret file must be refused");
        assert!(
            err.to_string().contains("symbolic link"),
            "unexpected error: {err}"
        );
        // Regular file succeeds.
        assert_eq!(
            read_secret_file(&target)
                .expect("regular file")
                .expose_secret(),
            "a".repeat(64)
        );
    }
}
