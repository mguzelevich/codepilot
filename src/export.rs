//! `codepilot export`: platform exports, one unmodified archive per repository.
//!
//! GitLab: Project Export API (`POST /projects/:id/export`, `GET .../export`,
//! `GET .../export/download`). GitHub: Migrations API, one repository per migration. The archive
//! is saved exactly as the server sends it; it is only read to check that it is complete.
//! Before exporting, a repository is checked against what a delivery needs: a commit on the
//! default branch and no Git submodules in it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use gitall::config::{Account, ProviderType};
use gitall::engine::{ListEvent, start_listing};
use gitall::providers::{MAX_PAGE_SIZE, Repo};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Semaphore};

use crate::archive::{self, Kind};
use crate::remote::{Remote, body_start, encode, s, send, send_any};

pub struct Options {
    pub dest: PathBuf,
    pub include_submodules: bool,
    /// GitLab: before the export, push a branch without the submodules
    pub strip_submodules: bool,
    pub force: bool,
    pub timeout: Duration,
    pub jobs: usize,
    /// set by `run`: archives go into `<dest>/<account dir>/` when several accounts are exported
    pub per_account: bool,
}

/// GitLab allows 6 export requests a minute per user: keep them 10 s apart per account
const START_GAP: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_secs(15);

enum Outcome {
    Exported(PathBuf, Kind),
    Exists(PathBuf),
    /// status for the report and why
    Skipped(&'static str, String),
    Failed(anyhow::Error),
}

/// archive file name of a repository: its server path with `/` turned into `__`
pub fn archive_name(full_path: &str) -> String {
    format!("{}.tar.gz", full_path.trim_matches('/').replace('/', "__"))
}

/// A client for archive downloads: no overall time limit, only for silence, and redirects kept
/// on the same host (the request carries the token).
fn download_client(follow: bool) -> Result<Client> {
    let policy = if follow {
        reqwest::redirect::Policy::custom(|attempt| {
            let from = attempt.previous().last().map(|u| u.origin());
            if attempt.previous().len() > 5 {
                attempt.error("too many redirects")
            } else if from.is_some_and(|o| o != attempt.url().origin()) {
                attempt.error("redirect to another host refused")
            } else {
                attempt.follow()
            }
        })
    } else {
        reqwest::redirect::Policy::none()
    };
    Ok(Client::builder()
        .user_agent("codepilot")
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(300))
        .redirect(policy)
        .build()?)
}

struct Clients {
    api: Client,
    /// authenticated download, same-host redirects only
    download: Client,
    /// GitHub archive: the authenticated request must not follow the redirect to storage
    no_redirect: Client,
    /// the storage link of a GitHub archive is signed: no token goes there
    plain: Client,
}

pub async fn run(remote: &Remote, opts: Options) -> Result<bool> {
    let ctx = &remote.ctx;
    let mut ok = true;
    if remote.bitbucket.is_some() {
        eprintln!(
            "[bitbucket] Bitbucket has no export API: use `codepilot sync` for its repositories"
        );
        if ctx.accounts.is_empty() {
            return Ok(false);
        }
    }
    let mut repos: Vec<Arc<Repo>> = Vec::new();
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
    repos.sort_by_key(|a| a.key());
    let total = repos.len();
    eprintln!("export: {total} repositories -> {}", opts.dest.display());
    if ctx.dry_run {
        for (i, r) in repos.iter().enumerate() {
            println!(
                "[{}/{total}] would export {}  -> {}",
                i + 1,
                r.key(),
                archive_name(&r.full_path)
            );
        }
        return Ok(ok);
    }
    std::fs::create_dir_all(&opts.dest)?;
    let clients = Arc::new(Clients {
        api: ctx.client.clone(),
        download: download_client(true)?,
        no_redirect: download_client(false)?,
        plain: Client::builder()
            .user_agent("codepilot")
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(300))
            .build()?,
    });
    // one gate per account: export starts are rate limited per user
    let gates: HashMap<String, Arc<Mutex<Option<Instant>>>> = ctx
        .accounts
        .iter()
        .map(|a| (a.name.clone(), Arc::new(Mutex::new(None))))
        .collect();
    let mut opts = opts;
    opts.per_account = ctx.accounts.len() > 1;
    let opts = Arc::new(opts);
    let permits = Arc::new(Semaphore::new(opts.jobs.max(1)));
    let mut tasks = tokio::task::JoinSet::new();
    for repo in repos {
        let (clients, opts, permits) = (clients.clone(), opts.clone(), permits.clone());
        let gate = gates[&repo.account.name].clone();
        tasks.spawn(async move {
            let _permit = permits.acquire().await;
            let outcome = export_one(&clients, &repo, &opts, &gate).await;
            (repo.key(), repo.full_path.clone(), outcome)
        });
    }
    let mut rows: Vec<[String; 6]> = Vec::new();
    let mut done = 0;
    let (mut exported, mut existing, mut skipped, mut failed) = (0, 0, 0, 0);
    while let Some(joined) = tasks.join_next().await {
        let (key, path, outcome) = match joined {
            Ok(v) => v,
            Err(e) => {
                ok = false;
                eprintln!("error: {e}");
                continue;
            }
        };
        done += 1;
        let rel = |p: &Path| {
            p.strip_prefix(&opts.dest)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/")
        };
        let size = |p: &Path| {
            std::fs::metadata(p)
                .map(|m| format!("{:.1}", m.len() as f64 / 1e6))
                .unwrap_or_default()
        };
        let row = match &outcome {
            Outcome::Exported(p, kind) => {
                exported += 1;
                println!("[{done}/{total}] exported   {key}  ({} MB)", size(p));
                [
                    key,
                    path,
                    "ok".into(),
                    rel(p),
                    size(p),
                    kind.as_str().into(),
                ]
            }
            Outcome::Exists(p) => {
                existing += 1;
                println!("[{done}/{total}] exists     {key}");
                [
                    key,
                    path,
                    "ok".into(),
                    rel(p),
                    size(p),
                    "already exported".into(),
                ]
            }
            Outcome::Skipped(status, why) => {
                skipped += 1;
                println!("[{done}/{total}] {status:<10} {key}  ({why})");
                [
                    key,
                    path,
                    (*status).into(),
                    String::new(),
                    String::new(),
                    why.clone(),
                ]
            }
            Outcome::Failed(e) => {
                failed += 1;
                ok = false;
                eprintln!("[{done}/{total}] FAILED     {key}\n    {e:#}");
                [
                    key,
                    path,
                    "failed".into(),
                    String::new(),
                    String::new(),
                    format!("{e:#}"),
                ]
            }
        };
        rows.push(row);
    }
    rows.sort();
    let status = opts.dest.join("export-status.csv");
    let mut csv = csv::Writer::from_path(&status)?;
    csv.write_record(["repo", "path", "status", "archive", "size_mb", "note"])?;
    for r in &rows {
        csv.write_record(r)?;
    }
    csv.flush()?;
    println!(
        "{exported} exported, {existing} already there, {skipped} skipped, {failed} failed. Status: {}",
        status.display()
    );
    Ok(ok)
}

async fn export_one(
    clients: &Clients,
    repo: &Repo,
    opts: &Options,
    gate: &Mutex<Option<Instant>>,
) -> Outcome {
    let dir = if opts.per_account {
        opts.dest.join(&repo.account.dir)
    } else {
        opts.dest.clone()
    };
    let file = dir.join(archive_name(&repo.full_path));
    if !opts.force && file.is_file() {
        let path = file.clone();
        if let Ok(Ok(_)) = tokio::task::spawn_blocking(move || archive::verify(&path)).await {
            return Outcome::Exists(file);
        }
    }
    let account = &repo.account;
    let result = async {
        let check = match account.kind {
            ProviderType::Gitlab => gitlab_check(&clients.api, account, &repo.full_path).await?,
            ProviderType::Github => github_check(&clients.api, account, &repo.full_path).await?,
        };
        match check {
            Check::Skip(status, why) => return Ok(Outcome::Skipped(status, why)),
            Check::Submodules(branch)
                if opts.strip_submodules && account.kind == ProviderType::Gitlab =>
            {
                let note = gitlab_strip_submodules(&clients.api, account, &repo.full_path, &branch)
                    .await
                    .context("cannot push the branch without submodules")?;
                eprintln!("    {}: {note}", repo.full_path);
            }
            Check::Submodules(_) if !opts.include_submodules => {
                return Ok(Outcome::Skipped(
                    "submodules",
                    "the default branch has .gitmodules: remove the submodules in a final commit, or use --strip-submodules or --include-submodules".into(),
                ));
            }
            _ => {}
        }
        let partial = PathBuf::from(format!("{}.partial", file.display()));
        std::fs::create_dir_all(&dir)?;
        let downloaded = match account.kind {
            ProviderType::Gitlab => {
                gitlab_export(clients, account, &repo.full_path, gate, opts.timeout, &partial)
                    .await
            }
            ProviderType::Github => {
                github_export(clients, account, &repo.full_path, gate, opts.timeout, &partial)
                    .await
            }
        };
        if let Err(e) = downloaded {
            // an interrupted download is never left behind
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
        let check = partial.clone();
        let verified = tokio::task::spawn_blocking(move || archive::verify(&check)).await?;
        match verified {
            Ok(kind) => {
                std::fs::rename(&partial, &file)
                    .with_context(|| format!("cannot write {}", file.display()))?;
                Ok(Outcome::Exported(file.clone(), kind))
            }
            Err(e) => {
                let _ = std::fs::remove_file(&partial);
                Err(e.context("the downloaded archive is not a complete export"))
            }
        }
    }
    .await;
    result.unwrap_or_else(Outcome::Failed)
}

enum Check {
    Ready,
    /// the default branch has `.gitmodules`; carries the name of that branch
    Submodules(String),
    Skip(&'static str, String),
}

async fn get_json(build: impl Fn() -> RequestBuilder, what: &str) -> Result<Value> {
    send(build, what)
        .await?
        .json()
        .await
        .with_context(|| format!("{what}: unexpected response"))
}

/// does a file exist at the tip of a branch: 200 yes, 404 no, anything else is an error
async fn file_exists(build: impl Fn() -> RequestBuilder, what: &str) -> Result<bool> {
    let res = send_any(build, what).await?;
    match res.status() {
        s if s.is_success() => Ok(true),
        StatusCode::NOT_FOUND => Ok(false),
        status => bail!("{what} -> {status}: {}", body_start(res).await),
    }
}

async fn wait_turn(gate: &Mutex<Option<Instant>>) -> tokio::sync::MutexGuard<'_, Option<Instant>> {
    let guard = gate.lock().await;
    if let Some(last) = *guard {
        let next = last + START_GAP;
        let now = Instant::now();
        if next > now {
            tokio::time::sleep(next - now).await;
        }
    }
    guard
}

async fn save_stream(res: reqwest::Response, to: &Path) -> Result<()> {
    let mut res = res;
    let mut out = tokio::fs::File::create(to)
        .await
        .with_context(|| format!("cannot create {}", to.display()))?;
    while let Some(chunk) = res.chunk().await.context("download interrupted")? {
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    Ok(())
}

// ---------------------------------------------------------------- GitLab

async fn gitlab_check(client: &Client, account: &Account, full: &str) -> Result<Check> {
    let base = format!("{}/projects/{}", account.api_url, encode(full));
    let auth = |b: RequestBuilder| b.header("private-token", &account.token);
    let project = get_json(|| auth(client.get(&base)), &format!("GET {base}")).await?;
    let branch = s(&project["default_branch"]);
    if project["empty_repo"] == true || branch.is_empty() {
        return Ok(Check::Skip("empty", "the repository has no commits".into()));
    }
    let url = format!(
        "{base}/repository/commits?ref_name={}&per_page=1",
        encode(&branch)
    );
    let commits = get_json(|| auth(client.get(&url)), &format!("GET {url}")).await?;
    if commits.as_array().is_none_or(Vec::is_empty) {
        return Ok(Check::Skip(
            "empty",
            format!("no commit on the default branch {branch}"),
        ));
    }
    let url = format!(
        "{base}/repository/files/.gitmodules?ref={}",
        encode(&branch)
    );
    if file_exists(|| auth(client.head(&url)), &format!("HEAD {url}")).await? {
        return Ok(Check::Submodules(branch));
    }
    Ok(Check::Ready)
}

/// the branch `--strip-submodules` pushes
pub const NO_SUBMODULES: &str = "export/no-submodules";

/// Pushes [`NO_SUBMODULES`]: one commit on top of the newest branch that continues the default
/// branch, removing `.gitmodules` and every submodule entry. Nothing else on the server changes;
/// a branch of that name that is already there is left as it is. The commit is made in the name
/// of the token's user, which a `member_check` push rule asks for.
async fn gitlab_strip_submodules(
    client: &Client,
    account: &Account,
    full: &str,
    default: &str,
) -> Result<String> {
    let base = format!("{}/projects/{}", account.api_url, encode(full));
    let auth = |b: RequestBuilder| b.header("private-token", &account.token);
    let url = format!("{base}/repository/branches/{}", encode(NO_SUBMODULES));
    if file_exists(|| auth(client.head(&url)), &format!("HEAD {url}")).await? {
        return Ok(format!("branch {NO_SUBMODULES} is already there"));
    }
    let tip = |name: &str| format!("{base}/repository/branches/{}", encode(name));
    let url = tip(default);
    let head = get_json(|| auth(client.get(&url)), &format!("GET {url}")).await?;
    let head = s(&head["commit"]["id"]);
    // the newest of the recently updated branches that has the default branch in its history
    let url = format!("{base}/repository/branches?per_page=20&sort=updated_desc");
    let branches = get_json(|| auth(client.get(&url)), &format!("GET {url}")).await?;
    let mut from = default.to_string();
    for b in branches.as_array().into_iter().flatten() {
        let name = s(&b["name"]);
        if name == default {
            break;
        }
        let url = format!(
            "{base}/repository/merge_base?refs[]={}&refs[]={}",
            encode(&head),
            encode(&s(&b["commit"]["id"]))
        );
        let Ok(common) = get_json(|| auth(client.get(&url)), &format!("GET {url}")).await else {
            continue;
        };
        if s(&common["id"]) == head {
            from = name;
            break;
        }
    }
    let url = format!("{}/user", account.api_url);
    let me = get_json(|| auth(client.get(&url)), &format!("GET {url}")).await?;
    let email = [s(&me["commit_email"]), s(&me["email"])]
        .into_iter()
        .find(|e| !e.is_empty())
        .ok_or_else(|| anyhow!("the token's user has no address for the commit"))?;
    let ident = (s(&me["name"]), email);
    let remote = format!("{}/{}.git", account.url.trim_end_matches('/'), full);
    let basic =
        base64::engine::general_purpose::STANDARD.encode(format!("oauth2:{}", account.token));
    let header = format!("Authorization: Basic {basic}");
    let branch = from.clone();
    let removed = tokio::task::spawn_blocking(move || {
        push_without_submodules(&remote, &branch, &ident, Some(&header))
    })
    .await??;
    Ok(format!(
        "pushed {NO_SUBMODULES} from {from}, {removed} submodules removed"
    ))
}

/// Fetches the tip of `from`, removes the submodules in one commit and pushes it as
/// [`NO_SUBMODULES`]. Returns the number of submodule entries removed.
fn push_without_submodules(
    remote: &str,
    from: &str,
    ident: &(String, String),
    auth_header: Option<&str>,
) -> Result<usize> {
    use std::process::Command;
    let tmp = tempfile::tempdir()?;
    let git = |args: &[&str]| -> Result<String> {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(tmp.path())
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", &ident.0)
            .env("GIT_AUTHOR_EMAIL", &ident.1)
            .env("GIT_COMMITTER_NAME", &ident.0)
            .env("GIT_COMMITTER_EMAIL", &ident.1);
        // the token travels in the environment, not on the command line
        if let Some(header) = auth_header {
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env("GIT_CONFIG_VALUE_0", header);
        }
        let out = cmd.output().context("cannot run git")?;
        if !out.status.success() {
            bail!(
                "git {}: {}",
                args.first().copied().unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    git(&["init", "-q", "--template="])?;
    git(&[
        "fetch",
        "-q",
        "--depth=1",
        "--no-recurse-submodules",
        remote,
        &format!("refs/heads/{from}"),
    ])?;
    // the index alone is enough: no file of the branch is written out
    git(&["read-tree", "FETCH_HEAD"])?;
    let mut removed = 0;
    for line in git(&["ls-files", "-s", "-z"])?.split('\0') {
        if let Some((meta, path)) = line.split_once('\t')
            && meta.starts_with("160000 ")
        {
            git(&["update-index", "--force-remove", "--", path])?;
            removed += 1;
        }
    }
    let had_file = git(&["ls-files", "--", ".gitmodules"])?.trim() == ".gitmodules";
    if had_file {
        git(&["update-index", "--force-remove", "--", ".gitmodules"])?;
    }
    if removed == 0 && !had_file {
        bail!("the branch {from} has no submodules to remove");
    }
    let tree = git(&["write-tree"])?;
    let commit = git(&[
        "commit-tree",
        tree.trim(),
        "-p",
        "FETCH_HEAD",
        "-m",
        "Remove submodules for the project export",
    ])?;
    git(&[
        "push",
        "-q",
        remote,
        &format!("{}:refs/heads/{NO_SUBMODULES}", commit.trim()),
    ])?;
    Ok(removed)
}

async fn gitlab_export(
    clients: &Clients,
    account: &Account,
    full: &str,
    gate: &Mutex<Option<Instant>>,
    timeout: Duration,
    to: &Path,
) -> Result<()> {
    let base = format!("{}/projects/{}/export", account.api_url, encode(full));
    let auth = |b: RequestBuilder| b.header("private-token", &account.token);
    let status_of = |v: &Value| v["export_status"].as_str().unwrap_or_default().to_string();
    // an archive of an earlier export reads `finished` until the new one replaces it
    let before =
        status_of(&get_json(|| auth(clients.api.get(&base)), &format!("GET {base}")).await?);
    {
        let mut last = wait_turn(gate).await;
        let res = send_any(|| auth(clients.api.post(&base)), &format!("POST {base}")).await?;
        *last = Some(Instant::now());
        let status = res.status();
        if status == StatusCode::NOT_FOUND {
            bail!(
                "POST {base} -> 404: project export is turned off on this server (admin setting \
                 `project_export_enabled`) or the token lacks the Maintainer role"
            );
        }
        if !status.is_success() {
            let body = body_start(res).await;
            // an export started earlier is as good as a new one
            if !(status == StatusCode::BAD_REQUEST && body.contains("already")) {
                bail!("POST {base} -> {status}: {body}");
            }
        }
    }
    let started = Instant::now();
    let mut not_started = 0;
    // `finished` is taken as this export's when no earlier archive was there, once the export
    // was seen in progress, or after two minutes of `finished` (a small export can finish
    // between two polls). GitLab reports a failed export as `finished` while an earlier archive
    // exists, so such a failure is not told apart from success.
    let mut seen_progress = false;
    let mut first_finished: Option<Instant> = None;
    loop {
        let wait = if started.elapsed() < Duration::from_secs(60) {
            Duration::from_secs(3)
        } else {
            POLL
        };
        tokio::time::sleep(wait).await;
        let state = get_json(|| auth(clients.api.get(&base)), &format!("GET {base}")).await?;
        match status_of(&state).as_str() {
            "finished" if !state["_links"]["api_url"].is_null() => {
                let since = *first_finished.get_or_insert_with(Instant::now);
                if before != "finished"
                    || seen_progress
                    || since.elapsed() >= Duration::from_secs(120)
                {
                    break;
                }
            }
            "failed" => bail!("the server reports that the export failed"),
            "none" => {
                not_started += 1;
                if not_started >= 20 {
                    bail!("the export did not start (status `none`): check the Maintainer role");
                }
            }
            "queued" | "started" | "regeneration_in_progress" => seen_progress = true,
            _ => {}
        }
        if started.elapsed() > timeout {
            bail!(
                "the export did not finish in {} min",
                timeout.as_secs() / 60
            );
        }
    }
    // downloads are rate limited too: wait for a free slot as long as the export may take
    let url = format!("{base}/download");
    loop {
        match send_any(|| auth(clients.download.get(&url)), &format!("GET {url}")).await {
            Ok(res) if res.status().is_success() => return save_stream(res, to).await,
            Ok(res) => {
                let status = res.status();
                bail!("GET {url} -> {status}: {}", body_start(res).await);
            }
            Err(e) if format!("{e:#}").contains("429") && started.elapsed() < timeout => {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

// ---------------------------------------------------------------- GitHub

fn github(b: RequestBuilder, account: &Account) -> RequestBuilder {
    b.bearer_auth(&account.token)
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
}

async fn github_check(client: &Client, account: &Account, full: &str) -> Result<Check> {
    let base = format!("{}/repos/{full}", account.api_url);
    let repo = get_json(
        || github(client.get(&base), account),
        &format!("GET {base}"),
    )
    .await?;
    let branch = s(&repo["default_branch"]);
    let url = format!("{base}/commits?sha={}&per_page=1", encode(&branch));
    let res = send_any(|| github(client.get(&url), account), &format!("GET {url}")).await?;
    // 409: the repository is empty
    if res.status() == StatusCode::CONFLICT {
        return Ok(Check::Skip("empty", "the repository has no commits".into()));
    }
    if !res.status().is_success() {
        let status = res.status();
        bail!("GET {url} -> {status}: {}", body_start(res).await);
    }
    let commits: Value = res.json().await?;
    if commits.as_array().is_none_or(Vec::is_empty) {
        return Ok(Check::Skip(
            "empty",
            format!("no commit on the default branch {branch}"),
        ));
    }
    let url = format!("{base}/contents/.gitmodules?ref={}", encode(&branch));
    if file_exists(|| github(client.get(&url), account), &format!("GET {url}")).await? {
        return Ok(Check::Submodules(branch));
    }
    Ok(Check::Ready)
}

async fn github_export(
    clients: &Clients,
    account: &Account,
    full: &str,
    gate: &Mutex<Option<Instant>>,
    timeout: Duration,
    to: &Path,
) -> Result<()> {
    let api = &account.api_url;
    let (owner, _) = full
        .split_once('/')
        .ok_or_else(|| anyhow!("unexpected repository path {full}"))?;
    let me = get_json(
        || github(clients.api.get(format!("{api}/user")), account),
        &format!("GET {api}/user"),
    )
    .await?;
    // a user's own repositories go through /user/migrations, an organisation's through /orgs
    let (base, repos) = if s(&me["login"]).eq_ignore_ascii_case(owner) {
        (format!("{api}/user/migrations"), json!([full]))
    } else {
        (
            format!("{api}/orgs/{}/migrations", encode(owner)),
            json!([full]),
        )
    };
    let body = json!({"repositories": repos, "lock_repositories": false});
    let migration = {
        let mut last = wait_turn(gate).await;
        let m = get_json(
            || github(clients.api.post(&base), account).json(&body),
            &format!("POST {base}"),
        )
        .await?;
        *last = Some(Instant::now());
        m
    };
    let id = migration["id"].to_string();
    let url = format!("{base}/{id}");
    let started = Instant::now();
    loop {
        tokio::time::sleep(POLL).await;
        let state = get_json(
            || github(clients.api.get(&url), account),
            &format!("GET {url}"),
        )
        .await?;
        match state["state"].as_str().unwrap_or_default() {
            "exported" => break,
            "failed" => bail!("the server reports that the migration failed"),
            _ => {}
        }
        if started.elapsed() > timeout {
            bail!(
                "the migration did not finish in {} min",
                timeout.as_secs() / 60
            );
        }
    }
    let url = format!("{base}/{id}/archive");
    let res = send_any(
        || github(clients.no_redirect.get(&url), account),
        &format!("GET {url}"),
    )
    .await?;
    if res.status().is_redirection() {
        let location = res
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow!("GET {url}: redirect without a location"))?
            .to_string();
        let res = send_any(|| clients.plain.get(&location), "GET archive storage").await?;
        if !res.status().is_success() {
            bail!("GET archive storage -> {}", res.status());
        }
        return save_stream(res, to).await;
    }
    if !res.status().is_success() {
        let status = res.status();
        bail!("GET {url} -> {status}: {}", body_start(res).await);
    }
    save_stream(res, to).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_without_submodules() {
        use std::process::Command;
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "T")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "T")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("main.c"), "int main() { return 0; }\n").unwrap();
        std::fs::write(
            work.join(".gitmodules"),
            "[submodule \"deps\"]\n\tpath = deps\n\turl = ../deps.git\n",
        )
        .unwrap();
        git(&work, &["add", "main.c", ".gitmodules"]);
        git(
            &work,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,1111111111111111111111111111111111111111,deps",
            ],
        );
        git(&work, &["commit", "-q", "-m", "with a submodule"]);
        let before = git(&work, &["rev-parse", "main"]);

        let remote = work.to_string_lossy().into_owned();
        let ident = ("Export".to_string(), "export@example.com".to_string());
        let removed = push_without_submodules(&remote, "main", &ident, None).unwrap();
        assert_eq!(removed, 1);
        // the new branch has the sources and no submodule; the old branch did not move
        let files = git(&work, &["ls-tree", "-r", "--name-only", NO_SUBMODULES]);
        assert_eq!(files, "main.c");
        assert_eq!(git(&work, &["rev-parse", "main"]), before);
        assert_eq!(
            git(&work, &["rev-parse", &format!("{NO_SUBMODULES}~1")]),
            before
        );
        assert_eq!(
            git(&work, &["log", "-1", "--format=%an <%ae>", NO_SUBMODULES]),
            "Export <export@example.com>"
        );
    }

    #[test]
    fn names() {
        assert_eq!(
            archive_name("fintech/backend/bam/product-chart"),
            "fintech__backend__bam__product-chart.tar.gz"
        );
    }
}
