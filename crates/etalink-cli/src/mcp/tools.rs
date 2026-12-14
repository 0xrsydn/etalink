//! The tool table: what is offered, how arguments become a command, and how a
//! command's report becomes a tool result.
//!
//! Arguments are decoded strictly (unknown members are refused) and then turned
//! into a command line that the CLI's own parser reads, so every flag rule the
//! CLI has (conflicts, duration syntax, ranges, environment defaults) applies
//! unchanged. Every value is attached as `--flag=value` and every positional
//! follows `--`, so no value can be read as a flag. The command then runs
//! through the same `execute` function as the CLI.
//!
//! The shared command code names CLI flags in its messages
//! (`--expires-in applies to a public link; add --public`). A model sees only
//! tool arguments, so the error messages and notices of a tool result name
//! the argument instead (`expiresIn applies to a public link; add public:
//! true`). Report data is never rewritten, and the operator's own flags
//! (`--allow`, `--root`, `--token-file`) keep their names.

use clap::Parser;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use etalink_core::ErrorCode;

use crate::cli::{Cli, Command};
use crate::diagnostics::{self, Diagnostics, Level, Notice};
use crate::failure::{CliError, CliResult};
use crate::report::{Executed, Failed, Report};
use crate::settings::Settings;
use crate::{capabilities, check, delete, inspect, list, publish, retain, views, visibility};

use super::Cancel;
use super::roots::Roots;

/// What the operator allowed beyond the defaults (`--allow`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Gates {
    /// `--allow publish-public`.
    pub publish_public: bool,
    /// `--allow delete`.
    pub delete: bool,
}

impl Gates {
    /// Reads the `--allow` values, which clap has already restricted.
    pub fn from_allow(values: &[String]) -> Self {
        Self {
            publish_public: values.iter().any(|value| value == "publish-public"),
            delete: values.iter().any(|value| value == "delete"),
        }
    }
}

/// Everything a tool call needs.
#[derive(Debug)]
pub struct Context {
    /// Endpoint and credential source, resolved once at startup.
    pub settings: Settings,
    /// The roots model paths are confined to.
    pub roots: Roots,
    /// `--allow`.
    pub gates: Gates,
    /// `--verbose`: local paths may appear in messages.
    pub verbose: bool,
}

/// One tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// `capabilities`.
    Capabilities,
    /// `check`.
    Check,
    /// `publish`.
    Publish,
    /// `list`.
    List,
    /// `inspect`.
    Inspect,
    /// `views`.
    Views,
    /// `make-public`.
    MakePublic,
    /// `make-private`.
    MakePrivate,
    /// `retain`.
    Retain,
    /// `delete`.
    Delete,
}

const ALL: [Tool; 10] = [
    Tool::Capabilities,
    Tool::Check,
    Tool::Publish,
    Tool::List,
    Tool::Inspect,
    Tool::Views,
    Tool::MakePublic,
    Tool::MakePrivate,
    Tool::Retain,
    Tool::Delete,
];

impl Tool {
    /// The tool's MCP name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Capabilities => "etalink_capabilities",
            Self::Check => "etalink_check",
            Self::Publish => "etalink_publish",
            Self::List => "etalink_list",
            Self::Inspect => "etalink_inspect",
            Self::Views => "etalink_views",
            Self::MakePublic => "etalink_make_public",
            Self::MakePrivate => "etalink_make_private",
            Self::Retain => "etalink_retain",
            Self::Delete => "etalink_delete",
        }
    }

    /// Whether this server offers the tool.
    pub fn offered(self, context: &Context) -> bool {
        match self {
            Self::Check | Self::Publish => !context.roots.is_empty(),
            Self::MakePublic => context.gates.publish_public,
            Self::Retain | Self::Delete => context.gates.delete,
            _ => true,
        }
    }

    /// The offered tool with this name.
    pub fn find(name: &str, context: &Context) -> Option<Self> {
        ALL.into_iter()
            .find(|tool| tool.name() == name)
            .filter(|tool| tool.offered(context))
    }

    /// Whether a cancellation must let the call finish (it releases an upload
    /// reservation) instead of dropping it.
    pub fn releases_on_cancel(self) -> bool {
        self == Self::Publish
    }
}

/// The `tools/list` result.
pub fn list_result(context: &Context) -> Value {
    let tools: Vec<Value> = ALL
        .into_iter()
        .filter(|tool| tool.offered(context))
        .map(|tool| definition(tool, context))
        .collect();
    json!({ "tools": tools })
}

/// Runs one call and returns its `CallToolResult`.
pub async fn call(tool: Tool, arguments: Value, context: &Context, cancel: Cancel) -> Value {
    let diagnostics = Diagnostics::collecting(context.verbose);
    let (result, notices) =
        diagnostics::collect(run(tool, arguments, context, diagnostics, cancel)).await;
    match result {
        Ok(rendered) => rendered.into_result(notices),
        Err(error) => Rendered::failure(&error, None).into_result(notices),
    }
}

/// A rendered report, before the notices are added.
struct Rendered {
    structured: Map<String, Value>,
    lines: Vec<String>,
    is_error: bool,
}

impl Rendered {
    fn from_executed<T: Report>(executed: Executed<T>) -> Self {
        match executed {
            Ok(report) => match report_parts(&report) {
                Ok((structured, lines)) => Self {
                    structured,
                    lines,
                    is_error: false,
                },
                Err(error) => Self::failure(&error, None),
            },
            Err(Failed { report, error }) => {
                let partial = report.as_ref().map(report_parts).transpose();
                match partial {
                    Ok(partial) => Self::failure(&error, partial),
                    Err(serialization) => Self::failure(&serialization, None),
                }
            }
        }
    }

    /// The same envelope the CLI writes under `--json`, with the partial
    /// report under `report` when there is one.
    fn failure(error: &CliError, partial: Option<(Map<String, Value>, Vec<String>)>) -> Self {
        let mut structured = match serde_json::to_value(error.envelope()) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        };
        let mut lines = Vec::new();
        if let Some((report, report_lines)) = partial {
            structured.insert("report".to_owned(), Value::Object(report));
            lines.extend(report_lines);
        }
        if let Some(Value::String(message)) = structured
            .get_mut("error")
            .and_then(|body| body.get_mut("message"))
        {
            *message = in_tool_terms(message);
        }
        lines.push(format!(
            "etalink: {}: {}",
            error.code(),
            in_tool_terms(&error.detail())
        ));
        Self {
            structured,
            lines,
            is_error: true,
        }
    }

    fn into_result(mut self, mut notices: Vec<Notice>) -> Value {
        for notice in &mut notices {
            notice.message = in_tool_terms(&notice.message);
        }
        // Notices lead the text, as they lead the result on a terminal.
        let mut text: Vec<String> = notices
            .iter()
            .map(|notice| {
                let label = match notice.level {
                    Level::Warning => "warning",
                    Level::Note => "note",
                };
                format!("{label}: {}", notice.message)
            })
            .collect();
        text.append(&mut self.lines);
        self.structured.insert(
            "notices".to_owned(),
            serde_json::to_value(&notices).unwrap_or_else(|_| Value::Array(Vec::new())),
        );
        json!({
            "content": [{ "type": "text", "text": text.join("\n") }],
            "structuredContent": Value::Object(self.structured),
            "isError": self.is_error,
        })
    }
}

/// The tool argument that sets each CLI flag a message can name. A boolean
/// flag reads as the argument set to `true`.
const ARGUMENT_NAMES: &[(&str, &str)] = &[
    ("directory", "directory: true"),
    ("public", "public: true"),
    ("private", "private: true"),
    ("keep", "keep: true"),
    ("server", "server: true"),
    ("expires-in", "expiresIn"),
    ("delete-after", "deleteAfter"),
    ("preview-image", "previewImage"),
    ("update", "update"),
    ("title", "title"),
    ("kind", "kind"),
    ("mode", "mode"),
    ("manifest", "manifest"),
    ("description", "description"),
    ("temporary", "temporary"),
    ("trial", "trial"),
    ("version", "version"),
    ("limit", "limit"),
    (
        "allow-repository-layout",
        "the CLI's --allow-repository-layout (not offered to tools)",
    ),
];

/// Rewrites each whole `--flag` of [`ARGUMENT_NAMES`] in `text` as its tool
/// argument. Other text, other flags, and a `--` inside a word are kept.
fn in_tool_terms(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("--") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let starts_word = out
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '-');
        let length = after
            .find(|c: char| !(c.is_ascii_lowercase() || c == '-'))
            .unwrap_or(after.len());
        let name = &after[..length];
        match ARGUMENT_NAMES.iter().find(|(flag, _)| *flag == name) {
            Some((_, argument)) if starts_word => {
                out.push_str(argument);
                rest = &after[length..];
            }
            _ => {
                out.push_str("--");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn report_parts<T: Report>(report: &T) -> CliResult<(Map<String, Value>, Vec<String>)> {
    match serde_json::to_value(report) {
        Ok(Value::Object(map)) => Ok((map, report.human())),
        _ => Err(CliError::reason(
            ErrorCode::Internal,
            "the result could not be serialized",
        )),
    }
}

/// Decodes the arguments, applies the gates and the roots, and runs the
/// command.
async fn run(
    tool: Tool,
    arguments: Value,
    context: &Context,
    diagnostics: Diagnostics,
    cancel: Cancel,
) -> CliResult<Rendered> {
    let settings = &context.settings;
    let rendered = match tool {
        Tool::Capabilities => {
            let _: Empty = decode(arguments)?;
            Rendered::from_executed(capabilities::execute(settings, diagnostics).await)
        }
        Tool::Check => {
            let input: BundleInput = decode(arguments)?;
            input.refuse_publish_arguments()?;
            let mut argv = Argv::new("check");
            input.push(&mut argv, context, diagnostics)?;
            let server = input.server.unwrap_or(false);
            argv.flag("server", server);
            let Command::Check(args) = argv.parse(input.path)? else {
                return Err(mismatch());
            };
            let settings = server.then_some(settings);
            Rendered::from_executed(
                check::execute(&args, settings, diagnostics, Some(&context.roots)).await,
            )
        }
        Tool::Publish => {
            let input: BundleInput = decode(arguments)?;
            if input.server.is_some() {
                return Err(not_taken());
            }
            input.require_gates(context.gates)?;
            let mut argv = Argv::new("publish");
            input.push(&mut argv, context, diagnostics)?;
            argv.option("update", input.update.as_deref());
            argv.flag("public", input.public.unwrap_or(false));
            argv.option("expires-in", input.expires_in.as_deref());
            argv.option("delete-after", input.delete_after.as_deref());
            argv.option("temporary", input.temporary.as_deref());
            argv.option("trial", input.trial.as_deref());
            let Command::Publish(args) = argv.parse(input.path)? else {
                return Err(mismatch());
            };
            Rendered::from_executed(
                publish::execute(&args, settings, diagnostics, Some(&context.roots), cancel).await,
            )
        }
        Tool::List => {
            let input: ListInput = decode(arguments)?;
            let mut argv = Argv::new("list");
            argv.option("kind", input.kind.as_deref());
            argv.option("title", input.title.as_deref());
            argv.flag("public", input.public.unwrap_or(false));
            argv.flag("private", input.private.unwrap_or(false));
            argv.option(
                "limit",
                input.limit.map(|limit| limit.to_string()).as_deref(),
            );
            let Command::List(args) = argv.parse_without_positionals()? else {
                return Err(mismatch());
            };
            Rendered::from_executed(list::execute(&args, settings, diagnostics).await)
        }
        Tool::Inspect => {
            let input: ArtifactInput = decode(arguments)?;
            let Command::Inspect(args) = Argv::new("inspect").parse(input.artifact_id)? else {
                return Err(mismatch());
            };
            Rendered::from_executed(inspect::execute(&args, settings, diagnostics).await)
        }
        Tool::Views => {
            let input: ArtifactInput = decode(arguments)?;
            let Command::Views(args) = Argv::new("views").parse(input.artifact_id)? else {
                return Err(mismatch());
            };
            Rendered::from_executed(views::execute(&args, settings, diagnostics).await)
        }
        Tool::MakePublic => {
            let input: MakePublicInput = decode(arguments)?;
            let mut argv = Argv::new("make-public");
            argv.option("version", input.version.as_deref());
            argv.option("expires-in", input.expires_in.as_deref());
            let Command::MakePublic(args) = argv.parse(input.artifact_id)? else {
                return Err(mismatch());
            };
            Rendered::from_executed(visibility::make_public(&args, settings, diagnostics).await)
        }
        Tool::MakePrivate => {
            let input: MakePrivateInput = decode(arguments)?;
            let mut argv = Argv::new("make-private");
            argv.option("version", input.version.as_deref());
            let Command::MakePrivate(args) = argv.parse(input.artifact_id)? else {
                return Err(mismatch());
            };
            Rendered::from_executed(visibility::make_private(&args, settings, diagnostics).await)
        }
        Tool::Retain => {
            let input: RetainInput = decode(arguments)?;
            let mut argv = Argv::new("retain");
            argv.option("delete-after", input.delete_after.as_deref());
            argv.flag("keep", input.keep.unwrap_or(false));
            let Command::Retain(args) = argv.parse(input.artifact_id)? else {
                return Err(mismatch());
            };
            Rendered::from_executed(retain::execute(&args, settings, diagnostics).await)
        }
        Tool::Delete => {
            let input: DeleteInput = decode(arguments)?;
            if input.artifact_ids.is_empty() || input.artifact_ids.len() > MAX_DELETE_IDS {
                return Err(CliError::reason(
                    ErrorCode::InvalidRequest,
                    format!("artifactIds must hold 1 to {MAX_DELETE_IDS} identifiers"),
                ));
            }
            let mut argv = Argv::new("delete");
            argv.positionals(input.artifact_ids);
            let Command::Delete(args) = argv.parse_without_positionals()? else {
                return Err(mismatch());
            };
            Rendered::from_executed(delete::execute(&args, settings, diagnostics).await)
        }
    };
    Ok(rendered)
}

/// The most identifiers one `etalink_delete` call takes.
const MAX_DELETE_IDS: usize = 100;

fn mismatch() -> CliError {
    CliError::reason(
        ErrorCode::Internal,
        "the tool arguments selected another command",
    )
}

/// Decodes tool arguments, refusing unknown members and wrong types. The
/// message names the problem but never repeats a value.
fn decode<T: DeserializeOwned>(arguments: Value) -> CliResult<T> {
    let arguments = match arguments {
        Value::Null => Value::Object(Map::new()),
        other => other,
    };
    serde_json::from_value(arguments).map_err(|error| {
        let category = if error.to_string().contains("unknown field") {
            NOT_TAKEN
        } else if error.to_string().contains("missing field") {
            "a required argument is missing"
        } else {
            "an argument has the wrong type"
        };
        CliError::reason(
            ErrorCode::InvalidRequest,
            format!("invalid tool arguments: {category}"),
        )
    })
}

/// A command line built from tool arguments.
struct Argv(Vec<String>);

impl Argv {
    fn new(command: &str) -> Self {
        Self(vec!["etalink".to_owned(), command.to_owned()])
    }

    fn flag(&mut self, name: &str, on: bool) {
        if on {
            self.0.push(format!("--{name}"));
        }
    }

    /// `--name=value`: the value is bound to its flag whatever it contains.
    fn option(&mut self, name: &str, value: Option<&str>) {
        if let Some(value) = value {
            self.0.push(format!("--{name}={value}"));
        }
    }

    /// Values after `--`, never read as flags.
    fn positionals(&mut self, values: Vec<String>) {
        self.0.push("--".to_owned());
        self.0.extend(values);
    }

    fn parse(mut self, positional: String) -> CliResult<Command> {
        self.positionals(vec![positional]);
        self.parse_without_positionals()
    }

    fn parse_without_positionals(self) -> CliResult<Command> {
        Cli::try_parse_from(self.0)
            .map(|cli| cli.command)
            .map_err(|error| {
                CliError::reason(
                    ErrorCode::InvalidRequest,
                    format!(
                        "invalid tool arguments: {}",
                        crate::usage::message(error.kind())
                    ),
                )
            })
    }
}

/// No arguments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

const NOT_TAKEN: &str = "an argument this tool does not take";

fn not_taken() -> CliError {
    CliError::reason(
        ErrorCode::InvalidRequest,
        format!("invalid tool arguments: {NOT_TAKEN}"),
    )
}

/// The arguments of `check` and `publish`, in one strict struct: serde cannot
/// refuse unknown members of a flattened struct, so each tool refuses the
/// members of the other instead.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BundleInput {
    path: String,
    directory: Option<bool>,
    manifest: Option<String>,
    title: Option<String>,
    description: Option<String>,
    preview_image: Option<String>,
    kind: Option<String>,
    mode: Option<String>,
    /// `check` only.
    server: Option<bool>,
    /// `publish` only, from here on.
    update: Option<String>,
    public: Option<bool>,
    expires_in: Option<String>,
    delete_after: Option<String>,
    temporary: Option<String>,
    trial: Option<String>,
}

impl BundleInput {
    fn refuse_publish_arguments(&self) -> CliResult<()> {
        let given = self.update.is_some()
            || self.public.is_some()
            || self.expires_in.is_some()
            || self.delete_after.is_some()
            || self.temporary.is_some()
            || self.trial.is_some();
        if given { Err(not_taken()) } else { Ok(()) }
    }

    /// Confines the paths and adds the bundle flags.
    fn push(&self, argv: &mut Argv, context: &Context, diagnostics: Diagnostics) -> CliResult<()> {
        context.roots.check(&self.path, diagnostics)?;
        if let Some(manifest) = &self.manifest {
            context.roots.check(manifest, diagnostics)?;
        }
        argv.flag("directory", self.directory.unwrap_or(false));
        argv.option("manifest", self.manifest.as_deref());
        argv.option("title", self.title.as_deref());
        argv.option("description", self.description.as_deref());
        argv.option("preview-image", self.preview_image.as_deref());
        argv.option("kind", self.kind.as_deref());
        argv.option("mode", self.mode.as_deref());
        Ok(())
    }
}

impl BundleInput {
    /// Refuses, before anything is read, a request this server was not
    /// started to allow. The server still checks the credential's scopes.
    fn require_gates(&self, gates: Gates) -> CliResult<()> {
        let public =
            self.public.unwrap_or(false) || self.temporary.is_some() || self.trial.is_some();
        let updates = self.update.is_some();
        let deletes =
            self.delete_after.is_some() || self.temporary.is_some() || self.trial.is_some();
        if (public || updates) && !gates.publish_public {
            let what = if updates && !public {
                "updating an artifact (which can replace content at an existing public link)"
            } else {
                "a public link"
            };
            return Err(not_allowed(what, "publish-public"));
        }
        if deletes && !gates.delete {
            return Err(not_allowed("a scheduled deletion", "delete"));
        }
        Ok(())
    }
}

fn not_allowed(what: &str, gate: &str) -> CliError {
    CliError::reason(
        ErrorCode::Forbidden,
        format!("{what} needs this MCP server to be started with --allow {gate}"),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    kind: Option<String>,
    title: Option<String>,
    public: Option<bool>,
    private: Option<bool>,
    limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ArtifactInput {
    artifact_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct MakePublicInput {
    artifact_id: String,
    version: Option<String>,
    expires_in: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct MakePrivateInput {
    artifact_id: String,
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RetainInput {
    artifact_id: String,
    delete_after: Option<String>,
    keep: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteInput {
    artifact_ids: Vec<String>,
}

/// A JSON Schema property.
fn property(kind: &str, description: &str) -> Value {
    json!({ "type": kind, "description": description })
}

const DURATION: &str = "A duration: one positive count and one unit of s, m, h, d, or w, for \
                        example 30m, 12h, 7d, or 2w.";
const ARTIFACT_ID: &str = "Artifact identifier, for example art_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a.";

fn bundle_properties(context: &Context) -> Map<String, Value> {
    let roots: Vec<&str> = context.roots.paths().collect();
    let mut properties = Map::new();
    properties.insert(
        "path".to_owned(),
        property(
            "string",
            &format!(
                "Absolute path of a finished file, or with directory: true of a build-output \
                 directory. It must be in normal form (no . or .. components, no trailing or \
                 repeated slash), contain no symbolic link, and lie inside one of: {}.",
                roots.join(", ")
            ),
        ),
    );
    for (name, kind, description) in [
        (
            "directory",
            "boolean",
            "Treat path as an explicit build-output directory and include its files.",
        ),
        (
            "manifest",
            "string",
            "Absolute path of a manifest document to use instead of a generated one, under the same rules as path. A directory uses artifact.json in its root when this is absent.",
        ),
        ("title", "string", "Title for a generated manifest."),
        (
            "description",
            "string",
            "Link-preview description for a generated manifest (1 to 300 characters).",
        ),
        (
            "previewImage",
            "string",
            "Bundle-relative path of a PNG or JPEG file in the upload, used as the link preview image of a generated manifest.",
        ),
        (
            "kind",
            "string",
            "Artifact kind for a generated manifest: web, media, or file.",
        ),
        (
            "mode",
            "string",
            "How a public link presents a generated web artifact: sandboxed (default) or direct.",
        ),
    ] {
        properties.insert(name.to_owned(), property(kind, description));
    }
    properties
}

fn schema(properties: Map<String, Value>, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": required,
        "additionalProperties": false,
    })
}

fn annotations(read_only: bool, destructive: bool, idempotent: bool, open_world: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": open_world,
    })
}

fn definition(tool: Tool, context: &Context) -> Value {
    let gates = context.gates;
    let (title, description, input_schema, hints) = match tool {
        Tool::Capabilities => (
            "Server capabilities",
            "Report what the connected Etalink server accepts: build, schema versions, \
             presentation profiles, and transfer limits."
                .to_owned(),
            schema(Map::new(), &[]),
            annotations(true, false, true, false),
        ),
        Tool::Check => {
            let mut properties = bundle_properties(context);
            properties.insert(
                "server".to_owned(),
                property("boolean", "Also compare the bundle with the connected server's limits and profiles. No upload is made."),
            );
            (
                "Check a bundle",
                "Check a finished file or build-output directory locally, without uploading \
                 it: manifest, media types, local references, size, and file count. A check \
                 with problems is an error result that still carries the report."
                    .to_owned(),
                schema(properties, &["path"]),
                annotations(true, false, true, false),
            )
        }
        Tool::Publish => {
            let mut properties = bundle_properties(context);
            properties.insert("update".to_owned(), property("string", &format!("Add the upload as a new version of this artifact instead of creating one. An existing public link of the artifact serves the new version at once. {ARTIFACT_ID}")));
            if gates.publish_public {
                properties.insert("public".to_owned(), property("boolean", "Also create (or keep) a public read-only link that anyone can open and that always serves the newest version."));
                properties.insert(
                    "expiresIn".to_owned(),
                    property(
                        "string",
                        &format!("With public: the link stops working after this long. {DURATION}"),
                    ),
                );
            }
            if gates.delete {
                properties.insert(
                    "deleteAfter".to_owned(),
                    property(
                        "string",
                        &format!("Delete the artifact this long after the upload. {DURATION}"),
                    ),
                );
            }
            if gates.publish_public && gates.delete {
                properties.insert(
                    "temporary".to_owned(),
                    property(
                        "string",
                        &format!("Share publicly for this long, then delete. {DURATION}"),
                    ),
                );
                properties.insert("trial".to_owned(), property("string", &format!("Publish a separate trial copy with a public link that stops, and is deleted, after this long. With update, the named artifact is not changed. {DURATION}")));
            }
            (
                "Publish an artifact",
                "Validate a finished file or build-output directory and upload it. The result \
                 is private unless a public link is requested; a public result carries its url. \
                 Hidden or secret-looking names are reported in notices: read them."
                    .to_owned(),
                schema(properties, &["path"]),
                annotations(false, false, false, true),
            )
        }
        Tool::List => {
            let mut properties = Map::new();
            properties.insert(
                "kind".to_owned(),
                property(
                    "string",
                    "Only artifacts of this kind: web, media, or file.",
                ),
            );
            properties.insert(
                "title".to_owned(),
                property(
                    "string",
                    "Only artifacts whose title contains this text (ASCII case ignored).",
                ),
            );
            properties.insert(
                "public".to_owned(),
                property("boolean", "Only artifacts with an active public link."),
            );
            properties.insert(
                "private".to_owned(),
                property("boolean", "Only artifacts without a public link."),
            );
            properties.insert("limit".to_owned(), json!({ "type": "integer", "minimum": 1, "maximum": 100, "description": "At most this many artifacts (default 100)." }));
            (
                "List artifacts",
                "List your artifacts, newest first, with their public URLs.".to_owned(),
                schema(properties, &[]),
                annotations(true, false, true, false),
            )
        }
        Tool::Inspect | Tool::Views => {
            let mut properties = Map::new();
            properties.insert("artifactId".to_owned(), property("string", ARTIFACT_ID));
            let (title, description) = if tool == Tool::Inspect {
                (
                    "Inspect an artifact",
                    "Show the committed metadata of one artifact.",
                )
            } else {
                (
                    "Artifact views",
                    "Show how often an artifact's public links were opened, when the server counts views.",
                )
            };
            (
                title,
                description.to_owned(),
                schema(properties, &["artifactId"]),
                annotations(true, false, true, false),
            )
        }
        Tool::MakePublic => {
            let mut properties = Map::new();
            properties.insert("artifactId".to_owned(), property("string", ARTIFACT_ID));
            properties.insert(
                "version".to_owned(),
                property(
                    "string",
                    "Pin the link to this version instead of following the newest one.",
                ),
            );
            properties.insert(
                "expiresIn".to_owned(),
                property(
                    "string",
                    &format!("The link stops working after this long. {DURATION}"),
                ),
            );
            (
                "Make an artifact public",
                "Create or reuse a public read-only link that anyone can open, and return its url."
                    .to_owned(),
                schema(properties, &["artifactId"]),
                annotations(false, false, true, true),
            )
        }
        Tool::MakePrivate => {
            let mut properties = Map::new();
            properties.insert("artifactId".to_owned(), property("string", ARTIFACT_ID));
            properties.insert(
                "version".to_owned(),
                property("string", "Withdraw only this version's pinned link."),
            );
            (
                "Make an artifact private",
                "Withdraw every public link of an artifact, or one pinned link.".to_owned(),
                schema(properties, &["artifactId"]),
                annotations(false, true, true, false),
            )
        }
        Tool::Retain => {
            let mut properties = Map::new();
            properties.insert("artifactId".to_owned(), property("string", ARTIFACT_ID));
            properties.insert("deleteAfter".to_owned(), property("string", &format!("Delete the artifact this long from now, replacing any earlier schedule. {DURATION}")));
            properties.insert(
                "keep".to_owned(),
                property(
                    "boolean",
                    "Cancel a scheduled deletion that has not passed yet.",
                ),
            );
            (
                "Schedule deletion",
                "Schedule (deleteAfter) or cancel (keep: true) an artifact's deletion. Give \
                 exactly one of the two."
                    .to_owned(),
                schema(properties, &["artifactId"]),
                annotations(false, true, true, false),
            )
        }
        Tool::Delete => {
            let mut properties = Map::new();
            properties.insert(
                "artifactIds".to_owned(),
                json!({
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1,
                    "maxItems": MAX_DELETE_IDS,
                    "description": "Artifacts to delete. Every identifier is checked before the first deletion.",
                }),
            );
            (
                "Delete artifacts",
                "Delete artifacts permanently: every later read is refused, and public links stop."
                    .to_owned(),
                schema(properties, &["artifactIds"]),
                annotations(false, true, true, false),
            )
        }
    };
    json!({
        "name": tool.name(),
        "title": title,
        "description": description,
        "inputSchema": input_schema,
        "annotations": hints,
    })
}
