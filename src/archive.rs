//! Platform export archives: a GitLab project export or a GitHub migration archive, one
//! repository each. Recognises the format, checks an archive without changing it, and opens one
//! for measuring: the repository as a bare clone with its PR / MR metadata next to it.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use flate2::bufread::GzDecoder;
use serde_json::Value;

use crate::gitx::{self, RepoDir};
use crate::prs::{self, Person, PrFile, PrMeta};
use crate::remote::s;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// GitLab project export: `VERSION`, `project.bundle`, `tree/project.json`, `tree/project/*.ndjson`
    Gitlab,
    /// GitHub migration archive: `repositories_*.json`, `repositories/<owner>/<name>.git`, `pull_requests_*.json`
    Github,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Gitlab => "gitlab",
            Kind::Github => "github",
        }
    }
}

/// gzip + tar reader of a file
pub fn reader(path: &Path) -> Result<tar::Archive<GzDecoder<BufReader<File>>>> {
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    Ok(tar::Archive::new(GzDecoder::new(BufReader::with_capacity(
        1 << 20,
        file,
    ))))
}

/// Path of an archive entry, `/` separated, without `./`. `None` for the root entry and for
/// anything that could leave the extraction directory (absolute paths, `..`).
pub fn clean_path(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn is_github_list(name: &str, list: &str) -> bool {
    !name.contains('/')
        && name
            .strip_prefix(list)
            .and_then(|r| r.strip_prefix('_'))
            .is_some_and(|r| r.ends_with(".json"))
}

/// Recognises the format by its entries. Reads the whole archive, so it also proves that the
/// gzip stream and the tar structure are intact. The file is not changed.
pub fn verify(path: &Path) -> Result<Kind> {
    let mut archive = reader(path)?;
    let (mut version, mut bundle, mut project_json, mut repos_json, mut bare) =
        (false, false, false, false, false);
    let mut entries = 0usize;
    for entry in archive.entries().context("not a gzip tar archive")? {
        entries += 1;
        let mut entry = entry.context("damaged archive")?;
        let name = entry.path().ok().and_then(|p| clean_path(&p));
        // read through the data: a truncated file fails here, not later
        std::io::copy(&mut entry, &mut std::io::sink()).context("damaged archive")?;
        let Some(name) = name else { continue };
        match name.as_str() {
            "VERSION" => version = true,
            "project.bundle" => bundle = true,
            "tree/project.json" | "project.json" => project_json = true,
            n if is_github_list(n, "repositories") => repos_json = true,
            n if n.starts_with("repositories/") && n.split('/').any(|p| p.ends_with(".git")) => {
                bare = true
            }
            _ => {}
        }
    }
    if entries == 0 {
        bail!("not a gzip tar archive, or an empty one");
    }
    // the tar end comes before the end of the gzip stream: read the rest, so that its checksum
    // and length are checked, and make sure nothing follows it
    let mut gz = archive.into_inner();
    std::io::copy(&mut gz, &mut std::io::sink()).context("damaged archive: gzip stream")?;
    let mut rest = gz.into_inner();
    if !rest.fill_buf()?.is_empty() {
        bail!("damaged archive: data after the end of the gzip stream");
    }
    if version && project_json {
        if !bundle {
            bail!("GitLab export without project.bundle: the repository is empty");
        }
        return Ok(Kind::Gitlab);
    }
    if repos_json {
        if !bare {
            bail!("GitHub migration archive without a repository");
        }
        return Ok(Kind::Github);
    }
    bail!("neither a GitLab project export nor a GitHub migration archive")
}

/// Unpacks the entries `want` accepts into `dest`; unsafe paths are skipped.
fn unpack(path: &Path, dest: &Path, want: impl Fn(&str) -> bool) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    let mut archive = reader(path)?;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let Some(name) = entry.path().ok().and_then(|p| clean_path(&p)) else {
            continue;
        };
        if !want(&name) {
            continue;
        }
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            continue;
        }
        entry
            .unpack_in(dest)
            .with_context(|| format!("cannot unpack {name}"))?;
    }
    Ok(())
}

/// An export archive opened for measuring. The temporary directory lives as long as this value.
pub struct Opened {
    pub kind: Kind,
    /// the bare repository, its PR metadata stored where `prs::load` finds it
    pub repo: RepoDir,
    /// description on the hosting service
    pub description: String,
    _tmp: tempfile::TempDir,
}

/// Opens an export archive: the repository as a bare clone with heads and tags, HEAD on the
/// default branch, `remote.origin.url` set to `reference`, PR / MR metadata in `prs.json`.
pub fn open(path: &Path, rel: &str, reference: &str) -> Result<Opened> {
    let kind = verify(path)?;
    let tmp = tempfile::Builder::new().prefix("codepilot-").tempdir()?;
    let opened = match kind {
        Kind::Gitlab => open_gitlab(path, tmp.path(), rel)?,
        Kind::Github => open_github(path, tmp.path(), rel)?,
    };
    let (dir, description, file) = opened;
    gitx::run(&dir, &["config", "remote.origin.url", reference])?;
    let repo = RepoDir {
        path: dir,
        rel: rel.to_string(),
    };
    prs::save(&prs::meta_path(&repo), &file)?;
    Ok(Opened {
        kind,
        repo,
        description,
        _tmp: tmp,
    })
}

type Parts = (PathBuf, String, PrFile);

fn read_json(path: &Path) -> Result<Value> {
    let text = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    json_lenient(&text).with_context(|| format!("{}: not JSON", path.display()))
}

/// JSON that may carry raw control characters inside strings, as some exports do
fn json_lenient(bytes: &[u8]) -> Result<Value> {
    match serde_json::from_slice(bytes) {
        Ok(v) => Ok(v),
        Err(_) => {
            let cleaned: Vec<u8> = bytes
                .iter()
                .map(|&b| if b < 0x20 && b != b'\n' { b' ' } else { b })
                .collect();
            Ok(serde_json::from_slice(&cleaned)?)
        }
    }
}

fn open_gitlab(path: &Path, tmp: &Path, rel: &str) -> Result<Parts> {
    let want = |n: &str| {
        matches!(
            n,
            "project.bundle"
                | "tree/project.json"
                | "tree/project/merge_requests.ndjson"
                | "tree/project/project_members.ndjson"
        )
    };
    let x = tmp.join("x");
    unpack(path, &x, want)?;
    let project = read_json(&x.join("tree/project.json")).unwrap_or(Value::Null);
    let dir = tmp.join("repo.git");
    std::fs::create_dir_all(&dir)?;
    init_bare(&dir)?;
    let bundle = x.join("project.bundle");
    let bundle = bundle.to_string_lossy();
    // heads and tags only: merge request heads and keep-around refs would inflate the counts
    gitx::run(
        &dir,
        &[
            "fetch",
            "-q",
            &bundle,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    )
    .context("cannot read project.bundle")?;
    let default_branch = pick_default(&dir, &s(&project["default_branch"]));
    if !default_branch.is_empty() {
        gitx::run(
            &dir,
            &[
                "symbolic-ref",
                "HEAD",
                &format!("refs/heads/{default_branch}"),
            ],
        )?;
    }
    let members = gitlab_members(&x.join("tree/project/project_members.ndjson"));
    let prs = gitlab_mrs(&x.join("tree/project/merge_requests.ndjson"), &members)?;
    let _ = std::fs::remove_dir_all(&x);
    Ok((
        dir,
        s(&project["description"]).trim().to_string(),
        PrFile {
            source: "gitlab export".into(),
            repo: rel.to_string(),
            prs,
        },
    ))
}

/// An empty bare repository. Refs are kept in a reftable when git can: branch names that differ
/// only in letter case then fit on a case-insensitive file system.
pub fn init_bare(dir: &Path) -> Result<()> {
    if gitx::run(dir, &["init", "-q", "--bare", "--ref-format=reftable"]).is_ok() {
        return Ok(());
    }
    gitx::run(dir, &["init", "-q", "--bare"]).map(|_| ())
}

/// the default branch named by the export when it exists, else main / master / any branch
pub fn pick_default(dir: &Path, named: &str) -> String {
    let exists = |b: &str| {
        gitx::text(
            dir,
            &["rev-parse", "--verify", "-q", &format!("refs/heads/{b}")],
        )
        .is_some()
    };
    if !named.is_empty() && exists(named) {
        return named.to_string();
    }
    for b in ["main", "master", "develop"] {
        if exists(b) {
            return b.to_string();
        }
    }
    gitx::text(
        dir,
        &[
            "for-each-ref",
            "--count=1",
            "--sort=-committerdate",
            "--format=%(refname:short)",
            "refs/heads",
        ],
    )
    .unwrap_or_default()
}

/// user id -> username of the project members
fn gitlab_members(path: &Path) -> HashMap<u64, String> {
    let mut map = HashMap::new();
    let Ok(file) = File::open(path) else {
        return map;
    };
    for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
        if let Ok(v) = json_lenient(&line)
            && let Some(id) = v["user"]["id"].as_u64()
        {
            map.insert(id, s(&v["user"]["username"]));
        }
    }
    map
}

/// one merge request line of `merge_requests.ndjson`
pub fn gitlab_mr(n: &Value, members: &HashMap<u64, String>) -> PrMeta {
    let author_id = n["author_id"].as_u64();
    let login = |id: Option<u64>| {
        id.and_then(|i| members.get(&i).cloned())
            .unwrap_or_default()
    };
    let (mut count, mut chars) = (0u32, 0u32);
    let mut participants: Vec<Person> = Vec::new();
    for note in n["notes"].as_array().into_iter().flatten() {
        if note["system"] == true {
            continue;
        }
        let id = note["author_id"].as_u64();
        let person = Person {
            login: login(id),
            name: s(&note["author"]["name"]),
            email: String::new(),
        };
        if prs::is_bot(&person.login) || prs::is_bot(&person.name) {
            continue;
        }
        if id == author_id {
            continue;
        }
        if !participants.contains(&person) {
            participants.push(person);
        }
        let text = s(&note["note"]);
        let text = text.trim();
        if !text.is_empty() {
            count += 1;
            chars += text.chars().count() as u32;
        }
    }
    let state = match n["state"].as_str() {
        Some("merged") => "merged",
        Some("opened") | Some("locked") => "open",
        _ => "closed",
    };
    let (title, body, branch) = (s(&n["title"]), s(&n["description"]), s(&n["source_branch"]));
    let diff = &n["merge_request_diff"];
    let head = [&n["diff_head_sha"], &diff["head_commit_sha"]]
        .into_iter()
        .map(s)
        .find(|v| !v.is_empty())
        .unwrap_or_default();
    let merge_sha = [&n["merge_commit_sha"], &n["squash_commit_sha"]]
        .into_iter()
        .map(s)
        .find(|v| !v.is_empty())
        // a fast-forward merge leaves no merge commit: the head is the best that is known
        .unwrap_or_else(|| {
            if state == "merged" {
                head.clone()
            } else {
                String::new()
            }
        });
    PrMeta {
        id: n["iid"].to_string(),
        state: state.into(),
        author: Person {
            login: login(author_id),
            ..Default::default()
        },
        merge_sha,
        base_sha: s(&diff["base_commit_sha"]),
        head_sha: head,
        discussion: Some(count),
        discussion_chars: chars,
        linked_issues: prs::linked_issues(&[&title, &body])
            .max(prs::is_issue_branch(&branch) as u32),
        participants,
        title,
        body,
        source_branch: branch,
        ..Default::default()
    }
}

fn gitlab_mrs(path: &Path, members: &HashMap<u64, String>) -> Result<Vec<PrMeta>> {
    let Ok(file) = File::open(path) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for line in BufReader::with_capacity(1 << 20, file).split(b'\n') {
        let line = line?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let n = json_lenient(&line).context("merge_requests.ndjson: bad line")?;
        found.push(gitlab_mr(&n, members));
    }
    found.sort_by_key(|p| p.id.parse::<u64>().unwrap_or(0));
    Ok(found)
}

/// login from a GitHub user url `https://github.com/<login>`
fn github_login(v: &Value) -> String {
    s(v).trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// all entries of the `<list>_NNNNNN.json` files in a directory
fn github_list(dir: &Path, list: &str) -> Vec<Value> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| is_github_list(&n.to_string_lossy(), list))
        })
        .collect();
    names.sort();
    names
        .iter()
        .filter_map(|p| read_json(p).ok())
        .flat_map(|v| v.as_array().cloned().unwrap_or_default())
        .collect()
}

fn open_github(path: &Path, tmp: &Path, rel: &str) -> Result<Parts> {
    let x = tmp.join("x");
    unpack(path, &x, |_| true)?;
    let repos = github_list(&x, "repositories");
    let meta = repos.first().cloned().unwrap_or(Value::Null);
    let bare = find_bare(&x.join("repositories"))
        .ok_or_else(|| anyhow!("no repository inside the migration archive"))?;
    let dir = tmp.join("repo.git");
    std::fs::create_dir_all(&dir)?;
    init_bare(&dir)?;
    gitx::run(
        &dir,
        &[
            "fetch",
            "-q",
            &bare.to_string_lossy(),
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    )
    .context("cannot read the repository of the migration archive")?;
    let default_branch = pick_default(&dir, &s(&meta["default_branch"]));
    if !default_branch.is_empty() {
        gitx::run(
            &dir,
            &[
                "symbolic-ref",
                "HEAD",
                &format!("refs/heads/{default_branch}"),
            ],
        )?;
    }
    let prs = github_prs(&x);
    let _ = std::fs::remove_dir_all(&x);
    Ok((
        dir,
        s(&meta["description"]).trim().to_string(),
        PrFile {
            source: "github export".into(),
            repo: rel.to_string(),
            prs,
        },
    ))
}

fn find_bare(dir: &Path) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.filter_map(|e| e.ok()) {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        if p.extension().is_some_and(|e| e == "git") {
            return Some(p);
        }
        if let Some(found) = find_bare(&p) {
            return Some(found);
        }
    }
    None
}

fn github_prs(dir: &Path) -> Vec<PrMeta> {
    // remarks per pull request url: (login, body)
    let mut talk: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (list, key) in [
        ("issue_comments", "pull_request"),
        ("pull_request_reviews", "pull_request"),
        ("pull_request_review_comments", "pull_request"),
    ] {
        for c in github_list(dir, list) {
            let url = s(&c[key]);
            if !url.is_empty() {
                talk.entry(url)
                    .or_default()
                    .push((github_login(&c["user"]), s(&c["body"])));
            }
        }
    }
    let mut found: Vec<PrMeta> = github_list(dir, "pull_requests")
        .iter()
        .map(|n| {
            let url = s(&n["url"]);
            let author = github_login(&n["user"]);
            let (mut count, mut chars) = (0u32, 0u32);
            let mut participants: Vec<Person> = Vec::new();
            for (login, body) in talk.get(&url).into_iter().flatten() {
                if login.is_empty() || prs::is_bot(login) || login.eq_ignore_ascii_case(&author) {
                    continue;
                }
                let person = Person {
                    login: login.clone(),
                    ..Default::default()
                };
                if !participants.contains(&person) {
                    participants.push(person);
                }
                let text = body.trim();
                if !text.is_empty() {
                    count += 1;
                    chars += text.chars().count() as u32;
                }
            }
            let merged = !n["merged_at"].is_null();
            let state = if merged {
                "merged"
            } else if n["closed_at"].is_null() {
                "open"
            } else {
                "closed"
            };
            let (title, body, branch) = (s(&n["title"]), s(&n["body"]), s(&n["head"]["ref"]));
            PrMeta {
                id: url.rsplit('/').next().unwrap_or_default().to_string(),
                state: state.into(),
                author: Person {
                    login: author,
                    ..Default::default()
                },
                merge_sha: s(&n["merge_commit_sha"]),
                base_sha: s(&n["base"]["sha"]),
                head_sha: s(&n["head"]["sha"]),
                discussion: Some(count),
                discussion_chars: chars,
                linked_issues: prs::linked_issues(&[&title, &body, &branch]),
                participants,
                title,
                body,
                source_branch: branch,
                ..Default::default()
            }
        })
        .collect();
    found.sort_by_key(|p| p.id.parse::<u64>().unwrap_or(0));
    found
}

/// The first prose paragraph of the README at the tip of `rev`: no headings, badges, code,
/// tables or markup; at most about 300 characters.
pub fn readme_excerpt(dir: &Path, rev: &str) -> String {
    let Some(list) = gitx::text(dir, &["ls-tree", "--name-only", rev]) else {
        return String::new();
    };
    let mut names: Vec<&str> = list
        .lines()
        .filter(|n| {
            let l = n.to_lowercase();
            l == "readme"
                || ["md", "markdown", "rst", "txt", "adoc"]
                    .iter()
                    .any(|e| l == format!("readme.{e}"))
        })
        .collect();
    names.sort_by_key(|n| !n.to_lowercase().ends_with(".md"));
    let Some(name) = names.first() else {
        return String::new();
    };
    let Ok(bytes) = gitx::run(dir, &["cat-file", "-p", &format!("{rev}:{name}")]) else {
        return String::new();
    };
    first_paragraph(&gitx::lossy(&bytes[..bytes.len().min(64 * 1024)]))
}

pub fn first_paragraph(text: &str) -> String {
    let link = regex::Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").unwrap();
    let mut in_code = false;
    let mut para: Vec<&str> = Vec::new();
    let take = |para: &mut Vec<&str>| -> Option<String> {
        let joined = para.join(" ");
        para.clear();
        let t = link.replace_all(&joined, "$1");
        let t: String = t
            .replace(['*', '`', '_'], "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        // a paragraph made of words, not a line of links or a stray label
        (t.split_whitespace().count() >= 4 && !is_boilerplate(&t)).then_some(t)
    };
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with("```") || l.starts_with("~~~") {
            in_code = !in_code;
            para.clear();
            continue;
        }
        if in_code {
            continue;
        }
        let markup = l.starts_with('#')
            || l.starts_with('<')
            || l.starts_with('|')
            || l.starts_with("[![")
            || l.starts_with("![")
            || l.starts_with("..")
            || l.starts_with("    ")
            || (!l.is_empty() && l.chars().all(|c| matches!(c, '=' | '-' | '~' | '^' | '*')));
        if l.is_empty() || markup {
            if let Some(t) = take(&mut para) {
                return shorten(&t, 300);
            }
            continue;
        }
        if l.starts_with("- ") || l.starts_with("* ") || l.starts_with("1.") {
            // a list: the paragraph before it, if any, is the description
            if let Some(t) = take(&mut para) {
                return shorten(&t, 300);
            }
            continue;
        }
        para.push(l);
    }
    take(&mut para)
        .map(|t| shorten(&t, 300))
        .unwrap_or_default()
}

/// Text that project templates put into every README: it says nothing about the project.
fn is_boilerplate(text: &str) -> bool {
    const TEMPLATES: [&str; 12] = [
        "to make it easy for you to get started with gitlab",
        "use the built-in continuous integration in gitlab",
        "runs the app in the development mode",
        "is one of the most popular",
        "<br",
        "already a pro? just edit this readme",
        "this project was bootstrapped with",
        "this project was generated with",
        "getting started",
        "edit a file, commit",
        "in the project directory, you can run",
        "add your files",
    ];
    let l = text.to_lowercase();
    if TEMPLATES.iter().any(|t| l.contains(t)) {
        return true;
    }
    // a list of versions or other bare tokens, not a sentence
    let words: Vec<&str> = l.split_whitespace().collect();
    let tokens = words
        .iter()
        .filter(|w| w.chars().any(|c| c.is_ascii_digit()) || **w == "version")
        .count();
    tokens * 2 >= words.len()
}

pub fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    let cut = match cut.rfind(' ') {
        Some(i) if i > max / 2 => &cut[..i],
        _ => &cut,
    };
    format!("{}…", cut.trim_end_matches([',', ';', ':', '.', ' ']))
}

/// whether a text needs translating before it goes into an English description
pub fn is_english(text: &str) -> bool {
    !text
        .chars()
        .any(|c| c.is_alphabetic() && !c.is_ascii() && !"éèêëàâäôöûüçñíóúáß".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn paths_stay_inside() {
        assert_eq!(
            clean_path(Path::new("./tree/project.json")).unwrap(),
            "tree/project.json"
        );
        assert_eq!(clean_path(Path::new("./")), None);
        assert_eq!(clean_path(Path::new("../etc/passwd")), None);
        assert_eq!(clean_path(Path::new("/etc/passwd")), None);
        assert_eq!(clean_path(Path::new("a/../../b")), None);
    }

    #[test]
    fn gitlab_merge_request() {
        let members = HashMap::from([(1, "ivan".to_string()), (2, "olena".to_string())]);
        let n = json!({
            "iid": 7, "title": "PAY-12 card limits", "description": "", "state": "merged",
            "source_branch": "feature/limits", "author_id": 1,
            "merge_commit_sha": null, "squash_commit_sha": "abc", "diff_head_sha": "def",
            "merge_request_diff": {"base_commit_sha": "000"},
            "notes": [
                {"note": "looks fine, but rename it", "author_id": 2, "system": false, "author": {"name": "Olena"}},
                {"note": "renamed", "author_id": 1, "system": false, "author": {"name": "Ivan"}},
                {"note": "merged", "author_id": 2, "system": true, "author": {"name": "Olena"}}
            ]
        });
        let pr = gitlab_mr(&n, &members);
        assert_eq!(pr.id, "7");
        assert_eq!(pr.state, "merged");
        assert_eq!(pr.merge_sha, "abc");
        assert_eq!(pr.head_sha, "def");
        assert_eq!(pr.base_sha, "000");
        assert_eq!(pr.discussion, Some(1));
        assert_eq!(pr.linked_issues, 1);
        assert_eq!(pr.author.login, "ivan");
        assert_eq!(pr.participants.len(), 1);
        assert_eq!(pr.participants[0].login, "olena");
    }

    #[test]
    fn fast_forward_merge_uses_head() {
        let n = json!({"iid": 1, "state": "merged", "diff_head_sha": "def", "notes": []});
        assert_eq!(gitlab_mr(&n, &HashMap::new()).merge_sha, "def");
        let n = json!({"iid": 2, "state": "opened", "diff_head_sha": "def"});
        let pr = gitlab_mr(&n, &HashMap::new());
        assert_eq!((pr.state.as_str(), pr.merge_sha.as_str()), ("open", ""));
    }

    #[test]
    fn control_characters_in_json() {
        let v = json_lenient(b"{\"a\": \"x\x01y\"}").unwrap();
        assert_eq!(v["a"], "x y");
    }

    #[test]
    fn readme_paragraph() {
        let text = "# Billing API\n\n[![build](x.svg)](y)\n\nService that rates calls and SMS\nfor the billing system.\n\n## Run\n";
        assert_eq!(
            first_paragraph(text),
            "Service that rates calls and SMS for the billing system."
        );
        assert_eq!(
            first_paragraph("# Title\n\n```\ncode here and more\n```\n"),
            ""
        );
        assert_eq!(
            first_paragraph("# App\n\nThis project was bootstrapped with Create React App.\n"),
            ""
        );
        assert_eq!(
            first_paragraph("version 1.10.x version 1.27.x version 2.10.x\n"),
            ""
        );
        let long = "word ".repeat(100);
        assert!(shorten(&long, 50).ends_with('…'));
    }

    fn export_file(dir: &Path) -> PathBuf {
        use flate2::{Compression, write::GzEncoder};
        let path = dir.join("p.tar.gz");
        let mut b = tar::Builder::new(GzEncoder::new(
            File::create(&path).unwrap(),
            Compression::default(),
        ));
        for (name, data) in [
            ("VERSION", &b"0.2.4"[..]),
            ("tree/project.json", b"{}"),
            ("project.bundle", b"bundle"),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            b.append_data(&mut h, name, data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap();
        path
    }

    #[test]
    fn verify_reads_to_the_gzip_end() {
        let tmp = tempfile::tempdir().unwrap();
        let path = export_file(tmp.path());
        assert_eq!(verify(&path).unwrap(), Kind::Gitlab);
        let bytes = std::fs::read(&path).unwrap();
        // the checksum and length at the end of the gzip stream are missing
        std::fs::write(&path, &bytes[..bytes.len() - 4]).unwrap();
        assert!(verify(&path).is_err());
        let mut extra = bytes.clone();
        extra.extend_from_slice(b"junk");
        std::fs::write(&path, extra).unwrap();
        assert!(verify(&path).is_err());
        std::fs::write(&path, b"").unwrap();
        assert!(verify(&path).is_err());
    }

    #[test]
    fn english_check() {
        assert!(is_english("Card limits service, café"));
        assert!(!is_english("Сервис лимитов"));
    }
}
