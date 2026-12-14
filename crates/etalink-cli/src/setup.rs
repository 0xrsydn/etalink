//! `etalink setup`: installs the Etalink agent skill for coding agents.
//!
//! The skill is one `SKILL.md`, compiled into this binary so that the installed
//! copy describes the CLI that installed it. Each agent reads skills from a
//! directory of its own:
//!
//! | Agent | User scope | Project scope (`--project`) |
//! | --- | --- | --- |
//! | `antigravity` (alias `agy`) | `~/.gemini/config/skills` | `./.agents/skills` |
//! | `claude` | `$CLAUDE_CONFIG_DIR/skills`, else `~/.claude/skills` | `./.claude/skills` |
//! | `codex` | `~/.agents/skills` | `./.agents/skills` |
//! | `pi` | `$PI_CODING_AGENT_DIR/skills`, else `~/.pi/agent/skills` | `./.pi/skills` |
//!
//! pi also reads the `.agents/skills` directory of the same scope, and keeps
//! the first of two skills with one name (with a warning). Under `--project`,
//! `antigravity` and `codex` both use `./.agents/skills`. So an agent whose
//! `.agents/skills` copy was already handled earlier in the same run (or, for
//! `pi`, already exists on disk) is *covered*, and nothing is written for it.
//!
//! Rules this command keeps:
//!
//! - Nothing is written unless an agent is named, and `--dry-run` writes
//!   nothing at all.
//! - An existing `SKILL.md` is never replaced without `--force`: identical
//!   content is `unchanged`, other content is `kept`.
//! - The agent's directory and its `skills` directory may be symbolic links
//!   (a dotfiles layout); they are created when absent. The `etalink` skill
//!   directory is opened without following a link, and the file is written
//!   relative to that handle: created exclusively under a temporary name, then
//!   renamed into place (without replacing anything unless `--force`). With
//!   `--force` a `SKILL.md` that is a symbolic link is itself replaced; its
//!   target is never written.
//! - No agent configuration, MCP setting, or credential is read or changed.
//! - Errors name the agent, not the path, unless `--verbose` is passed. The
//!   report shows each path, with the home directory written as `~`.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use serde::Serialize;

use etalink_core::{Error, ErrorCode};

use crate::cli::SetupArgs;
use crate::diagnostics::{Diagnostics, sanitize_text};
use crate::failure::CliError;
use crate::report::{Executed, Failed, Report};
use crate::safe_fs::commit;

/// The skill, as installed.
pub const SKILL: &str = include_str!("../skill/SKILL.md");

/// The skill's directory name, which is also its `name`.
const SKILL_NAME: &str = "etalink";

/// The file every agent loads.
const SKILL_FILE: &str = "SKILL.md";

/// The variable that relocates Claude Code's configuration directory.
const CLAUDE_VARIABLE: &str = "CLAUDE_CONFIG_DIR";

/// The variable that relocates pi's agent directory.
const PI_VARIABLE: &str = "PI_CODING_AGENT_DIR";

/// An existing `SKILL.md` larger than this is not read: it is not this skill.
const MAX_COMPARED_BYTES: u64 = 256 * 1024;

/// A coding agent that `setup` installs the skill for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    /// Google Antigravity (`antigravity`, or its CLI alias `agy`).
    Antigravity,
    /// Claude Code.
    Claude,
    /// OpenAI Codex.
    Codex,
    /// pi.
    Pi,
}

impl Agent {
    /// Parses one agent name.
    fn parse(name: &str) -> Option<Self> {
        match name {
            "antigravity" | "agy" => Some(Self::Antigravity),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            _ => None,
        }
    }

    /// The agent's name on the command line and in the report.
    fn name(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    /// True when this agent's own skills directory is the shared `.agents/skills`
    /// directory for this scope.
    fn uses_shared_dir(self, project: bool) -> bool {
        matches!(self, Self::Codex) || (project && matches!(self, Self::Antigravity))
    }
}

/// The environment `setup` resolves its directories from.
#[derive(Debug, Clone, Default)]
pub struct Environment {
    /// `HOME`.
    pub home: Option<OsString>,
    /// `CLAUDE_CONFIG_DIR`.
    pub claude_config_dir: Option<OsString>,
    /// `PI_CODING_AGENT_DIR`.
    pub pi_agent_dir: Option<OsString>,
    /// The current directory, for `--project`.
    pub current_dir: Option<PathBuf>,
}

impl Environment {
    /// Reads the process environment.
    pub fn from_process() -> Self {
        Self {
            home: std::env::var_os("HOME"),
            claude_config_dir: std::env::var_os(CLAUDE_VARIABLE),
            pi_agent_dir: std::env::var_os(PI_VARIABLE),
            current_dir: std::env::current_dir().ok(),
        }
    }
}

/// What `setup` did, or would do, for one agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The skill was written where there was none.
    Installed,
    /// A different `SKILL.md` was replaced (`--force`).
    Replaced,
    /// The installed `SKILL.md` is this version already.
    Unchanged,
    /// A different `SKILL.md` exists and was left alone.
    Kept,
    /// Another agent's `.agents/skills` copy already serves this agent, so
    /// nothing was written for it.
    Covered,
}

impl Outcome {
    /// The human verb, in the tense that fits a dry run or a real one.
    fn verb(self, dry_run: bool) -> &'static str {
        match (self, dry_run) {
            (Self::Installed, false) => "installed",
            (Self::Installed, true) => "would install",
            (Self::Replaced, false) => "replaced",
            (Self::Replaced, true) => "would replace",
            (Self::Unchanged, _) => "unchanged",
            (Self::Kept, false) => "kept",
            (Self::Kept, true) => "would keep",
            (Self::Covered, _) => "covered by",
        }
    }
}

/// One line of the `setup` report.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupEntry {
    /// The agent.
    pub agent: Agent,
    /// What happened.
    pub outcome: Outcome,
    /// The `SKILL.md` the agent reads, with the home directory as `~` and a
    /// project path relative to the current directory.
    pub path: String,
}

/// `setup` output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupReport {
    /// The skill's name.
    pub skill: &'static str,
    /// `user` or `project`.
    pub scope: &'static str,
    /// True when nothing was written.
    pub dry_run: bool,
    /// One entry per agent, in installation order.
    pub agents: Vec<SetupEntry>,
}

impl Report for SetupReport {
    fn human(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .agents
            .iter()
            .map(|entry| {
                format!(
                    "{}: {} {}",
                    entry.agent.name(),
                    entry.outcome.verb(self.dry_run),
                    entry.path
                )
            })
            .collect();
        if self
            .agents
            .iter()
            .any(|entry| entry.outcome == Outcome::Kept)
        {
            lines.push(
                "An existing SKILL.md differs from this version; --force replaces it.".to_owned(),
            );
        }
        if !self.dry_run
            && self
                .agents
                .iter()
                .any(|entry| matches!(entry.outcome, Outcome::Installed | Outcome::Replaced))
        {
            lines.push("Start a new agent session to load the skill.".to_owned());
        }
        lines
    }
}

/// Where one agent's skill lives.
#[derive(Debug)]
struct Target {
    agent: Agent,
    /// The `skills` directory.
    skills: PathBuf,
    /// The report's form of `skills/etalink/SKILL.md`.
    display: String,
}

/// Runs `setup`.
pub fn execute(
    args: &SetupArgs,
    environment: &Environment,
    diagnostics: Diagnostics,
) -> Executed<SetupReport> {
    let agents = parse_agents(&args.agents)?;
    let targets = agents
        .iter()
        .map(|agent| resolve(*agent, args.project, environment))
        .collect::<Result<Vec<_>, _>>()?;
    let mut report = SetupReport {
        skill: SKILL_NAME,
        scope: if args.project { "project" } else { "user" },
        dry_run: args.dry_run,
        agents: Vec::with_capacity(targets.len()),
    };
    let mut shared_handled = false;
    for target in &targets {
        match setup_one(target, shared_handled, args, environment, diagnostics) {
            Ok(entry) => {
                if target.agent.uses_shared_dir(args.project) {
                    shared_handled = true;
                }
                report.agents.push(entry);
            }
            // The agents already done are reported before the failure.
            Err(error) => return Err(Failed::after(report, error)),
        }
    }
    Ok(report)
}

/// Installs, or plans, the skill for one agent.
fn setup_one(
    target: &Target,
    shared_handled: bool,
    args: &SetupArgs,
    environment: &Environment,
    diagnostics: Diagnostics,
) -> Result<SetupEntry, CliError> {
    if target.agent.uses_shared_dir(args.project) && shared_handled {
        return Ok(SetupEntry {
            agent: target.agent,
            outcome: Outcome::Covered,
            path: target.display.clone(),
        });
    }
    if target.agent == Agent::Pi {
        let shared = resolve(Agent::Codex, args.project, environment)?;
        if shared_handled || exists(&shared.skills, diagnostics)? {
            return Ok(SetupEntry {
                agent: Agent::Pi,
                outcome: Outcome::Covered,
                path: shared.display,
            });
        }
    }
    let outcome = install(target, args.force, args.dry_run, diagnostics)?;
    Ok(SetupEntry {
        agent: target.agent,
        outcome,
        path: target.display.clone(),
    })
}

/// Parses, orders, and deduplicates the agent names.
fn parse_agents(names: &[String]) -> Result<Vec<Agent>, CliError> {
    if names.is_empty() {
        return Err(CliError::reason(
            ErrorCode::InvalidRequest,
            "name one or more agents: antigravity (or agy), claude, codex, or pi",
        ));
    }
    let mut agents = Vec::with_capacity(names.len());
    for name in names {
        let Some(agent) = Agent::parse(name) else {
            // The value is not echoed: an argument on a command line may be
            // anything an operator pasted.
            return Err(CliError::reason(
                ErrorCode::InvalidRequest,
                "unknown agent; choose antigravity (or agy), claude, codex, or pi",
            ));
        };
        agents.push(agent);
    }
    agents.sort();
    agents.dedup();
    Ok(agents)
}

/// Resolves one agent's skills directory.
fn resolve(agent: Agent, project: bool, environment: &Environment) -> Result<Target, CliError> {
    if project {
        let base = project_base(environment)?;
        let relative: &[&str] = match agent {
            Agent::Antigravity | Agent::Codex => &[".agents", "skills"],
            Agent::Claude => &[".claude", "skills"],
            Agent::Pi => &[".pi", "skills"],
        };
        return Ok(project_target(agent, &base, relative));
    }
    let home = home(environment)?;
    let skills = match agent {
        Agent::Antigravity => home.join(".gemini").join("config").join("skills"),
        Agent::Claude => relocated(environment.claude_config_dir.as_ref(), CLAUDE_VARIABLE)?
            .unwrap_or_else(|| home.join(".claude"))
            .join("skills"),
        Agent::Codex => home.join(".agents").join("skills"),
        Agent::Pi => relocated(environment.pi_agent_dir.as_ref(), PI_VARIABLE)?
            .unwrap_or_else(|| home.join(".pi").join("agent"))
            .join("skills"),
    };
    let display = display_user(&skills, &home);
    Ok(Target {
        agent,
        skills,
        display,
    })
}

/// A project-scope target under `base`.
fn project_target(agent: Agent, base: &Path, relative: &[&str]) -> Target {
    let skills = relative
        .iter()
        .fold(base.to_path_buf(), |path, part| path.join(part));
    let display = format!("./{}/{SKILL_NAME}/{SKILL_FILE}", relative.join("/"));
    Target {
        agent,
        skills,
        display,
    }
}

/// `HOME`, which must be an absolute path.
fn home(environment: &Environment) -> Result<PathBuf, CliError> {
    match environment.home.as_ref().map(PathBuf::from) {
        Some(home) if home.is_absolute() => Ok(home),
        _ => Err(CliError::reason(
            ErrorCode::InvalidRequest,
            "HOME is not set to an absolute path",
        )),
    }
}

/// The current directory, for `--project`.
fn project_base(environment: &Environment) -> Result<PathBuf, CliError> {
    environment
        .current_dir
        .clone()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            CliError::reason(
                ErrorCode::InvalidRequest,
                "the current directory could not be read",
            )
        })
}

/// A directory that a variable relocates. An empty value counts as unset; a
/// relative one is refused rather than resolved against the current directory.
fn relocated(value: Option<&OsString>, variable: &str) -> Result<Option<PathBuf>, CliError> {
    match value {
        None => Ok(None),
        Some(value) if value.is_empty() => Ok(None),
        Some(value) => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                Ok(Some(path))
            } else {
                Err(CliError::reason(
                    ErrorCode::InvalidRequest,
                    format!("{variable} must be an absolute path"),
                ))
            }
        }
    }
}

/// The report's form of a user-scope `SKILL.md`: `~/…` under the home
/// directory, else the full path.
fn display_user(skills: &Path, home: &Path) -> String {
    let file = skills.join(SKILL_NAME).join(SKILL_FILE);
    let text = match file.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => file.display().to_string(),
    };
    sanitize_text(&text)
}

/// True when `skills/etalink/SKILL.md` exists, whatever its type.
fn exists(skills: &Path, diagnostics: Diagnostics) -> Result<bool, CliError> {
    let Some(directory) = open_skill_directory(skills, Agent::Codex, false, diagnostics)? else {
        return Ok(false);
    };
    match rustix::fs::statat(&directory, SKILL_FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(fs_error(
            Agent::Codex,
            "could not be inspected",
            error,
            skills,
            diagnostics,
        )),
    }
}

/// What is at `skills/etalink/SKILL.md` now.
enum Existing {
    Missing,
    Same,
    Different,
}

/// Installs, or plans, one agent's skill.
fn install(
    target: &Target,
    force: bool,
    dry_run: bool,
    diagnostics: Diagnostics,
) -> Result<Outcome, CliError> {
    let directory = open_skill_directory(&target.skills, target.agent, !dry_run, diagnostics)?;
    let existing = match &directory {
        Some(directory) => inspect(directory, target, diagnostics)?,
        None => Existing::Missing,
    };
    let outcome = match existing {
        Existing::Missing => Outcome::Installed,
        Existing::Same => Outcome::Unchanged,
        Existing::Different if force => Outcome::Replaced,
        Existing::Different => Outcome::Kept,
    };
    if dry_run || !matches!(outcome, Outcome::Installed | Outcome::Replaced) {
        return Ok(outcome);
    }
    let Some(directory) = directory else {
        return Err(CliError::local(Error::Internal(
            "the skill directory was not opened".to_owned(),
        )));
    };
    write(
        &directory,
        target,
        outcome == Outcome::Replaced,
        diagnostics,
    )?;
    Ok(outcome)
}

/// Opens `skills/etalink` without following a link at `etalink`.
///
/// With `create`, `skills` (and its parents) and `etalink` are created when
/// absent. Without it, a missing directory is `Ok(None)`.
fn open_skill_directory(
    skills: &Path,
    agent: Agent,
    create: bool,
    diagnostics: Diagnostics,
) -> Result<Option<OwnedFd>, CliError> {
    if create && let Err(error) = std::fs::create_dir_all(skills) {
        return Err(CliError::reason(
            ErrorCode::InvalidPath,
            format!(
                "the {} skills directory could not be created: {}{}",
                agent.name(),
                sanitize_text(&error.to_string()),
                diagnostics.path_suffix(skills)
            ),
        ));
    }
    // The agent's own directories may be links the operator made; only the
    // directory this command owns is opened without following one.
    let parent = match rustix::fs::openat(
        rustix::fs::CWD,
        skills,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(parent) => parent,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(error) => {
            return Err(fs_error(
                agent,
                "skills directory could not be opened",
                error,
                skills,
                diagnostics,
            ));
        }
    };
    if create {
        match rustix::fs::mkdirat(&parent, SKILL_NAME, Mode::from_bits_truncate(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => {
                return Err(fs_error(
                    agent,
                    "skill directory could not be created",
                    error,
                    skills,
                    diagnostics,
                ));
            }
        }
    }
    match rustix::fs::openat(
        &parent,
        SKILL_NAME,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(directory) => Ok(Some(directory)),
        Err(Errno::NOENT) if !create => Ok(None),
        // Linux reports a link opened with `O_DIRECTORY | O_NOFOLLOW` as
        // `ENOTDIR`, so the entry's own type tells the two cases apart.
        Err(Errno::LOOP) => Err(symlinked(agent, skills, diagnostics)),
        Err(Errno::NOTDIR)
            if rustix::fs::statat(&parent, SKILL_NAME, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink) =>
        {
            Err(symlinked(agent, skills, diagnostics))
        }
        Err(Errno::NOTDIR) => Err(CliError::reason(
            ErrorCode::InvalidPath,
            format!(
                "the {} skill directory is not a directory{}",
                agent.name(),
                diagnostics.path_suffix(&skills.join(SKILL_NAME))
            ),
        )),
        Err(error) => Err(fs_error(
            agent,
            "skill directory could not be opened",
            error,
            skills,
            diagnostics,
        )),
    }
}

/// The refusal for an `etalink` skill directory that is a symbolic link.
fn symlinked(agent: Agent, skills: &Path, diagnostics: Diagnostics) -> CliError {
    CliError::reason(
        ErrorCode::InvalidPath,
        format!(
            "the {} skill directory is a symbolic link; refusing to write through it{}",
            agent.name(),
            diagnostics.path_suffix(&skills.join(SKILL_NAME))
        ),
    )
}

/// Compares an existing `SKILL.md` with this version.
fn inspect(
    directory: &OwnedFd,
    target: &Target,
    diagnostics: Diagnostics,
) -> Result<Existing, CliError> {
    let stat = match rustix::fs::statat(directory, SKILL_FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(Existing::Missing),
        Err(error) => {
            return Err(fs_error(
                target.agent,
                "SKILL.md could not be inspected",
                error,
                &target.skills,
                diagnostics,
            ));
        }
    };
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => {}
        // A link is someone's own arrangement: it is kept, and with --force
        // the link itself is replaced.
        FileType::Symlink => return Ok(Existing::Different),
        _ => {
            return Err(CliError::reason(
                ErrorCode::InvalidPath,
                format!(
                    "the {} SKILL.md is not a regular file{}",
                    target.agent.name(),
                    diagnostics.path_suffix(&target.skills.join(SKILL_NAME).join(SKILL_FILE))
                ),
            ));
        }
    }
    let handle = rustix::fs::openat(
        directory,
        SKILL_FILE,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        fs_error(
            target.agent,
            "SKILL.md could not be read",
            error,
            &target.skills,
            diagnostics,
        )
    })?;
    let mut content = Vec::new();
    std::fs::File::from(handle)
        .take(MAX_COMPARED_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(|error| io_error(target, "SKILL.md could not be read", &error, diagnostics))?;
    if content == SKILL.as_bytes() {
        Ok(Existing::Same)
    } else {
        Ok(Existing::Different)
    }
}

/// Writes the skill under a temporary name and renames it into place.
fn write(
    directory: &OwnedFd,
    target: &Target,
    replace: bool,
    diagnostics: Diagnostics,
) -> Result<(), CliError> {
    let temporary = temporary_name()?;
    let handle = rustix::fs::openat(
        directory,
        &temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o644),
    )
    .map_err(|error| {
        fs_error(
            target.agent,
            "SKILL.md could not be created",
            error,
            &target.skills,
            diagnostics,
        )
    })?;
    let mut file = std::fs::File::from(handle);
    let written = file
        .write_all(SKILL.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| io_error(target, "SKILL.md could not be written", &error, diagnostics));
    drop(file);
    let committed = written.and_then(|()| {
        commit(
            directory,
            &temporary,
            OsStr::new(SKILL_FILE),
            replace,
            diagnostics,
        )
        .map_err(CliError::local)
    });
    if committed.is_err() {
        let _ = rustix::fs::unlinkat(directory, &temporary, AtFlags::empty());
    }
    committed
}

/// A fresh temporary file name, hidden and unique to this attempt.
fn temporary_name() -> Result<OsString, CliError> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|error| {
        CliError::local(Error::Internal(format!(
            "operating-system randomness unavailable: {error}"
        )))
    })?;
    let suffix: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(OsString::from(format!(".{SKILL_FILE}.{suffix}.tmp")))
}

/// A filesystem refusal that names the agent, and the path only under
/// `--verbose`.
fn fs_error(
    agent: Agent,
    what: &str,
    error: Errno,
    path: &Path,
    diagnostics: Diagnostics,
) -> CliError {
    CliError::reason(
        ErrorCode::InvalidPath,
        format!(
            "the {} {what}: {}{}",
            agent.name(),
            sanitize_text(&error.to_string()),
            diagnostics.path_suffix(path)
        ),
    )
}

/// An I/O refusal for one target.
fn io_error(
    target: &Target,
    what: &str,
    error: &std::io::Error,
    diagnostics: Diagnostics,
) -> CliError {
    CliError::reason(
        ErrorCode::InvalidPath,
        format!(
            "the {} {what}: {}{}",
            target.agent.name(),
            sanitize_text(&error.to_string()),
            diagnostics.path_suffix(&target.skills)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(home: Option<&str>) -> Environment {
        Environment {
            home: home.map(OsString::from),
            claude_config_dir: None,
            pi_agent_dir: None,
            current_dir: None,
        }
    }

    /// The directory rules, including the cases a test cannot set up through
    /// the binary without a real home: no HOME, a relative HOME, and the user
    /// and project forms of each path.
    #[test]
    fn directories_follow_the_variables_and_refuse_relative_values() {
        let environment = at(Some("/home/someone"));
        for (agent, skills) in [
            (Agent::Antigravity, "/home/someone/.gemini/config/skills"),
            (Agent::Claude, "/home/someone/.claude/skills"),
            (Agent::Codex, "/home/someone/.agents/skills"),
            (Agent::Pi, "/home/someone/.pi/agent/skills"),
        ] {
            assert_eq!(
                resolve(agent, false, &environment).unwrap().skills,
                Path::new(skills)
            );
        }

        let mut relocated = at(Some("/home/someone"));
        relocated.claude_config_dir = Some("/srv/claude".into());
        relocated.pi_agent_dir = Some(OsString::new());
        let claude = resolve(Agent::Claude, false, &relocated).unwrap();
        assert_eq!(
            claude.display, "/srv/claude/skills/etalink/SKILL.md",
            "outside home"
        );
        let pi = resolve(Agent::Pi, false, &relocated).unwrap();
        assert_eq!(
            pi.skills,
            Path::new("/home/someone/.pi/agent/skills"),
            "empty is unset"
        );

        relocated.pi_agent_dir = Some("relative/pi".into());
        let error = resolve(Agent::Pi, false, &relocated).unwrap_err();
        assert!(
            error.detail().contains("PI_CODING_AGENT_DIR"),
            "{}",
            error.detail()
        );
        assert!(!error.detail().contains("relative"), "the value was echoed");

        for home in [None, Some("home"), Some("")] {
            let error = resolve(Agent::Codex, false, &at(home)).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidRequest, "{home:?}");
        }
        let mut project = at(None);
        project.current_dir = Some("/work".into());
        let antigravity = resolve(Agent::Antigravity, true, &project).unwrap();
        assert_eq!(antigravity.skills, Path::new("/work/.agents/skills"));
        assert_eq!(antigravity.display, "./.agents/skills/etalink/SKILL.md");
        let pi = resolve(Agent::Pi, true, &project).unwrap();
        assert_eq!(pi.skills, Path::new("/work/.pi/skills"));
        assert_eq!(pi.display, "./.pi/skills/etalink/SKILL.md");

        assert_eq!(
            parse_agents(&["agy".to_owned(), "antigravity".to_owned()]).unwrap(),
            vec![Agent::Antigravity]
        );
    }
}
