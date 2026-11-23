//! The CODE METRICS sheet: one row per project group, as Markdown and CSV, with per-repository
//! and per-PR detail next to it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;

use crate::gitx::{self, RepoDir};
use crate::loc::{self, TreeStats};
use crate::prs::{self, Level, Scored};

#[derive(Default, Clone, Debug)]
pub struct RepoMetrics {
    pub rel: String,
    pub group: String,
    pub category: String,
    pub language: String,
    pub languages: BTreeMap<String, u64>,
    pub loc: u64,
    pub test_loc: u64,
    pub comment_loc: u64,
    pub source_files: u64,
    pub untested_files: u64,
    pub functions: u64,
    pub classes: u64,
    pub commits: u64,
    pub prs: u64,
    pub merged: u64,
    /// merged PRs whose diff is known
    pub scored: u64,
    pub pr_loc: u64,
    pub simple: u64,
    pub standard: u64,
    pub rich: u64,
    pub pr_source: String,
    pub sample: String,
    pub reference: String,
    /// branch whose tree was measured, and the default branch
    pub branch: String,
    pub default_branch: String,
    pub systems: BTreeSet<String>,
    pub error: String,
    pub pr_rows: Vec<Scored>,
}

fn pct(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| (1000.0 * part as f64 / whole as f64).round() / 10.0)
}

fn has(paths: &[String], test: impl Fn(&str, &str) -> bool) -> bool {
    paths
        .iter()
        .any(|p| test(&p.to_lowercase(), &loc::file_name(p).to_lowercase()))
}

pub fn category(stats: &TreeStats) -> String {
    let p = &stats.paths;
    let lang = stats.primary_language.as_str();
    let manifest = |name: &str| {
        stats
            .manifests
            .iter()
            .filter(|(k, _)| loc::file_name(k) == name)
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let package = manifest("package.json");
    let flutter = has(p, |_, n| n == "pubspec.yaml");
    let react_native = package.contains("\"react-native\"") || package.contains("\"expo\"");
    let android = has(p, |_, n| n == "androidmanifest.xml");
    let ios = has(p, |f, n| {
        n == "podfile" || n == "info.plist" || f.contains(".xcodeproj/")
    });
    if flutter
        || react_native
        || ((android || ios) && matches!(lang, "KOTLIN" | "JAVA" | "SWIFT" | "OBJECTIVEC" | "DART"))
    {
        return "Mobile app".into();
    }
    let total: u64 = stats.languages.values().sum();
    let share = |names: &[&str]| -> f64 {
        if total == 0 {
            return 0.0;
        }
        stats
            .languages
            .iter()
            .filter(|(k, _)| names.contains(&k.as_str()))
            .map(|(_, v)| *v)
            .sum::<u64>() as f64
            / total as f64
    };
    let infra_files = has(p, |f, n| {
        n.ends_with(".tf")
            || n == "chart.yaml"
            || f.contains("/playbooks/")
            || f.contains("/roles/")
            || n == "helmfile.yaml"
            || n == "kustomization.yaml"
    });
    if (infra_files && stats.code_loc < 3000)
        || share(&["HCL"]) > 0.5
        || (lang == "BASH" && has(p, |_, n| n.starts_with("dockerfile")))
        || lang == "HCL"
    {
        return "Infrastructure / DevOps".into();
    }
    if has(p, |_, n| n == "dbt_project.yml")
        || share(&["SQL", "PL/SQL", "TSQL"]) > 0.6
        || has(p, |f, _| f.contains("/dags/"))
    {
        return "Data / analytics".into();
    }
    let frontend = [
        "\"react\"",
        "\"vue\"",
        "\"@angular/core\"",
        "\"svelte\"",
        "\"next\"",
        "\"nuxt\"",
        "\"solid-js\"",
        "\"preact\"",
    ]
    .iter()
    .any(|d| package.contains(d))
        || (lang == "HTML" && !package.is_empty());
    let server_js = [
        "\"express\"",
        "\"@nestjs/core\"",
        "\"fastify\"",
        "\"koa\"",
        "\"hapi\"",
        "\"@hapi/hapi\"",
        "\"apollo-server\"",
    ]
    .iter()
    .any(|d| package.contains(d));
    let backend_lang = matches!(
        lang,
        "GO" | "RUST"
            | "PYTHON"
            | "JAVA"
            | "KOTLIN"
            | "PHP"
            | "RUBY"
            | "CSHARP"
            | "SCALA"
            | "ELIXIR"
    );
    let web_backend = backend_lang
        && has(p, |f, n| {
            matches!(
                n,
                "manage.py"
                    | "artisan"
                    | "config.ru"
                    | "wsgi.py"
                    | "asgi.py"
                    | "openapi.yaml"
                    | "openapi.yml"
                    | "swagger.yaml"
                    | "swagger.json"
            ) || f.contains("/controllers/")
                || f.contains("/handlers/")
                || f.contains("/routes/")
                || f.contains("/api/")
                || n.ends_with("controller.java")
                || n.ends_with("controller.kt")
                || n.ends_with("controller.cs")
                || n.ends_with(".proto")
        });
    match (frontend, server_js || web_backend) {
        (true, true) => "Full stack web".into(),
        (true, false) => "Web frontend".into(),
        (false, true) => "Backend service / API".into(),
        (false, false) => {
            let library = has(p, |_, n| {
                matches!(
                    n,
                    "setup.py" | "setup.cfg" | ".npmignore" | "cargo.toml" | "pubspec.yaml"
                ) || n.ends_with(".gemspec")
                    || n.ends_with(".podspec")
                    || n.ends_with(".nuspec")
            }) || package.contains("\"main\"")
                && !package.contains("\"private\": true");
            if has(p, |f, n| {
                f.contains("/cmd/") || n == "main.go" || n == "main.rs" || n == "__main__.py"
            }) && !library
            {
                "CLI / tooling".into()
            } else if library {
                "Library / SDK".into()
            } else if backend_lang {
                "Backend service / API".into()
            } else if matches!(lang, "JAVASCRIPT" | "TYPESCRIPT" | "HTML") {
                "Web frontend".into()
            } else if lang.is_empty() {
                "Docs / configuration".into()
            } else {
                "Other".into()
            }
        }
    }
}

/// what makes the project runnable on its own
fn sample(paths: &[String]) -> String {
    let root = |names: &[&str]| {
        paths
            .iter()
            .any(|p| !p.contains('/') && names.contains(&p.to_lowercase().as_str()))
    };
    let mut hints = Vec::new();
    for (label, names) in [
        (
            "docker-compose",
            &[
                "docker-compose.yml",
                "docker-compose.yaml",
                "compose.yml",
                "compose.yaml",
            ][..],
        ),
        ("Dockerfile", &["dockerfile"]),
        ("Makefile", &["makefile", "justfile", "taskfile.yml"]),
        ("package.json", &["package.json"]),
        (
            "build manifest",
            &[
                "go.mod",
                "cargo.toml",
                "pom.xml",
                "build.gradle",
                "build.gradle.kts",
                "pubspec.yaml",
                "composer.json",
                "pyproject.toml",
                "requirements.txt",
                "gemfile",
                "mix.exs",
            ],
        ),
    ] {
        if root(names) {
            hints.push(label);
        }
    }
    let readme = paths
        .iter()
        .any(|p| !p.contains('/') && p.to_lowercase().starts_with("readme"));
    match (hints.is_empty(), readme) {
        (true, _) => "no build entry point found".into(),
        (false, true) => format!("runnable: {}; README", hints.join(", ")),
        (false, false) => format!("runnable: {}; no README", hints.join(", ")),
    }
}

static SYSTEM_HOSTS: [(&str, &str); 22] = [
    ("atlassian.net/browse", "Jira"),
    ("atlassian.net/wiki", "Confluence"),
    ("jira.", "Jira"),
    ("confluence.", "Confluence"),
    ("notion.so", "Notion"),
    ("linear.app", "Linear"),
    ("slack.com", "Slack"),
    ("trello.com", "Trello"),
    ("asana.com", "Asana"),
    ("sentry.io", "Sentry"),
    ("figma.com", "Figma"),
    ("youtrack", "YouTrack"),
    ("clickup.com", "ClickUp"),
    ("docs.google.com", "Google Docs"),
    ("miro.com", "Miro"),
    ("redmine", "Redmine"),
    ("monday.com", "monday.com"),
    ("app.shortcut.com", "Shortcut"),
    ("dev.azure.com", "Azure DevOps"),
    ("zendesk.com", "Zendesk"),
    ("grafana", "Grafana"),
    ("datadoghq", "Datadog"),
];
static TRACKER_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([A-Z][A-Z0-9]{1,9})-\d+\b").unwrap());

const KEY_MARK: &str = "key:";

/// the systems of a row as text: named tools, then the issue key prefixes seen in messages
fn systems_text(systems: &BTreeSet<String>) -> String {
    let mut named: Vec<String> = systems
        .iter()
        .filter(|s| !s.starts_with(KEY_MARK))
        .cloned()
        .collect();
    let keys: Vec<&str> = systems
        .iter()
        .filter_map(|s| s.strip_prefix(KEY_MARK))
        .collect();
    if !keys.is_empty() {
        let more = if keys.len() > 8 {
            format!(" and {} more", keys.len() - 8)
        } else {
            String::new()
        };
        named.push(format!(
            "issue tracker keys ({}{more})",
            keys[..keys.len().min(8)].join(", ")
        ));
    }
    named.join(", ")
}

fn systems(paths: &[String], texts: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let lower = texts.to_lowercase();
    for (needle, name) in SYSTEM_HOSTS {
        if lower.contains(needle) {
            found.insert(name.to_string());
        }
    }
    let mut keys: BTreeMap<&str, u32> = BTreeMap::new();
    for c in TRACKER_KEY.captures_iter(texts) {
        let prefix = c.get(1).unwrap().as_str();
        if ![
            "UTF", "ISO", "SHA", "CVE", "COVID", "HTTP", "RFC", "TLS", "AES", "MD", "ES", "PEP",
            "X", "IEEE", "UTC", "GMT", "HS", "RS", "EC", "ED", "VERSION", "RELEASE", "BUILD", "V",
            "RC", "BETA", "ALPHA", "API", "IOS", "JDK", "JAVA", "PYTHON",
        ]
        .contains(&prefix)
        {
            *keys.entry(prefix).or_default() += 1;
        }
    }
    // kept apart as `key:ABC` so that a group can list the keys of all its repositories once
    for (prefix, _) in keys.iter().filter(|(_, n)| **n >= 5).take(6) {
        found.insert(format!("{KEY_MARK}{prefix}"));
    }
    for (test, name) in [
        (".gitlab-ci.yml", "GitLab CI"),
        (".github/workflows/", "GitHub Actions"),
        ("jenkinsfile", "Jenkins"),
        ("bitbucket-pipelines.yml", "Bitbucket Pipelines"),
        (".circleci/", "CircleCI"),
        ("sonar-project.properties", "SonarQube"),
        (".sentryclirc", "Sentry"),
    ] {
        if paths.iter().any(|p| {
            p.to_lowercase().starts_with(test) || p.to_lowercase().contains(&format!("/{test}"))
        }) {
            found.insert(name.to_string());
        }
    }
    found
}

pub fn group_of(rel: &str, depth: usize, root_name: &str) -> String {
    let parts: Vec<&str> = rel.split('/').collect();
    let parents = &parts[..parts.len() - 1];
    if parents.is_empty() || depth == 0 {
        return root_name.to_string();
    }
    parents[..depth.min(parents.len())].join("/")
}

/// `newest`: measure the tree of the branch with the newest commit when the default branch
/// lags behind it, instead of HEAD.
pub fn analyze(repo: &RepoDir, group: String, newest: bool) -> RepoMetrics {
    let mut m = RepoMetrics {
        rel: repo.rel.clone(),
        group,
        reference: gitx::origin_url(&repo.path),
        ..Default::default()
    };
    let dir = &repo.path;
    m.commits = gitx::text(dir, &["rev-list", "--all", "--count"])
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let Some(head) = gitx::head_rev(dir).filter(|_| m.commits > 0) else {
        m.error = "empty repository".into();
        return m;
    };
    m.default_branch = gitx::default_branch(dir, &head);
    let rev = match gitx::newest_branch(dir, &head).filter(|_| newest) {
        Some((r, name)) => {
            m.branch = name;
            r
        }
        None => {
            m.branch = m.default_branch.clone();
            head
        }
    };
    let stats = match loc::analyze_tree(dir, &rev) {
        Ok(s) => s,
        Err(e) => {
            m.error = format!("{e:#}");
            return m;
        }
    };
    m.category = category(&stats);
    m.sample = sample(&stats.paths);
    m.language = stats.primary_language.clone();
    m.loc = stats.code_loc;
    m.test_loc = stats.test_loc;
    m.comment_loc = stats.comment_loc;
    m.source_files = stats.source_files;
    m.untested_files = stats.untested_files;
    m.functions = stats.functions;
    m.classes = stats.classes;

    let file = match prs::load(repo) {
        Some(f) => f,
        None => prs::from_git_log(dir).unwrap_or_default(),
    };
    m.pr_source = if file.source == "git-log" {
        "merge commits".into()
    } else {
        format!("{} API", file.source)
    };
    m.pr_rows = prs::score(dir, &file);
    m.prs = m.pr_rows.len() as u64;
    for pr in &m.pr_rows {
        if pr.state != "merged" {
            continue;
        }
        m.merged += 1;
        if pr.diff == "none" {
            continue;
        }
        m.scored += 1;
        m.pr_loc += pr.lines as u64;
        match pr.level {
            Level::Simple => m.simple += 1,
            Level::Standard => m.standard += 1,
            Level::Rich => m.rich += 1,
        }
    }
    let mut texts = gitx::run(dir, &["log", "--all", "-n", "5000", "--format=%s%n%b"])
        .map(|o| gitx::lossy(&o))
        .unwrap_or_default();
    for pr in &file.prs {
        texts.push_str(&pr.title);
        texts.push('\n');
        texts.push_str(&pr.body);
        texts.push('\n');
    }
    m.systems = systems(&stats.paths, &texts);
    m.languages = stats.languages;
    m
}

/// rows of one group, or of everything, summed
pub fn total(name: &str, rows: &[&RepoMetrics]) -> RepoMetrics {
    let mut t = RepoMetrics {
        rel: name.to_string(),
        group: name.to_string(),
        ..Default::default()
    };
    let mut categories: BTreeMap<&str, u64> = BTreeMap::new();
    let mut samples = 0;
    for r in rows {
        t.loc += r.loc;
        t.test_loc += r.test_loc;
        t.comment_loc += r.comment_loc;
        t.source_files += r.source_files;
        t.untested_files += r.untested_files;
        t.functions += r.functions;
        t.classes += r.classes;
        t.commits += r.commits;
        t.prs += r.prs;
        t.merged += r.merged;
        t.scored += r.scored;
        t.pr_loc += r.pr_loc;
        t.simple += r.simple;
        t.standard += r.standard;
        t.rich += r.rich;
        t.systems.extend(r.systems.iter().cloned());
        for (k, v) in &r.languages {
            *t.languages.entry(k.clone()).or_default() += v;
        }
        if !r.category.is_empty() {
            *categories.entry(&r.category).or_default() += r.loc.max(1);
        }
        samples += r.sample.starts_with("runnable") as usize;
    }
    t.language = loc::pick_language(&t.languages);
    // the category of the repositories written in the group's language, when there are any
    let mut matching: BTreeMap<&str, u64> = BTreeMap::new();
    for r in rows
        .iter()
        .filter(|r| !r.category.is_empty() && r.language == t.language)
    {
        *matching.entry(&r.category).or_default() += r.loc.max(1);
    }
    let pick = if matching.is_empty() {
        &categories
    } else {
        &matching
    };
    t.category = pick
        .iter()
        .max_by_key(|(_, v)| **v)
        .map(|(k, _)| k.to_string())
        .unwrap_or_default();
    t.sample = format!("{samples} of {} repos have a build entry point", rows.len());
    t
}

pub const HEADER: [&str; 21] = [
    "Project Name",
    "Category",
    "Primary Coding Language",
    "Total LoC",
    "# of Repos",
    "# of PRs",
    "# of Merged PRs",
    "Avg LoC per PR",
    "% Simple PRs",
    "% Standard PRs",
    "% Rich PRs",
    "# of Commits",
    "# of Functions",
    "# of Classes",
    "% Test-to-Code Ratio",
    "% Untested Files",
    "Comment Ratio",
    "Sample code",
    "References",
    "Business systems",
    "Price",
];

fn num(v: Option<f64>) -> String {
    v.map(|v| format!("{v:.1}")).unwrap_or_default()
}

pub fn cells(m: &RepoMetrics, repos: usize) -> Vec<String> {
    vec![
        m.rel.clone(),
        m.category.clone(),
        m.language.clone(),
        m.loc.to_string(),
        repos.to_string(),
        m.prs.to_string(),
        m.merged.to_string(),
        num((m.scored > 0).then(|| (10.0 * m.pr_loc as f64 / m.scored as f64).round() / 10.0)),
        num(pct(m.simple, m.scored)),
        num(pct(m.standard, m.scored)),
        num(pct(m.rich, m.scored)),
        m.commits.to_string(),
        m.functions.to_string(),
        m.classes.to_string(),
        num(pct(m.test_loc, m.loc)),
        num(pct(m.untested_files, m.source_files)),
        num(pct(m.comment_loc, m.loc)),
        m.sample.clone(),
        m.reference.clone(),
        systems_text(&m.systems),
        String::new(),
    ]
}

fn md_row(cells: &[String]) -> String {
    let escaped: Vec<String> = cells
        .iter()
        .map(|c| c.replace('|', "\\|").replace('\n', " "))
        .collect();
    format!("| {} |\n", escaped.join(" | "))
}

fn md_table(
    header: &[&str],
    rows: &[Vec<String>],
    numeric_from: usize,
    numeric_to: usize,
) -> String {
    let mut out = md_row(&header.iter().map(|h| h.to_string()).collect::<Vec<_>>());
    let align: Vec<String> = (0..header.len())
        .map(|i| {
            if (numeric_from..numeric_to).contains(&i) {
                "---:".to_string()
            } else {
                "---".to_string()
            }
        })
        .collect();
    out.push_str(&md_row(&align));
    for r in rows {
        out.push_str(&md_row(r));
    }
    out
}

pub fn today() -> String {
    // civil date from the unix time (days since 1970-01-01), UTC
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86400) as i64;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + (m <= 2) as i64)
}

pub fn write_reports(out: &Path, rows: &[RepoMetrics], scanned: &str) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let mut groups: BTreeMap<&str, Vec<&RepoMetrics>> = BTreeMap::new();
    for r in rows {
        groups.entry(&r.group).or_default().push(r);
    }
    let group_rows: Vec<(RepoMetrics, usize)> = groups
        .iter()
        .map(|(name, members)| (total(name, members), members.len()))
        .collect();
    let everything = total("Total", &rows.iter().collect::<Vec<_>>());

    let mut csv = csv::Writer::from_path(out.join("metrics.csv"))?;
    csv.write_record(HEADER)?;
    for (g, n) in &group_rows {
        csv.write_record(cells(g, *n))?;
    }
    csv.write_record(cells(&everything, rows.len()))?;
    csv.flush()?;

    let mut csv = csv::Writer::from_path(out.join("repos.csv"))?;
    let mut header: Vec<&str> = vec!["Group"];
    header.extend(HEADER);
    header.extend([
        "Code LoC in tests",
        "PR source",
        "Merged PRs classified",
        "Branch measured",
        "Default branch",
        "Note",
    ]);
    csv.write_record(&header)?;
    for r in rows {
        let mut c = vec![r.group.clone()];
        c.extend(cells(r, 1));
        c.extend([
            r.test_loc.to_string(),
            r.pr_source.clone(),
            r.scored.to_string(),
            r.branch.clone(),
            r.default_branch.clone(),
            r.error.clone(),
        ]);
        csv.write_record(c)?;
    }
    csv.flush()?;

    let mut csv = csv::Writer::from_path(out.join("prs.csv"))?;
    csv.write_record([
        "repo",
        "pr",
        "state",
        "level",
        "files",
        "lines_changed",
        "touches_tests",
        "discussion_comments",
        "linked_issues",
        "diff_source",
    ])?;
    for r in rows {
        for p in &r.pr_rows {
            csv.write_record([
                r.rel.clone(),
                p.id.clone(),
                p.state.clone(),
                if p.state == "merged" && p.diff != "none" {
                    p.level.as_str().to_string()
                } else {
                    String::new()
                },
                p.files.to_string(),
                p.lines.to_string(),
                p.touches_tests.to_string(),
                p.discussion.map(|d| d.to_string()).unwrap_or_default(),
                p.linked_issues.to_string(),
                p.diff.to_string(),
            ])?;
        }
    }
    csv.flush()?;

    let api = rows.iter().filter(|r| r.pr_source.ends_with("API")).count();
    let mut md = format!(
        "# Code metrics\n\nGenerated {} from `{scanned}`: {} repositories in {} groups.\n\n## CODE METRICS\n\n",
        today(),
        rows.len(),
        groups.len()
    );
    let mut table: Vec<Vec<String>> = group_rows.iter().map(|(g, n)| cells(g, *n)).collect();
    let mut last = cells(&everything, rows.len());
    last[0] = "**Total**".into();
    table.push(last);
    md.push_str(&md_table(&HEADER, &table, 3, 17));
    md.push_str("\n## Repositories\n\n");
    let detail_header = [
        "Repository",
        "Category",
        "Language",
        "LoC",
        "PRs",
        "Merged",
        "Avg LoC/PR",
        "% Simple",
        "% Standard",
        "% Rich",
        "Commits",
        "Functions",
        "Classes",
        "% Test/Code",
        "% Untested",
        "Comment ratio",
        "PR source",
    ];
    let detail: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let c = cells(r, 1);
            let mut row: Vec<String> = [0usize, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
                .iter()
                .map(|i| c[*i].clone())
                .collect();
            row.push(if r.error.is_empty() {
                r.pr_source.clone()
            } else {
                r.error.clone()
            });
            row
        })
        .collect();
    md.push_str(&md_table(&detail_header, &detail, 3, 16));
    md.push_str(&format!(
        "\n## How the numbers are made\n\n\
- **Total LoC**: code lines counted by tokei at the tip of the branch with the newest commits: the default branch, unless another branch (often `release/*` or `develop`) has commits the default branch does not; `repos.csv` names the branch measured. Tests, functions, classes and comments are taken from the same tree. Blank lines and comments are not counted. Tests, lock files, minified and generated files, and vendored directories ({}) are left out, as are data and prose formats (JSON, YAML, Markdown, XML, TOML, SVG).\n\
- **Primary Coding Language**: the language with the most code lines, as a portal token. Stylesheets and C/C++ headers never win; markup, SQL and shell win only when nothing else is there.\n\
- **# of PRs / Merged PRs**: from the hosting API when `codepilot prs` was run ({api} of {} repositories here), otherwise merged PRs recovered from merge and squash commit messages.\n\
- **Avg LoC per PR**: added plus removed code lines of a merged PR (the same file rules as Total LoC), taken from the commits in the clone.\n\
- **Simple**: 1-2 files and no discussion. **Rich**: a linked issue and substantive review comments (two or more remarks by other people, or one longer than 200 characters). **Standard**: everything else. Without API data reviews are unknown: up to 2 files and no tests is simple, a linked issue with more than 10 files stands in for rich.\n\
- **# of Functions / Classes**: declarations counted with per-language line patterns in non-test code. An estimate, not a parser.\n\
- **% Test-to-Code Ratio**: code lines in test files divided by code lines elsewhere. **% Untested Files**: source files with no test file named after them. **Comment Ratio**: comment lines per 100 code lines.\n\
- **Business systems**: tools referenced in commit messages, PR texts and CI files.\n\
- **Category** and **Sample code** are inferred from manifests and build files; review them before sending. **Price** is left empty.\n",
        loc::EXCLUDE_DIRS[..9].join(", "),
        rows.len()
    ));
    std::fs::write(out.join("metrics.md"), md)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups() {
        assert_eq!(group_of("team/api", 1, "root"), "team");
        assert_eq!(group_of("team/core/api", 1, "root"), "team");
        assert_eq!(group_of("team/core/api", 2, "root"), "team/core");
        assert_eq!(group_of("api", 1, "root"), "root");
        assert_eq!(group_of("a/b", 0, "root"), "root");
    }

    #[test]
    fn date_is_iso() {
        let d = today();
        assert_eq!(d.len(), 10);
        assert!(d.starts_with("20"));
    }

    #[test]
    fn finds_systems() {
        let s = systems(
            &[".gitlab-ci.yml".into(), "src/a.rs".into()],
            "PAY-1 PAY-2 PAY-3 PAY-4 PAY-5 see https://corp.slack.com/x UTF-8",
        );
        assert!(s.contains("GitLab CI") && s.contains("Slack"));
        assert_eq!(
            systems_text(&s),
            "GitLab CI, Slack, issue tracker keys (PAY)"
        );
    }
}
