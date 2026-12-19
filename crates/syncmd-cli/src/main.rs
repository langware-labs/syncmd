//! `syncmd` CLI — a thin wrapper over `syncmd_core::{plan, sync}`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use owo_colors::{OwoColorize, Stream::Stdout};
use syncmd_core::report::{GroupStatus, UnconfiguredKind};
use syncmd_core::{plan, sync, Error, Strategy, SyncOpts, SyncReport};

#[derive(Parser)]
#[command(
    name = "syncmd",
    about = "Keep equivalent AI-harness asset files converged on the latest change.",
    version
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show what would change. Writes nothing.
    Plan {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Comma-separated sources to sync for this run (`all` for every known one).
        /// Default: the `sources` list in syncmd.toml, else claude,agents. See `syncmd source list`.
        #[arg(long, alias = "formats", value_delimiter = ',')]
        sources: Option<Vec<String>>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        recursive: bool,
    },
    /// Converge the group(s) on the latest change.
    Sync {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Comma-separated sources to sync for this run (`all` for every known one).
        /// Default: the `sources` list in syncmd.toml, else claude,agents. See `syncmd source list`.
        #[arg(long, alias = "formats", value_delimiter = ',')]
        sources: Option<Vec<String>>,
        /// How to resolve divergence (more than one member changed).
        #[arg(long, value_enum, default_value_t = StrategyArg::Newest)]
        strategy: StrategyArg,
        /// Compute the plan but write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Back up overwritten members to <path>.syncmd.bak (default on).
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        backup: bool,
        /// Create absent members from the winner (default on).
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        create_missing: bool,
        /// Propagate a deletion across the group.
        #[arg(long)]
        allow_delete: bool,
        #[arg(long)]
        recursive: bool,
        #[arg(long)]
        json: bool,
    },
    /// List, add, remove or delete the sources this repo syncs (saved in syncmd.toml).
    Source {
        #[command(subcommand)]
        cmd: SourceCmd,
    },
    /// Same as `source list`.
    Formats,
}

#[derive(Subcommand)]
enum SourceCmd {
    /// Show every known source, whether it is synced here, and its files found in the repo.
    List {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Start syncing these sources.
    Add {
        #[arg(required = true)]
        names: Vec<String>,
        /// A path inside the repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Stop syncing these sources. Their files stay on disk (`delete` deletes them).
    Remove {
        #[arg(required = true)]
        names: Vec<String>,
        /// A path inside the repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Delete these sources' files from the repository, and stop syncing them.
    Delete {
        #[arg(required = true)]
        names: Vec<String>,
        /// A path inside the repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Also delete files git cannot bring back: untracked, or with uncommitted changes.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Copy, Clone, ValueEnum)]
enum StrategyArg {
    Newest,
    Error,
    Interactive,
}

impl From<StrategyArg> for Strategy {
    fn from(s: StrategyArg) -> Strategy {
        match s {
            StrategyArg::Newest => Strategy::Newest,
            StrategyArg::Error => Strategy::Error,
            StrategyArg::Interactive => Strategy::Interactive,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let (result, json) = match cli.cmd {
        Cmd::Plan {
            path,
            sources,
            json,
            recursive,
        } => {
            let opts = SyncOpts {
                sources,
                recursive,
                ..SyncOpts::default()
            };
            (plan(&path, &opts), json)
        }
        Cmd::Sync {
            path,
            sources,
            strategy,
            dry_run,
            backup,
            create_missing,
            allow_delete,
            recursive,
            json,
        } => {
            let opts = SyncOpts {
                sources,
                strategy: Some(strategy.into()),
                dry_run,
                backup,
                create_missing,
                allow_delete,
                recursive,
            };
            (sync(&path, &opts), json)
        }
        Cmd::Formats => return finish(print_sources(std::path::Path::new("."))),
        Cmd::Source { cmd } => {
            return finish(match cmd {
                SourceCmd::List { path } => print_sources(&path),
                SourceCmd::Add { names, path } => edit_sources(&path, &names, true),
                SourceCmd::Remove { names, path } => edit_sources(&path, &names, false),
                SourceCmd::Delete { names, path, force, json } => {
                    delete_sources(&path, &names, force, json)
                }
            })
        }
    };

    match result {
        Ok(report) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                print_human(&report);
            }
            ExitCode::from(report.exit_code() as u8)
        }
        Err(e) => fail(&e),
    }
}

/// Print the error and exit with its code.
fn fail(e: &Error) -> ExitCode {
    eprintln!("syncmd: {e}");
    ExitCode::from(e.exit_code() as u8)
}

/// Exit 0, or fail with the error.
fn finish(result: Result<(), Error>) -> ExitCode {
    result.map_or_else(|e| fail(&e), |()| ExitCode::SUCCESS)
}

/// One row per known source: synced here or not, where it mounts, and what was found.
fn print_sources(path: &std::path::Path) -> Result<(), Error> {
    for s in syncmd_core::sources(path)? {
        let state = if s.enabled {
            format!("{}", "synced    ".if_supports_color(Stdout, |t| t.green()))
        } else if s.found.is_empty() {
            format!("{}", "off       ".if_supports_color(Stdout, |t| t.dimmed()))
        } else {
            format!("{}", "not synced".if_supports_color(Stdout, |t| t.yellow()))
        };
        let found = match s.found.len() {
            0 => String::new(),
            n => format!("  ({n} file(s) in repo)"),
        };
        println!(
            "{} {state}  {}{}",
            format!("{:<14}", s.name).if_supports_color(Stdout, |t| t.cyan()),
            s.patterns.join(", "),
            found.if_supports_color(Stdout, |t| t.dimmed()),
        );
    }
    println!(
        "\n{}",
        "Change the list with `syncmd source add|remove|delete <name>`; override one run with --sources=<a,b>."
            .if_supports_color(Stdout, |t| t.dimmed())
    );
    Ok(())
}

/// `source add` / `source remove`: save the new list to syncmd.toml and print it.
fn edit_sources(path: &std::path::Path, names: &[String], add: bool) -> Result<(), Error> {
    let sources = if add {
        syncmd_core::add_sources(path, names)?
    } else {
        syncmd_core::remove_sources(path, names)?
    };
    println!("syncmd.toml: sources = [{}]", sources.join(", "));
    if !add {
        println!("Files already written for the removed sources are left on disk.");
    }
    Ok(())
}

/// `source delete`: delete the sources' files and print what went.
fn delete_sources(
    path: &std::path::Path,
    names: &[String],
    force: bool,
    json: bool,
) -> Result<(), Error> {
    let done = syncmd_core::delete_sources(path, names, force)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&done).unwrap());
    } else if done.deleted.is_empty() {
        println!("Nothing to delete: these sources have no sync target in the repository.");
    } else {
        for path in &done.deleted {
            println!("deleted  {path}");
        }
    }
    Ok(())
}

fn print_human(report: &SyncReport) {
    if report.groups.is_empty() {
        println!(
            "{}",
            "No syncmd groups found under the given path."
                .if_supports_color(Stdout, |t| t.dimmed())
        );
        print_unconfigured(report);
        return;
    }
    for g in &report.groups {
        let status = colored_status(g.status);
        let winner = g
            .winner_path
            .as_deref()
            .map(|w| format!(" — winner: {w}"))
            .unwrap_or_default();
        println!(
            "{status} {} {}{}",
            g.name.if_supports_color(Stdout, |t| t.bold()),
            format!("({})", g.type_.as_str()).if_supports_color(Stdout, |t| t.dimmed()),
            winner.if_supports_color(Stdout, |t| t.dimmed()),
        );
        for m in &g.mounts {
            if m.action == "skip" {
                continue;
            }
            let action = colored_action(&m.action);
            let applied = if m.applied {
                String::new()
            } else {
                format!(
                    " {}",
                    "(planned)".if_supports_color(Stdout, |t| t.dimmed())
                )
            };
            println!("    {action} {}{applied}", m.path);
        }
        if !g.overridden.is_empty() {
            println!(
                "    {}",
                format!("overridden: {}", g.overridden.join(", "))
                    .if_supports_color(Stdout, |t| t.dimmed())
            );
        }
        if let Some(note) = &g.note {
            println!(
                "    {}",
                format!("note: {note}").if_supports_color(Stdout, |t| t.yellow())
            );
        }
    }
    print_summary(report);
    print_unconfigured(report);
}

/// Warn about sources that have files here but are not synced, with the command to add them.
fn print_unconfigured(report: &SyncReport) {
    if report.unconfigured.is_empty() {
        return;
    }
    println!(
        "\n{}",
        format!(
            "warning: {} source(s) have files here but are not synced",
            report.unconfigured.len()
        )
        .if_supports_color(Stdout, |t| t.yellow())
    );
    for u in &report.unconfigured {
        let (what, why) = match u.kind {
            UnconfiguredKind::UnsyncedCopy => {
                let more = match u.paths.len() {
                    1 => String::new(),
                    n => format!(" (+{} more)", n - 1),
                };
                (format!("{}{more}", u.paths[0]), "copy will go stale")
            }
            UnconfiguredKind::NoTarget => (
                format!("{} (no sync target)", u.paths[0]),
                "tool gets no instructions",
            ),
        };
        println!("  {:<14} {what}  — {why}", u.source);
    }
    let names: Vec<&str> = report.unconfigured.iter().map(|u| u.source.as_str()).collect();
    println!("  add them:  syncmd source add {}", names.join(" "));
    println!("  or delete their files:  syncmd source delete <name>");
}

fn colored_status(s: GroupStatus) -> String {
    match s {
        GroupStatus::InSync => format!("{}", "✓ in sync   ".if_supports_color(Stdout, |t| t.green())),
        GroupStatus::Propagated => {
            format!("{}", "↻ propagated".if_supports_color(Stdout, |t| t.cyan()))
        }
        GroupStatus::DivergedResolved => {
            format!("{}", "⇄ resolved  ".if_supports_color(Stdout, |t| t.yellow()))
        }
        GroupStatus::Conflict => {
            format!("{}", "✗ conflict  ".if_supports_color(Stdout, |t| t.style(owo_colors::style().red().bold())))
        }
        GroupStatus::Skipped => {
            format!("{}", "- skipped   ".if_supports_color(Stdout, |t| t.dimmed()))
        }
        GroupStatus::Noop => format!("{}", "· noop      ".if_supports_color(Stdout, |t| t.dimmed())),
    }
}

fn colored_action(action: &str) -> String {
    let padded = format!("{action:<7}");
    match action {
        "create" => format!("{}", padded.if_supports_color(Stdout, |t| t.green())),
        "write" | "update" => format!("{}", padded.if_supports_color(Stdout, |t| t.yellow())),
        "delete" => format!("{}", padded.if_supports_color(Stdout, |t| t.red())),
        _ => format!("{}", padded.if_supports_color(Stdout, |t| t.dimmed())),
    }
}

fn print_summary(report: &SyncReport) {
    let s = &report.summary;
    let conflicts = if s.conflicts > 0 {
        format!(
            "{}",
            format!("{} conflict", s.conflicts).if_supports_color(Stdout, |t| t.style(owo_colors::style().red().bold()))
        )
    } else {
        format!("{} conflict", s.conflicts)
    };
    let written = if s.written > 0 {
        format!(
            "{}",
            format!("{} file(s) written", s.written).if_supports_color(Stdout, |t| t.bold())
        )
    } else {
        format!("{} file(s) written", s.written)
    };
    println!(
        "\n{} group(s): {} in sync, {} propagated, {conflicts}, {} skipped, {written}.",
        s.groups, s.in_sync, s.propagated, s.skipped
    );
}
