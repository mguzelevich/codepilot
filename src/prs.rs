//! Pull / merge requests: metadata from the hosting API or from merge commits, and their classes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::gitx::{self, RepoDir};
use crate::loc;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Person {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub login: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct PrMeta {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// open | closed | merged
    pub state: String,
    #[serde(default)]
    pub author: Person,
    #[serde(default)]
    pub source_branch: String,
    #[serde(default)]
    pub merge_sha: String,
    #[serde(default)]
    pub base_sha: String,
    #[serde(default)]
    pub head_sha: String,
    /// comments and review remarks written by people other than the author (bots excluded);
    /// `None` when the source has no discussion data (merge commits only)
    #[serde(default)]
    pub discussion: Option<u32>,
    /// total length of those comments
    #[serde(default)]
    pub discussion_chars: u32,
    #[serde(default)]
    pub linked_issues: u32,
    /// commenters and reviewers
    #[serde(default)]
    pub participants: Vec<Person>,
    /// counters reported by the API, used when the commits are not in the clone
    #[serde(default)]
    pub changed_files: Option<u32>,
    #[serde(default)]
    pub lines_changed: Option<u32>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct PrFile {
    /// github | gitlab | bitbucket | git-log
    pub source: String,
    #[serde(default)]
    pub repo: String,
    pub prs: Vec<PrMeta>,
}

pub fn meta_path(repo: &RepoDir) -> PathBuf {
    repo.git_dir().join("codepilot").join("prs.json")
}

/// Metadata stored by `codepilot prs` inside the clone, or the `<name>.prs.json` that `scrub`
/// writes next to a clean `<name>.git`.
pub fn load(repo: &RepoDir) -> Option<PrFile> {
    let sibling = repo
        .path
        .to_string_lossy()
        .strip_suffix(".git")
        .map(|base| PathBuf::from(format!("{base}.prs.json")));
    let text = std::fs::read_to_string(meta_path(repo))
        .ok()
        .or_else(|| std::fs::read_to_string(sibling?).ok())?;
    serde_json::from_str(&text).ok()
}

pub fn save(path: &Path, file: &PrFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(file)?)?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
}

static ISSUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?|refs?|related to|issue)\s*:?\s+(?:[\w./-]+)?#\d+|/(?:issues|browse|work_items)/[\w-]+|\b[A-Z][A-Z0-9]{1,9}-\d+\b").unwrap()
});
static NOT_TRACKER_KEYS: [&str; 14] = [
    "UTF", "ISO", "SHA", "CVE", "COVID", "HTTP", "RFC", "TLS", "AES", "MD", "ES", "PEP", "X",
    "IEEE",
];

/// number of issue references in the texts of a PR: closing keywords, issue urls, tracker keys
pub fn linked_issues(texts: &[&str]) -> u32 {
    let mut found: Vec<String> = Vec::new();
    for text in texts {
        for m in ISSUE_RE.find_iter(text) {
            let m = m.as_str();
            if let Some((prefix, _)) = m.split_once('-')
                && NOT_TRACKER_KEYS.contains(&prefix)
            {
                continue;
            }
            let key = m.to_lowercase();
            if !found.contains(&key) {
                found.push(key);
            }
        }
    }
    found.len() as u32
}

/// GitLab names a branch made from an issue `<number>-<title>`
pub fn is_issue_branch(branch: &str) -> bool {
    branch
        .split_once('-')
        .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

pub fn is_bot(login: &str) -> bool {
    let l = login.to_lowercase();
    l.ends_with("[bot]")
        || l.ends_with("-bot")
        || l.ends_with("_bot")
        || l == "ghost"
        || [
            "dependabot",
            "renovate",
            "github-actions",
            "gitlab-bot",
            "sonarcloud",
            "codecov-",
            "snyk-",
            "project_",
            "group_",
        ]
        .iter()
        .any(|b| l.starts_with(b))
            && (l.contains("bot")
                || l.contains("_")
                || l.contains("-")
                || l == "renovate"
                || l == "dependabot")
}

static PR_MESSAGE_RES: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        Regex::new(r"(?i)pull request #(\d+)").unwrap(),
        Regex::new(r"(?i)merge request[^\n!]*!(\d+)").unwrap(),
        Regex::new(r"\(#(\d+)\)\s*$").unwrap(),
    ]
});

/// Merged PRs recovered from commit messages: `pull request #N`, `See merge request g/p!N`, `(#N)`.
/// One commit per number, a merge commit wins over a plain one.
pub fn from_git_log(dir: &Path) -> Result<PrFile> {
    let out = gitx::run(dir, &["log", "--all", "--format=%H%x1f%P%x1f%s%x1f%b%x1e"])?;
    let text = gitx::lossy(&out);
    let mut chosen: Vec<(String, PrMeta, bool)> = Vec::new();
    for record in text.split('\x1e') {
        let record = record.trim_matches('\n');
        let fields: Vec<&str> = record.splitn(4, '\x1f').collect();
        if fields.len() < 3 {
            continue;
        }
        let (sha, parents, subject) = (fields[0], fields[1], fields[2]);
        let body = fields.get(3).copied().unwrap_or("");
        let id = PR_MESSAGE_RES[..2]
            .iter()
            .find_map(|re| re.captures(subject).or_else(|| re.captures(body)))
            .or_else(|| PR_MESSAGE_RES[2].captures(subject.trim()))
            .map(|c| c[1].to_string());
        let Some(id) = id else { continue };
        let is_merge = parents.split_whitespace().count() > 1;
        let meta = PrMeta {
            id: id.clone(),
            title: subject.to_string(),
            body: body.to_string(),
            state: "merged".into(),
            merge_sha: sha.to_string(),
            linked_issues: linked_issues(&[subject, body]),
            ..Default::default()
        };
        match chosen.iter_mut().find(|c| c.0 == id) {
            Some(prev) if is_merge && !prev.2 => *prev = (id, meta, is_merge),
            Some(_) => {}
            None => chosen.push((id, meta, is_merge)),
        }
    }
    Ok(PrFile {
        source: "git-log".into(),
        repo: String::new(),
        prs: chosen.into_iter().map(|c| c.1).collect(),
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Simple,
    Standard,
    Rich,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Standard => "standard",
            Self::Rich => "rich",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Scored {
    pub id: String,
    pub state: String,
    pub files: u32,
    pub lines: u32,
    pub touches_tests: bool,
    pub discussion: Option<u32>,
    pub linked_issues: u32,
    pub level: Level,
    /// where the diff came from: range | merge-commit | api | none
    pub diff: &'static str,
}

/// two or more remarks from other people, or one that is more than a line of text
const SUBSTANTIVE_COMMENTS: u32 = 2;
const SUBSTANTIVE_CHARS: u32 = 200;

/// The classes of the CODE METRICS sheet:
/// simple: 1-2 files and no discussion; rich: a linked issue and substantive review comments;
/// standard: everything in between. Without discussion data (PRs recovered from merge commits)
/// reviews are unknown: up to 2 files without tests is simple, a linked issue together with more
/// than 10 files stands in for rich.
pub fn classify(
    files: u32,
    touches_tests: bool,
    discussion: Option<u32>,
    discussion_chars: u32,
    linked_issues: u32,
) -> Level {
    match discussion {
        Some(n) => {
            let substantive =
                n >= SUBSTANTIVE_COMMENTS || (n >= 1 && discussion_chars >= SUBSTANTIVE_CHARS);
            if linked_issues > 0 && substantive {
                Level::Rich
            } else if files <= 2 && n == 0 {
                Level::Simple
            } else {
                Level::Standard
            }
        }
        None => {
            if files <= 2 && !touches_tests {
                Level::Simple
            } else if files > 10 && linked_issues > 0 {
                Level::Rich
            } else {
                Level::Standard
            }
        }
    }
}

type Changes = Vec<(String, u32, u32)>;

fn parse_numstat(line: &str) -> Option<(String, u32, u32)> {
    let mut parts = line.splitn(3, '\t');
    let (a, r, path) = (parts.next()?, parts.next()?, parts.next()?);
    Some((
        path.to_string(),
        a.parse().unwrap_or(0),
        r.parse().unwrap_or(0),
    ))
}

/// which of the ids are commits of this repository
fn existing_commits(dir: &Path, shas: &[&str]) -> HashSet<String> {
    let mut found = HashSet::new();
    let Ok(mut child) = gitx::command(dir)
        .args(["cat-file", "--batch-check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return found;
    };
    let mut stdin = child.stdin.take().unwrap();
    let list = shas.join("\n") + "\n";
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(list.as_bytes());
    });
    if let Ok(out) = child.wait_with_output() {
        for (line, sha) in gitx::lossy(&out.stdout).lines().zip(shas) {
            if line.split(' ').nth(1) == Some("commit") {
                found.insert(sha.to_string());
            }
        }
    }
    let _ = writer.join();
    found
}

/// What each commit changed against its first parent (what a merge brought into the target
/// branch), for many commits through one `git log`.
fn merge_changes(dir: &Path, shas: &[&str]) -> HashMap<String, Changes> {
    let mut map: HashMap<String, Changes> = HashMap::new();
    if shas.is_empty() {
        return map;
    }
    let Ok(mut child) = gitx::command(dir)
        .args([
            "log",
            "--no-walk=unsorted",
            "--stdin",
            "-m",
            "--first-parent",
            "--root",
            "--numstat",
            "--no-renames",
            "--format=%x1e%H",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return map;
    };
    let mut stdin = child.stdin.take().unwrap();
    let list = shas.join("\n") + "\n";
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(list.as_bytes());
    });
    if let Ok(out) = child.wait_with_output() {
        for record in gitx::lossy(&out.stdout).split('\x1e').skip(1) {
            let mut lines = record.lines();
            let sha = lines.next().unwrap_or("").trim().to_string();
            map.insert(sha, lines.filter_map(parse_numstat).collect());
        }
    }
    let _ = writer.join();
    map
}

pub fn score(dir: &Path, file: &PrFile) -> Vec<Scored> {
    let merged: Vec<&PrMeta> = file.prs.iter().filter(|p| p.state == "merged").collect();
    let ids: Vec<&str> = merged
        .iter()
        .flat_map(|p| {
            [
                p.merge_sha.as_str(),
                p.base_sha.as_str(),
                p.head_sha.as_str(),
            ]
        })
        .filter(|s| !s.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let known = existing_commits(dir, &ids);
    let has_range = |p: &PrMeta| known.contains(&p.base_sha) && known.contains(&p.head_sha);
    let merges: Vec<&str> = merged
        .iter()
        .filter(|p| !has_range(p) && known.contains(&p.merge_sha))
        .map(|p| p.merge_sha.as_str())
        .collect();
    let by_merge = merge_changes(dir, &merges);
    file.prs
        .iter()
        .map(|pr| {
            let (mut files, mut lines, mut tests, mut diff) = (0, 0, false, "none");
            let mut changes: Option<(Changes, &'static str)> = None;
            if pr.state == "merged" {
                if has_range(pr) {
                    // what the branch changed since it left the target branch
                    let range = format!("{}...{}", pr.base_sha, pr.head_sha);
                    changes = gitx::run(dir, &["diff", "--numstat", "--no-renames", &range])
                        .ok()
                        .map(|o| {
                            (
                                gitx::lossy(&o)
                                    .lines()
                                    .filter_map(parse_numstat)
                                    .collect::<Changes>(),
                                "range",
                            )
                        })
                        .filter(|c| !c.0.is_empty());
                }
                if changes.is_none() {
                    changes = by_merge
                        .get(&pr.merge_sha)
                        .cloned()
                        .map(|c| (c, "merge-commit"));
                }
                match changes {
                    Some((changes, source)) => {
                        let kept: Vec<_> =
                            changes.iter().filter(|c| !loc::is_noise(&c.0)).collect();
                        files = kept.len() as u32;
                        // lines of code only: resources and data files would drown them
                        lines = kept
                            .iter()
                            .filter(|c| loc::is_code_path(&c.0))
                            .map(|c| c.1 + c.2)
                            .sum();
                        tests = kept.iter().any(|c| loc::is_test_path(&c.0));
                        diff = source;
                    }
                    None => {
                        if let Some(n) = pr.changed_files {
                            files = n;
                            lines = pr.lines_changed.unwrap_or(0);
                            diff = "api";
                        }
                    }
                }
            }
            Scored {
                id: pr.id.clone(),
                state: pr.state.clone(),
                files,
                lines,
                touches_tests: tests,
                discussion: pr.discussion,
                linked_issues: pr.linked_issues,
                level: classify(
                    files,
                    tests,
                    pr.discussion,
                    pr.discussion_chars,
                    pr.linked_issues,
                ),
                diff,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels() {
        // API data: discussion decides
        assert_eq!(classify(1, false, Some(0), 0, 0), Level::Simple);
        assert_eq!(classify(2, true, Some(0), 0, 1), Level::Simple);
        assert_eq!(classify(1, false, Some(1), 20, 0), Level::Standard);
        assert_eq!(classify(5, true, Some(0), 0, 1), Level::Standard);
        assert_eq!(classify(40, false, Some(5), 900, 0), Level::Standard);
        assert_eq!(classify(4, true, Some(3), 90, 1), Level::Rich);
        assert_eq!(classify(4, true, Some(1), 450, 2), Level::Rich);
        // merge commits only: size decides
        assert_eq!(classify(2, false, None, 0, 0), Level::Simple);
        assert_eq!(classify(2, true, None, 0, 0), Level::Standard);
        assert_eq!(classify(11, false, None, 0, 0), Level::Standard);
        assert_eq!(classify(11, false, None, 0, 1), Level::Rich);
    }

    #[test]
    fn issues() {
        assert_eq!(linked_issues(&["Fixes #12 and closes org/repo#7"]), 2);
        assert_eq!(linked_issues(&["PAY-123: add refunds", "see PAY-123"]), 1);
        assert_eq!(linked_issues(&["https://x.atlassian.net/browse/OPS-9"]), 1);
        assert_eq!(
            linked_issues(&["switch to UTF-8 and SHA-256, bump (#44)"]),
            0
        );
    }

    #[test]
    fn bots() {
        assert!(is_bot("dependabot[bot]"));
        assert!(is_bot("renovate-bot"));
        assert!(!is_bot("abbott"));
    }
}
