//! The command-line surface.
//!
//! Command lines are not trusted input: they are visible to other processes
//! through `/proc` and are recorded in shell history, so no command accepts a
//! credential, and rejection messages never echo a raw argument. A parse failure
//! is rendered by [`crate::usage`] instead of clap's own text, because clap's
//! message repeats the offending argument verbatim — including a path an
//! operator pasted by mistake.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use etalink_core::Error;

use crate::duration::parse_duration;
use crate::failure::{CliError, CliResult};
use crate::settings::ENDPOINT_VARIABLE;

/// Long help, printed by `etalink --help`.
const LONG_ABOUT: &str = "\
Private Etalink client (local prototype).

Credentials: the bearer secret is read from the environment variable \
ETALINK_TOKEN, or from the file named by --token-file. It is never accepted as \
a command-line argument, never printed, and never written to the output.

Endpoint: --endpoint or ETALINK_ENDPOINT, defaulting to http://127.0.0.1:8787. \
Only a literal loopback or Tailscale address (100.64.0.0/10, fd7a:115c:a1e0::/48) \
is accepted; this build has no TLS and sends no credential to any other host.

Exit codes: 0 success, 1 internal error, 2 usage error, 3 unsupported, \
4 request rejected (the JSON code distinguishes the reason).

Public links: `publish --public` and `make-public` return a URL that anyone \
can open and that always shows the newest version; `publish --update ID` adds a \
version under the same URL; `make-private` withdraws the artifact's links. \
`--expires-in 7d` makes a link stop working after that long. Link sharing (--share, --visibility link) \
is not implemented and fails with `unsupported`.";

/// Private Etalink client (local prototype).
#[derive(Debug, Parser)]
#[command(
    name = "etalink",
    version,
    about = "Private Etalink client (local prototype)",
    long_about = LONG_ABOUT
)]
pub struct Cli {
    /// Emit machine-readable JSON on stdout, and JSON errors on stderr.
    #[arg(long, global = true)]
    pub json: bool,

    /// Include local paths in diagnostics. Without it, no local path is echoed.
    #[arg(long, global = true)]
    pub verbose: bool,

    /// Private API endpoint: a literal loopback or Tailscale address such as
    /// http://127.0.0.1:8787 or http://100.64.0.1:8787.
    #[arg(
        long,
        global = true,
        env = ENDPOINT_VARIABLE,
        hide_env_values = true,
        value_name = "URL"
    )]
    pub endpoint: Option<String>,

    /// Read the bearer secret from this file instead of ETALINK_TOKEN. The
    /// file must be a regular file that is not readable or writable by group or
    /// others (mode 0600).
    #[arg(long, global = true, value_name = "PATH")]
    pub token_file: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

/// One CLI command.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print build and wire-contract versions.
    Version,
    /// Validate and privately upload a finished artifact.
    Publish(PublishArgs),
    /// List your artifacts, newest first, with public URLs. Filters narrow it.
    List(ListArgs),
    /// Show the committed metadata of one artifact.
    Inspect(InspectArgs),
    /// Show how often an artifact's public links were opened, when the server
    /// counts views.
    Views(ViewsArgs),
    /// Download the newest version of one artifact.
    Download(DownloadArgs),
    /// Tombstone one artifact and deny later reads.
    Delete(DeleteArgs),
    /// Create a public link that follows the newest version (or pin one with
    /// --version).
    MakePublic(MakePublicArgs),
    /// Withdraw every public link of an artifact (or one pinned link with
    /// --version).
    MakePrivate(VisibilityArgs),
    /// Schedule (--delete-after) or cancel (--keep) an artifact's deletion.
    Retain(RetainArgs),
    /// Report what the connected server accepts: build, schema versions,
    /// presentation profiles, and transfer limits.
    Capabilities,
    /// Check a bundle locally without uploading it: manifest, profile
    /// requirements, content types, local references, size, and file count.
    Check(CheckArgs),
    /// Serve these commands as Model Context Protocol tools over stdio, for
    /// one local MCP client. Stdout carries only the protocol.
    Mcp(McpArgs),
    /// Install the Etalink skill for coding agents (antigravity/agy, claude,
    /// codex, pi), so they know how to publish with this CLI. Never replaces
    /// an existing SKILL.md without --force, and changes no agent settings.
    Setup(SetupArgs),
}

/// `setup` arguments.
#[derive(Debug, Args)]
pub struct SetupArgs {
    /// Agents to install the skill for: antigravity (alias agy;
    /// ~/.gemini/config/skills), claude (~/.claude/skills or
    /// $CLAUDE_CONFIG_DIR/skills), codex (~/.agents/skills), pi
    /// (~/.pi/agent/skills or $PI_CODING_AGENT_DIR/skills; pi also reads
    /// ~/.agents/skills, so codex covers it).
    #[arg(value_name = "AGENT", required_unless_present = "print")]
    pub agents: Vec<String>,

    /// Install into the current directory (./.agents/skills for antigravity
    /// and codex, ./.claude/skills, ./.pi/skills) instead of the home
    /// directory.
    #[arg(long)]
    pub project: bool,

    /// Replace an existing SKILL.md that differs from this version.
    #[arg(long)]
    pub force: bool,

    /// Report what would be written, and write nothing.
    #[arg(long)]
    pub dry_run: bool,

    /// Print the skill to stdout instead of installing it, for an agent not
    /// listed here.
    #[arg(long, conflicts_with_all = ["agents", "project", "force", "dry_run"])]
    pub print: bool,
}

/// `mcp` arguments.
#[derive(Debug, Args)]
pub struct McpArgs {
    /// A directory the tools may read from; repeat for several. Paths given to
    /// the tools must be absolute and inside one of them. Without a root,
    /// the publish and check tools are not offered.
    #[arg(long = "root", value_name = "DIR")]
    pub roots: Vec<PathBuf>,

    /// Offer tools beyond the defaults; repeat for both. `publish-public`:
    /// make_public, and public links from publish. `delete`: delete, retain,
    /// and scheduled deletion from publish. The credential's scopes still
    /// decide on the server.
    #[arg(long = "allow", value_name = "GATE", value_parser = ["publish-public", "delete"])]
    pub allow: Vec<String>,
}

/// `publish` arguments.
#[derive(Debug, Args)]
pub struct PublishArgs {
    /// Explicit file to upload. A directory is refused unless --directory says
    /// it is an explicit build output.
    #[arg(value_name = "PATH")]
    pub path: PathBuf,

    /// Treat PATH as an explicit build-output directory and upload its files.
    #[arg(long)]
    pub directory: bool,

    /// Also accept a directory that contains repository markers (.git, .jj,
    /// .hg, .svn, target, node_modules).
    #[arg(long)]
    pub allow_repository_layout: bool,

    /// Use this manifest document instead of generating one. A directory input
    /// uses artifact.json in its root when this is absent.
    #[arg(long, value_name = "PATH")]
    pub manifest: Option<PathBuf>,

    /// Title for a generated manifest. Rejected when a manifest is supplied.
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    /// Description shown on link previews of a public link, for a generated
    /// manifest (1 to 300 characters). Rejected when a manifest is supplied.
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Bundle-relative path of a PNG or JPEG file in the upload, used as the
    /// link preview image of a generated manifest. Rejected when a manifest is
    /// supplied.
    #[arg(long, value_name = "BUNDLE_PATH")]
    pub preview_image: Option<String>,

    /// Artifact kind for a generated manifest: web, media, or file.
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,

    /// How a public link presents a generated manifest's web artifact:
    /// `sandboxed` (the default) or `direct`, which serves it from an origin
    /// of its own with browser storage, on a server that enables `direct-v1`.
    /// Without the flag, ETALINK_MODE decides. Rejected when a manifest is
    /// supplied.
    #[arg(long, value_name = "MODE")]
    pub mode: Option<String>,

    /// Visibility of the published version: `private` or `public`.
    #[arg(long, value_name = "VISIBILITY", default_value = "private")]
    pub visibility: String,

    /// Request link sharing. Not implemented in this build.
    #[arg(long)]
    pub share: bool,

    /// Also create a public read-only link that always serves the newest
    /// version; same as --visibility public.
    #[arg(long)]
    pub public: bool,

    /// Add this upload as a new version of an existing artifact instead of
    /// creating a new one. Its artifact link keeps the same URL.
    #[arg(long, value_name = "ARTIFACT_ID")]
    pub update: Option<String>,

    /// With --public: the link stops working after this long, for example
    /// 30m, 12h, 7d, or 2w. On an existing link it replaces the expiry.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub expires_in: Option<u64>,

    /// Delete the artifact this long after the upload, for example 30d,
    /// replacing any earlier schedule. Needs the delete scope. Without
    /// --public the artifact stays private until then.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub delete_after: Option<u64>,

    /// Share for this long, then delete: the same as --public --expires-in
    /// DURATION --delete-after DURATION.
    #[arg(
        long,
        value_name = "DURATION",
        value_parser = parse_duration,
        conflicts_with_all = ["expires_in", "delete_after", "visibility", "share"]
    )]
    pub temporary: Option<u64>,

    /// Publish a trial copy to review before going live: a separate
    /// artifact with a public link that stops, and the copy is deleted,
    /// after DURATION. With --update the named artifact is not changed.
    /// Needs the publish_public and delete scopes.
    #[arg(
        long,
        value_name = "DURATION",
        value_parser = parse_duration,
        conflicts_with_all = ["temporary", "share", "visibility"]
    )]
    pub trial: Option<u64>,

    /// Send up to this many files at the same time (1 to 16, default 8). 1
    /// sends them one after another.
    #[arg(
        long,
        value_name = "N",
        env = TRANSFERS_VARIABLE,
        value_parser = clap::value_parser!(u8).range(1..=i64::from(MAX_TRANSFERS))
    )]
    pub transfers: Option<u8>,
}

/// The variable that sets `publish --transfers`.
pub const TRANSFERS_VARIABLE: &str = "ETALINK_TRANSFERS";

/// Files `publish` sends at the same time unless told otherwise.
///
/// Each transfer is one connection and one request on the server. Eight hide
/// most of the per-file latency of a remote object store without opening more
/// connections than a small server should hold for one client.
pub const DEFAULT_TRANSFERS: u8 = 8;

/// The most files `publish` sends at the same time. The server does not cap
/// connections (`docs/API_CONTRACT.md` section 7.1), so the client bounds what
/// one publish may hold open.
pub const MAX_TRANSFERS: u8 = 16;

/// How many files `publish` sends at the same time.
///
/// `chosen` is `--transfers` or [`TRANSFERS_VARIABLE`], already validated by
/// the parser. `legacy` is the value of the variable's name from before the
/// rename, with that name; it is read only when `chosen` is absent, and a value
/// outside the range is refused, never replaced by the default.
pub fn transfers_from(chosen: Option<u8>, legacy: Option<(&str, &str)>) -> CliResult<u8> {
    match (chosen, legacy) {
        (Some(count), _) => Ok(count),
        (None, Some((text, name))) => match text.parse::<u8>() {
            Ok(count) if (1..=MAX_TRANSFERS).contains(&count) => Ok(count),
            _ => Err(CliError::local(Error::InvalidRequest(format!(
                "{name} must be a number from 1 to {MAX_TRANSFERS}"
            )))),
        },
        (None, None) => Ok(DEFAULT_TRANSFERS),
    }
}

impl PublishArgs {
    /// How many files to send at the same time; see [`transfers_from`].
    pub fn transfers(&self) -> CliResult<u8> {
        let legacy = etalink_core::legacy::legacy_variable(TRANSFERS_VARIABLE)
            .and_then(|name| std::env::var(&name).ok().map(|value| (value, name)));
        transfers_from(
            self.transfers,
            legacy
                .as_ref()
                .map(|(value, name)| (value.as_str(), name.as_str())),
        )
    }

    /// The manifest flags.
    pub fn manifest_args(&self) -> crate::manifest::ManifestArgs {
        crate::manifest::ManifestArgs {
            manifest: self.manifest.clone(),
            title: self.title.clone(),
            kind: self.kind.clone(),
            description: self.description.clone(),
            preview_image: self.preview_image.clone(),
            mode: self.mode.clone(),
        }
    }
}

/// `check` arguments: the input and manifest flags of `publish`.
#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Explicit file to check. A directory is refused unless --directory says
    /// it is an explicit build output.
    #[arg(value_name = "PATH")]
    pub path: PathBuf,

    /// Treat PATH as an explicit build-output directory.
    #[arg(long)]
    pub directory: bool,

    /// Also accept a directory that contains repository markers.
    #[arg(long)]
    pub allow_repository_layout: bool,

    /// Use this manifest document instead of generating one.
    #[arg(long, value_name = "PATH")]
    pub manifest: Option<PathBuf>,

    /// Title for a generated manifest.
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    /// Description for a generated manifest.
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Preview image path for a generated manifest.
    #[arg(long, value_name = "BUNDLE_PATH")]
    pub preview_image: Option<String>,

    /// Artifact kind for a generated manifest: web, media, or file.
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,

    /// How a public link presents a generated manifest's web artifact:
    /// `sandboxed` (the default) or `direct`, which serves it from an origin
    /// of its own with browser storage, on a server that enables `direct-v1`.
    /// Without the flag, ETALINK_MODE decides. Rejected when a manifest is
    /// supplied.
    #[arg(long, value_name = "MODE")]
    pub mode: Option<String>,

    /// Also compare the bundle with the connected server's capabilities
    /// (needs a credential; no upload is made).
    #[arg(long)]
    pub server: bool,
}

impl CheckArgs {
    /// The manifest flags.
    pub fn manifest_args(&self) -> crate::manifest::ManifestArgs {
        crate::manifest::ManifestArgs {
            manifest: self.manifest.clone(),
            title: self.title.clone(),
            kind: self.kind.clone(),
            description: self.description.clone(),
            preview_image: self.preview_image.clone(),
            mode: self.mode.clone(),
        }
    }
}

/// `retain` arguments.
#[derive(Debug, Args)]
#[command(group(
    clap::ArgGroup::new("schedule")
        .required(true)
        .args(["delete_after", "keep"])
))]
pub struct RetainArgs {
    /// Artifact identifier, for example art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a.
    #[arg(value_name = "ARTIFACT_ID")]
    pub artifact_id: String,

    /// Delete the artifact this long from now, for example 30d, replacing
    /// any earlier schedule.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub delete_after: Option<u64>,

    /// Cancel a scheduled deletion that has not passed yet.
    #[arg(long)]
    pub keep: bool,
}

/// `make-public` and `make-private` arguments.
#[derive(Debug, Args)]
pub struct VisibilityArgs {
    /// Artifact identifier, for example art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a.
    #[arg(value_name = "ARTIFACT_ID")]
    pub artifact_id: String,

    /// Act on one version only: make-public pins the link to it, and
    /// make-private withdraws only its pinned link.
    #[arg(long, value_name = "VERSION_ID")]
    pub version: Option<String>,
}

/// `make-public` arguments.
#[derive(Debug, Args)]
pub struct MakePublicArgs {
    #[command(flatten)]
    pub target: VisibilityArgs,

    /// The link stops working after this long, for example 30m, 12h, 7d, or
    /// 2w. On an existing link it replaces the expiry; without it an existing
    /// link keeps its expiry and a new one never expires.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub expires_in: Option<u64>,
}

/// `inspect` arguments.
#[derive(Debug, Args)]
pub struct InspectArgs {
    /// Artifact identifier, for example art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a.
    #[arg(value_name = "ARTIFACT_ID")]
    pub artifact_id: String,
}

/// `views` arguments.
#[derive(Debug, Args)]
pub struct ViewsArgs {
    /// Artifact identifier, for example art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a.
    #[arg(value_name = "ARTIFACT_ID")]
    pub artifact_id: String,
}

/// `download` arguments.
#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Artifact identifier, for example art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a.
    #[arg(value_name = "ARTIFACT_ID")]
    pub artifact_id: String,

    /// Destination: a file when the newest version holds exactly one file, and
    /// a directory otherwise.
    #[arg(long, value_name = "PATH")]
    pub output: PathBuf,

    /// Replace destination files that already exist.
    #[arg(long)]
    pub force: bool,
}

/// `delete` arguments.
#[derive(Debug, Args)]
pub struct DeleteArgs {
    /// One or more artifact identifiers, for example
    /// art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a. Every identifier is checked before
    /// the first deletion.
    #[arg(value_name = "ARTIFACT_ID", required = true, num_args = 1..)]
    pub artifact_ids: Vec<String>,
}

/// `list` arguments.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only artifacts of this kind: web, media, or file.
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,

    /// Only artifacts whose title contains this text (ASCII case ignored).
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    /// Only artifacts with an active public link.
    #[arg(long, conflicts_with = "private")]
    pub public: bool,

    /// Only artifacts without a public link.
    #[arg(long)]
    pub private: bool,

    /// At most this many artifacts (1 to 100; default 100).
    #[arg(long, value_name = "N")]
    pub limit: Option<u32>,
}

/// True when `--json` appears in the raw arguments before any `--`.
///
/// Used only when clap could not parse the command line: a usage error must
/// still honour the requested output mode, and the parsed value is not
/// available then. Scanning stops at `--` so a positional argument that happens
/// to be spelled `--json` cannot switch the mode.
pub fn json_requested<I>(args: I) -> bool
where
    I: IntoIterator,
    I::Item: AsRef<std::ffi::OsStr>,
{
    let mut args = args.into_iter();
    args.next();
    for argument in args {
        let argument = argument.as_ref();
        if argument == "--" {
            return false;
        }
        if argument == "--json" {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_transfer_count_falls_back_to_the_old_variable_name() {
        let old = "ARTIFACT_TRANSFERS";
        assert_eq!(transfers_from(None, None).unwrap(), DEFAULT_TRANSFERS);
        assert_eq!(transfers_from(None, Some(("3", old))).unwrap(), 3);
        assert_eq!(transfers_from(None, Some(("16", old))).unwrap(), 16);
        // The flag or the new variable wins, even over an unusable old value.
        assert_eq!(transfers_from(Some(2), Some(("3", old))).unwrap(), 2);
        assert_eq!(transfers_from(Some(2), Some(("eight", old))).unwrap(), 2);
    }

    #[test]
    fn an_unusable_old_transfer_count_is_refused_without_echoing_it() {
        for value in ["0", "17", "-1", "eight", "", " 4", "256"] {
            let error = transfers_from(None, Some((value, "ARTIFACT_TRANSFERS"))).unwrap_err();
            let text = format!("{error:?}");
            assert!(
                text.contains("ARTIFACT_TRANSFERS must be"),
                "{value:?}: {text}"
            );
            assert!(!text.contains("eight"), "{text}");
        }
    }
    use clap::{CommandFactory, Parser};

    #[test]
    fn json_detection_ignores_arguments_after_a_separator() {
        assert!(json_requested(["etalink", "publish", "x", "--json"]));
        assert!(json_requested(["etalink", "--json"]));
        assert!(!json_requested(["etalink", "publish", "x"]));
        assert!(!json_requested(["etalink", "publish", "--", "--json"]));
        assert!(!json_requested(["etalink"]));
    }

    #[test]
    fn long_help_documents_the_exact_variable_names() {
        use crate::credential::TOKEN_VARIABLE;
        use crate::settings::ENDPOINT_VARIABLE;

        assert!(LONG_ABOUT.contains(TOKEN_VARIABLE), "{LONG_ABOUT}");
        assert!(LONG_ABOUT.contains(ENDPOINT_VARIABLE), "{LONG_ABOUT}");
        let mut command = Cli::command();
        let help = command.render_long_help().to_string();
        assert!(help.contains(TOKEN_VARIABLE), "{help}");
        assert!(help.contains(ENDPOINT_VARIABLE), "{help}");
    }

    #[test]
    fn no_command_accepts_a_credential_value() {
        // A token on the command line must be a usage error, not an accepted
        // secret: command lines are readable by other processes.
        for rejected in [
            vec!["etalink", "publish", "index.html", "--token", "secret"],
            vec!["etalink", "inspect", "art_0", "--token=secret"],
            vec![
                "etalink", "download", "art_0", "--output", "out", "--bearer", "secret",
            ],
            vec!["etalink", "publish", "index.html", "--password", "secret"],
        ] {
            let error = Cli::try_parse_from(&rejected).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }
}
