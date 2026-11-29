//! Work against the hosting services: clone / update through gitall, and PR / MR metadata
//! (state, discussion, linked issues, people) through the GitHub, GitLab and Bitbucket APIs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use gitall::config::{Account, Env, ProviderType, load_config, resolve_path};
use gitall::engine::{Action, Ctx, Filter, ListEvent, start_listing};
use gitall::git::{Git, is_cloned};
use gitall::providers::{MAX_PAGE_SIZE, http_client};
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::gitx::{self, RepoDir};
use crate::prs::{self, Person, PrFile, PrMeta};

pub struct Common {
    pub env: Option<String>,
    pub root: Option<String>,
    pub account: Vec<String>,
    pub jobs: Option<usize>,
    pub skip_archived: bool,
    pub skip_forks: bool,
    pub dry_run: bool,
    pub prefixes: Vec<String>,
}

pub struct Bitbucket {
    pub workspaces: Vec<String>,
    pub email: String,
    pub token: String,
    pub root: PathBuf,
}

impl Bitbucket {
    fn basic(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", self.email, self.token))
    }
}

pub struct Remote {
    pub ctx: Arc<Ctx>,
    pub bitbucket: Option<Bitbucket>,
}

/// Settings come from the same place as gitall's: the environment, `./.env` (GITALL_* only) and
/// the file named with `-e`. Must run before the async runtime starts: it sets process variables.
pub fn context(common: &Common) -> Result<Remote> {
    let mut env = Env::from_process();
    let default = Path::new(".env");
    if default.is_file() {
        env.load_file(default, false)?;
    }
    if let Some(file) = &common.env {
        env.load_file(&resolve_path(file), true)?;
    }
    for (key, value) in env.child_env() {
        // SAFETY: called from `main` before the runtime starts: no other threads exist yet
        unsafe { std::env::set_var(key, value) };
    }
    let var = |key: &str| env.get(key).map(str::trim).filter(|v| !v.is_empty());
    let workspaces: Vec<String> = var("GITALL_BITBUCKET_WORKSPACES")
        .unwrap_or("")
        .split([',', ' '])
        .filter(|s| !s.is_empty())
        .map(|w| {
            w.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(w)
                .to_string()
        })
        .collect();
    let has_accounts = var("GITALL_ACCOUNTS").is_some();
    let (mut root, mut accounts, jobs, retries) = if has_accounts || workspaces.is_empty() {
        let config = load_config(&env)?;
        (config.root, config.accounts, config.jobs, config.retries)
    } else {
        (
            resolve_path(var("GITALL_ROOT").unwrap_or(".")),
            Vec::new(),
            8,
            None,
        )
    };
    if let Some(r) = &common.root {
        root = resolve_path(r);
        for a in &mut accounts {
            a.root = root.join(&a.dir);
        }
    }
    let wanted: Vec<String> = common.account.iter().map(|a| a.to_lowercase()).collect();
    if !wanted.is_empty() {
        accounts.retain(|a| wanted.contains(&a.name.to_lowercase()));
    }
    let bitbucket = if workspaces.is_empty()
        || !(wanted.is_empty() || wanted.iter().any(|w| w == "bitbucket"))
    {
        None
    } else {
        Some(Bitbucket {
            workspaces,
            email: var("GITALL_BITBUCKET_EMAIL")
                .ok_or_else(|| anyhow!("GITALL_BITBUCKET_EMAIL is required"))?
                .to_string(),
            token: var("GITALL_BITBUCKET_TOKEN")
                .ok_or_else(|| anyhow!("GITALL_BITBUCKET_TOKEN is required"))?
                .to_string(),
            root: root.join("bitbucket.org"),
        })
    };
    if accounts.is_empty() && bitbucket.is_none() {
        bail!("no accounts match: {}", common.account.join(", "));
    }
    Ok(Remote {
        ctx: Arc::new(Ctx {
            accounts: accounts.into_iter().map(Arc::new).collect(),
            filter: Filter {
                prefixes: common.prefixes.clone(),
                skip_archived: common.skip_archived,
                skip_forks: common.skip_forks,
            },
            jobs: common.jobs.unwrap_or(jobs).max(1),
            dry_run: common.dry_run,
            git: Git::new(&env, retries.unwrap_or(3)),
            client: http_client()?,
        }),
        bitbucket,
    })
}

/// One API call with retries on network errors, 5xx and rate limiting. Any other response, a
/// client error included, is returned as it is.
pub(crate) async fn send_any(
    build: impl Fn() -> RequestBuilder,
    what: &str,
) -> Result<reqwest::Response> {
    let mut attempt = 0u32;
    loop {
        let (error, wait) = match build().send().await {
            Ok(res) => {
                let status = res.status();
                let limited = status.as_u16() == 403
                    && res
                        .headers()
                        .get("x-ratelimit-remaining")
                        .is_some_and(|v| v.as_bytes() == b"0");
                if !(status.is_server_error() || status.as_u16() == 429 || limited) {
                    return Ok(res);
                }
                let wait = res
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(|s| s.clamp(1, 300));
                (format!("{status}"), wait)
            }
            Err(e) => (format!("{}", e.without_url()), None),
        };
        if attempt >= 4 {
            bail!("{what} -> {error} (failed after {} attempts)", attempt + 1);
        }
        let wait = wait.unwrap_or(4u64 << attempt);
        tokio::time::sleep(Duration::from_secs(wait)).await;
        attempt += 1;
    }
}

/// one API call that must succeed, with the retries of [`send_any`]
pub(crate) async fn send(
    build: impl Fn() -> RequestBuilder,
    what: &str,
) -> Result<reqwest::Response> {
    let res = send_any(build, what).await?;
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    bail!("{what} -> {status}: {}", body_start(res).await)
}

/// the first 300 characters of a response body, for error messages
pub(crate) async fn body_start(res: reqwest::Response) -> String {
    res.text()
        .await
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect()
}

pub(crate) fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// remarks of other people on a PR: (count, total length, who)
struct Discussion {
    author: String,
    count: u32,
    chars: u32,
    people: Vec<Person>,
}

impl Discussion {
    fn new(author: &str) -> Self {
        Self {
            author: author.to_lowercase(),
            count: 0,
            chars: 0,
            people: Vec::new(),
        }
    }

    fn add(&mut self, login: &str, name: &str, body: &str, extra: u32) {
        if login.is_empty() || prs::is_bot(login) {
            return;
        }
        let person = Person {
            login: login.to_string(),
            name: name.to_string(),
            email: String::new(),
        };
        if !self.people.contains(&person) && login.to_lowercase() != self.author {
            self.people.push(person);
        }
        if login.to_lowercase() == self.author {
            return;
        }
        let text = body.trim();
        if !text.is_empty() {
            self.count += 1;
            self.chars += text.chars().count() as u32;
        }
        self.count += extra;
    }
}

const GITHUB_QUERY: &str = r#"query($owner:String!,$name:String!,$after:String){
  repository(owner:$owner,name:$name){
    pullRequests(first:25,after:$after,orderBy:{field:CREATED_AT,direction:ASC}){
      pageInfo{hasNextPage endCursor}
      nodes{
        number title body state headRefName baseRefOid headRefOid changedFiles additions deletions
        mergeCommit{oid}
        author{login ... on User{name}}
        closingIssuesReferences{totalCount}
        comments(first:50){nodes{author{login ... on User{name}} body}}
        reviews(first:50){nodes{author{login ... on User{name}} body comments(first:30){nodes{body}}}}
      }
    }
  }
}"#;

async fn github_prs(client: &Client, account: &Account, full_path: &str) -> Result<Vec<PrMeta>> {
    let endpoint = match account.api_url.strip_suffix("/api/v3") {
        Some(base) => format!("{base}/api/graphql"),
        None => format!("{}/graphql", account.api_url),
    };
    let (owner, name) = full_path
        .split_once('/')
        .ok_or_else(|| anyhow!("unexpected repository path {full_path}"))?;
    let mut after = Value::Null;
    let mut found = Vec::new();
    loop {
        let body = json!({"query": GITHUB_QUERY, "variables": {"owner": owner, "name": name, "after": after}});
        let res = send(
            || {
                client
                    .post(&endpoint)
                    .bearer_auth(&account.token)
                    .json(&body)
            },
            &format!("POST {endpoint} ({full_path})"),
        )
        .await?;
        let reply: Value = res.json().await.context("unexpected GraphQL response")?;
        if let Some(errors) = reply["errors"].as_array().filter(|e| !e.is_empty()) {
            bail!("GraphQL: {}", s(&errors[0]["message"]));
        }
        let page = &reply["data"]["repository"]["pullRequests"];
        for n in page["nodes"].as_array().into_iter().flatten() {
            let author = s(&n["author"]["login"]);
            let mut talk = Discussion::new(&author);
            for c in n["comments"]["nodes"].as_array().into_iter().flatten() {
                talk.add(
                    &s(&c["author"]["login"]),
                    &s(&c["author"]["name"]),
                    &s(&c["body"]),
                    0,
                );
            }
            for r in n["reviews"]["nodes"].as_array().into_iter().flatten() {
                let inline = r["comments"]["nodes"]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice);
                let chars: usize = inline.iter().map(|c| s(&c["body"]).chars().count()).sum();
                let before = talk.chars;
                talk.add(
                    &s(&r["author"]["login"]),
                    &s(&r["author"]["name"]),
                    &s(&r["body"]),
                    inline.len() as u32,
                );
                if talk.chars > before || s(&r["author"]["login"]).to_lowercase() != talk.author {
                    talk.chars += chars as u32;
                }
            }
            let (title, text, branch) = (s(&n["title"]), s(&n["body"]), s(&n["headRefName"]));
            let closing = n["closingIssuesReferences"]["totalCount"]
                .as_u64()
                .unwrap_or(0) as u32;
            found.push(PrMeta {
                id: n["number"].to_string(),
                state: match n["state"].as_str() {
                    Some("MERGED") => "merged",
                    Some("OPEN") => "open",
                    _ => "closed",
                }
                .into(),
                author: Person {
                    login: author,
                    name: s(&n["author"]["name"]),
                    email: String::new(),
                },
                merge_sha: s(&n["mergeCommit"]["oid"]),
                base_sha: s(&n["baseRefOid"]),
                head_sha: s(&n["headRefOid"]),
                discussion: Some(talk.count),
                discussion_chars: talk.chars,
                linked_issues: closing.max(prs::linked_issues(&[&title, &text, &branch])),
                participants: talk.people,
                changed_files: n["changedFiles"].as_u64().map(|v| v as u32),
                lines_changed: Some(
                    (n["additions"].as_u64().unwrap_or(0) + n["deletions"].as_u64().unwrap_or(0))
                        as u32,
                ),
                title,
                body: text,
                source_branch: branch,
            });
        }
        if page["pageInfo"]["hasNextPage"] != true {
            return Ok(found);
        }
        after = page["pageInfo"]["endCursor"].clone();
    }
}

pub(crate) fn encode(path: &str) -> String {
    path.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

async fn gitlab_prs(client: &Client, account: &Account, full_path: &str) -> Result<Vec<PrMeta>> {
    let base = format!(
        "{}/projects/{}/merge_requests",
        account.api_url,
        encode(full_path)
    );
    let get = |url: String| async move {
        let res = send(
            || client.get(&url).header("private-token", &account.token),
            &format!("GET {url}"),
        )
        .await?;
        res.json::<Vec<Value>>()
            .await
            .with_context(|| format!("GET {url}: unexpected response"))
    };
    let mut found = Vec::new();
    for page in 1.. {
        let items = get(format!(
            "{base}?state=all&order_by=created_at&sort=asc&per_page={MAX_PAGE_SIZE}&page={page}"
        ))
        .await?;
        for n in &items {
            let author = s(&n["author"]["username"]);
            let mut talk = Discussion::new(&author);
            if n["user_notes_count"].as_u64().unwrap_or(0) > 0 {
                for note in get(format!(
                    "{base}/{}/notes?per_page={MAX_PAGE_SIZE}",
                    n["iid"]
                ))
                .await?
                {
                    if note["system"] != true {
                        talk.add(
                            &s(&note["author"]["username"]),
                            &s(&note["author"]["name"]),
                            &s(&note["body"]),
                            0,
                        );
                    }
                }
            }
            let merged = n["state"] == "merged";
            let (title, text, branch) =
                (s(&n["title"]), s(&n["description"]), s(&n["source_branch"]));
            let from_issue = prs::is_issue_branch(&branch);
            let merge_sha = [&n["merge_commit_sha"], &n["squash_commit_sha"]]
                .into_iter()
                .map(s)
                .find(|v| !v.is_empty());
            found.push(PrMeta {
                id: n["iid"].to_string(),
                state: match n["state"].as_str() {
                    Some("merged") => "merged",
                    Some("opened") => "open",
                    _ => "closed",
                }
                .into(),
                author: Person {
                    login: author,
                    name: s(&n["author"]["name"]),
                    email: String::new(),
                },
                // a fast-forward merge leaves no merge commit: the head is the best that is known
                merge_sha: merge_sha
                    .unwrap_or_else(|| if merged { s(&n["sha"]) } else { String::new() }),
                head_sha: s(&n["sha"]),
                discussion: Some(talk.count),
                discussion_chars: talk.chars,
                linked_issues: prs::linked_issues(&[&title, &text]).max(from_issue as u32),
                participants: talk.people,
                title,
                body: text,
                source_branch: branch,
                ..Default::default()
            });
        }
        if items.len() < MAX_PAGE_SIZE {
            break;
        }
    }
    Ok(found)
}

async fn bitbucket_pages(client: &Client, bb: &Bitbucket, first: String) -> Result<Vec<Value>> {
    let mut values = Vec::new();
    let mut next = Some(first);
    while let Some(url) = next {
        if !url.starts_with("https://api.bitbucket.org/") {
            bail!("next page link points to another server: {url}");
        }
        let res = send(
            || {
                client
                    .get(&url)
                    .header("authorization", format!("Basic {}", bb.basic()))
            },
            &format!("GET {url}"),
        )
        .await?;
        let page: Value = res
            .json()
            .await
            .with_context(|| format!("GET {url}: unexpected response"))?;
        values.extend(page["values"].as_array().cloned().unwrap_or_default());
        next = page["next"].as_str().map(str::to_string);
    }
    Ok(values)
}

async fn bitbucket_prs(
    client: &Client,
    bb: &Bitbucket,
    workspace: &str,
    slug: &str,
    dir: &Path,
) -> Result<Vec<PrMeta>> {
    let base = format!(
        "https://api.bitbucket.org/2.0/repositories/{}/{}/pullrequests",
        encode(workspace),
        encode(slug)
    );
    let items = bitbucket_pages(
        client,
        bb,
        format!("{base}?state=MERGED&state=OPEN&state=DECLINED&state=SUPERSEDED&pagelen=50"),
    )
    .await?;
    // the API gives abbreviated commit ids
    let full = |v: &Value| {
        let short = s(v);
        if short.is_empty() {
            return short;
        }
        gitx::text(
            dir,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("{short}^{{commit}}"),
            ],
        )
        .unwrap_or(short)
    };
    let mut found = Vec::new();
    for n in &items {
        let author = s(&n["author"]["nickname"]);
        let mut talk = Discussion::new(&author);
        if n["comment_count"].as_u64().unwrap_or(0) > 0 {
            for c in bitbucket_pages(
                client,
                bb,
                format!("{base}/{}/comments?pagelen=100", n["id"]),
            )
            .await?
            {
                if c["deleted"] != true {
                    talk.add(
                        &s(&c["user"]["nickname"]),
                        &s(&c["user"]["display_name"]),
                        &s(&c["content"]["raw"]),
                        0,
                    );
                }
            }
        }
        let (title, text, branch) = (
            s(&n["title"]),
            s(&n["description"]),
            s(&n["source"]["branch"]["name"]),
        );
        found.push(PrMeta {
            id: n["id"].to_string(),
            state: match n["state"].as_str() {
                Some("MERGED") => "merged",
                Some("OPEN") => "open",
                _ => "closed",
            }
            .into(),
            author: Person {
                login: author,
                name: s(&n["author"]["display_name"]),
                email: String::new(),
            },
            merge_sha: full(&n["merge_commit"]["hash"]),
            discussion: Some(talk.count),
            discussion_chars: talk.chars,
            linked_issues: prs::linked_issues(&[&title, &text, &branch]),
            participants: talk.people,
            title,
            body: text,
            source_branch: branch,
            ..Default::default()
        });
    }
    Ok(found)
}

fn store(dir: &Path, rel: &str, source: &str, found: Vec<PrMeta>) -> Result<usize> {
    let repo = RepoDir {
        path: dir.to_path_buf(),
        rel: rel.to_string(),
    };
    let count = found.len();
    prs::save(
        &prs::meta_path(&repo),
        &PrFile {
            source: source.into(),
            repo: rel.to_string(),
            prs: found,
        },
    )?;
    Ok(count)
}

async fn bitbucket_repos(
    client: &Client,
    bb: &Bitbucket,
    filter: &Filter,
) -> Result<Vec<(String, String)>> {
    let mut repos = Vec::new();
    for ws in &bb.workspaces {
        let url = format!(
            "https://api.bitbucket.org/2.0/repositories/{}?pagelen=100&sort=slug",
            encode(ws)
        );
        for r in bitbucket_pages(client, bb, url).await? {
            let slug = s(&r["slug"]);
            if slug.is_empty() || slug.contains(['/', '\\']) || slug == ".." {
                continue;
            }
            let path = format!("{ws}/{slug}");
            let wanted = filter.prefixes.is_empty()
                || filter.prefixes.iter().any(|p| {
                    path.starts_with(p.trim_start_matches('/'))
                        || format!("bitbucket.org/{path}").starts_with(p.as_str())
                });
            if wanted {
                repos.push((ws.clone(), slug));
            }
        }
    }
    Ok(repos)
}

fn bitbucket_git(bb: &Bitbucket, cwd: Option<&Path>, args: &[&str]) -> Result<()> {
    let mut cmd = std::process::Command::new("git");
    // through the environment: the token is neither stored in .git/config nor visible in `ps`
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            "http.https://bitbucket.org/.extraHeader",
        )
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("Authorization: Basic {}", bb.basic()),
        );
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let out = cmd.output().context("cannot run git")?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args[0],
            gitx::lossy(&out.stderr).lines().last().unwrap_or("failed")
        );
    }
    Ok(())
}

async fn bitbucket_sync(remote: &Remote, bb: &Bitbucket) -> bool {
    let repos = match bitbucket_repos(&remote.ctx.client, bb, &remote.ctx.filter).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[bitbucket] listing FAILED\n  {e:#}");
            return false;
        }
    };
    eprintln!(
        "[bitbucket] {} repositories -> {}",
        repos.len(),
        bb.root.display()
    );
    let mut ok = true;
    for (i, (ws, slug)) in repos.iter().enumerate() {
        let dir = bb.root.join(ws).join(slug);
        let label = format!("[{}/{}]", i + 1, repos.len());
        if remote.ctx.dry_run {
            println!("{label} skipped    bitbucket.org/{ws}/{slug}  (dry-run)");
            continue;
        }
        let result = if is_cloned(&dir) {
            bitbucket_git(bb, Some(&dir), &["fetch", "--all", "--prune", "--quiet"]).map(|()| {
                // fast-forward when it is safe; a diverged or dirty checkout is left alone
                let _ = bitbucket_git(bb, Some(&dir), &["merge", "--ff-only", "--quiet", "@{u}"]);
                "fetched"
            })
        } else {
            std::fs::create_dir_all(dir.parent().unwrap_or(&bb.root))
                .map_err(Into::into)
                .and_then(|()| {
                    let url = format!("https://bitbucket.org/{ws}/{slug}.git");
                    let made = bitbucket_git(
                        bb,
                        None,
                        &["clone", "--quiet", "--", &url, &dir.to_string_lossy()],
                    );
                    if made.is_err() {
                        let _ = std::fs::remove_dir_all(&dir);
                    }
                    made.map(|()| "cloned")
                })
        };
        match result {
            Ok(status) => println!("{label} {status:<10} bitbucket.org/{ws}/{slug}"),
            Err(e) => {
                ok = false;
                eprintln!("{label} error      bitbucket.org/{ws}/{slug}\n    {e:#}");
            }
        }
    }
    ok
}

/// clone what is missing, fetch and fast-forward the rest
pub async fn sync(remote: &Remote) -> bool {
    let mut ok = true;
    if !remote.ctx.accounts.is_empty() {
        ok &= gitall::cli::run(remote.ctx.clone(), Action::Sync).await;
    }
    if let Some(bb) = &remote.bitbucket {
        ok &= bitbucket_sync(remote, bb).await;
    }
    ok
}

/// Downloads PR / MR metadata of every cloned repository into `<repo>/.git/codepilot/prs.json`.
pub async fn fetch_prs(remote: &Remote) -> bool {
    let ctx = &remote.ctx;
    let mut ok = true;
    let mut repos = Vec::new();
    let mut listing = start_listing(ctx, MAX_PAGE_SIZE);
    while let Some(ev) = listing.next().await {
        match ev {
            ListEvent::Repo(repo) => repos.push(repo),
            ListEvent::Failed { account, error, .. } => {
                ok = false;
                eprintln!("[{}] listing FAILED\n  {error}", account.name);
            }
            ListEvent::Notice { account, text } => eprintln!("[{}] {text}", account.name),
            _ => {}
        }
    }
    let total = repos.len();
    let permits = Arc::new(Semaphore::new(ctx.jobs.min(4)));
    let mut tasks = tokio::task::JoinSet::new();
    for repo in repos {
        let (ctx, permits) = (ctx.clone(), permits.clone());
        tasks.spawn(async move {
            let _permit = permits.acquire().await;
            let dir = repo.dir();
            if !is_cloned(&dir) {
                return (
                    repo.key(),
                    Err(anyhow!("not cloned: run `codepilot sync` first")),
                );
            }
            let fetched = match repo.account.kind {
                ProviderType::Github => {
                    github_prs(&ctx.client, &repo.account, &repo.full_path).await
                }
                ProviderType::Gitlab => {
                    gitlab_prs(&ctx.client, &repo.account, &repo.full_path).await
                }
            };
            let source = repo.account.kind.as_str();
            (
                repo.key(),
                fetched.and_then(|found| store(&dir, &repo.local_path, source, found)),
            )
        });
    }
    let mut done = 0;
    let mut report = |key: String, result: Result<usize>, total: usize| {
        done += 1;
        match result {
            Ok(n) => println!("[{done}/{total}] {n:>5} PRs  {key}"),
            Err(e) => {
                eprintln!("[{done}/{total}] error      {key}\n    {e:#}");
                return false;
            }
        }
        true
    };
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((key, result)) => ok &= report(key, result, total),
            Err(e) => {
                ok = false;
                eprintln!("error: {e}");
            }
        }
    }
    if let Some(bb) = &remote.bitbucket {
        match bitbucket_repos(&ctx.client, bb, &ctx.filter).await {
            Ok(list) => {
                let total = total + list.len();
                for (ws, slug) in list {
                    let dir = bb.root.join(&ws).join(&slug);
                    let key = format!("bitbucket.org/{ws}/{slug}");
                    let result = if is_cloned(&dir) {
                        match bitbucket_prs(&ctx.client, bb, &ws, &slug, &dir).await {
                            Ok(found) => store(&dir, &format!("{ws}/{slug}"), "bitbucket", found),
                            Err(e) => Err(e),
                        }
                    } else {
                        Err(anyhow!("not cloned: run `codepilot sync` first"))
                    };
                    ok &= report(key, result, total);
                }
            }
            Err(e) => {
                ok = false;
                eprintln!("[bitbucket] listing FAILED\n  {e:#}");
            }
        }
    }
    ok
}
