//! `etalink setup`: the installed skill, its paths, and its refusals.
//!
//! Every test points HOME (and the relocation variables) at a temporary
//! directory, so no test reads or writes a real agent directory. `setup` never
//! contacts the server; each test checks that the stub saw no request.

mod common;

use std::path::Path;

use common::{Invocation, Stub, envelope, exit_code, stderr, stdout};
use serde_json::Value;

/// The skill as compiled into the binary.
const SKILL: &str = include_str!("../skill/SKILL.md");

/// Runs `etalink` with HOME set to `home`.
fn run(home: &Path, args: &[&str]) -> std::process::Output {
    let stub = Stub::start();
    let output = Invocation::new(args)
        .without_token()
        .env("HOME", home.to_str().unwrap())
        .run(&stub);
    assert_eq!(stub.requests().len(), 0, "setup contacted the server");
    output
}

fn json(output: &std::process::Output) -> Value {
    serde_json::from_str(&stdout(output))
        .unwrap_or_else(|error| panic!("stdout was not JSON ({error}): {:?}", stdout(output)))
}

#[test]
fn installs_for_each_named_agent_and_covers_pi_through_codex() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["setup", "pi", "codex", "claude", "--json"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    let report = json(&output);
    assert_eq!(report["skill"], "etalink");
    assert_eq!(report["scope"], "user");
    assert_eq!(report["dryRun"], false);
    let agents: Vec<(&str, &str, &str)> = report["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["agent"].as_str().unwrap(),
                entry["outcome"].as_str().unwrap(),
                entry["path"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        agents,
        [
            ("claude", "installed", "~/.claude/skills/etalink/SKILL.md"),
            ("codex", "installed", "~/.agents/skills/etalink/SKILL.md"),
            ("pi", "covered", "~/.agents/skills/etalink/SKILL.md"),
        ]
    );
    for file in [
        ".claude/skills/etalink/SKILL.md",
        ".agents/skills/etalink/SKILL.md",
    ] {
        assert_eq!(
            std::fs::read_to_string(home.path().join(file)).unwrap(),
            SKILL
        );
    }
    assert!(!home.path().join(".pi").exists(), "pi got a second copy");
}

#[test]
fn human_output_names_each_path_and_the_next_step() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["setup", "claude"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "claude: installed ~/.claude/skills/etalink/SKILL.md\n\
         Start a new agent session to load the skill.\n"
    );
    let home_text = home.path().to_str().unwrap();
    assert!(
        !stdout(&output).contains(home_text),
        "the home path was shown"
    );

    let output = run(home.path(), &["setup", "claude"]);
    assert_eq!(
        stdout(&output),
        "claude: unchanged ~/.claude/skills/etalink/SKILL.md\n"
    );
}

#[test]
fn an_edited_skill_is_kept_until_force() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join(".agents/skills/etalink/SKILL.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "edited by hand").unwrap();

    let output = run(home.path(), &["setup", "codex"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("codex: kept"),
        "{}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("--force replaces it"),
        "{}",
        stdout(&output)
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "edited by hand");

    let output = run(home.path(), &["setup", "codex", "--force", "--json"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    assert_eq!(json(&output)["agents"][0]["outcome"], "replaced");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), SKILL);
}

#[test]
fn a_dry_run_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["setup", "claude", "pi", "--dry-run"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "claude: would install ~/.claude/skills/etalink/SKILL.md\n\
         pi: would install ~/.pi/agent/skills/etalink/SKILL.md\n"
    );
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn relocation_variables_choose_the_directories() {
    let home = tempfile::tempdir().unwrap();
    let claude = tempfile::tempdir().unwrap();
    let pi = tempfile::tempdir().unwrap();
    let stub = Stub::start();
    let output = Invocation::new(&["setup", "claude", "pi", "--json"])
        .without_token()
        .env("HOME", home.path().to_str().unwrap())
        .env("CLAUDE_CONFIG_DIR", claude.path().to_str().unwrap())
        .env("PI_CODING_AGENT_DIR", pi.path().to_str().unwrap())
        .run(&stub);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    assert!(claude.path().join("skills/etalink/SKILL.md").is_file());
    assert!(pi.path().join("skills/etalink/SKILL.md").is_file());
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);

    let output = Invocation::new(&["setup", "claude", "--json"])
        .without_token()
        .env("HOME", home.path().to_str().unwrap())
        .env("CLAUDE_CONFIG_DIR", "relative/claude")
        .run(&stub);
    assert_eq!(exit_code(&output), 4);
    let error = envelope(&output);
    assert_eq!(error["error"]["code"], "invalid_request");
    assert!(
        !stderr(&output).contains("relative/claude"),
        "the value was echoed"
    );
}

#[test]
fn project_scope_writes_under_the_current_directory() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    // The harness runs the child in the test's current directory; this one
    // runs from the project directory, with the same isolated environment.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_etalink"))
        .args(["setup", "--project", "claude", "codex", "--json"])
        .current_dir(project.path())
        .env("HOME", home.path())
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .unwrap();
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    let report = json(&output);
    assert_eq!(report["scope"], "project");
    assert_eq!(
        report["agents"][0]["path"],
        "./.claude/skills/etalink/SKILL.md"
    );
    assert!(
        project
            .path()
            .join(".claude/skills/etalink/SKILL.md")
            .is_file()
    );
    assert!(
        project
            .path()
            .join(".agents/skills/etalink/SKILL.md")
            .is_file()
    );
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn a_symlinked_skill_directory_is_refused_even_with_force() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let skills = home.path().join(".claude/skills");
    std::fs::create_dir_all(&skills).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), skills.join("etalink")).unwrap();

    let output = run(home.path(), &["setup", "claude", "--force", "--json"]);
    assert_eq!(exit_code(&output), 4);
    let error = envelope(&output);
    assert_eq!(error["error"]["code"], "invalid_path");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("symbolic link"), "{message}");
    assert!(
        !message.contains(home.path().to_str().unwrap()),
        "{message}"
    );
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);

    let output = run(
        home.path(),
        &["setup", "claude", "--force", "--verbose", "--json"],
    );
    let message = envelope(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(message.contains(home.path().to_str().unwrap()), "{message}");
}

#[test]
fn unknown_agents_and_missing_agents_are_refused_without_echo() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["setup", "mystery-agent", "--json"]);
    assert_eq!(exit_code(&output), 4);
    assert_eq!(envelope(&output)["error"]["code"], "invalid_request");
    assert!(
        !stderr(&output).contains("mystery-agent"),
        "{}",
        stderr(&output)
    );

    let output = run(home.path(), &["setup", "--json"]);
    assert_eq!(exit_code(&output), 2, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_request");
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn print_writes_the_skill_and_nothing_else() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["setup", "--print"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    assert_eq!(stdout(&output), SKILL);
    assert!(stderr(&output).is_empty());
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);

    let output = run(home.path(), &["setup", "--print", "--json"]);
    assert_eq!(exit_code(&output), 2);
    assert!(stdout(&output).is_empty());

    let output = run(home.path(), &["setup", "--print", "claude"]);
    assert_eq!(exit_code(&output), 2);
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn the_skill_has_portable_frontmatter() {
    let mut lines = SKILL.lines();
    assert_eq!(lines.next(), Some("---"));
    let frontmatter: Vec<&str> = lines.take_while(|line| *line != "---").collect();
    assert!(frontmatter.contains(&"name: etalink"), "{frontmatter:?}");
    let description = frontmatter
        .iter()
        .find_map(|line| line.strip_prefix("description: "))
        .expect("a description");
    // The Agent Skills limit, and a YAML plain scalar: no ": " inside it.
    assert!(
        (1..=1024).contains(&description.chars().count()),
        "{description}"
    );
    assert!(!description.contains(": "), "{description}");
}

#[test]
fn force_replaces_a_symlinked_skill_file_and_never_writes_its_target() {
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".agents/skills/etalink");
    std::fs::create_dir_all(&directory).unwrap();
    let outside = home.path().join("outside.md");
    std::fs::write(&outside, "outside").unwrap();
    std::os::unix::fs::symlink(&outside, directory.join("SKILL.md")).unwrap();

    let output = run(home.path(), &["setup", "codex", "--json"]);
    assert_eq!(json(&output)["agents"][0]["outcome"], "kept");
    let output = run(home.path(), &["setup", "codex", "--force", "--json"]);
    assert_eq!(json(&output)["agents"][0]["outcome"], "replaced");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
    let installed = directory.join("SKILL.md");
    assert!(installed.symlink_metadata().unwrap().is_file());
    assert_eq!(std::fs::read_to_string(&installed).unwrap(), SKILL);
    let names: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["SKILL.md"], "a temporary file was left behind");
}

#[test]
fn a_symlinked_agent_directory_is_followed() {
    let home = tempfile::tempdir().unwrap();
    let dotfiles = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(dotfiles.path(), home.path().join(".claude")).unwrap();
    let output = run(home.path(), &["setup", "claude"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    assert!(dotfiles.path().join("skills/etalink/SKILL.md").is_file());
}

#[test]
fn a_failure_reports_the_agents_installed_before_it() {
    let home = tempfile::tempdir().unwrap();
    let pi = home.path().join(".pi/agent/skills");
    std::fs::create_dir_all(&pi).unwrap();
    std::fs::write(pi.join("etalink"), "a file, not a directory").unwrap();

    let output = run(home.path(), &["setup", "claude", "pi", "--json"]);
    assert_eq!(exit_code(&output), 4);
    let report = json(&output);
    assert_eq!(report["agents"].as_array().unwrap().len(), 1);
    assert_eq!(report["agents"][0]["agent"], "claude");
    let error = envelope(&output);
    assert_eq!(error["error"]["code"], "invalid_path");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("pi skill directory is not a directory"),
        "{error}"
    );
}

#[test]
fn installs_for_antigravity_and_accepts_agy_as_an_alias() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["setup", "agy", "antigravity", "--json"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    let report = json(&output);
    let agents = report["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["agent"], "antigravity");
    assert_eq!(agents[0]["outcome"], "installed");
    assert_eq!(
        agents[0]["path"],
        "~/.gemini/config/skills/etalink/SKILL.md"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join(".gemini/config/skills/etalink/SKILL.md"))
            .unwrap(),
        SKILL
    );

    // User-scope Antigravity writes ~/.gemini/config/skills, not ~/.agents/skills,
    // so pi still installs its own copy when codex is not present.
    let output = run(home.path(), &["setup", "antigravity", "pi", "--json"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    let report = json(&output);
    let entries: Vec<(&str, &str, &str)> = report["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["agent"].as_str().unwrap(),
                entry["outcome"].as_str().unwrap(),
                entry["path"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        entries,
        [
            (
                "antigravity",
                "unchanged",
                "~/.gemini/config/skills/etalink/SKILL.md",
            ),
            ("pi", "installed", "~/.pi/agent/skills/etalink/SKILL.md"),
        ]
    );
}

#[test]
fn project_scope_shares_agents_dir_between_antigravity_codex_and_pi() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();

    let run_project = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_etalink"))
            .args(args)
            .current_dir(project.path())
            .env("HOME", home.path())
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("PI_CODING_AGENT_DIR")
            .output()
            .unwrap()
    };

    // Dry run writes nothing and reports codex and pi as covered.
    let output = run_project(&["setup", "--project", "agy", "codex", "pi", "--dry-run"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "antigravity: would install ./.agents/skills/etalink/SKILL.md\n\
         codex: covered by ./.agents/skills/etalink/SKILL.md\n\
         pi: covered by ./.agents/skills/etalink/SKILL.md\n"
    );
    assert_eq!(std::fs::read_dir(project.path()).unwrap().count(), 0);

    // Real install writes ./.agents/skills/etalink/SKILL.md once and covers codex and pi.
    let output = run_project(&["setup", "--project", "pi", "codex", "agy", "--json"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    let report = json(&output);
    let entries: Vec<(&str, &str, &str)> = report["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["agent"].as_str().unwrap(),
                entry["outcome"].as_str().unwrap(),
                entry["path"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        entries,
        [
            (
                "antigravity",
                "installed",
                "./.agents/skills/etalink/SKILL.md"
            ),
            ("codex", "covered", "./.agents/skills/etalink/SKILL.md"),
            ("pi", "covered", "./.agents/skills/etalink/SKILL.md"),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(project.path().join(".agents/skills/etalink/SKILL.md")).unwrap(),
        SKILL
    );
    assert!(!project.path().join(".pi").exists(), "pi got a second copy");

    // Edited file: antigravity keeps it and codex is still covered; --force replaces once.
    let skill_path = project.path().join(".agents/skills/etalink/SKILL.md");
    std::fs::write(&skill_path, "edited by hand").unwrap();
    let output = run_project(&["setup", "--project", "antigravity", "codex", "--json"]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    let report = json(&output);
    assert_eq!(report["agents"][0]["outcome"], "kept");
    assert_eq!(report["agents"][1]["outcome"], "covered");
    assert_eq!(
        std::fs::read_to_string(&skill_path).unwrap(),
        "edited by hand"
    );

    let output = run_project(&[
        "setup",
        "--project",
        "antigravity",
        "codex",
        "--force",
        "--json",
    ]);
    assert_eq!(exit_code(&output), 0, "{}", stderr(&output));
    let report = json(&output);
    assert_eq!(report["agents"][0]["outcome"], "replaced");
    assert_eq!(report["agents"][1]["outcome"], "covered");
    assert_eq!(std::fs::read_to_string(&skill_path).unwrap(), SKILL);
}

#[test]
fn project_scope_symlink_refusal_does_not_mark_later_shared_agents_covered() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let skills = project.path().join(".agents/skills");
    std::fs::create_dir_all(&skills).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), skills.join("etalink")).unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_etalink"))
        .args(["setup", "--project", "antigravity", "codex", "pi", "--json"])
        .current_dir(project.path())
        .env("HOME", home.path())
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .unwrap();
    assert_eq!(exit_code(&output), 4);
    assert!(
        json(&output)["agents"].as_array().unwrap().is_empty(),
        "{}",
        stdout(&output)
    );
    let error = envelope(&output);
    assert_eq!(error["error"]["code"], "invalid_path");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("antigravity skill directory is a symbolic link"),
        "{error}"
    );
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}
