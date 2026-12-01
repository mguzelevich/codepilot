//! codepilot: repository code metrics and personal-data scrubbing.

mod archive;
mod authors;
mod bundle;
mod cleanexport;
mod export;
mod gitx;
mod loc;
mod metrics;
mod pii;
mod prs;
mod remote;
mod rename;
mod scrub;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use rayon::prelude::*;

use crate::authors::{Registry, Replacer};
use crate::gitx::RepoDir;
use crate::pii::Counts;

#[derive(Parser)]
#[command(
    name = "codepilot",
    version,
    about = "Code metrics (Markdown / CSV) and personal-data scrubbing for git repositories"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct RemoteArgs {
    /// only repositories whose path starts with one of these
    prefixes: Vec<String>,
    /// env file with GITALL_* settings (overrides the environment and ./.env)
    #[arg(short, long, value_name = "file")]
    env: Option<String>,
    /// directory the repositories are cloned into
    #[arg(short, long, value_name = "dir")]
    root: Option<String>,
    /// only these accounts (`bitbucket` for the Bitbucket workspaces)
    #[arg(short, long, value_name = "name")]
    account: Vec<String>,
    #[arg(short, long, value_name = "n")]
    jobs: Option<usize>,
    #[arg(long)]
    skip_archived: bool,
    #[arg(long)]
    skip_forks: bool,
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Args)]
struct LocalArgs {
    /// directories with git repositories (working clones or bare), searched recursively
    #[arg(required = true)]
    paths: Vec<PathBuf>,
    /// where reports and the author registry are written
    #[arg(short, long, value_name = "dir", default_value = "codepilot-out")]
    out: PathBuf,
    /// how deep to look for repositories
    #[arg(long, value_name = "n", default_value_t = 6)]
    depth: usize,
    #[arg(short, long, value_name = "n")]
    jobs: Option<usize>,
}

#[derive(Args)]
struct RegistryArgs {
    /// author registry file [default: <out>/authors.json]
    #[arg(long, value_name = "file")]
    registry: Option<PathBuf>,
    /// do not merge identities that only share a full name
    #[arg(long)]
    no_name_merge: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Clone missing repositories and update the rest (GitHub, GitLab through gitall; Bitbucket)
    Sync(RemoteArgs),
    /// Download PR / MR metadata of the cloned repositories: state, discussion, linked issues
    Prs(RemoteArgs),
    /// Export repositories through the platform export API (GitLab project export, GitHub
    /// migration): one unmodified .tar.gz per repository
    Export {
        #[command(flatten)]
        remote: RemoteArgs,
        /// where the archives and export-status.csv go
        #[arg(short, long, value_name = "dir", default_value = "codepilot-export")]
        out: PathBuf,
        /// export repositories whose default branch has Git submodules too
        #[arg(long)]
        include_submodules: bool,
        /// GitLab: for a repository whose default branch has submodules, first push the branch
        /// `export/no-submodules` (one commit that removes them, on top of the newest branch
        /// that continues the default one), then export. This writes to the server
        #[arg(long)]
        strip_submodules: bool,
        /// export again even when a complete archive is already there
        #[arg(long)]
        force: bool,
        /// minutes to wait for one export to be ready
        #[arg(long, value_name = "min", default_value_t = 180)]
        timeout: u64,
    },
    /// Pack export archives into one .tar.gz per group: each export unpacked into its own folder,
    /// metrics and an English README at the root
    Bundle {
        /// directories with export archives (*.tar.gz), searched recursively
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// where the group archives, INDEX.csv, descriptions.csv and the overall metrics go
        #[arg(short, long, value_name = "dir", default_value = "codepilot-bundles")]
        out: PathBuf,
        /// groups file: `slug<TAB>title<TAB>path prefixes separated by spaces`, one per line
        #[arg(long, value_name = "file")]
        groups: Option<PathBuf>,
        /// without a groups file, or for repositories it does not match: path components
        /// that make a group
        #[arg(long, value_name = "n", default_value_t = 1)]
        group_depth: usize,
        /// leave out the archives the groups file does not match
        #[arg(long)]
        only_groups: bool,
        /// repository descriptions to use (CSV with `repo` and `description` columns)
        /// [default: <out>/descriptions.csv when it exists]
        #[arg(long, value_name = "file")]
        descriptions: Option<PathBuf>,
        /// web address the repository paths are under, for the References column
        #[arg(long, value_name = "url")]
        base_url: Option<String>,
        /// measure the default branch even when another branch has newer commits
        #[arg(long)]
        head_only: bool,
        #[arg(short, long, value_name = "n")]
        jobs: Option<usize>,
    },
    /// Compute the CODE METRICS sheet: metrics.md, metrics.csv, repos.csv, prs.csv
    Metrics {
        #[command(flatten)]
        local: LocalArgs,
        /// path components that make a project group (a row of the sheet)
        #[arg(long, value_name = "n", default_value_t = 1)]
        group_depth: usize,
        /// measure the default branch (HEAD) even when another branch has newer commits
        #[arg(long)]
        head_only: bool,
    },
    /// Build the registry of authors, committers and commenters with their aliases
    Authors {
        #[command(flatten)]
        local: LocalArgs,
        #[command(flatten)]
        registry: RegistryArgs,
    },
    /// Write clean copies of GitLab export archives: the same entries, with the history of
    /// project.bundle and the people and texts of the metadata scrubbed
    ScrubExport {
        /// directories with GitLab export archives (.tar.gz), searched recursively
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// where the clean archives go, under the same relative paths
        #[arg(
            short,
            long,
            value_name = "dir",
            default_value = "codepilot-clean-export"
        )]
        dest: PathBuf,
        /// where the report and the author registry are written
        #[arg(short, long, value_name = "dir", default_value = "codepilot-out")]
        out: PathBuf,
        #[command(flatten)]
        registry: RegistryArgs,
        /// keep the clean bare repositories in this directory
        #[arg(long, value_name = "dir")]
        keep_repos: Option<PathBuf>,
        /// remove directories with this name from the history (may be repeated)
        #[arg(long, value_name = "name")]
        drop_dir: Vec<String>,
        /// file with one secret value per line: each is replaced by REDACTED wherever it is
        /// written (history, messages, metadata); values under 8 characters are ignored
        #[arg(long, value_name = "file")]
        secrets: Option<PathBuf>,
        /// make the branch with the newest commits the default branch of the clean archive
        /// (HEAD of project.bundle and default_branch of the project), when those commits are
        /// not in the default branch of the export already
        #[arg(long)]
        newest_default: bool,
        /// end the default branch of the clean archive with a commit that removes its
        /// submodules (`.gitmodules` and the entries). Only the archive changes, not the server
        #[arg(long)]
        strip_submodules: bool,
        #[arg(short, long, value_name = "n")]
        jobs: Option<usize>,
    },
    /// Write clean copies of the repositories: people become pseudonyms, personal data is removed
    Scrub {
        #[command(flatten)]
        local: LocalArgs,
        #[command(flatten)]
        registry: RegistryArgs,
        /// where the clean bare repositories go
        #[arg(short, long, value_name = "dir", default_value = "codepilot-clean")]
        dest: PathBuf,
        /// keep dependency directories, dumps, logs and photos in the history
        #[arg(long)]
        keep_paths: bool,
        /// only rewrite people; leave addresses, phones, cards and secrets of others in files
        #[arg(long)]
        aliases_only: bool,
        /// pack every clean repository into a single .bundle file instead of a directory
        #[arg(long)]
        bundle: bool,
        /// replace a name everywhere: file contents, paths, branch and tag names, messages, PR
        /// texts and the names of the clean repositories (OLD=NEW; may be repeated)
        #[arg(long, value_name = "OLD=NEW")]
        rename: Vec<String>,
    },
}

fn pool(jobs: Option<usize>) {
    if let Some(n) = jobs {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(n.max(1))
            .build_global();
    }
}

fn find_repos(local: &LocalArgs) -> Result<Vec<RepoDir>> {
    for p in &local.paths {
        if !p.is_dir() {
            bail!("not a directory: {}", p.display());
        }
    }
    let repos = gitx::discover(&local.paths, local.depth);
    if repos.is_empty() {
        bail!(
            "no git repositories under {}",
            local
                .paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(repos)
}

fn progress(done: &AtomicUsize, total: usize, status: &str, name: &str) {
    let n = done.fetch_add(1, Ordering::SeqCst) + 1;
    eprintln!(
        "[{n:>w$}/{total}] {status:<8} {name}",
        w = total.to_string().len()
    );
}

fn run_metrics(local: &LocalArgs, group_depth: usize, newest: bool) -> Result<bool> {
    let repos = find_repos(local)?;
    let root_name = |p: &Path| {
        std::fs::canonicalize(p)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "repositories".into())
    };
    let root = root_name(&local.paths[0]);
    eprintln!("metrics: {} repositories", repos.len());
    let done = AtomicUsize::new(0);
    let mut rows: Vec<metrics::RepoMetrics> = repos
        .par_iter()
        .map(|repo| {
            let m = metrics::analyze(
                repo,
                metrics::group_of(&repo.rel, group_depth, &root),
                newest,
            );
            progress(
                &done,
                repos.len(),
                if m.error.is_empty() { "ok" } else { "skipped" },
                &repo.rel,
            );
            m
        })
        .collect();
    rows.sort_by(|a, b| (&a.group, &a.rel).cmp(&(&b.group, &b.rel)));
    let scanned = local
        .paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    metrics::write_reports(&local.out, &rows, &scanned)?;
    let total = metrics::total("Total", &rows.iter().collect::<Vec<_>>());
    println!(
        "{} repositories, {} LoC, {} commits, {} PRs ({} merged). Reports: {}",
        rows.len(),
        total.loc,
        total.commits,
        total.prs,
        total.merged,
        ["metrics.md", "metrics.csv", "repos.csv", "prs.csv"]
            .map(|f| local.out.join(f).display().to_string())
            .join(", ")
    );
    Ok(true)
}

/// reads identities of all repositories into the registry and saves it with its reports
fn build_registry(repos: &[RepoDir], local: &LocalArgs, args: &RegistryArgs) -> Result<Registry> {
    let path = args
        .registry
        .clone()
        .unwrap_or_else(|| local.out.join("authors.json"));
    let mut registry = Registry::load(&path)?;
    let known = registry.persons.len();
    let sightings: Vec<authors::Sighting> = repos
        .par_iter()
        .flat_map(|repo| {
            let mut found = match authors::gather_git(repo) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("warning: {}: {e:#}", repo.rel);
                    Vec::new()
                }
            };
            if let Some(file) = prs::load(repo) {
                found.extend(authors::gather_prs(&file, &repo.rel));
            }
            found
        })
        .collect();
    registry.absorb(sightings, !args.no_name_merge);
    std::fs::create_dir_all(&local.out)?;
    registry.save(&path)?;
    registry.write_csv(&local.out.join("authors.csv"))?;
    registry.write_md(&local.out.join("authors.md"))?;
    eprintln!(
        "authors: {} people and {} bots ({} new) -> {}",
        registry.humans(),
        registry.persons.len() - registry.humans(),
        registry.persons.len().saturating_sub(known),
        path.display()
    );
    Ok(registry)
}

struct ScrubRow {
    repo: String,
    result: Result<scrub::Outcome>,
    pr_counts: Counts,
}

fn run_scrub(
    local: &LocalArgs,
    args: &RegistryArgs,
    dest: &Path,
    options: scrub::Options,
    bundle: bool,
    renamer: Option<&rename::Renamer>,
) -> Result<bool> {
    let repos: Vec<RepoDir> = find_repos(local)?
        .into_iter()
        .filter(RepoDir::has_commits)
        .collect();
    let dest_abs = std::fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf());
    if repos.iter().any(|r| r.path.starts_with(&dest_abs)) {
        bail!("--dest must not be inside the scanned directories");
    }
    let registry = build_registry(&repos, local, args)?;
    let replacer = Replacer::new(&registry);
    std::fs::create_dir_all(dest)?;
    eprintln!("scrub: {} repositories -> {}", repos.len(), dest.display());
    let done = AtomicUsize::new(0);
    let mut rows: Vec<ScrubRow> = repos
        .par_iter()
        .map(|repo| {
            // with --rename the clean repository is named by its new name
            let rel = renamer.map_or(repo.rel.clone(), |r| r.apply_str(&repo.rel));
            let target = dest.join(format!("{rel}.git"));
            let mut pr_counts = Counts::default();
            let result =
                scrub::scrub_repo(repo, &target, &replacer, options, renamer).and_then(|outcome| {
                    if let Some(file) = prs::load(repo) {
                        let clean = scrub::scrub_prs(
                            &file,
                            &replacer,
                            renamer,
                            &outcome.sha_map,
                            &mut pr_counts,
                        );
                        prs::save(&dest.join(format!("{rel}.prs.json")), &clean)?;
                    }
                    if bundle {
                        let file = dest.join(format!("{rel}.bundle"));
                        gitx::run(
                            &target,
                            &[
                                "bundle",
                                "create",
                                "--quiet",
                                &file.to_string_lossy(),
                                "--all",
                            ],
                        )?;
                        std::fs::remove_dir_all(&target)?;
                    }
                    Ok(outcome)
                });
            progress(
                &done,
                repos.len(),
                if result.is_ok() { "clean" } else { "error" },
                &rel,
            );
            ScrubRow {
                repo: rel,
                result,
                pr_counts,
            }
        })
        .collect();
    rows.sort_by(|a, b| a.repo.cmp(&b.repo));

    const KINDS: [&str; 9] = [
        "renamed",
        "alias",
        "email",
        "phone",
        "card",
        "iban",
        "secret",
        "private_key",
        "tax_id",
    ];
    let mut csv = csv::Writer::from_path(local.out.join("scrub-report.csv"))?;
    let mut header = vec![
        "repo",
        "status",
        "commits",
        "identities_rewritten",
        "messages_changed",
        "files_changed",
        "paths_removed",
    ];
    header.extend(KINDS);
    header.extend([
        "leftover_identities",
        "leftover_files_at_head",
        "leftover_old_names",
        "error",
    ]);
    csv.write_record(&header)?;
    let mut md = format!(
        "# Scrub report\n\nGenerated {}. Clean repositories: `{}`.\n\n",
        metrics::today(),
        dest.display()
    );
    let mut removed = String::new();
    let (mut failed, mut leftovers) = (0, 0);
    let mut sum = Counts::default();
    let (mut identities, mut files, mut paths) = (0u64, 0u64, 0usize);
    for row in &rows {
        match &row.result {
            Ok(o) => {
                let mut counts = o.counts.clone();
                counts.merge(&row.pr_counts);
                sum.merge(&counts);
                identities += o.identities;
                files += o.blobs;
                paths += o.deleted.len();
                leftovers += o.leftover_identities.len() as u64
                    + o.leftover_files
                    + o.leftover_renames.len() as u64;
                let mut rec = vec![
                    row.repo.clone(),
                    "clean".into(),
                    o.commits.to_string(),
                    o.identities.to_string(),
                    o.messages.to_string(),
                    o.blobs.to_string(),
                    o.deleted.len().to_string(),
                ];
                rec.extend(KINDS.iter().map(|k| counts.get(k).to_string()));
                rec.extend([
                    o.leftover_identities.len().to_string(),
                    o.leftover_files.to_string(),
                    o.leftover_renames.len().to_string(),
                    String::new(),
                ]);
                csv.write_record(rec)?;
                if !o.deleted.is_empty() {
                    removed.push_str(&format!("\n### {}\n\n", row.repo));
                    for (path, kind) in o.deleted.iter().take(200) {
                        removed.push_str(&format!("- `{path}` ({kind})\n"));
                    }
                    if o.deleted.len() > 200 {
                        removed.push_str(&format!("- and {} more\n", o.deleted.len() - 200));
                    }
                }
            }
            Err(e) => {
                failed += 1;
                let mut rec = vec![row.repo.clone(), "error".into()];
                rec.extend(std::iter::repeat_n(String::new(), header.len() - 3));
                rec.push(format!("{e:#}"));
                csv.write_record(rec)?;
            }
        }
    }
    csv.flush()?;
    md.push_str(&format!(
        "| | |\n|---|---:|\n| Repositories cleaned | {} |\n| Failed | {failed} |\n| Commit identities rewritten | {identities} |\n| Files rewritten (all history) | {files} |\n| Paths removed from history | {paths} |\n",
        rows.len() - failed
    ));
    for k in KINDS {
        md.push_str(&format!("| Replaced: {k} | {} |\n", sum.get(k)));
    }
    md.push_str(&format!(
        "| Leftovers found by the final check | {leftovers} |\n"
    ));
    for row in &rows {
        match &row.result {
            Ok(o) if !o.leftover_identities.is_empty() || o.leftover_files > 0 => md.push_str(&format!(
                "\n**{}**: {} identities not in the registry, {} files at HEAD still contain a registry address (lock files and binaries are not rewritten).\n",
                row.repo,
                o.leftover_identities.len(),
                o.leftover_files
            )),
            Err(e) => md.push_str(&format!("\n**{}** failed: {e:#}\n", row.repo)),
            _ => {}
        }
        match &row.result {
            Ok(o) if !o.leftover_renames.is_empty() => md.push_str(&format!(
                "\n**{}**: an old name of --rename is still found in: {}.\n",
                row.repo,
                o.leftover_renames
                    .iter()
                    .take(10)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            )),
            _ => {}
        }
    }
    if !removed.is_empty() {
        md.push_str("\n## Removed paths\n");
        md.push_str(&removed);
    }
    std::fs::write(local.out.join("scrub-report.md"), md)?;
    println!(
        "{} cleaned, {failed} failed; {identities} identities, {files} files rewritten, {paths} paths removed, {leftovers} leftovers. Report: {}",
        rows.len() - failed,
        local.out.join("scrub-report.md").display()
    );
    Ok(failed == 0 && leftovers == 0)
}

fn remote_context(args: RemoteArgs) -> Result<remote::Remote> {
    remote::context(&remote::Common {
        env: args.env,
        root: args.root,
        account: args.account,
        jobs: args.jobs,
        skip_archived: args.skip_archived,
        skip_forks: args.skip_forks,
        dry_run: args.dry_run,
        prefixes: args.prefixes,
    })
}

fn run_export(args: RemoteArgs, options: export::Options) -> Result<bool> {
    let remote = remote_context(args)?;
    tokio::runtime::Runtime::new()?.block_on(export::run(&remote, options))
}

fn run_remote(args: RemoteArgs, prs: bool) -> Result<bool> {
    let remote = remote_context(args)?;
    let runtime = tokio::runtime::Runtime::new()?;
    Ok(runtime.block_on(async {
        if prs {
            remote::fetch_prs(&remote).await
        } else {
            remote::sync(&remote).await
        }
    }))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Sync(args) => run_remote(args, false),
        Command::Prs(args) => run_remote(args, true),
        Command::Export {
            remote,
            out,
            include_submodules,
            strip_submodules,
            force,
            timeout,
        } => {
            let options = export::Options {
                dest: out,
                include_submodules,
                strip_submodules,
                force,
                timeout: std::time::Duration::from_secs(timeout.max(1) * 60),
                jobs: remote.jobs.unwrap_or(4),
                per_account: false,
            };
            run_export(remote, options)
        }
        Command::Bundle {
            paths,
            out,
            groups,
            group_depth,
            only_groups,
            descriptions,
            base_url,
            head_only,
            jobs,
        } => {
            pool(jobs);
            bundle::run(&bundle::Options {
                paths,
                out,
                groups,
                group_depth,
                only_groups,
                descriptions,
                base_url,
                newest: !head_only,
            })
        }
        Command::Metrics {
            local,
            group_depth,
            head_only,
        } => {
            pool(local.jobs);
            run_metrics(&local, group_depth, !head_only)
        }
        Command::Authors { local, registry } => {
            pool(local.jobs);
            find_repos(&local)
                .and_then(|repos| build_registry(&repos, &local, &registry))
                .map(|r| {
                    println!(
                        "{} people, {} bots. Registry: {}",
                        r.humans(),
                        r.persons.len() - r.humans(),
                        local.out.join("authors.md").display()
                    );
                    true
                })
        }
        Command::ScrubExport {
            paths,
            dest,
            out,
            registry,
            keep_repos,
            drop_dir,
            secrets,
            newest_default,
            strip_submodules,
            jobs,
        } => {
            pool(jobs);
            pii::set_extra_drop_dirs(&drop_dir);
            cleanexport::run(&cleanexport::Options {
                paths,
                dest,
                out,
                registry: registry.registry,
                no_name_merge: registry.no_name_merge,
                scrub: scrub::Options {
                    delete_paths: true,
                    redact_blobs: true,
                },
                keep_repos,
                secrets,
                newest_default,
                strip_submodules,
            })
        }
        Command::Scrub {
            local,
            registry,
            dest,
            keep_paths,
            aliases_only,
            bundle,
            rename,
        } => {
            pool(local.jobs);
            let options = scrub::Options {
                delete_paths: !keep_paths,
                redact_blobs: !aliases_only,
            };
            match rename::Renamer::from_args(&rename) {
                Ok(renamer) => {
                    run_scrub(&local, &registry, &dest, options, bundle, renamer.as_ref())
                }
                Err(e) => Err(e),
            }
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}
