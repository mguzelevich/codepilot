//! Thin helpers around the `git` CLI and repository discovery.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

pub fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "safe.directory=*", "-c", "core.quotepath=false"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    cmd
}

/// stdout of a git command; an error when git fails
pub fn run(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = command(dir)
        .args(args)
        .output()
        .with_context(|| format!("cannot run git {}", args.first().unwrap_or(&"")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "git {} in {}: {}",
            args.first().unwrap_or(&""),
            dir.display(),
            err.lines().next().unwrap_or("failed")
        );
    }
    Ok(out.stdout)
}

/// trimmed stdout, `None` when git fails or prints nothing
pub fn text(dir: &Path, args: &[&str]) -> Option<String> {
    let out = run(dir, args).ok()?;
    let s = String::from_utf8_lossy(&out).trim().to_string();
    (!s.is_empty()).then_some(s)
}

pub fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[derive(Clone, Debug)]
pub struct RepoDir {
    pub path: PathBuf,
    /// path relative to the scanned root, `/` separated; the name of the repository in reports
    pub rel: String,
}

impl RepoDir {
    /// directory that holds git's own files
    pub fn git_dir(&self) -> PathBuf {
        match text(&self.path, &["rev-parse", "--absolute-git-dir"]) {
            Some(p) => PathBuf::from(p),
            None => self.path.join(".git"),
        }
    }

    pub fn has_commits(&self) -> bool {
        text(&self.path, &["rev-list", "--all", "--max-count=1"]).is_some()
    }
}

fn is_repo(dir: &Path) -> bool {
    dir.join(".git").exists()
        || (dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir())
}

const SKIP_DIRS: [&str; 6] = [
    "node_modules",
    "target",
    "vendor",
    "codepilot-out",
    "codepilot-clean",
    "_users.bak",
];

fn walk(root: &Path, dir: &Path, depth: usize, found: &mut Vec<RepoDir>) {
    if is_repo(dir) {
        let rel = dir
            .strip_prefix(root)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| {
                dir.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "repo".into())
            });
        let rel = rel.strip_suffix(".git").unwrap_or(&rel).to_string();
        found.push(RepoDir {
            path: dir.to_path_buf(),
            rel,
        });
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_ref())
        })
        .map(|e| e.path())
        .collect();
    dirs.sort();
    for d in dirs {
        walk(root, &d, depth - 1, found);
    }
}

/// Git repositories (working clones and bare) under the given roots; a repository is never entered.
pub fn discover(roots: &[PathBuf], depth: usize) -> Vec<RepoDir> {
    let mut found = Vec::new();
    for root in roots {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let before = found.len();
        walk(&root, &root, depth, &mut found);
        // several roots: keep names apart
        if roots.len() > 1 {
            let prefix = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            for r in &mut found[before..] {
                if r.path != root {
                    r.rel = format!("{prefix}/{}", r.rel);
                }
            }
        }
    }
    found
}

/// Reads many blobs through one `git cat-file --batch` process.
/// `on` gets (index in `shas`, content); blobs over `limit` bytes arrive truncated to `limit`.
pub fn cat_blobs(
    dir: &Path,
    shas: &[String],
    limit: usize,
    mut on: impl FnMut(usize, Vec<u8>),
) -> Result<()> {
    if shas.is_empty() {
        return Ok(());
    }
    let mut child = command(dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot run git cat-file")?;
    let mut stdin = child.stdin.take().unwrap();
    let list = shas.join("\n") + "\n";
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(list.as_bytes());
    });
    let mut out = BufReader::with_capacity(1 << 16, child.stdout.take().unwrap());
    let mut header = String::new();
    for index in 0..shas.len() {
        header.clear();
        if out.read_line(&mut header)? == 0 {
            break;
        }
        let mut parts = header.split_whitespace();
        let (_sha, kind, size) = (parts.next(), parts.next(), parts.next());
        if kind == Some("missing") || size.is_none() {
            continue;
        }
        let size: usize = size.unwrap().parse().unwrap_or(0);
        let keep = size.min(limit);
        let mut data = vec![0u8; keep];
        out.read_exact(&mut data)?;
        // the rest of an oversized blob and the trailing newline
        std::io::copy(
            &mut (&mut out).take((size - keep) as u64 + 1),
            &mut std::io::sink(),
        )?;
        on(index, data);
    }
    drop(out);
    let _ = writer.join();
    let _ = child.wait();
    Ok(())
}

pub struct TreeEntry {
    pub sha: String,
    pub size: u64,
    pub path: String,
}

/// Regular files of a tree-ish (symlinks and submodules are left out).
pub fn ls_tree(dir: &Path, rev: &str) -> Result<Vec<TreeEntry>> {
    let out = run(dir, &["ls-tree", "-r", "-z", "-l", rev])?;
    let mut entries = Vec::new();
    for rec in out.split(|b| *b == 0) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&rec[..tab]);
        let mut parts = meta.split_whitespace();
        let (mode, kind, sha, size) = (parts.next(), parts.next(), parts.next(), parts.next());
        if kind != Some("blob") || mode == Some("120000") {
            continue;
        }
        entries.push(TreeEntry {
            sha: sha.unwrap_or_default().to_string(),
            size: size.and_then(|s| s.parse().ok()).unwrap_or(0),
            path: lossy(&rec[tab + 1..]),
        });
    }
    Ok(entries)
}

/// The commit metrics are taken from: HEAD, or the remote default branch of an empty checkout.
pub fn head_rev(dir: &Path) -> Option<String> {
    for rev in ["HEAD", "refs/remotes/origin/HEAD"] {
        if text(
            dir,
            &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")],
        )
        .is_some()
        {
            return Some(rev.to_string());
        }
    }
    // any branch at all
    text(
        dir,
        &[
            "for-each-ref",
            "--count=1",
            "--sort=-committerdate",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )
}

/// Short branch name of a ref: `refs/remotes/origin/release/5.x` -> `release/5.x`.
pub fn branch_name(r: &str) -> String {
    let r = r.strip_prefix("refs/heads/").unwrap_or(r);
    let r = r.strip_prefix("refs/remotes/").unwrap_or(r);
    r.strip_prefix("origin/").unwrap_or(r).to_string()
}

/// The branch with the newest commit, when that commit is not already in the default branch.
/// Teams often keep the current code in `release/*` or `develop` while the default branch lags
/// behind. Returns (ref, branch name); `None` keeps the default branch.
pub fn newest_branch(dir: &Path, default: &str) -> Option<(String, String)> {
    let list = text(
        dir,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    let newest = list.lines().find(|r| !r.ends_with("/HEAD"))?.to_string();
    let contained = command(dir)
        .args(["merge-base", "--is-ancestor", &newest, default])
        .status()
        .is_ok_and(|s| s.success());
    (!contained).then(|| {
        let name = branch_name(&newest);
        (newest, name)
    })
}

/// Name of the default branch behind HEAD (or origin/HEAD).
pub fn default_branch(dir: &Path, head: &str) -> String {
    text(dir, &["symbolic-ref", "-q", head])
        .map(|r| branch_name(&r))
        .unwrap_or_else(|| head.to_string())
}

/// origin url without credentials
pub fn origin_url(dir: &Path) -> String {
    let url = text(dir, &["config", "--get", "remote.origin.url"]).unwrap_or_default();
    match url.split_once("://") {
        Some((scheme, rest)) => match rest.split_once('@') {
            Some((cred, host)) if !cred.contains('/') => format!("{scheme}://{host}"),
            _ => url,
        },
        None => url,
    }
}
