//! Registry of people found in repositories (authors, committers, co-authors, PR authors and
//! commenters) with all their aliases, and the replacer that turns every alias into a pseudonym.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::LazyLock;

use aho_corasick::{AhoCorasick, MatchKind};
use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::gitx::{self, RepoDir};
use crate::pii::{Counts, skip_email};
use crate::prs::{self, PrFile};

pub const PSEUDO_DOMAIN: &str = "example.invalid";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Pseudonym {
    pub name: String,
    pub email: String,
    pub login: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PersonEntry {
    pub id: u32,
    /// human | bot
    pub kind: String,
    /// true: the identity is left as it is (bots, or people who agreed to stay named)
    #[serde(default)]
    pub keep: bool,
    pub pseudonym: Pseudonym,
    pub names: BTreeSet<String>,
    pub emails: BTreeSet<String>,
    pub logins: BTreeSet<String>,
    #[serde(default)]
    pub commits: u64,
    #[serde(default)]
    pub comments: u64,
    #[serde(default)]
    pub repos: BTreeSet<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Registry {
    pub version: u32,
    /// keys the hashes of addresses that belong to nobody in the registry; keep it private
    pub salt: String,
    pub persons: Vec<PersonEntry>,
}

/// One appearance of a person: every name, address and login in it belongs to the same identity.
#[derive(Default, Clone, Debug)]
pub struct Sighting {
    pub names: Vec<String>,
    pub emails: Vec<String>,
    pub logins: Vec<String>,
    pub commits: u64,
    pub comments: u64,
    pub repo: String,
}

const GENERIC_NAMES: [&str; 16] = [
    "unknown",
    "root",
    "admin",
    "administrator",
    "user",
    "developer",
    "dev",
    "ubuntu",
    "test",
    "git",
    "your name",
    "name",
    "nobody",
    "system",
    "author",
    "support",
];
const GENERIC_LOGINS: [&str; 20] = [
    "admin",
    "root",
    "dev",
    "info",
    "support",
    "git",
    "user",
    "test",
    "mail",
    "hello",
    "team",
    "office",
    "github",
    "gitlab",
    "bitbucket",
    "contact",
    "work",
    "code",
    "noreply",
    "developer",
];
const BOT_MARKERS: [&str; 10] = [
    "dependabot",
    "renovate",
    "github-actions",
    "[bot]",
    "noreply@github.com",
    "gitlab-bot",
    "semantic-release",
    "snyk-bot",
    "greenkeeper",
    "web-flow",
];

pub const CODE_AT_WORDS: [&str; 30] = [
    "main",
    "override",
    "property",
    "objc",
    "available",
    "test",
    "param",
    "return",
    "returns",
    "author",
    "since",
    "see",
    "throws",
    "deprecated",
    "inject",
    "component",
    "module",
    "entity",
    "table",
    "column",
    "value",
    "data",
    "media",
    "import",
    "include",
    "charset",
    "admin",
    "root",
    "types",
    "angular",
];

fn clean_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// a name that identifies a person well enough to merge identities and to be searched in texts
fn distinctive_name(name: &str) -> bool {
    let words: Vec<&str> = name.split_whitespace().collect();
    words.len() >= 2
        && name.chars().count() >= 6
        && !GENERIC_NAMES.contains(&name.to_lowercase().as_str())
        && words.iter().all(|w| w.chars().any(char::is_alphabetic))
}

/// login hidden in a hosting no-reply address: `123+octo@users.noreply.github.com`
fn noreply_login(email: &str) -> Option<String> {
    let (local, domain) = email.rsplit_once('@')?;
    if !domain.starts_with("users.noreply.") {
        return None;
    }
    let login = local
        .split_once(['+', '-'])
        .filter(|(id, _)| id.bytes().all(|b| b.is_ascii_digit()))
        .map_or(local, |(_, l)| l);
    (!login.is_empty()).then(|| login.to_string())
}

fn is_bot(s: &Sighting) -> bool {
    s.names.iter().chain(&s.emails).chain(&s.logins).any(|v| {
        let v = v.to_lowercase();
        BOT_MARKERS.iter().any(|m| v.contains(m))
    }) || s.logins.iter().any(|l| prs::is_bot(l))
}

static TRAILER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*[\w-]+-by:[ \t]*([^<\n]*?)[ \t]*<([^>\n]+)>").unwrap()
});
static MAILMAP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([^<>]*)<([^<>]+)>").unwrap());

/// authors, committers, taggers, `*-by:` trailers and `.mailmap` of a repository
pub fn gather_git(repo: &RepoDir) -> Result<Vec<Sighting>> {
    let mut idents: HashMap<(String, String), u64> = HashMap::new();
    let out = gitx::run(
        &repo.path,
        &[
            "log",
            "--all",
            "--format=%an%x1f%ae%x1f%cn%x1f%ce%x1f%B%x1e",
        ],
    )?;
    for record in gitx::lossy(&out).split('\x1e') {
        let f: Vec<&str> = record.trim_start_matches('\n').splitn(5, '\x1f').collect();
        if f.len() < 4 {
            continue;
        }
        *idents.entry((f[0].into(), f[1].into())).or_default() += 1;
        if (f[0], f[1]) != (f[2], f[3]) {
            idents.entry((f[2].into(), f[3].into())).or_default();
        }
        if let Some(body) = f.get(4) {
            for c in TRAILER_RE.captures_iter(body) {
                idents.entry((c[1].into(), c[2].into())).or_default();
            }
        }
    }
    if let Ok(out) = gitx::run(
        &repo.path,
        &[
            "for-each-ref",
            "--format=%(taggername)%1f%(taggeremail)",
            "refs/tags",
        ],
    ) {
        for line in gitx::lossy(&out).lines() {
            if let Some((name, email)) = line.split_once('\x1f')
                && !email.is_empty()
            {
                idents
                    .entry((name.into(), email.trim_matches(['<', '>']).into()))
                    .or_default();
            }
        }
    }
    let mut sightings: Vec<Sighting> = idents
        .into_iter()
        .map(|((name, email), commits)| Sighting {
            names: vec![name],
            emails: vec![email],
            commits,
            repo: repo.rel.clone(),
            ..Default::default()
        })
        .collect();
    // every line of a mailmap lists identities of one person
    if let Ok(out) = gitx::run(&repo.path, &["cat-file", "-p", "HEAD:.mailmap"]) {
        for line in gitx::lossy(&out)
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
        {
            let mut s = Sighting {
                repo: repo.rel.clone(),
                ..Default::default()
            };
            for c in MAILMAP_RE.captures_iter(line) {
                s.names.push(c[1].to_string());
                s.emails.push(c[2].to_string());
            }
            if !s.emails.is_empty() {
                sightings.push(s);
            }
        }
    }
    Ok(sightings)
}

/// PR authors and everyone who commented or reviewed
pub fn gather_prs(file: &PrFile, repo: &str) -> Vec<Sighting> {
    let mut seen: BTreeMap<prs::Person, u64> = BTreeMap::new();
    for pr in &file.prs {
        *seen.entry(pr.author.clone()).or_default() += 1;
        for p in &pr.participants {
            *seen.entry(p.clone()).or_default() += 1;
        }
    }
    seen.into_iter()
        .filter(|(p, _)| !(p.login.is_empty() && p.name.is_empty() && p.email.is_empty()))
        .map(|(p, n)| Sighting {
            names: vec![p.name],
            emails: vec![p.email],
            logins: vec![p.login],
            comments: n,
            repo: repo.to_string(),
            ..Default::default()
        })
        .collect()
}

struct UnionFind {
    parent: Vec<usize>,
    index: HashMap<String, usize>,
}

impl UnionFind {
    fn node(&mut self, key: String) -> usize {
        if let Some(i) = self.index.get(&key) {
            return *i;
        }
        let i = self.parent.len();
        self.parent.push(i);
        self.index.insert(key, i);
        i
    }

    fn find(&mut self, mut i: usize) -> usize {
        while self.parent[i] != i {
            self.parent[i] = self.parent[self.parent[i]];
            i = self.parent[i];
        }
        i
    }

    fn union(&mut self, a: usize, b: usize) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            self.parent[a.max(b)] = a.min(b);
        }
    }
}

fn pseudonym(id: u32) -> Pseudonym {
    Pseudonym {
        name: format!("Developer {id:03}"),
        email: format!("dev{id:03}@{PSEUDO_DOMAIN}"),
        login: format!("dev{id:03}"),
    }
}

impl Registry {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("{}: not an author registry", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
    }

    /// Adds sightings and merges identities that share an address, a login or (with `name_merge`)
    /// a full name. People already in the registry keep their number and pseudonym.
    pub fn absorb(&mut self, sightings: Vec<Sighting>, name_merge: bool) {
        if self.salt.is_empty() {
            self.version = 1;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            self.salt = format!(
                "{:016x}{:08x}",
                fnv(&nanos.to_le_bytes(), 0),
                std::process::id()
            );
        }
        // known people first: their records anchor the groups
        let mut all: Vec<(Option<usize>, Sighting)> = self
            .persons
            .iter()
            .enumerate()
            .map(|(i, p)| {
                (
                    Some(i),
                    Sighting {
                        names: p.names.iter().cloned().collect(),
                        emails: p.emails.iter().cloned().collect(),
                        logins: p.logins.iter().cloned().collect(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        all.extend(sightings.into_iter().map(|s| (None, s)));

        for (_, s) in &mut all {
            s.names = s
                .names
                .iter()
                .map(|n| clean_name(n))
                .filter(|n| !n.is_empty())
                .collect();
            s.emails = s
                .emails
                .iter()
                .map(|e| e.trim().to_lowercase())
                .filter(|e| e.contains('@'))
                .collect();
            s.logins = s
                .logins
                .iter()
                .map(|l| l.trim().trim_start_matches('@').to_string())
                .filter(|l| !l.is_empty())
                .collect();
            for login in s
                .emails
                .iter()
                .filter_map(|e| noreply_login(e))
                .collect::<Vec<_>>()
            {
                s.logins.push(login);
            }
        }
        // accounts that really exist: an address is tied to a login only when somebody has it
        let accounts: BTreeSet<String> = all
            .iter()
            .flat_map(|(_, s)| s.logins.iter().map(|l| l.to_lowercase()))
            .collect();

        let mut uf = UnionFind {
            parent: Vec::new(),
            index: HashMap::new(),
        };
        let mut roots: Vec<usize> = Vec::with_capacity(all.len());
        for (known, s) in &all {
            let mut keys: Vec<String> = Vec::new();
            keys.extend(s.emails.iter().map(|e| format!("e:{e}")));
            keys.extend(s.logins.iter().map(|l| format!("l:{}", l.to_lowercase())));
            // `jdoe@corp.com` belongs to the account `jdoe`; `github@jdoe.me` says nothing
            for email in &s.emails {
                let local = email.split('@').next().unwrap_or("");
                if local.len() >= 4
                    && accounts.contains(local)
                    && !GENERIC_LOGINS.contains(&local)
                    && !skip_email(email)
                {
                    keys.push(format!("l:{local}"));
                }
            }
            if name_merge || known.is_some() {
                keys.extend(
                    s.names
                        .iter()
                        .filter(|n| distinctive_name(n))
                        .map(|n| format!("n:{}", n.to_lowercase())),
                );
            }
            if keys.is_empty() {
                // only a short name: its own identity
                keys.extend(s.names.iter().map(|n| format!("s:{}", n.to_lowercase())));
            }
            let nodes: Vec<usize> = keys.into_iter().map(|k| uf.node(k)).collect();
            for pair in nodes.windows(2) {
                uf.union(pair[0], pair[1]);
            }
            roots.push(nodes.first().copied().unwrap_or(usize::MAX));
        }

        let mut groups: BTreeMap<usize, PersonEntry> = BTreeMap::new();
        let mut anchors: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        // (appearances, appearances that look like a bot) of every new group
        let mut votes: BTreeMap<usize, (u32, u32)> = BTreeMap::new();
        for ((known, s), node) in all.iter().zip(&roots) {
            if *node == usize::MAX {
                continue;
            }
            let root = uf.find(*node);
            let entry = groups.entry(root).or_default();
            let vote = votes.entry(root).or_default();
            vote.0 += 1;
            vote.1 += is_bot(s) as u32;
            entry.names.extend(s.names.iter().cloned());
            entry.emails.extend(s.emails.iter().cloned());
            entry.logins.extend(s.logins.iter().cloned());
            entry.commits += s.commits;
            entry.comments += s.comments;
            if !s.repo.is_empty() {
                entry.repos.insert(s.repo.clone());
            }
            if let Some(i) = known {
                anchors.entry(root).or_default().push(*i);
            }
        }

        let mut next_id = self.persons.iter().map(|p| p.id).max().unwrap_or(0) + 1;
        let mut persons: Vec<PersonEntry> = Vec::new();
        let mut fresh: Vec<PersonEntry> = Vec::new();
        for (root, mut entry) in groups {
            // a person who once committed under a bot's name is still a person
            if votes.get(&root).is_some_and(|(all, bots)| all == bots) {
                entry.kind = "bot".into();
            }
            match anchors.get(&root) {
                Some(known) => {
                    // identities that turned out to be one person collapse into the oldest record
                    let first =
                        &self.persons[*known.iter().min_by_key(|i| self.persons[**i].id).unwrap()];
                    entry.id = first.id;
                    entry.kind = first.kind.clone();
                    entry.keep = first.keep;
                    entry.pseudonym = first.pseudonym.clone();
                    for i in known {
                        let old = &self.persons[*i];
                        entry.commits = entry.commits.max(old.commits);
                        entry.comments = entry.comments.max(old.comments);
                        entry.repos.extend(old.repos.iter().cloned());
                    }
                    persons.push(entry);
                }
                None => fresh.push(entry),
            }
        }
        fresh.sort_by(|a, b| {
            (b.commits, b.comments, &a.names, &a.emails)
                .cmp(&(a.commits, a.comments, &b.names, &b.emails))
        });
        for mut entry in fresh {
            entry.id = next_id;
            next_id += 1;
            if entry.kind.is_empty() {
                entry.kind = "human".into();
            }
            entry.keep = entry.kind == "bot";
            entry.pseudonym = pseudonym(entry.id);
            persons.push(entry);
        }
        persons.sort_by_key(|p| p.id);
        self.persons = persons;
    }

    pub fn humans(&self) -> usize {
        self.persons.iter().filter(|p| p.kind != "bot").count()
    }

    pub fn write_csv(&self, path: &Path) -> Result<()> {
        let mut w = csv::Writer::from_path(path)?;
        w.write_record([
            "id",
            "kind",
            "keep",
            "pseudonym_name",
            "pseudonym_email",
            "pseudonym_login",
            "commits",
            "pr_activity",
            "repos",
            "names",
            "emails",
            "logins",
        ])?;
        for p in &self.persons {
            let join = |s: &BTreeSet<String>| s.iter().cloned().collect::<Vec<_>>().join("; ");
            w.write_record([
                p.id.to_string(),
                p.kind.clone(),
                p.keep.to_string(),
                p.pseudonym.name.clone(),
                p.pseudonym.email.clone(),
                p.pseudonym.login.clone(),
                p.commits.to_string(),
                p.comments.to_string(),
                p.repos.len().to_string(),
                join(&p.names),
                join(&p.emails),
                join(&p.logins),
            ])?;
        }
        w.flush()?;
        Ok(())
    }

    pub fn write_md(&self, path: &Path) -> Result<()> {
        let mut out = String::from(
            "# Author registry\n\nConfidential: this file maps real people to pseudonyms. Do not ship it with the cleaned data.\n\n",
        );
        out.push_str(&format!(
            "People: {}. Bots (kept as they are): {}. Aliases: {}.\n\n",
            self.humans(),
            self.persons.len() - self.humans(),
            self.persons
                .iter()
                .map(|p| p.names.len() + p.emails.len() + p.logins.len())
                .sum::<usize>()
        ));
        out.push_str("| # | Pseudonym | Kind | Commits | PR activity | Repos | Names | Emails | Logins |\n|---:|---|---|---:|---:|---:|---|---|---|\n");
        for p in &self.persons {
            let join = |s: &BTreeSet<String>| {
                s.iter()
                    .map(|v| v.replace('|', "\\|"))
                    .collect::<Vec<_>>()
                    .join("<br>")
            };
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                p.id,
                if p.keep {
                    "(kept)".to_string()
                } else {
                    p.pseudonym.name.clone()
                },
                p.kind,
                p.commits,
                p.comments,
                p.repos.len(),
                join(&p.names),
                join(&p.emails),
                join(&p.logins)
            ));
        }
        std::fs::write(path, out)?;
        Ok(())
    }
}

pub fn fnv(data: &[u8], seed: u64) -> u64 {
    let mut h = 0xcbf29ce484222325u64 ^ seed;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Clone, Copy, PartialEq)]
enum Alias {
    Email,
    Name,
    Login,
}

/// Rewrites every alias of the registry into its pseudonym.
pub struct Replacer {
    ac: Option<AhoCorasick>,
    targets: Vec<(Alias, String)>,
    by_email: HashMap<String, Pseudonym>,
    by_name: HashMap<String, Pseudonym>,
    by_login: HashMap<String, Pseudonym>,
    kept: BTreeSet<String>,
    seed: u64,
    /// values given with `--secrets`: replaced wherever they are written
    literals: Option<AhoCorasick>,
    /// the same values for the final check: every occurrence, also in a stream
    literal_scan: Option<AhoCorasick>,
}

impl Replacer {
    pub fn new(registry: &Registry) -> Self {
        let mut patterns: Vec<String> = Vec::new();
        let mut targets = Vec::new();
        let (mut by_email, mut by_name, mut by_login) =
            (HashMap::new(), HashMap::new(), HashMap::new());
        let mut kept = BTreeSet::new();
        for p in &registry.persons {
            if p.keep {
                kept.extend(p.emails.iter().cloned());
                kept.extend(p.names.iter().map(|n| n.to_lowercase()));
                continue;
            }
            for email in &p.emails {
                by_email.insert(email.to_lowercase(), p.pseudonym.clone());
                patterns.push(email.clone());
                targets.push((Alias::Email, p.pseudonym.email.clone()));
            }
            for name in &p.names {
                by_name
                    .entry(name.to_lowercase())
                    .or_insert_with(|| p.pseudonym.clone());
                if distinctive_name(name) {
                    patterns.push(name.clone());
                    targets.push((Alias::Name, p.pseudonym.name.clone()));
                }
            }
            for login in &p.logins {
                by_login.insert(login.to_lowercase(), p.pseudonym.clone());
                // `@main`, `@override` are code even when somebody took them as a login
                if login.len() >= 3 && !CODE_AT_WORDS.contains(&login.to_lowercase().as_str()) {
                    patterns.push(format!("@{login}"));
                    targets.push((Alias::Login, format!("@{}", p.pseudonym.login)));
                }
            }
        }
        let ac = (!patterns.is_empty()).then(|| {
            AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .ascii_case_insensitive(true)
                .build(&patterns)
                .expect("alias automaton")
        });
        Self {
            ac,
            targets,
            by_email,
            by_name,
            by_login,
            kept,
            seed: fnv(registry.salt.as_bytes(), 0),
            literals: None,
            literal_scan: None,
        }
    }

    /// Values that are replaced by `REDACTED` in every text, exactly as written. Short ones are
    /// left out: they would match inside ordinary words.
    pub fn set_literals(&mut self, values: &[String]) {
        let mut list: Vec<&str> = values
            .iter()
            .map(|v| v.trim())
            .filter(|v| v.len() >= 8 && *v != "REDACTED")
            .collect();
        list.sort();
        list.dedup();
        self.literals = (!list.is_empty()).then(|| {
            AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(&list)
                .expect("literal automaton")
        });
        self.literal_scan =
            (!list.is_empty()).then(|| AhoCorasick::new(&list).expect("literal automaton"));
    }

    /// Logins of the registry written inside a name, such as the branch
    /// `ivan.petrenko-main-patch-12345` of GitLab's web editor: (login, pseudonym). Short logins
    /// are left out, they are too often ordinary words.
    pub fn logins_in(&self, name: &str) -> Vec<(String, String)> {
        let lower = name.to_lowercase();
        let bytes = lower.as_bytes();
        let mut found = Vec::new();
        for (login, p) in &self.by_login {
            if login.len() < 6 || *login == p.login.to_lowercase() {
                continue;
            }
            let whole = lower.match_indices(login.as_str()).any(|(at, m)| {
                let before = at.checked_sub(1).map(|i| bytes[i]);
                let after = bytes.get(at + m.len()).copied();
                !before.is_some_and(|b| b.is_ascii_alphanumeric())
                    && !after.is_some_and(|b| b.is_ascii_alphanumeric())
            });
            if whole {
                found.push((login.clone(), p.login.clone()));
            }
        }
        found
    }

    pub fn has_literals(&self) -> bool {
        self.literal_scan.is_some()
    }

    /// how many times a `--secrets` value is still written in the data
    pub fn literal_hits(&self, data: &[u8]) -> u64 {
        self.literal_scan
            .as_ref()
            .map_or(0, |ac| ac.find_iter(data).count() as u64)
    }

    /// the same for a stream that does not fit in memory
    pub fn literal_stream_hits(&self, reader: impl std::io::Read) -> std::io::Result<u64> {
        let Some(ac) = self.literal_scan.as_ref() else {
            return Ok(0);
        };
        let mut hits = 0;
        for m in ac.stream_find_iter(reader) {
            m?;
            hits += 1;
        }
        Ok(hits)
    }

    /// Replaces every `--secrets` value by `REDACTED`, in text or binary data alike.
    pub fn replace_literals(&self, data: &[u8], counts: &mut Counts) -> Option<Vec<u8>> {
        let ac = self.literals.as_ref()?;
        let mut out: Vec<u8> = Vec::new();
        let (mut last, mut hits) = (0, 0);
        for m in ac.find_iter(data) {
            out.extend_from_slice(&data[last..m.start()]);
            out.extend_from_slice(b"REDACTED");
            last = m.end();
            hits += 1;
        }
        if hits == 0 {
            return None;
        }
        out.extend_from_slice(&data[last..]);
        counts.add("secret", hits);
        Some(out)
    }

    /// stand-in for an address that belongs to nobody in the registry
    pub fn anon_email(&self, email: &str) -> String {
        format!(
            "anon-{:08x}@{PSEUDO_DOMAIN}",
            fnv(email.to_lowercase().as_bytes(), self.seed) as u32
        )
    }

    /// pseudonym of a commit identity
    pub fn ident(&self, name: &str, email: &str) -> (String, String) {
        let lower = email.trim().to_lowercase();
        if self.kept.contains(&lower)
            || (lower.is_empty() && self.kept.contains(&name.to_lowercase()))
        {
            return (name.to_string(), email.to_string());
        }
        if let Some(p) = self
            .by_email
            .get(&lower)
            .or_else(|| self.by_name.get(&clean_name(name).to_lowercase()))
        {
            return (p.name.clone(), p.email.clone());
        }
        if lower.ends_with(&format!("@{PSEUDO_DOMAIN}")) {
            return (name.to_string(), email.to_string());
        }
        let anon = self.anon_email(if lower.is_empty() { name } else { &lower });
        (format!("Developer {}", &anon[5..13]), anon)
    }

    pub fn login(&self, login: &str) -> String {
        if login.is_empty() || prs::is_bot(login) {
            return login.to_string();
        }
        match self.by_login.get(&login.to_lowercase()) {
            Some(p) => p.login.clone(),
            None => format!(
                "anon-{:08x}",
                fnv(login.to_lowercase().as_bytes(), self.seed) as u32
            ),
        }
    }

    pub fn person(&self, p: &prs::Person) -> prs::Person {
        if p.login.is_empty() && p.name.is_empty() && p.email.is_empty() {
            return p.clone();
        }
        let known = self
            .by_login
            .get(&p.login.to_lowercase())
            .or_else(|| self.by_email.get(&p.email.to_lowercase()))
            .or_else(|| self.by_name.get(&clean_name(&p.name).to_lowercase()));
        match known {
            Some(k) => prs::Person {
                login: k.login.clone(),
                name: k.name.clone(),
                email: if p.email.is_empty() {
                    String::new()
                } else {
                    k.email.clone()
                },
            },
            None if prs::is_bot(&p.login) => p.clone(),
            None => {
                let login = self.login(if p.login.is_empty() {
                    &p.name
                } else {
                    &p.login
                });
                prs::Person {
                    name: format!("Developer {}", &login[5..]),
                    email: if p.email.is_empty() {
                        String::new()
                    } else {
                        format!("{login}@{PSEUDO_DOMAIN}")
                    },
                    login,
                }
            }
        }
    }

    /// Replaces known aliases in raw bytes. `None` when nothing matched.
    pub fn replace_aliases(&self, data: &[u8], counts: &mut Counts) -> Option<Vec<u8>> {
        let ac = self.ac.as_ref()?;
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
        let mut out: Vec<u8> = Vec::new();
        let mut last = 0;
        let mut hits = 0;
        for m in ac.find_iter(data) {
            let (kind, target) = &self.targets[m.pattern().as_usize()];
            let before = m.start().checked_sub(1).map(|i| data[i]);
            let after = data.get(m.end()).copied();
            let after2 = data.get(m.end() + 1).copied();
            let ok = match kind {
                Alias::Email => {
                    !before.is_some_and(|b| word(b) || matches!(b, b'.' | b'+' | b'-' | b'%'))
                        && !after.is_some_and(|b| word(b) || b == b'-')
                        && !(after == Some(b'.') && after2.is_some_and(word))
                }
                Alias::Name => !before.is_some_and(word) && !after.is_some_and(word),
                Alias::Login => {
                    !before.is_some_and(|b| word(b) || b == b'.')
                        && !after.is_some_and(|b| word(b) || b == b'-')
                        && !(after == Some(b'.') && after2.is_some_and(word))
                }
            };
            if !ok {
                continue;
            }
            out.extend_from_slice(&data[last..m.start()]);
            out.extend_from_slice(target.as_bytes());
            last = m.end();
            hits += 1;
        }
        if hits == 0 {
            return None;
        }
        out.extend_from_slice(&data[last..]);
        counts.add("alias", hits);
        Some(out)
    }

    /// Aliases first, then the generic detectors on what is left. `None` when nothing changed.
    pub fn scrub_text(&self, data: &[u8], counts: &mut Counts) -> Option<Vec<u8>> {
        match self.replace_literals(data, counts) {
            Some(first) => Some(self.scrub_rest(&first, counts).unwrap_or(first)),
            None => self.scrub_rest(data, counts),
        }
    }

    fn scrub_rest(&self, data: &[u8], counts: &mut Counts) -> Option<Vec<u8>> {
        let replaced = self.replace_aliases(data, counts);
        let current: &[u8] = replaced.as_deref().unwrap_or(data);
        match std::str::from_utf8(current) {
            Ok(text) => match crate::pii::redact(text, counts, &|e| self.anon_email(e)) {
                Some(new) => Some(new.into_bytes()),
                None => replaced,
            },
            // Not UTF-8 (Latin-1, Windows-1251 and the like): every byte is taken as one character,
            // which keeps addresses, digits and keys readable, and is written back byte for byte.
            Err(_) => {
                let text: String = current.iter().map(|&b| b as char).collect();
                match crate::pii::redact(&text, counts, &|e| self.anon_email(e)) {
                    Some(new) if new.chars().all(|c| (c as u32) < 256) => {
                        Some(new.chars().map(|c| c as u8).collect())
                    }
                    _ => replaced,
                }
            }
        }
    }

    pub fn scrub_str(&self, text: &str, counts: &mut Counts) -> String {
        match self.scrub_text(text.as_bytes(), counts) {
            Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            None => text.to_string(),
        }
    }

    /// every real address and distinctive name that must not survive, for the final check
    pub fn forbidden(&self) -> Vec<String> {
        let mut all: Vec<String> = self.by_email.keys().cloned().collect();
        all.sort();
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_secrets() {
        let mut r = Replacer::new(&Registry::default());
        assert!(!r.has_literals());
        r.set_literals(&["Zx81-very-secret".to_string(), "short".to_string()]);
        assert!(r.has_literals());
        let mut c = Counts::default();
        // binary data: the value goes all the same, the rest is untouched
        let data = b"\x00\x01key=Zx81-very-secret\x00short\xff";
        let out = r.replace_literals(data, &mut c).unwrap();
        assert_eq!(out, b"\x00\x01key=REDACTED\x00short\xff");
        assert_eq!(c.get("secret"), 1);
        assert_eq!(r.literal_hits(data), 1);
        assert_eq!(r.literal_hits(&out), 0);
        assert_eq!(r.literal_stream_hits(&data[..]).unwrap(), 1);
    }

    fn sight(name: &str, email: &str, login: &str, commits: u64) -> Sighting {
        Sighting {
            names: vec![name.into()],
            emails: vec![email.into()],
            logins: vec![login.into()],
            commits,
            ..Default::default()
        }
    }

    fn registry() -> Registry {
        let mut r = Registry::default();
        r.absorb(
            vec![
                sight("Ivan Petrov", "ivan@corp.ua", "", 10),
                sight("ivan", "Ivan@Corp.ua", "", 2),
                sight("Ivan Petrov", "ipetrov@gmail.com", "", 1),
                sight("", "77+ipetrov@users.noreply.github.com", "", 1),
                sight("Олена Коваль", "olena@corp.ua", "", 5),
                sight("Olena K", "", "olena", 0),
                sight(
                    "dependabot[bot]",
                    "49699333+dependabot[bot]@users.noreply.github.com",
                    "",
                    3,
                ),
                sight("Petro Other", "petro@corp.ua", "", 4),
                sight("Anna One", "github@anna.dev", "", 2),
                sight("Bohdan Two", "github@bohdan.me", "", 1),
                sight("ci-bot", "petro@corp.ua", "", 1),
            ],
            true,
        );
        r
    }

    #[test]
    fn merges_aliases() {
        let r = registry();
        assert_eq!(r.persons.len(), 6, "{:#?}", r.persons);
        // a shared mailbox name on private domains does not make one person
        assert!(
            r.persons
                .iter()
                .any(|p| p.emails.len() == 1 && p.emails.contains("github@anna.dev"))
        );
        // a person who once committed under a bot's name stays a person
        let petro = r
            .persons
            .iter()
            .find(|p| p.emails.contains("petro@corp.ua"))
            .unwrap();
        assert!(petro.kind == "human" && !petro.keep && petro.names.contains("ci-bot"));
        let ivan = &r.persons[0];
        assert_eq!(ivan.commits, 14);
        assert_eq!(ivan.emails.len(), 3);
        assert!(ivan.logins.contains("ipetrov"));
        assert_eq!(ivan.pseudonym.name, "Developer 001");
        let olena = r
            .persons
            .iter()
            .find(|p| p.emails.contains("olena@corp.ua"))
            .unwrap();
        assert!(olena.logins.contains("olena") && olena.names.contains("Olena K"));
        let bot = r.persons.iter().find(|p| p.kind == "bot").unwrap();
        assert!(bot.keep);
    }

    #[test]
    fn registry_is_stable() {
        let mut r = registry();
        let before: Vec<(u32, Pseudonym)> = r
            .persons
            .iter()
            .map(|p| (p.id, p.pseudonym.clone()))
            .collect();
        r.absorb(
            vec![
                sight("New Person", "new@corp.ua", "", 99),
                sight("I. Petrov", "ivan@corp.ua", "", 1),
            ],
            true,
        );
        for (id, pseudo) in before {
            assert_eq!(
                r.persons.iter().find(|p| p.id == id).unwrap().pseudonym,
                pseudo
            );
        }
        assert_eq!(r.persons.last().unwrap().id, 7);
        assert!(r.persons[0].names.contains("I. Petrov"));
    }

    #[test]
    fn scrubs_text_that_is_not_utf8() {
        let r = registry();
        let rep = Replacer::new(&r);
        let mut c = Counts::default();
        // Windows-1251 bytes around an address nobody in the registry owns
        let mut data = vec![0xcf, 0xee, 0xf7, 0xf2, 0xe0, b':', b' '];
        data.extend_from_slice(b"unknown@corp.ua");
        data.extend_from_slice(&[b' ', 0xe8, b'\n']);
        assert!(std::str::from_utf8(&data).is_err());
        let out = rep.scrub_text(&data, &mut c).expect("rewritten");
        assert_eq!(c.get("email"), 1);
        assert!(out.starts_with(&[
            0xcf, 0xee, 0xf7, 0xf2, 0xe0, b':', b' ', b'a', b'n', b'o', b'n', b'-'
        ]));
        assert!(out.ends_with(&[b' ', 0xe8, b'\n']));
        assert!(!out.windows(7).any(|w| w == b"unknown"));
    }

    #[test]
    fn replaces() {
        let r = registry();
        let rep = Replacer::new(&r);
        let mut c = Counts::default();
        let text = "Author: Ivan Petrov <IVAN@corp.ua>, cc @ipetrov and unknown@corp.ua; Олена Коваль; NotIvan Petrovich\n";
        let out = rep.scrub_str(text, &mut c);
        assert!(
            out.starts_with("Author: Developer 001 <dev001@example.invalid>, cc @dev001 and anon-"),
            "{out}"
        );
        assert!(out.contains("; Developer 002; NotIvan Petrovich"), "{out}");
        assert_eq!(c.get("alias"), 4);
        assert_eq!(c.get("email"), 1);
        assert_eq!(
            rep.ident("whoever", "ivan@corp.ua"),
            ("Developer 001".into(), "dev001@example.invalid".into())
        );
        assert_eq!(
            rep.ident(
                "dependabot[bot]",
                "49699333+dependabot[bot]@users.noreply.github.com"
            )
            .0,
            "dependabot[bot]"
        );
        let (name, email) = rep.ident("Stranger", "s@x.io");
        assert!(
            name.starts_with("Developer ") && email.starts_with("anon-") && !email.contains("x.io")
        );
        // an address is not rewritten inside a longer one
        assert_eq!(
            rep.replace_aliases(b"xivan@corp.ua ivan@corp.ua.org", &mut c),
            None
        );
    }
}
