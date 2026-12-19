//! CLI-level tests: exit codes and JSON output through the real `syncmd` binary.

use std::process::Command;

use assert_cmd::prelude::*;
use predicates::prelude::*;
use tempfile::TempDir;

/// Build a temp git repo with a fixed identity. Returns the dir.
fn repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    run_git(&dir, &["init", "-q", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "t"]);
    run_git(&dir, &["config", "user.email", "t@t.dev"]);
    dir
}

fn run_git(dir: &TempDir, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn write(dir: &TempDir, rel: &str, content: &str) {
    let p = dir.path().join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn commit(dir: &TempDir, msg: &str) {
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", msg]);
}

#[test]
fn sync_in_sync_exits_0() {
    let dir = repo();
    write(&dir, "AGENTS.md", "x\n");
    write(&dir, "CLAUDE.md", "x\n");
    write(&dir, ".github/copilot-instructions.md", "x\n");
    write(&dir, ".cursorrules", "x\n");
    write(&dir, "GEMINI.md", "x\n");
    commit(&dir, "synced");

    Command::cargo_bin("syncmd")
        .unwrap()
        .args(["sync", "."])
        .current_dir(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("in sync"));
}

#[test]
fn sync_bootstrap_creates_and_exits_0() {
    let dir = repo();
    write(&dir, "CLAUDE.md", "seed\n");
    commit(&dir, "only claude");

    Command::cargo_bin("syncmd")
        .unwrap()
        .args(["sync", "."])
        .current_dir(dir.path())
        .assert()
        .success();
    assert!(dir.path().join("AGENTS.md").exists());
}

#[test]
fn conflict_strategy_error_exits_1() {
    let dir = repo();
    write(&dir, "AGENTS.md", "base\n");
    write(&dir, "CLAUDE.md", "base\n");
    commit(&dir, "base");
    write(&dir, "AGENTS.md", "a\n");
    commit(&dir, "edit a");
    write(&dir, "CLAUDE.md", "c\n");
    commit(&dir, "edit c");

    Command::cargo_bin("syncmd")
        .unwrap()
        .args(["sync", ".", "--strategy", "error"])
        .current_dir(dir.path())
        .assert()
        .code(1)
        .stdout(predicate::str::contains("conflict"));
}

#[test]
fn not_a_repo_exits_2() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("CLAUDE.md"), "x\n").unwrap();

    Command::cargo_bin("syncmd")
        .unwrap()
        .args(["sync", "."])
        .current_dir(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("not a git repository"));
}

#[test]
fn json_output_is_flow_sdk_shaped() {
    let dir = repo();
    write(&dir, "CLAUDE.md", "seed\n");
    commit(&dir, "only claude");

    let out = Command::cargo_bin("syncmd")
        .unwrap()
        .args(["plan", ".", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["type"], "sync_report");
    assert!(json["groups"].is_array());
    // plan writes nothing.
    assert!(!dir.path().join("AGENTS.md").exists());
}

/// Run `syncmd <args>` in `dir` and return the assertion handle.
fn syncmd(dir: &TempDir, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("syncmd")
        .unwrap()
        .args(args)
        .current_dir(dir.path())
        .assert()
}

#[test]
fn plan_warns_until_the_source_is_added() {
    let dir = repo();
    write(&dir, "CLAUDE.md", "x\n");
    write(&dir, "AGENTS.md", "x\n");
    write(&dir, ".cursorrules", "old\n");
    commit(&dir, "init");
    let warning = || {
        predicate::str::contains("warning: 1 source(s)")
            .and(predicate::str::contains("syncmd source add cursor"))
    };

    syncmd(&dir, &["plan", "."]).success().stdout(warning());

    // Adding twice saves the same list.
    for _ in 0..2 {
        syncmd(&dir, &["source", "add", "cursor"]).success();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("syncmd.toml")).unwrap(),
            "sources = [\"claude\", \"agents\", \"cursor\"]\n"
        );
    }
    syncmd(&dir, &["plan", "."])
        .success()
        .stdout(predicate::str::contains("warning").not());

    syncmd(&dir, &["source", "remove", "cursor"]).success();
    syncmd(&dir, &["plan", "."]).success().stdout(warning());

    syncmd(&dir, &["source", "add", "nope"])
        .code(2)
        .stderr(predicate::str::contains("unknown source 'nope'"));
}

#[test]
fn source_remove_keeps_the_rules_and_comments_in_the_file() {
    let dir = repo();
    write(&dir, "CLAUDE.md", "x\n");
    write(
        &dir,
        "syncmd.toml",
        r#"# keep me
[[rule]]
group = "instructions"
type = "claude_md"
layout = "file"
mounts = [
  { harness = "claude", pattern = "CLAUDE.md" },
  { harness = "agents", pattern = "AGENTS.md" },
  { harness = "cursor", pattern = ".cursorrules" },
]
"#,
    );
    commit(&dir, "init");

    syncmd(&dir, &["source", "remove", "cursor"]).success();
    let text = std::fs::read_to_string(dir.path().join("syncmd.toml")).unwrap();
    assert!(text.contains("# keep me") && text.contains("[[rule]]"), "{text}");

    // The file still loads, and cursor is no longer a target.
    syncmd(&dir, &["sync", "."]).success();
    assert!(dir.path().join("AGENTS.md").exists());
    assert!(!dir.path().join(".cursorrules").exists());
}

/// The repo `source delete` is tried on: two synced sources, and stale copies for three more.
fn repo_with_stale_copies() -> TempDir {
    let dir = repo();
    for file in ["CLAUDE.md", "AGENTS.md"] {
        write(&dir, file, "rules\n");
    }
    write(&dir, "CONVENTIONS.md", "old\n");
    write(&dir, ".amazonq/rules/project.md", "old\n");
    write(&dir, ".github/skills/dev/SKILL.md", "old\n");
    write(&dir, ".github/skills/dev/modes/plan.md", "more\n");
    write(&dir, ".github/workflows/ci.yml", "on: push\n");
    commit(&dir, "init");
    dir
}

#[test]
fn source_delete_deletes_the_files_and_nothing_else() {
    let dir = repo_with_stale_copies();
    let has = |rel: &str| dir.path().join(rel).exists();

    syncmd(&dir, &["source", "delete", "aider", "amazonq", "github", "--json"])
        .success()
        .stdout(
            predicate::str::contains("\"CONVENTIONS.md\"")
                .and(predicate::str::contains("\".amazonq/rules/project.md\""))
                .and(predicate::str::contains("\".github/skills/dev/\"")),
        );

    // A skill goes as a whole folder; folders left empty go too, others stay.
    assert!(!has("CONVENTIONS.md") && !has(".amazonq") && !has(".github/skills"));
    assert!(has(".github/workflows/ci.yml") && has("CLAUDE.md") && has("AGENTS.md"));
    // These sources were never synced: there is no list to take them off.
    assert!(!has("syncmd.toml"));
    syncmd(&dir, &["plan", "."])
        .success()
        .stdout(predicate::str::contains("warning").not());

    syncmd(&dir, &["source", "delete", "aider"])
        .success()
        .stdout(predicate::str::contains("Nothing to delete"));
}

#[test]
fn source_delete_refuses_files_git_cannot_bring_back() {
    let dir = repo_with_stale_copies();
    write(&dir, ".github/skills/dev/modes/plan.md", "edited\n");

    syncmd(&dir, &["source", "delete", "aider", "github"])
        .code(1)
        .stderr(predicate::str::contains(".github/skills/dev/modes/plan.md"));
    assert!(dir.path().join("CONVENTIONS.md").exists(), "nothing is deleted on a refusal");

    syncmd(&dir, &["source", "delete", "aider", "github", "--force"]).success();
    assert!(!dir.path().join("CONVENTIONS.md").exists());
    assert!(!dir.path().join(".github/skills").exists());
}

#[test]
fn source_delete_takes_a_synced_source_off_the_list() {
    let dir = repo_with_stale_copies();
    syncmd(&dir, &["source", "add", "aider"]).success();
    commit(&dir, "sync aider");

    syncmd(&dir, &["source", "delete", "aider"]).success();
    assert!(!dir.path().join("CONVENTIONS.md").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("syncmd.toml")).unwrap(),
        "sources = [\"claude\", \"agents\"]\n"
    );
}
