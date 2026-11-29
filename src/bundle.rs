//! `codepilot bundle`: export archives packed by group. A group archive holds every export of
//! the group unpacked into a folder named after the repository path, untouched, and at its root
//! the CODE METRICS of the group and a README in English that describes every repository.
//! No archive is packed inside another one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use rayon::prelude::*;

use crate::archive::{self, Kind};
use crate::metrics::{self, RepoMetrics};

pub struct Options {
    pub paths: Vec<PathBuf>,
    pub out: PathBuf,
    pub groups: Option<PathBuf>,
    pub group_depth: usize,
    pub only_groups: bool,
    pub descriptions: Option<PathBuf>,
    pub base_url: Option<String>,
    pub newest: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub slug: String,
    pub title: String,
    pub prefixes: Vec<String>,
}

/// `slug<TAB>title<TAB>prefix prefix ...` per line; empty lines and `#` comments are skipped
pub fn parse_groups(text: &str) -> Result<Vec<Group>> {
    let mut groups = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() != 3 {
            bail!(
                "groups file, line {}: expected `slug<TAB>title<TAB>prefixes`",
                i + 1
            );
        }
        let slug = slugify(parts[0]);
        if slug.is_empty() {
            bail!("groups file, line {}: empty slug", i + 1);
        }
        let prefixes: Vec<String> = parts[2]
            .split_whitespace()
            .map(|p| p.trim_matches('/').to_string())
            .filter(|p| !p.is_empty())
            .collect();
        if prefixes.is_empty() {
            bail!("groups file, line {}: no path prefixes", i + 1);
        }
        groups.push(Group {
            slug,
            title: parts[1].trim().to_string(),
            prefixes,
        });
    }
    Ok(groups)
}

/// letters, digits, `-`, `_` and `.`; everything else becomes `-`
pub fn slugify(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    s.trim_matches(['-', '.']).to_string()
}

/// (group slug, group title, product) of a repository: the group with the longest matching
/// prefix, whose product is that prefix; otherwise the first `depth` path components.
pub fn assign(
    rel: &str,
    groups: &[Group],
    depth: usize,
    only_groups: bool,
) -> Option<(String, String, String)> {
    let mut best: Option<(&Group, &str)> = None;
    for g in groups {
        for p in &g.prefixes {
            let matches = rel == p || rel.starts_with(&format!("{p}/"));
            if matches && best.is_none_or(|(_, b)| p.len() > b.len()) {
                best = Some((g, p));
            }
        }
    }
    if let Some((g, p)) = best {
        return Some((g.slug.clone(), g.title.clone(), p.to_string()));
    }
    if only_groups && !groups.is_empty() {
        return None;
    }
    let name = metrics::group_of(rel, depth, "repositories");
    Some((slugify(&name.replace('/', "__")), name.clone(), name))
}

/// `group__sub__name.tar.gz` -> `group/sub/name`
pub fn rel_of(file: &Path) -> Option<String> {
    let name = file.file_name()?.to_string_lossy().into_owned();
    let stem = name.strip_suffix(".tar.gz")?;
    let rel = stem.replace("__", "/");
    (!rel.is_empty()
        && rel
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".."))
    .then_some(rel)
}

/// Repository paths of archives from the `export-status.csv` files `export` writes: the archive
/// name alone cannot tell `a/b__c` from `a/b/c`.
fn read_manifest(csv_path: &Path, paths: &mut HashMap<PathBuf, String>) -> Result<()> {
    let base = csv_path.parent().unwrap_or(Path::new("."));
    let mut rd = csv::Reader::from_path(csv_path)
        .with_context(|| format!("cannot read {}", csv_path.display()))?;
    let headers = rd.headers()?.clone();
    let col = |name: &str| headers.iter().position(|h| h == name);
    let (Some(archive), Some(path)) = (col("archive"), col("path")) else {
        return Ok(());
    };
    for rec in rd.records() {
        let rec = rec?;
        let (a, p) = (rec.get(archive).unwrap_or(""), rec.get(path).unwrap_or(""));
        if a.is_empty() || p.is_empty() {
            continue;
        }
        if let Ok(file) = std::fs::canonicalize(base.join(a)) {
            paths.insert(file, p.trim_matches('/').to_string());
        }
    }
    Ok(())
}

fn find_archives(
    roots: &[PathBuf],
    skip: &Path,
    found: &mut Vec<PathBuf>,
    manifest: &mut HashMap<PathBuf, String>,
) -> Result<()> {
    for root in roots {
        if !root.is_dir() {
            bail!("not a directory: {}", root.display());
        }
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            if std::fs::canonicalize(&dir).is_ok_and(|d| d == skip) {
                continue;
            }
            for e in std::fs::read_dir(&dir)?.filter_map(|e| e.ok()) {
                let p = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(p);
                } else if name.ends_with(".tar.gz") {
                    found.push(p);
                } else if name == "export-status.csv" {
                    read_manifest(&p, manifest)?;
                }
            }
        }
    }
    found.sort();
    Ok(())
}

struct Item {
    archive: PathBuf,
    rel: String,
    slug: String,
    title: String,
    kind: Kind,
    metrics: RepoMetrics,
    hosting: String,
    readme: String,
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn requests(kind: Kind) -> &'static str {
    match kind {
        Kind::Gitlab => "merge requests",
        Kind::Github => "pull requests",
    }
}

/// what the numbers say about a repository, in one sentence
fn facts(m: &RepoMetrics, kind: Kind) -> String {
    let what = if m.category.is_empty() {
        "Repository".to_string()
    } else {
        m.category.clone()
    };
    let lang = if m.language.is_empty() {
        String::new()
    } else {
        format!(" in {}", m.language)
    };
    let req = requests(kind);
    format!(
        "{what}{lang}: {}, {}, {} ({} merged).",
        counted(m.loc, "line of code", "lines of code"),
        counted(m.commits, "commit", "commits"),
        counted(m.prs, &req[..req.len() - 1], req),
        thousands(m.merged)
    )
}

/// `1 commit`, `1,234 commits`
fn counted(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", thousands(n), if n == 1 { one } else { many })
}

/// draft description: an English text from the hosting service or the README, then the facts
fn draft(item: &Item) -> (String, bool) {
    let lead = [&item.hosting, &item.readme]
        .into_iter()
        .find(|t| !t.is_empty() && archive::is_english(t))
        .map(|t| {
            let t = archive::shorten(t.trim(), 300);
            if t.ends_with(['.', '!', '?', '…']) {
                t
            } else {
                format!("{t}.")
            }
        });
    let untranslated = [&item.hosting, &item.readme]
        .into_iter()
        .any(|t| !t.is_empty() && !archive::is_english(t));
    let facts = facts(&item.metrics, item.kind);
    let review = lead.is_none() || untranslated;
    match lead {
        Some(lead) => (format!("{lead} {facts}"), review),
        None => (facts, review),
    }
}

fn read_descriptions(path: &Path) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    let mut rd =
        csv::Reader::from_path(path).with_context(|| format!("cannot read {}", path.display()))?;
    let headers = rd.headers()?.clone();
    let col = |name: &str| headers.iter().position(|h| h.trim() == name);
    let (Some(repo), Some(desc)) = (col("repo"), col("description")) else {
        bail!(
            "{}: needs the columns `repo` and `description`",
            path.display()
        );
    };
    for rec in rd.records() {
        let rec = rec?;
        let (r, d) = (
            rec.get(repo).unwrap_or("").trim(),
            rec.get(desc).unwrap_or("").trim(),
        );
        if !r.is_empty() && !d.is_empty() {
            map.insert(r.to_string(), d.to_string());
        }
    }
    Ok(map)
}

pub fn run(opts: &Options) -> Result<bool> {
    let groups = match &opts.groups {
        Some(p) => parse_groups(
            &std::fs::read_to_string(p).with_context(|| format!("cannot read {}", p.display()))?,
        )?,
        None => Vec::new(),
    };
    std::fs::create_dir_all(&opts.out)?;
    let out_abs = std::fs::canonicalize(&opts.out)?;
    let mut files = Vec::new();
    let mut manifest = HashMap::new();
    find_archives(&opts.paths, &out_abs, &mut files, &mut manifest)?;
    if files.is_empty() {
        bail!("no .tar.gz archives found");
    }

    let mut seen: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut jobs = Vec::new();
    let mut left_out = Vec::new();
    let mut unnamed = 0;
    for f in files {
        let known = std::fs::canonicalize(&f)
            .ok()
            .and_then(|c| manifest.get(&c).cloned());
        let Some(rel) = known.or_else(|| rel_of(&f)) else {
            eprintln!(
                "error: {}: cannot tell the repository from the file name",
                f.display()
            );
            unnamed += 1;
            continue;
        };
        if let Some(other) = seen.insert(rel.clone(), f.clone()) {
            bail!(
                "two archives for {rel}: {} and {}",
                other.display(),
                f.display()
            );
        }
        match assign(&rel, &groups, opts.group_depth, opts.only_groups) {
            Some(g) => jobs.push((f, rel, g)),
            None => left_out.push(rel),
        }
    }
    for rel in &left_out {
        eprintln!("left out (no group): {rel}");
    }
    eprintln!("bundle: {} archives", jobs.len());

    let done = AtomicUsize::new(0);
    let total = jobs.len();
    let results: Vec<Result<Item, (String, anyhow::Error)>> = jobs
        .par_iter()
        .map(|(file, rel, (slug, title, product))| {
            let reference = match &opts.base_url {
                Some(base) => format!("{}/{rel}", base.trim_end_matches('/')),
                None => rel.clone(),
            };
            let item = match archive::open(file, rel, &reference) {
                Ok(opened) => {
                    let mut m = metrics::analyze(&opened.repo, product.clone(), opts.newest);
                    m.rel = rel.clone();
                    let readme = archive::readme_excerpt(&opened.repo.path, "HEAD");
                    Ok(Item {
                        archive: file.clone(),
                        rel: rel.clone(),
                        slug: slug.clone(),
                        title: title.clone(),
                        kind: opened.kind,
                        metrics: m,
                        hosting: opened.description.clone(),
                        readme,
                    })
                }
                // a complete archive goes into the package even when it cannot be measured
                Err(e) => match archive::verify(file) {
                    Ok(kind) => {
                        eprintln!("warning: {rel}: not measured: {e:#}");
                        Ok(Item {
                            archive: file.clone(),
                            rel: rel.clone(),
                            slug: slug.clone(),
                            title: title.clone(),
                            kind,
                            metrics: RepoMetrics {
                                rel: rel.clone(),
                                group: product.clone(),
                                reference: reference.clone(),
                                error: format!("not measured: {e:#}"),
                                ..Default::default()
                            },
                            hosting: String::new(),
                            readme: String::new(),
                        })
                    }
                    Err(_) => Err(e),
                },
            };
            let n = done.fetch_add(1, Ordering::SeqCst) + 1;
            eprintln!(
                "[{n:>w$}/{total}] {:<8} {rel}",
                if item.is_ok() { "measured" } else { "error" },
                w = total.to_string().len()
            );
            item.map_err(|e| (rel.clone(), e))
        })
        .collect();
    let mut items = Vec::new();
    let mut failed = Vec::new();
    for r in results {
        match r {
            Ok(i) => items.push(i),
            Err((rel, e)) => {
                eprintln!("error: {rel}: {e:#}");
                failed.push(rel);
            }
        }
    }
    items.sort_by(|a, b| (&a.slug, &a.rel).cmp(&(&b.slug, &b.rel)));

    // descriptions: the edited file when there is one, a fresh draft otherwise
    let draft_path = opts.out.join("descriptions.csv");
    let edited_path = opts
        .descriptions
        .clone()
        .or_else(|| draft_path.is_file().then(|| draft_path.clone()));
    let edited = match &edited_path {
        Some(p) => read_descriptions(p)?,
        None => HashMap::new(),
    };
    let mut descriptions: HashMap<String, String> = HashMap::new();
    let mut to_review = 0;
    let mut draft_rows = Vec::new();
    for item in &items {
        let (text, review) = draft(item);
        to_review += review as usize;
        draft_rows.push([
            item.rel.clone(),
            item.title.clone(),
            text.clone(),
            item.hosting.clone(),
            item.readme.clone(),
            if review { "yes" } else { "" }.to_string(),
        ]);
        let chosen = edited.get(&item.rel).cloned().unwrap_or(text);
        descriptions.insert(item.rel.clone(), chosen);
    }
    if !draft_path.is_file() && !draft_rows.is_empty() {
        let mut w = csv::Writer::from_path(&draft_path)?;
        w.write_record([
            "repo",
            "group",
            "description",
            "hosting_description",
            "readme_excerpt",
            "needs_review",
        ])?;
        for r in &draft_rows {
            w.write_record(r)?;
        }
        w.flush()?;
    }

    // one archive per group
    let mut by_group: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
    for item in &items {
        by_group.entry(&item.slug).or_default().push(item);
    }
    let written: Vec<Result<[String; 9]>> = by_group
        .par_iter()
        .map(|(slug, members)| {
            write_group(&opts.out, slug, members, &descriptions).inspect_err(|_| {
                // a half-written package is never left behind
                let _ = std::fs::remove_file(opts.out.join(format!("{slug}.tar.gz.partial")));
            })
        })
        .collect();
    let mut index = csv::Writer::from_path(opts.out.join("INDEX.csv"))?;
    index.write_record([
        "archive",
        "group",
        "repositories",
        "products",
        "lines_of_code",
        "commits",
        "requests",
        "merged",
        "size_mb",
    ])?;
    let unmeasured = items
        .iter()
        .filter(|i| i.metrics.error.starts_with("not measured"))
        .count();
    let mut ok = failed.is_empty() && unmeasured == 0 && unnamed == 0;
    for w in written {
        match w {
            Ok(row) => {
                println!("{}: {} repositories, {} MB", row[0], row[2], row[8]);
                index.write_record(&row)?;
            }
            Err(e) => {
                ok = false;
                eprintln!("error: {e:#}");
            }
        }
    }
    index.flush()?;

    // the overall sheet, one row per group
    let rows: Vec<RepoMetrics> = items
        .iter()
        .map(|i| {
            let mut m = i.metrics.clone();
            m.group = i.title.clone();
            m
        })
        .collect();
    metrics::write_reports(&opts.out, &rows, "the export archives")?;
    if unmeasured > 0 {
        println!(
            "{unmeasured} repositories are packed but not measured: see the Note column of repos.csv"
        );
    }
    println!(
        "{} groups, {} repositories{}{}. Descriptions: {} ({to_review} to review){}",
        by_group.len(),
        items.len(),
        if failed.is_empty() {
            String::new()
        } else {
            format!(", {} failed", failed.len())
        },
        if left_out.is_empty() {
            String::new()
        } else {
            format!(", {} left out", left_out.len())
        },
        edited_path
            .as_ref()
            .map_or(draft_path.display().to_string(), |p| p
                .display()
                .to_string()),
        if edited_path.is_some() {
            ""
        } else {
            "; edit it and run again to use the edits"
        }
    );
    Ok(ok)
}

fn write_group(
    out: &Path,
    slug: &str,
    members: &[&Item],
    descriptions: &HashMap<String, String>,
) -> Result<[String; 9]> {
    let title = members[0].title.clone();
    let rows: Vec<RepoMetrics> = members.iter().map(|i| i.metrics.clone()).collect();
    let reports = tempfile::Builder::new().prefix("codepilot-").tempdir()?;
    metrics::write_reports(reports.path(), &rows, &title)?;
    let total = metrics::total("Total", &rows.iter().collect::<Vec<_>>());
    let products: BTreeSet<&str> = rows.iter().map(|r| r.group.as_str()).collect();
    let readme = readme(&title, members, &total, &products, descriptions);

    let target = out.join(format!("{slug}.tar.gz"));
    let partial = out.join(format!("{slug}.tar.gz.partial"));
    let file =
        File::create(&partial).with_context(|| format!("cannot create {}", partial.display()))?;
    let mut tar = tar::Builder::new(GzEncoder::new(
        BufWriter::with_capacity(1 << 20, file),
        Compression::default(),
    ));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let add = |tar: &mut tar::Builder<_>, name: &str, data: &[u8]| -> Result<()> {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(now);
        h.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut h, name, data)?;
        Ok(())
    };
    add(&mut tar, "README.md", readme.as_bytes())?;
    for name in ["metrics.md", "metrics.csv", "repos.csv", "prs.csv"] {
        add(&mut tar, name, &std::fs::read(reports.path().join(name))?)?;
    }
    for item in members {
        copy_export(&mut tar, &item.archive, &item.rel)
            .with_context(|| format!("{}: cannot copy into {slug}.tar.gz", item.rel))?;
    }
    let mut w = tar.into_inner()?.finish()?;
    w.flush()?;
    drop(w);
    std::fs::rename(&partial, &target)?;
    let size = std::fs::metadata(&target)?.len();
    Ok([
        format!("{slug}.tar.gz"),
        title,
        members.len().to_string(),
        products.len().to_string(),
        total.loc.to_string(),
        total.commits.to_string(),
        total.prs.to_string(),
        total.merged.to_string(),
        format!("{:.1}", size as f64 / 1e6),
    ])
}

/// Copies every entry of an export archive under `<rel>/` with its content, size, mode and
/// modification time. Each entry gets a fresh header, so nothing of the source header (a ustar
/// prefix, a size kept in a pax record) can move or cut it. An entry that cannot be copied as it
/// is (a link, a sparse or special file, a path leaving the folder) is an error: the folder must
/// hold the whole export.
fn copy_export<W: Write>(tar: &mut tar::Builder<W>, source: &Path, rel: &str) -> Result<()> {
    let mut archive = archive::reader(source)?;
    let mut dirs = BTreeSet::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw = entry.path()?.into_owned();
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        let path = match archive::clean_path(&raw) {
            Some(p) => p,
            // the root entry `./`
            None if raw.components().all(|c| c == std::path::Component::CurDir) => continue,
            None => bail!("entry with an unsafe path: {}", raw.display()),
        };
        let name = format!("{rel}/{path}");
        let mut header = tar::Header::new_gnu();
        header.set_mode(entry.header().mode().unwrap_or(0o644));
        header.set_mtime(entry.header().mtime().unwrap_or(0));
        match kind {
            tar::EntryType::Directory => {
                if dirs.insert(name.clone()) {
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_size(0);
                    tar.append_data(&mut header, &name, std::io::empty())?;
                }
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let size = entry.size();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(size);
                let mut counted = Counted {
                    inner: &mut entry,
                    n: 0,
                };
                tar.append_data(&mut header, &name, &mut counted)?;
                if counted.n != size {
                    bail!("{path}: {} of {size} bytes copied", counted.n);
                }
            }
            other => bail!("{path}: entry of type {other:?} cannot be copied unchanged"),
        }
    }
    Ok(())
}

/// counts the bytes read through it
struct Counted<'a, R> {
    inner: &'a mut R,
    n: u64,
}

impl<R: std::io::Read> std::io::Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n += k as u64;
        Ok(k)
    }
}

fn readme(
    title: &str,
    members: &[&Item],
    total: &RepoMetrics,
    products: &BTreeSet<&str>,
    descriptions: &HashMap<String, String>,
) -> String {
    let kinds: BTreeSet<&str> = members.iter().map(|i| i.kind.as_str()).collect();
    let gitlab = kinds.contains("gitlab");
    let github = kinds.contains("github");
    let what = match (gitlab, github) {
        (true, false) => "GitLab project export",
        (false, true) => "GitHub migration archive",
        _ => "platform export (GitLab project export or GitHub migration archive)",
    };
    let req = if github && !gitlab {
        "Pull requests"
    } else {
        "Merge requests"
    };
    let mut md = format!(
        "# {title}\n\nPrepared {}. {} repositories of {} products. Every folder holds the {what} of one repository, unpacked and otherwise unchanged: the full history with all branches and tags, and the {} with their discussions.\n\n",
        metrics::today(),
        members.len(),
        products.len(),
        req.to_lowercase(),
    );
    md.push_str(&format!(
        "| | |\n|---|---:|\n| Products | {} |\n| Repositories | {} |\n| Lines of code | {} |\n| Commits | {} |\n| {req} (merged) | {} ({}) |\n\n",
        products.len(),
        members.len(),
        thousands(total.loc),
        thousands(total.commits),
        thousands(total.prs),
        thousands(total.merged),
    ));
    md.push_str("## Contents\n\n- `README.md`: this file.\n- `metrics.md`, `metrics.csv`: the CODE METRICS sheet, one row per product and a total; `metrics.md` explains how each number is made.\n- `repos.csv`: the same columns for every repository, with the branch measured.\n- `prs.csv`: every merge or pull request with its class.\n- `<repository path>/`: the export of that repository.\n\n");
    if gitlab {
        md.push_str("## Inside a GitLab export folder\n\n- `project.bundle`: the git repository with its full history, all branches and tags.\n- `tree/project.json`: the project settings.\n- `tree/project/merge_requests.ndjson`: merge requests with their commits, diffs and discussions; the other `tree/project/*.ndjson` files hold pipelines, members, protected branches and the rest of the export.\n- `VERSION`, `GITLAB_VERSION`, `GITLAB_REVISION`: the export format and the GitLab version that wrote it.\n\nClone a repository with `git clone <folder>/project.bundle <name>`. To import a folder into GitLab, pack it back with `tar czf <name>.tar.gz -C <folder> .` and use New project > Import project > GitLab export.\n\n");
    }
    if github {
        md.push_str("## Inside a GitHub migration folder\n\n- `repositories/<owner>/<name>.git`: the bare git repository with its full history, all branches and tags.\n- `pull_requests_*.json`, `pull_request_reviews_*.json`, `issue_comments_*.json` and the other `*.json` files: pull requests, reviews, comments, issues and users.\n\nClone a repository with `git clone <folder>/repositories/<owner>/<name>.git <name>`.\n\n");
    }
    md.push_str("## Repositories\n");
    let mut by_product: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
    for i in members {
        by_product.entry(&i.metrics.group).or_default().push(i);
    }
    for (product, items) in by_product {
        let loc: u64 = items.iter().map(|i| i.metrics.loc).sum();
        md.push_str(&format!(
            "\n### {product}\n\n{} repositories, {} lines of code.\n\n",
            items.len(),
            thousands(loc)
        ));
        for i in items {
            let text = descriptions
                .get(&i.rel)
                .cloned()
                .unwrap_or_else(|| facts(&i.metrics, i.kind));
            md.push_str(&format!("- **`{}`**: {}\n", i.rel, text.replace('\n', " ")));
        }
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups() -> Vec<Group> {
        parse_groups(
            "# domains\ncustomer\tCustomer management\tfin/backend/crm fin/backend/kms\n\nchannels\tChannels and communications\tfin/backend/chat fin/backend/chat/bots\n",
        )
        .unwrap()
    }

    #[test]
    fn groups_file() {
        let g = groups();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].slug, "customer");
        assert_eq!(g[1].prefixes, ["fin/backend/chat", "fin/backend/chat/bots"]);
        assert!(parse_groups("a\tb\n").is_err());
        assert!(parse_groups("a\tb\t \n").is_err());
    }

    #[test]
    fn longest_prefix_wins() {
        let g = groups();
        let (slug, _, product) = assign("fin/backend/crm/api", &g, 1, false).unwrap();
        assert_eq!(
            (slug.as_str(), product.as_str()),
            ("customer", "fin/backend/crm")
        );
        let (_, _, product) = assign("fin/backend/chat/bots/x", &g, 1, false).unwrap();
        assert_eq!(product, "fin/backend/chat/bots");
        // a prefix matches whole path components only
        let (slug, title, _) = assign("fin/backend/crmx/api", &g, 2, false).unwrap();
        assert_eq!(
            (slug.as_str(), title.as_str()),
            ("fin__backend", "fin/backend")
        );
        assert!(assign("fin/backend/crmx/api", &g, 2, true).is_none());
    }

    #[test]
    fn names_from_files() {
        assert_eq!(
            rel_of(Path::new("x/fin__backend__crm__api.tar.gz")).unwrap(),
            "fin/backend/crm/api"
        );
        assert!(rel_of(Path::new("x/a____b.tar.gz")).is_none());
        assert!(rel_of(Path::new("x/a.zip")).is_none());
        assert_eq!(slugify("Customer / compliance"), "Customer---compliance");
    }

    fn source_archive(
        dir: &Path,
        build: impl FnOnce(&mut tar::Builder<GzEncoder<File>>),
    ) -> PathBuf {
        let path = dir.join("src.tar.gz");
        let mut b = tar::Builder::new(GzEncoder::new(
            File::create(&path).unwrap(),
            Compression::default(),
        ));
        build(&mut b);
        b.into_inner().unwrap().finish().unwrap();
        path
    }

    fn copied(src: &Path, dir: &Path) -> Result<Vec<(String, Vec<u8>)>> {
        let out = dir.join("out.tar.gz");
        let mut b = tar::Builder::new(GzEncoder::new(File::create(&out)?, Compression::default()));
        copy_export(&mut b, src, "grp/repo")?;
        b.into_inner()?.finish()?;
        let mut found = Vec::new();
        let mut rd = archive::reader(&out)?;
        for e in rd.entries()? {
            let mut e = e?;
            let name = e.path()?.to_string_lossy().into_owned();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut e, &mut data)?;
            found.push((name, data));
        }
        Ok(found)
    }

    #[test]
    fn copies_long_and_prefixed_paths_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let long = format!("tree/project/{}/merge_requests.ndjson", "x".repeat(120));
        let src = source_archive(tmp.path(), |b| {
            // a ustar header that keeps its directory in the prefix field
            let mut h = tar::Header::new_ustar();
            h.set_path("tree/project/merge_requests.ndjson").unwrap();
            h.set_size(3);
            h.set_mode(0o644);
            h.set_cksum();
            {
                let raw = h.as_ustar_mut().unwrap();
                raw.name = [0; 100];
                raw.name[..21].copy_from_slice(b"merge_requests.ndjson");
                raw.prefix = [0; 155];
                raw.prefix[..12].copy_from_slice(b"tree/project");
            }
            h.set_cksum();
            b.append(&h, &b"abc"[..]).unwrap();
            let mut h = tar::Header::new_gnu();
            h.set_size(5);
            h.set_mode(0o644);
            b.append_data(&mut h, &long, &b"hello"[..]).unwrap();
            let mut h = tar::Header::new_gnu();
            h.set_size(2);
            h.set_mode(0o644);
            b.append_data(&mut h, "./project.bundle", &b"PK"[..])
                .unwrap();
        });
        let found = copied(&src, tmp.path()).unwrap();
        assert_eq!(
            found,
            vec![
                (
                    "grp/repo/tree/project/merge_requests.ndjson".to_string(),
                    b"abc".to_vec()
                ),
                (format!("grp/repo/{long}"), b"hello".to_vec()),
                ("grp/repo/project.bundle".to_string(), b"PK".to_vec()),
            ]
        );
    }

    #[test]
    fn refuses_what_cannot_be_copied_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source_archive(tmp.path(), |b| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            b.append_link(&mut h, "link", "/etc/passwd").unwrap();
        });
        let err = copied(&src, tmp.path()).unwrap_err();
        assert!(format!("{err:#}").contains("cannot be copied"), "{err:#}");
    }

    #[test]
    fn numbers() {
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(12), "12");
    }
}
