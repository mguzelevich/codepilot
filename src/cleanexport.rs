//! Clean copies of GitLab project exports. Every archive keeps its entries and their order;
//! inside, the history of `project.bundle` is rewritten like `scrub` does it, and the people,
//! texts, diffs and commit ids in `tree/**/*.json` and `*.ndjson` follow that rewrite.
//! Attachments under `uploads/` are left out: they are files nobody can check.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use aho_corasick::AhoCorasick;
use anyhow::{Context, Result, anyhow, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use rayon::prelude::*;
use regex::Regex;
use serde_json::{Map, Value};

use crate::archive;
use crate::authors::{Registry, Replacer, Sighting};
use crate::gitx::{self, RepoDir};
use crate::pii::{self, Counts};
use crate::prs::Person;
use crate::rename::Renamer;
use crate::scrub;

/// refs outside branches and tags (merge request heads, keep-around refs) travel through the
/// rewrite as branches under this name
const CARRY: &str = "refs/heads/codepilot-refs/";
/// the same for a ref that points at a tag object: a branch cannot hold one
const CARRY_TAGS: &str = "refs/tags/codepilot-refs/";

/// Attachments and snippet repositories: files that are not cleaned and therefore left out.
fn left_out(name: &str) -> bool {
    name.starts_with("uploads/") || (name.starts_with("snippets/") && name.ends_with(".bundle"))
}

pub struct Options {
    pub paths: Vec<PathBuf>,
    pub dest: PathBuf,
    pub out: PathBuf,
    pub registry: Option<PathBuf>,
    pub no_name_merge: bool,
    pub scrub: scrub::Options,
    /// keep the clean bare repositories here, for checks and metrics
    pub keep_repos: Option<PathBuf>,
    /// file with one value per line that is replaced by `REDACTED` wherever it is written
    pub secrets: Option<PathBuf>,
    /// make the branch with the newest commits the default branch of the clean archive
    pub newest_default: bool,
    /// end the default branch of the clean archive with a commit that removes its submodules
    pub strip_submodules: bool,
}

struct Entry {
    raw: PathBuf,
    name: Option<String>,
    header: tar::Header,
    file: bool,
}

struct Prepared {
    /// path of the archive below the scanned directory
    rel_file: String,
    /// repository path, from the archive name
    rel: String,
    tmp: tempfile::TempDir,
    entries: Vec<Entry>,
    sightings: Vec<Sighting>,
}

#[derive(Default)]
struct Done {
    outcome: scrub::Outcome,
    counts: Counts,
    json_values: u64,
    json_leftovers: u64,
    /// `--secrets` values still written in the history, a ref name or the metadata
    secret_leftovers: u64,
    /// default branch of the clean archive, and the one of the export when it was another
    default_branch: String,
    was_default: String,
    /// logins found in branch and tag names and renamed
    ref_logins: usize,
    /// submodule entries removed from the default branch by a final commit
    submodules: usize,
    uploads: usize,
    refs: usize,
    size: u64,
}

static SHA_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[0-9a-f]{40}\b").unwrap());
static SHORT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[0-9a-f]{8}\b").unwrap());
static MENTION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|[^\w.@/+-])@([a-z0-9][a-z0-9._-]{2,})").unwrap());
/// words after `@` in notes that are no people
const MENTION_SKIP: [&str; 12] = [
    "here", "all", "channel", "everyone", "param", "return", "throws", "media", "import", "types",
    "todo", "group",
];
static STAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}-\d\d-\d\d([T ][0-9:.]+(Z|[+-]\d\d:?\d\d| UTC)?)?$").unwrap()
});

const PERSON_KEYS: [&str; 20] = [
    "user",
    "author",
    "commit_author",
    "committer",
    "last_edited_by",
    "updated_by",
    "merged_by",
    "merge_user",
    "resolved_by",
    "closed_by",
    "assignee",
    "owner",
    "created_by",
    "reviewer",
    "assignees",
    "reviewers",
    "approved_by",
    "participants",
    "creator",
    "pusher",
];
const EMAIL_KEYS: [&str; 3] = ["email", "public_email", "invite_email"];

fn text_of(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn is_person(map: &Map<String, Value>, key: &str) -> bool {
    map.contains_key("username")
        || (PERSON_KEYS.contains(&key)
            && (map.get("name").is_some_and(Value::is_string)
                || map.get("email").is_some_and(Value::is_string)))
}

fn find_archives(dir: &Path, root: &Path, found: &mut Vec<(PathBuf, String)>) {
    if dir.is_file() {
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        if name.ends_with(".tar.gz") {
            found.push((dir.to_path_buf(), name.into_owned()));
        }
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<PathBuf> = read.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    items.sort();
    for item in items {
        let name = item.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with('.') || name.starts_with('_') {
            continue;
        }
        if item.is_dir() {
            find_archives(&item, root, found);
        } else if name.ends_with(".tar.gz") {
            let rel = item
                .strip_prefix(root)
                .unwrap_or(&item)
                .to_string_lossy()
                .replace('\\', "/");
            found.push((item.clone(), rel));
        }
    }
}

fn collect_people(v: &Value, key: &str, repo: &str, found: &mut Vec<Sighting>) {
    match v {
        Value::Object(map) => {
            if is_person(map, key) {
                let mut s = Sighting {
                    repo: repo.to_string(),
                    ..Default::default()
                };
                for field in ["name", "email", "public_email", "username"] {
                    let value = text_of(map, field);
                    if value.trim().is_empty() {
                        continue;
                    }
                    match field {
                        "name" => s.names.push(value),
                        "username" => s.logins.push(value),
                        _ => s.emails.push(value),
                    }
                }
                if key != "commit_author" && key != "committer" {
                    s.comments = 1;
                }
                if !(s.names.is_empty() && s.emails.is_empty() && s.logins.is_empty()) {
                    found.push(s);
                }
            }
            for (k, x) in map {
                collect_people(x, k, repo, found);
            }
        }
        Value::Array(list) => list
            .iter()
            .for_each(|x| collect_people(x, key, repo, found)),
        _ => {}
    }
}

/// one sighting per distinct identity of a repository
fn dedup(found: Vec<Sighting>) -> Vec<Sighting> {
    type Key = (Vec<String>, Vec<String>, Vec<String>);
    let mut seen: BTreeMap<Key, Sighting> = BTreeMap::new();
    for s in found {
        let key = (s.names.clone(), s.emails.clone(), s.logins.clone());
        match seen.get_mut(&key) {
            Some(old) => {
                old.commits += s.commits;
                old.comments += s.comments;
            }
            None => {
                seen.insert(key, s);
            }
        }
    }
    seen.into_values().collect()
}

fn json_files(x: &Path, entries: &[Entry]) -> Vec<(PathBuf, bool)> {
    entries
        .iter()
        .filter(|e| e.file)
        .filter_map(|e| e.name.as_deref())
        .filter(|n| !n.starts_with("uploads/"))
        .filter(|n| n.ends_with(".json") || n.ends_with(".ndjson"))
        .map(|n| (x.join(n), n.ends_with(".ndjson")))
        .collect()
}

fn each_value(path: &Path, lines: bool, mut f: impl FnMut(&str) -> Result<()>) -> Result<()> {
    if lines {
        let mut reader = BufReader::with_capacity(1 << 20, File::open(path)?);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            f(&line)?;
        }
    }
    f(&std::fs::read_to_string(path)?)
}

fn prepare(archive_path: &Path, rel_file: &str, work: &Path) -> Result<Prepared> {
    let file_name = Path::new(rel_file)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let rel = file_name
        .strip_suffix(".tar.gz")
        .unwrap_or(&file_name)
        .replace("__", "/");
    let tmp = tempfile::Builder::new()
        .prefix("export-")
        .tempdir_in(work)?;
    let x = tmp.path().join("x");
    std::fs::create_dir_all(&x)?;
    let mut entries = Vec::new();
    let mut reader = archive::reader(archive_path)?;
    for entry in reader.entries().context("not a gzip tar archive")? {
        let mut entry = entry.context("damaged archive")?;
        let raw = entry.path()?.into_owned();
        let name = archive::clean_path(&raw);
        let kind = entry.header().entry_type();
        let header = entry.header().clone();
        if kind.is_dir() {
            if let Some(n) = &name {
                std::fs::create_dir_all(x.join(n))?;
            }
            entries.push(Entry {
                raw,
                name,
                header,
                file: false,
            });
        } else if kind.is_file() {
            let Some(n) = name else {
                bail!("unsafe path in the archive: {}", raw.display());
            };
            let target = x.join(&n);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // attachments are not carried over, so they are not written out either
            if !left_out(&n) {
                let mut out = BufWriter::new(File::create(&target)?);
                std::io::copy(&mut entry, &mut out)?;
                out.flush()?;
            }
            entries.push(Entry {
                raw,
                name: Some(n),
                header,
                file: true,
            });
        } else {
            bail!("unexpected entry type in the archive: {}", raw.display());
        }
    }
    let has = |n: &str| entries.iter().any(|e| e.name.as_deref() == Some(n));
    if !(has("VERSION") && has("tree/project.json") && has("project.bundle")) {
        bail!("not a GitLab project export with a repository");
    }
    if let Some(other) = entries
        .iter()
        .filter_map(|e| e.name.as_deref())
        .find(|n| n.ends_with(".bundle") && *n != "project.bundle" && !left_out(n))
    {
        bail!("{other}: only project.bundle can be cleaned");
    }
    if entries.iter().any(|e| {
        e.file
            && e.name
                .as_deref()
                .is_some_and(|n| n.starts_with("lfs-objects/"))
    }) {
        bail!("the export carries LFS objects, which cannot be cleaned");
    }

    let src = tmp.path().join("src.git");
    std::fs::create_dir_all(&src)?;
    archive::init_bare(&src)?;
    let bundle = x.join("project.bundle");
    gitx::run(
        &src,
        &["fetch", "-q", &bundle.to_string_lossy(), "+refs/*:refs/*"],
    )
    .context("cannot read project.bundle")?;
    let project: Value = serde_json::from_str(
        &std::fs::read_to_string(x.join("tree/project.json")).unwrap_or_default(),
    )
    .unwrap_or(Value::Null);
    let named = project["default_branch"].as_str().unwrap_or_default();
    let default = archive::pick_default(&src, named);
    if !default.is_empty() {
        gitx::run(
            &src,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{default}")],
        )?;
    }
    // everything that is not a branch or a tag becomes a branch for the time of the rewrite
    let list = gitx::run(
        &src,
        &[
            "for-each-ref",
            "--format=%(objectname) %(objecttype) %(refname)",
        ],
    )?;
    let mut moves = String::new();
    for line in gitx::lossy(&list).lines() {
        let mut fields = line.splitn(3, ' ');
        let (Some(sha), Some(kind), Some(name)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if name.starts_with(CARRY_TAGS) {
            bail!("the repository has a tag under codepilot-refs, the name the rewrite needs");
        }
        if name.starts_with(CARRY) || name == CARRY.trim_end_matches('/') {
            bail!("the repository has a branch under codepilot-refs, the name the rewrite needs");
        }
        if name.starts_with("refs/heads/") || name.starts_with("refs/tags/") {
            continue;
        }
        let rest = name.strip_prefix("refs/").unwrap_or(name);
        let carry = if kind == "commit" { CARRY } else { CARRY_TAGS };
        moves.push_str(&format!("create {carry}{rest} {sha}\ndelete {name}\n"));
    }
    update_refs(&src, &moves)?;

    let repo = RepoDir {
        path: src,
        rel: rel.clone(),
    };
    let mut sightings = crate::authors::gather_git(&repo)?;
    let mut people = Vec::new();
    for (path, lines) in json_files(&x, &entries) {
        each_value(&path, lines, |text| {
            if !text.trim().is_empty() {
                let v: Value = serde_json::from_str(text).context("not valid JSON")?;
                collect_people(&v, "", &rel, &mut people);
            }
            Ok(())
        })?;
    }
    sightings.extend(dedup(people));
    Ok(Prepared {
        rel_file: rel_file.to_string(),
        rel,
        tmp,
        entries,
        sightings,
    })
}

fn update_refs(dir: &Path, commands: &str) -> Result<()> {
    if commands.is_empty() {
        return Ok(());
    }
    use std::process::Stdio;
    let mut child = gitx::command(dir)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(commands.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git update-ref: {}", gitx::lossy(&out.stderr).trim());
    }
    Ok(())
}

struct Json<'a> {
    replacer: &'a Replacer,
    sha_map: &'a HashMap<String, String>,
    /// logins found in branch and tag names: replaced wherever they are written
    renamer: Option<&'a Renamer>,
    /// first eight characters of an old commit id -> of the new one, unambiguous ones only
    short: HashMap<String, String>,
    delete_paths: bool,
    counts: Counts,
    changed: u64,
}

impl Json<'_> {
    fn set(&mut self, map: &mut Map<String, Value>, key: &str, new: String) {
        if let Some(Value::String(old)) = map.get_mut(key)
            && *old != new
        {
            *old = new;
            self.changed += 1;
        }
    }

    fn person(&mut self, map: &mut Map<String, Value>) {
        let (name, login) = (text_of(map, "name"), text_of(map, "username"));
        let (email, public) = (text_of(map, "email"), text_of(map, "public_email"));
        if login.is_empty() && !email.is_empty() {
            // a commit identity: the same pseudonym as in the rewritten history
            let (n, e) = self.replacer.ident(&name, &email);
            self.set(map, "name", n);
            self.set(map, "email", e);
            return;
        }
        let known = if email.is_empty() { &public } else { &email };
        let p = self.replacer.person(&Person {
            login,
            name,
            email: known.clone(),
        });
        self.set(map, "name", p.name);
        self.set(map, "username", p.login);
        for key in ["email", "public_email"] {
            if !text_of(map, key).is_empty() {
                self.set(map, key, p.email.clone());
            }
        }
        for key in ["avatar_url", "web_url"] {
            if map.get(key).is_some_and(Value::is_string) {
                map.insert(key.to_string(), Value::Null);
                self.changed += 1;
            }
        }
    }

    fn shas(&self, text: &str) -> Option<String> {
        if self.sha_map.is_empty() || !SHA_RE.is_match(text) {
            return None;
        }
        let new = SHA_RE.replace_all(text, |c: &regex::Captures| {
            self.sha_map
                .get(&c[0])
                .cloned()
                .unwrap_or_else(|| c[0].to_string())
        });
        (new != text).then(|| new.into_owned())
    }

    /// a system note lists commits by the first eight characters of their ids
    fn note(&mut self, text: &str) -> Option<String> {
        let mut current = text.to_string();
        if !self.short.is_empty() && SHORT_RE.is_match(text) {
            current = SHORT_RE
                .replace_all(text, |c: &regex::Captures| {
                    self.short
                        .get(&c[0])
                        .cloned()
                        .unwrap_or_else(|| c[0].to_string())
                })
                .into_owned();
        }
        if let Some(new) = self.text(&current, true) {
            current = new;
        }
        (current != text).then_some(current)
    }

    /// `@login` of anybody, in the registry or not; code words and package scopes stay
    fn mentions(&self, text: &str) -> Option<String> {
        if !text.contains('@') {
            return None;
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for c in MENTION_RE.captures_iter(text) {
            let m = c.get(2).unwrap();
            let login = m.as_str().trim_end_matches(['.', '-']);
            let after = text[m.start() + login.len()..].chars().next();
            let lower = login.to_lowercase();
            if after == Some('/')
                || crate::authors::CODE_AT_WORDS.contains(&lower.as_str())
                || MENTION_SKIP.contains(&lower.as_str())
            {
                continue;
            }
            let new = self.replacer.login(login);
            // `@Override`, `@Autowired`: a capitalised word nobody in the registry answers to
            if new.starts_with("anon-") && login.starts_with(|c: char| c.is_ascii_uppercase()) {
                continue;
            }
            out.push_str(&text[last..m.start()]);
            out.push_str(&new);
            last = m.start() + login.len();
        }
        if last == 0 {
            return None;
        }
        out.push_str(&text[last..]);
        (out != text).then_some(out)
    }

    /// Text of the metadata. `prose` is everything but a diff: titles, descriptions, notes,
    /// variables. There a line `password = value` is a secret even without quotes, and an
    /// `@name` is a person.
    fn text(&mut self, text: &str, prose: bool) -> Option<String> {
        if text.len() < 5 || STAMP_RE.is_match(text) {
            return None;
        }
        if text.len() == 40 && SHA_RE.is_match(text) {
            return self.sha_map.get(text).cloned();
        }
        let mut current = self.shas(text).unwrap_or_else(|| text.to_string());
        if prose {
            if let Some(new) = self.mentions(&current) {
                current = new;
            }
            let mut out = String::with_capacity(current.len());
            let mut hits = 0;
            for line in current.split_inclusive('\n') {
                match pii::redact_config_line(line) {
                    Some(new) => {
                        hits += 1;
                        out.push_str(&new);
                    }
                    None => out.push_str(line),
                }
            }
            if hits > 0 {
                self.counts.add("secret", hits);
                current = out;
            }
        }
        let clean = self.replacer.scrub_str(&current, &mut self.counts);
        (clean != text).then_some(clean)
    }

    /// the diff of one file: nothing for a removed path, configuration rules for a config file
    fn diff(&mut self, path: &str, diff: &str) -> Option<String> {
        if self.delete_paths && pii::drop_path(path).is_some() {
            return (!diff.is_empty()).then(String::new);
        }
        let mut current = diff.to_string();
        if pii::is_config_file(path) {
            let mut out = String::with_capacity(diff.len());
            let mut hits = 0;
            for line in diff.split_inclusive('\n') {
                // `@@ -1,2 +1,3 @@ context line`: the context is a line of the file too
                let hunk = line
                    .strip_prefix("@@")
                    .and_then(|rest| rest.find("@@"))
                    .map(|at| (at + 4 + 1).min(line.len()))
                    .filter(|at| line.is_char_boundary(*at));
                let mark = hunk.unwrap_or_else(|| {
                    line.chars()
                        .next()
                        .filter(|c| matches!(c, '+' | '-' | ' '))
                        .map_or(0, char::len_utf8)
                });
                match pii::redact_config_line(&line[mark..]) {
                    Some(new) => {
                        hits += 1;
                        out.push_str(&line[..mark]);
                        out.push_str(&new);
                    }
                    None => out.push_str(line),
                }
            }
            self.counts.add("secret", hits);
            current = out;
        }
        if let Some(new) = self.text(&current, false) {
            current = new;
        }
        (current != diff).then_some(current)
    }

    fn walk(&mut self, v: &mut Value, key: &str) {
        match v {
            Value::Object(map) => {
                let mut done: Vec<&str> = Vec::new();
                if is_person(map, key) {
                    self.person(map);
                    done.extend(["name", "username", "email", "public_email"]);
                }
                for (n, e) in [
                    ("author_name", "author_email"),
                    ("committer_name", "committer_email"),
                ] {
                    if map.get(n).is_some_and(Value::is_string)
                        && map.get(e).is_some_and(Value::is_string)
                    {
                        let (name, email) = self.replacer.ident(&text_of(map, n), &text_of(map, e));
                        self.set(map, n, name);
                        self.set(map, e, email);
                        done.extend([n, e]);
                    }
                }
                let path = ["new_path", "old_path"]
                    .iter()
                    .map(|k| text_of(map, k))
                    .find(|p| !p.is_empty());
                if let Some(path) = path {
                    for field in ["utf8_diff", "diff", "diff_export"] {
                        if !map.contains_key(field) {
                            continue;
                        }
                        let old = text_of(map, field);
                        if let Some(new) = self.diff(&path, &old) {
                            self.set(map, field, new);
                        }
                        done.push(field);
                    }
                }
                // a variable: {"key": "DB_PASSWORD", "value": "..."}
                if map.get("key").is_some_and(Value::is_string)
                    && map.get("value").is_some_and(Value::is_string)
                {
                    let line = format!("{}={}", text_of(map, "key"), text_of(map, "value"));
                    if pii::redact_config_line(&line).is_some() {
                        self.set(map, "value", "REDACTED".to_string());
                        self.counts.add("secret", 1);
                        done.push("value");
                    }
                }
                for (k, x) in map.iter_mut() {
                    if !done.contains(&k.as_str()) {
                        self.walk(x, k);
                    }
                }
            }
            Value::Array(list) => list.iter_mut().for_each(|x| self.walk(x, key)),
            Value::String(s) => {
                if let Some(r) = self.renamer {
                    let new = r.apply_str(s);
                    if new != *s {
                        *s = new;
                        self.changed += 1;
                    }
                }
                // a listed secret goes from any value, whatever its key says it is
                if let Some(new) = self
                    .replacer
                    .replace_literals(s.as_bytes(), &mut self.counts)
                {
                    *s = String::from_utf8_lossy(&new).into_owned();
                    self.changed += 1;
                }
                let new = if EMAIL_KEYS.contains(&key) || key.ends_with("_email") {
                    (!s.trim().is_empty())
                        .then(|| self.replacer.ident("", s).1)
                        .filter(|n| n != s)
                } else if key.ends_with("_at") || key.ends_with("_date") {
                    None
                } else if key == "sha" || key.ends_with("_sha") || key == "commit_id" {
                    self.sha_map.get(s.as_str()).cloned()
                } else if key == "note" {
                    self.note(s)
                } else {
                    self.text(s, true)
                };
                if let Some(new) = new {
                    *s = new;
                    self.changed += 1;
                }
            }
            _ => {}
        }
    }

    /// the clean text of one JSON document, `None` when nothing changes
    fn document(&mut self, text: &str) -> Result<Option<String>> {
        if text.trim().is_empty() {
            return Ok(None);
        }
        // a document that cannot be read cannot be cleaned: the archive fails
        let mut v: Value = serde_json::from_str(text).context("not valid JSON")?;
        let before = self.changed;
        self.walk(&mut v, "");
        Ok((self.changed != before).then(|| {
            let mut out = serde_json::to_string(&v).unwrap_or_else(|_| text.to_string());
            if text.ends_with('\n') {
                out.push('\n');
            }
            out
        }))
    }

    fn file(&mut self, path: &Path, lines: bool) -> Result<()> {
        let fresh = path.with_extension("codepilot-new");
        let mut out = BufWriter::with_capacity(1 << 20, File::create(&fresh)?);
        each_value(path, lines, |text| {
            match self.document(text)? {
                Some(new) => out.write_all(new.as_bytes())?,
                None => out.write_all(text.as_bytes())?,
            }
            Ok(())
        })?;
        out.flush()?;
        drop(out);
        std::fs::rename(&fresh, path)?;
        Ok(())
    }
}

fn clean_one(
    p: &Prepared,
    replacer: &Replacer,
    forbidden: Option<&AhoCorasick>,
    opts: &Options,
) -> Result<Done> {
    let x = p.tmp.path().join("x");
    let src = RepoDir {
        path: p.tmp.path().join("src.git"),
        rel: p.rel.clone(),
    };
    let clean = match &opts.keep_repos {
        Some(dir) => dir.join(format!("{}.git", p.rel)),
        None => p.tmp.path().join("clean.git"),
    };
    if let Some(parent) = clean.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // a branch or tag named after somebody: that login is renamed in the whole repository,
    // refs, files, messages and metadata alike
    let names = gitx::run(
        &src.path,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/tags",
        ],
    )?;
    let mut logins: BTreeMap<String, String> = BTreeMap::new();
    for name in gitx::lossy(&names).lines() {
        if !(name.starts_with(CARRY) || name.starts_with(CARRY_TAGS)) {
            logins.extend(replacer.logins_in(name));
        }
    }
    let pairs: Vec<(String, String)> = logins.into_iter().collect();
    let renamer = match pairs.is_empty() {
        true => None,
        false => Some(Renamer::new(&pairs)?),
    };
    let outcome = scrub::scrub_repo(&src, &clean, replacer, opts.scrub, renamer.as_ref())?;
    let mut done = Done {
        ref_logins: pairs.len(),
        ..Default::default()
    };

    // the carried refs get their names back; a keep-around ref is named after its commit
    let list = gitx::run(
        &clean,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            CARRY.trim_end_matches('/'),
            CARRY_TAGS.trim_end_matches('/'),
        ],
    )?;
    let mut moves = String::new();
    for line in gitx::lossy(&list).lines() {
        let Some((sha, name)) = line.split_once(' ') else {
            continue;
        };
        let rest = name
            .strip_prefix(CARRY)
            .or_else(|| name.strip_prefix(CARRY_TAGS))
            .unwrap_or(name);
        let target = match rest.strip_prefix("keep-around/") {
            Some(_) => format!("refs/keep-around/{sha}"),
            None => format!("refs/{rest}"),
        };
        moves.push_str(&format!("update {target} {sha}\ndelete {name}\n"));
        done.refs += 1;
    }
    update_refs(&clean, &moves)?;
    let named = gitx::default_branch(&clean, "HEAD");
    done.default_branch = named.clone();
    if opts.newest_default
        && let Some((newest, name)) = gitx::newest_branch(&clean, "HEAD")
        && newest.starts_with("refs/heads/")
    {
        // the current code is on another branch than the one the project calls default
        gitx::run(&clean, &["symbolic-ref", "HEAD", &newest])?;
        done.default_branch = name;
        done.was_default = named;
    }
    if opts.strip_submodules {
        done.submodules = strip_submodules(&clean, p.tmp.path())?;
    }
    // fast-import writes a pack with few deltas: without this the bundle is several times larger
    gitx::run(
        &clean,
        &[
            "repack",
            "-a",
            "-d",
            "-f",
            "-q",
            "--depth=50",
            "--window=50",
        ],
    )?;
    let bundle = x.join("project.bundle");
    std::fs::remove_file(&bundle)?;
    gitx::run(
        &clean,
        &[
            "bundle",
            "create",
            "--quiet",
            &bundle.to_string_lossy(),
            "--all",
        ],
    )
    .context("cannot write project.bundle")?;
    gitx::run(
        &clean,
        &["bundle", "verify", "-q", &bundle.to_string_lossy()],
    )
    .context("the new project.bundle does not verify")?;

    let mut short: HashMap<String, Option<String>> = HashMap::new();
    for (old, new) in &outcome.sha_map {
        if old.len() >= 8 && new.len() >= 8 {
            short
                .entry(old[..8].to_string())
                .and_modify(|v| *v = None)
                .or_insert_with(|| Some(new[..8].to_string()));
        }
    }
    let mut json = Json {
        replacer,
        sha_map: &outcome.sha_map,
        renamer: renamer.as_ref(),
        short: short
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect(),
        delete_paths: opts.scrub.delete_paths,
        counts: Counts::default(),
        changed: 0,
    };
    let files = json_files(&x, &p.entries);
    for (path, lines) in &files {
        json.file(path, *lines)
            .with_context(|| format!("cannot rewrite {}", path.display()))?;
    }
    done.json_values = json.changed;
    done.counts = json.counts;
    if !done.was_default.is_empty() {
        // the project names the same default branch as HEAD of the bundle
        let path = x.join("tree/project.json");
        let mut project: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)
            .context("tree/project.json is not valid JSON")?;
        project["default_branch"] = Value::String(done.default_branch.clone());
        std::fs::write(&path, serde_json::to_string(&project)?)?;
    }
    if forbidden.is_some() || replacer.has_literals() {
        for (path, _) in &files {
            let mut reader = BufReader::with_capacity(1 << 20, File::open(path)?);
            let mut line = Vec::new();
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line)? == 0 {
                    break;
                }
                if let Some(ac) = forbidden {
                    done.json_leftovers += ac.find_iter(&line).count() as u64;
                }
                done.secret_leftovers += replacer.literal_hits(&line);
            }
        }
    }
    if replacer.has_literals() {
        // every object of the clean repository, whatever commit or file holds it, and ref names
        use std::process::Stdio;
        let mut child = gitx::command(&clean)
            .args(["cat-file", "--batch-all-objects", "--batch"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot run git cat-file")?;
        let hits = replacer.literal_stream_hits(BufReader::with_capacity(
            1 << 20,
            child.stdout.take().unwrap(),
        ));
        let status = child.wait()?;
        done.secret_leftovers += hits.context("cannot read the clean repository")?;
        if !status.success() {
            bail!("git cat-file failed: the clean history could not be checked for secrets");
        }
        let refs = gitx::run(&clean, &["for-each-ref", "--format=%(refname)"])?;
        done.secret_leftovers += replacer.literal_hits(&refs);
    }

    let target = opts.dest.join(&p.rel_file);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let partial = target.with_extension("gz.partial");
    let gz = GzEncoder::new(
        BufWriter::with_capacity(1 << 20, File::create(&partial)?),
        Compression::default(),
    );
    let mut tar = tar::Builder::new(gz);
    for e in &p.entries {
        let mut header = e.header.clone();
        if !e.file {
            header.set_size(0);
            append(&mut tar, &mut header, &e.raw, std::io::empty())?;
            continue;
        }
        let name = e.name.as_deref().unwrap_or_default();
        if left_out(name) {
            done.uploads += 1;
            continue;
        }
        let path = x.join(name);
        header.set_size(std::fs::metadata(&path)?.len());
        append(
            &mut tar,
            &mut header,
            &e.raw,
            BufReader::new(File::open(&path)?),
        )?;
    }
    tar.into_inner()?.finish()?.flush()?;
    archive::verify(&partial).context("the clean archive does not verify")?;
    std::fs::rename(&partial, &target)?;
    done.size = std::fs::metadata(&target)?.len();
    if opts.keep_repos.is_none() {
        let _ = std::fs::remove_dir_all(&clean);
    }
    done.outcome = outcome;
    Ok(done)
}

/// Ends the default branch with one commit that removes `.gitmodules` and every submodule entry.
/// Only the clean repository changes: the commit is made here, by nobody in particular, one
/// second after the commit it follows. Returns the number of submodule entries removed.
fn strip_submodules(repo: &Path, tmp: &Path) -> Result<usize> {
    let Some(head) = gitx::text(repo, &["symbolic-ref", "-q", "HEAD"]) else {
        return Ok(0);
    };
    let Some(tip) = gitx::text(repo, &["rev-parse", "--verify", "-q", &head]) else {
        return Ok(0);
    };
    let index = tmp.join("strip-submodules.index");
    let _ = std::fs::remove_file(&index);
    let empty = tmp.join("strip-submodules.worktree");
    std::fs::create_dir_all(&empty)?;
    let git = |args: &[&str], date: Option<&str>| -> Result<String> {
        let mut cmd = gitx::command(repo);
        // the repository is bare; the index commands want a work tree, an empty one will do
        cmd.args(args)
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_DIR", repo)
            .env("GIT_WORK_TREE", &empty);
        if let Some(date) = date {
            for who in ["AUTHOR", "COMMITTER"] {
                cmd.env(format!("GIT_{who}_NAME"), "codepilot")
                    .env(format!("GIT_{who}_EMAIL"), "codepilot@example.invalid")
                    .env(format!("GIT_{who}_DATE"), date);
            }
        }
        let out = cmd.output().context("cannot run git")?;
        if !out.status.success() {
            bail!(
                "git {}: {}",
                args.first().copied().unwrap_or_default(),
                gitx::lossy(&out.stderr).trim()
            );
        }
        Ok(gitx::lossy(&out.stdout))
    };
    git(&["read-tree", &tip], None)?;
    let mut removed = 0;
    let mut file = false;
    for line in git(&["ls-files", "-s", "-z"], None)?.split('\0') {
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let link = meta.starts_with("160000 ");
        if link || path == ".gitmodules" {
            git(&["update-index", "--force-remove", "--", path], None)?;
            removed += usize::from(link);
            file |= !link;
        }
    }
    if removed > 0 || file {
        let tree = git(&["write-tree"], None)?;
        let seconds: i64 = git(&["log", "-1", "--format=%ct", &tip], None)?
            .trim()
            .parse()
            .unwrap_or(0);
        let commit = git(
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                &tip,
                "-m",
                "Remove submodules",
            ],
            Some(&format!("{} +0000", seconds + 1)),
        )?;
        git(&["update-ref", &head, commit.trim(), &tip], None)?;
    }
    let _ = std::fs::remove_file(&index);
    Ok(removed)
}

/// Writes an entry under the exact name it had: the header as it was when the name fits in it.
fn append<W: Write, R: std::io::Read>(
    tar: &mut tar::Builder<W>,
    header: &mut tar::Header,
    raw: &Path,
    data: R,
) -> Result<()> {
    let same = header
        .path()
        .is_ok_and(|p| p.as_os_str() == raw.as_os_str());
    if same {
        header.set_cksum();
        tar.append(header, data)?;
    } else {
        tar.append_data(header, raw, data)?;
    }
    Ok(())
}

pub fn run(opts: &Options) -> Result<bool> {
    let mut found = Vec::new();
    for path in &opts.paths {
        let root = std::fs::canonicalize(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        find_archives(&root, &root, &mut found);
    }
    if found.is_empty() {
        bail!("no .tar.gz archives found");
    }
    std::fs::create_dir_all(&opts.dest)?;
    std::fs::create_dir_all(&opts.out)?;
    let dest = std::fs::canonicalize(&opts.dest)?;
    if found.iter().any(|(p, _)| p.starts_with(&dest)) {
        bail!("--dest must not be inside the scanned directories");
    }
    let work = tempfile::Builder::new()
        .prefix(".codepilot-work-")
        .tempdir_in(&opts.out)?;
    let mut names: Vec<&str> = found.iter().map(|(_, rel)| rel.as_str()).collect();
    names.extend(found.iter().filter_map(|(p, _)| p.file_name()?.to_str()));
    names.sort();
    if let Some(pair) = names
        .windows(2)
        .find(|w| w[0] == w[1] && w[0].contains('/'))
    {
        bail!("{} is found twice in the scanned directories", pair[0]);
    }
    let mut files: Vec<&str> = found
        .iter()
        .filter_map(|(p, _)| p.file_name()?.to_str())
        .collect();
    files.sort();
    if let Some(pair) = files.windows(2).find(|w| w[0] == w[1]) {
        bail!("two archives are named {}", pair[0]);
    }
    // what an earlier run left for these archives must not pass for the result of this one
    for (_, rel) in &found {
        let _ = std::fs::remove_file(opts.dest.join(rel));
    }
    eprintln!(
        "scrub-export: {} archives -> {}",
        found.len(),
        opts.dest.display()
    );

    let done = AtomicUsize::new(0);
    let step = |status: &str, name: &str| {
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        eprintln!("[{n}/{}] {status:<8} {name}", found.len());
    };
    let prepared: Vec<(String, Result<Prepared>)> = found
        .par_iter()
        .map(|(path, rel_file)| {
            let result = prepare(path, rel_file, work.path());
            step(if result.is_ok() { "read" } else { "error" }, rel_file);
            if let Err(e) = &result {
                eprintln!("    {e:#}");
            }
            (rel_file.clone(), result)
        })
        .collect();

    let registry_path = opts
        .registry
        .clone()
        .unwrap_or_else(|| opts.out.join("authors.json"));
    let mut registry = Registry::load(&registry_path)?;
    let known = registry.persons.len();
    let sightings: Vec<Sighting> = prepared
        .iter()
        .filter_map(|(_, p)| p.as_ref().ok())
        .flat_map(|p| p.sightings.iter().cloned())
        .collect();
    registry.absorb(sightings, !opts.no_name_merge);
    registry.save(&registry_path)?;
    eprintln!(
        "authors: {} people and {} bots ({} new) -> {}",
        registry.humans(),
        registry.persons.len() - registry.humans(),
        registry.persons.len().saturating_sub(known),
        registry_path.display()
    );
    let mut replacer = Replacer::new(&registry);
    if let Some(file) = &opts.secrets {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("cannot read {}", file.display()))?;
        let values: Vec<String> = text
            .trim_start_matches('\u{feff}')
            .lines()
            .map(str::to_string)
            .collect();
        let short = values
            .iter()
            .filter(|v| !v.trim().is_empty() && v.trim().len() < 8)
            .count();
        if short > 0 {
            eprintln!("warning: {short} values of --secrets are under 8 characters and ignored");
        }
        replacer.set_literals(&values);
    }
    let words = replacer.forbidden();
    let forbidden = (!words.is_empty())
        .then(|| {
            AhoCorasick::builder()
                .ascii_case_insensitive(true)
                .build(&words)
                .map_err(|e| anyhow!("{e}"))
        })
        .transpose()?;

    done.store(0, Ordering::Relaxed);
    let mut rows: Vec<(String, Result<Done>)> = prepared
        .into_par_iter()
        .map(|(rel_file, p)| {
            let Ok(p) = p else {
                // reported when it was read
                return (rel_file, p.map(|_| Done::default()));
            };
            let result = Ok(p).and_then(|p: Prepared| {
                let result = clean_one(&p, &replacer, forbidden.as_ref(), opts);
                if result.is_err() {
                    let _ = std::fs::remove_file(
                        opts.dest.join(&p.rel_file).with_extension("gz.partial"),
                    );
                }
                result
            });
            step(if result.is_ok() { "clean" } else { "error" }, &rel_file);
            if let Err(e) = &result {
                eprintln!("    {e:#}");
            }
            (rel_file, result)
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    const KINDS: [&str; 8] = [
        "alias",
        "email",
        "phone",
        "card",
        "iban",
        "secret",
        "private_key",
        "tax_id",
    ];
    let mut csv = csv::Writer::from_path(opts.out.join("scrub-export-report.csv"))?;
    let mut header = vec![
        "archive",
        "status",
        "size_bytes",
        "commits",
        "identities_rewritten",
        "messages_changed",
        "files_changed",
        "paths_removed",
        "metadata_values_changed",
        "attachments_removed",
        "other_refs_kept",
        "default_branch",
        "default_branch_in_export",
        "logins_in_ref_names_renamed",
        "submodules_removed",
    ];
    header.extend(KINDS);
    header.extend([
        "leftover_identities",
        "leftover_files_at_head",
        "leftover_in_metadata",
        "leftover_secrets",
        "error",
    ]);
    csv.write_record(&header)?;
    let (mut failed, mut leftovers) = (0u64, 0u64);
    let mut removed = String::new();
    for (name, result) in &rows {
        match result {
            Ok(d) => {
                let o = &d.outcome;
                let mut counts = o.counts.clone();
                counts.merge(&d.counts);
                let left = o.leftover_identities.len() as u64
                    + o.leftover_renames.len() as u64
                    + o.leftover_files
                    + d.json_leftovers
                    + d.secret_leftovers;
                leftovers += left;
                let mut rec = vec![
                    name.clone(),
                    if left > 0 { "leftovers" } else { "clean" }.into(),
                    d.size.to_string(),
                    o.commits.to_string(),
                    o.identities.to_string(),
                    o.messages.to_string(),
                    o.blobs.to_string(),
                    o.deleted.len().to_string(),
                    d.json_values.to_string(),
                    d.uploads.to_string(),
                    d.refs.to_string(),
                    d.default_branch.clone(),
                    if d.was_default.is_empty() {
                        d.default_branch.clone()
                    } else {
                        d.was_default.clone()
                    },
                    d.ref_logins.to_string(),
                    d.submodules.to_string(),
                ];
                rec.extend(KINDS.iter().map(|k| counts.get(k).to_string()));
                rec.extend([
                    o.leftover_identities.len().to_string(),
                    o.leftover_files.to_string(),
                    d.json_leftovers.to_string(),
                    d.secret_leftovers.to_string(),
                    String::new(),
                ]);
                csv.write_record(rec)?;
                if !o.deleted.is_empty() {
                    removed.push_str(&format!("\n### {name}\n\n"));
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
                let mut rec = vec![name.clone(), "error".into()];
                rec.extend(std::iter::repeat_n(String::new(), header.len() - 3));
                rec.push(format!("{e:#}"));
                csv.write_record(rec)?;
            }
        }
    }
    csv.flush()?;
    let mut md = format!(
        "# Clean export report\n\n{} archives cleaned, {failed} failed, {leftovers} leftovers found by the final check.\n",
        rows.len() as u64 - failed
    );
    for (name, result) in &rows {
        if let Err(e) = result {
            md.push_str(&format!("\n**{name}** failed: {e:#}\n"));
        }
    }
    if !removed.is_empty() {
        md.push_str("\n## Paths removed from the history\n");
        md.push_str(&removed);
    }
    std::fs::write(opts.out.join("scrub-export-report.md"), md)?;
    println!(
        "{} cleaned, {failed} failed, {leftovers} leftovers. Report: {}",
        rows.len() as u64 - failed,
        opts.out.join("scrub-export-report.csv").display()
    );
    Ok(failed == 0 && leftovers == 0)
}
