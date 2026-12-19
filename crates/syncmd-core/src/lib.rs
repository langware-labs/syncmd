//! `syncmd-core` — keep a group of equivalent AI-harness asset files converged on the latest
//! change.
//!
//! The crate is layered so the decision logic is a pure function:
//! * [`registry`] — declarative rules (built-in defaults + `syncmd.toml`).
//! * [`discovery`] — turn a path into [`model::Asset`] groups with discovered git state.
//! * [`git`] — the [`git::GitBackend`] query trait (gix impl behind the `gix-backend` feature).
//! * [`plan`] — the **pure** group decision ([`plan::plan_group`]).
//! * [`execute`] — apply the per-mount actions (atomic writes, backups).
//! * [`report`] — the flow-sdk-shaped [`report::SyncReport`].

pub mod discovery;
pub mod error;
pub mod execute;
pub mod git;
pub mod id;
pub mod model;
pub mod plan;
pub mod registry;
pub mod report;

use std::path::{Path, PathBuf};

pub use error::{Error, Result};
pub use model::{
    Action, Asset, AssetMount, AssetType, Baseline, Decision, DecisionKind, MountState, Oid,
    PlanOpts, Strategy, WinnerReason,
};
pub use report::{
    GroupReport, GroupStatus, MountReport, SyncReport, UnconfiguredKind, UnconfiguredSource,
};

use crate::git::GitBackend;

/// Options for [`plan`] / [`sync`], mirroring the actionable CLI flags.
#[derive(Debug, Clone)]
pub struct SyncOpts {
    /// Sync exactly these sources (e.g. `claude`, `cursor`; `all` for every known one).
    /// `None` (the default) uses the `sources` list in `syncmd.toml`, else
    /// [`registry::DEFAULT_SOURCES`].
    pub sources: Option<Vec<String>>,
    /// Override the per-rule strategy for every group.
    pub strategy: Option<Strategy>,
    /// Compute everything but write nothing (also the semantics of [`plan`]).
    pub dry_run: bool,
    /// Back up overwritten members to `<path>.syncmd.bak`.
    pub backup: bool,
    /// Create absent members from the winner.
    pub create_missing: bool,
    /// Propagate deletions across the group.
    pub allow_delete: bool,
    /// Reserved for multi-repo fan-out; single-repo discovery already recurses directories.
    pub recursive: bool,
}

impl Default for SyncOpts {
    fn default() -> Self {
        SyncOpts {
            sources: None,
            strategy: None,
            dry_run: false,
            backup: true,
            create_missing: true,
            allow_delete: false,
            recursive: false,
        }
    }
}

/// Discover + plan only. Writes nothing; the report's actions are marked `applied = false`.
pub fn plan(path: &Path, opts: &SyncOpts) -> Result<SyncReport> {
    let git = git::gix_backend::GixBackend::new();
    run(&git, path, opts, false)
}

/// Discover + plan + execute. Honors `opts.dry_run` (which suppresses writes).
pub fn sync(path: &Path, opts: &SyncOpts) -> Result<SyncReport> {
    let git = git::gix_backend::GixBackend::new();
    run(&git, path, opts, true)
}

/// The shared engine, generic over a [`GitBackend`] so tests can inject a fake.
///
/// `write` is `false` for [`plan`]; for [`sync`] writes happen unless `opts.dry_run`.
pub fn run(
    git: &dyn GitBackend,
    path: &Path,
    opts: &SyncOpts,
    write: bool,
) -> Result<SyncReport> {
    let repo = open_repo(git, path)?;
    let catalog = registry::Registry::load(&repo.workdir)?;
    let enabled = catalog.enabled_sources(opts.sources.as_deref())?;
    let files = discovery::list_repo_files(&repo.workdir);
    let scope = discovery::Scope::new(&repo.workdir, path);
    let groups = discovery::discover(git, &catalog.filtered(&enabled), &repo, &scope, &files)?;

    let apply = write && !opts.dry_run;
    let mut report = SyncReport::new(repo.workdir.to_string_lossy().to_string());

    for g in &groups {
        let plan_opts = PlanOpts {
            strategy: opts.strategy.unwrap_or(g.strategy),
            backup: opts.backup,
            create_missing: opts.create_missing,
            allow_delete: opts.allow_delete,
        };
        let decision = plan::plan_group(&g.asset, &g.states, &g.baseline, plan_opts);
        let diverged = plan::was_divergence(&g.states, &g.baseline);
        let overridden = plan::overridden_losers(&decision, &g.states, &g.baseline);

        if apply {
            execute::execute(&repo, &decision, opts.dry_run)?;
        }

        let note = group_note(&decision, &repo);
        let gr = report::group_report(
            &g.asset,
            &decision,
            &g.baseline,
            diverged,
            overridden,
            note,
            apply,
        );
        report.groups.push(gr);
    }

    report.unconfigured = discovery::unconfigured(&catalog, &enabled, &files, &scope);
    report.finalize();
    Ok(report)
}

/// The git repository containing `path`.
fn open_repo(git: &dyn GitBackend, path: &Path) -> Result<git::RepoHandle> {
    if !path.exists() {
        return Err(Error::BadPath(path.to_path_buf()));
    }
    git.discover_repo(path)?
        .ok_or_else(|| Error::NotARepo(path.to_path_buf()))
}

/// The working-tree root of the git repository containing `path`.
fn repo_root(path: &Path) -> Result<PathBuf> {
    Ok(open_repo(&git::gix_backend::GixBackend::new(), path)?.workdir)
}

/// Start syncing `names` in the repository containing `path` (saved in `syncmd.toml`).
/// Returns the saved list.
pub fn add_sources(path: &Path, names: &[String]) -> Result<Vec<String>> {
    registry::edit_sources(&repo_root(path)?, names, true)
}

/// Stop syncing `names` in the repository containing `path`. Their files stay on disk.
/// Returns the saved list.
pub fn remove_sources(path: &Path, names: &[String]) -> Result<Vec<String>> {
    registry::edit_sources(&repo_root(path)?, names, false)
}

/// What [`delete_sources`] did.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SourceDelete {
    #[serde(rename = "type")]
    pub type_: &'static str,
    pub root: String,
    /// The deleted files and folders (a folder ends with `/`), repo-relative.
    pub deleted: Vec<String>,
    /// The sources the repo syncs now.
    pub sources: Vec<String>,
}

/// Delete the files of `names` from the repository containing `path`: every sync target of
/// theirs that exists (a skill or a spec is its whole folder), and the folders that leaves
/// empty. A deleted source that was synced is also taken off the list in `syncmd.toml`.
///
/// Git is the backup, so a file it cannot bring back (untracked, or with uncommitted changes)
/// stops the whole call with [`Error::Uncommitted`] before anything is deleted, unless `force`.
pub fn delete_sources(path: &Path, names: &[String], force: bool) -> Result<SourceDelete> {
    let git = git::gix_backend::GixBackend::new();
    let repo = open_repo(&git, path)?;
    let catalog = registry::Registry::load(&repo.workdir)?;
    let names = catalog.validate_sources(names)?;
    let files = discovery::list_repo_files(&repo.workdir);
    let targets = discovery::delete_targets(&catalog, &files, &names);

    if !force {
        let mut lost = Vec::new();
        for file in &files {
            let inside = |t: &String| file == t || (t.ends_with('/') && file.starts_with(t.as_str()));
            if targets.iter().any(inside) && git.is_dirty(&repo, file)? {
                lost.push(file.clone());
            }
        }
        if !lost.is_empty() {
            return Err(Error::Uncommitted(lost));
        }
    }
    execute::delete_targets(&repo.workdir, &targets)?;

    let mut sources = catalog.enabled_sources(None)?;
    if names.iter().any(|n| sources.contains(n)) {
        sources = registry::edit_sources(&repo.workdir, &names, false)?;
    }
    Ok(SourceDelete {
        type_: "source_delete",
        root: repo.workdir.to_string_lossy().to_string(),
        deleted: targets.into_iter().collect(),
        sources,
    })
}

/// One known source: whether this repo syncs it, where it mounts, and which of its sync
/// targets exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    pub name: String,
    pub enabled: bool,
    pub patterns: Vec<String>,
    pub found: Vec<String>,
}

/// Every source the repo's registry knows, for `syncmd source list`.
pub fn sources(path: &Path) -> Result<Vec<SourceInfo>> {
    let root = repo_root(path)?;
    let catalog = registry::Registry::load(&root)?;
    let enabled = catalog.enabled_sources(None)?;
    let files = discovery::list_repo_files(&root);
    let scope = discovery::Scope::new(&root, &root);
    let mut found = discovery::present_targets(&catalog, &files, &scope);
    Ok(catalog
        .known_harnesses()
        .into_iter()
        .map(|name| SourceInfo {
            enabled: enabled.contains(&name),
            patterns: catalog.patterns_for(&name),
            found: found.remove(&name).unwrap_or_default(),
            name,
        })
        .collect())
}

fn group_note(decision: &Decision, repo: &git::RepoHandle) -> Option<String> {
    let mut notes = Vec::new();
    if let DecisionKind::Skipped { reason } = &decision.kind {
        if reason == "delete_blocked" {
            notes.push("deletion not propagated; pass --allow-delete to apply".to_string());
        }
    }
    if repo.shallow {
        notes.push("shallow clone: baseline may be beyond the history boundary".to_string());
    }
    if notes.is_empty() {
        None
    } else {
        Some(notes.join("; "))
    }
}
