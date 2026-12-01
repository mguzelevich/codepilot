//! End to end on a repository made on the spot: metrics, author registry and scrub.
//! Needs `git`, no network.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str], who: (&str, &str)) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", who.0)
        .env("GIT_AUTHOR_EMAIL", who.1)
        .env("GIT_COMMITTER_NAME", who.0)
        .env("GIT_COMMITTER_EMAIL", who.1)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(dir: &Path, path: &str, text: &str) {
    let file = dir.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

fn codepilot(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_codepilot"))
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

const IVAN: (&str, &str) = ("Ivan Petrenko", "ivan.petrenko@corp.example.ua");
const IVAN_HOME: (&str, &str) = ("ivan", "vanya1987@gmail.com");
const OLENA: (&str, &str) = ("Олена Коваль", "olena@corp.example.ua");

fn make_repo(root: &Path) -> PathBuf {
    let repo = root.join("team/shop-api");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"], IVAN);
    write(
        &repo,
        "src/orders.py",
        "# orders\nclass Orders:\n    def total(self, items):\n        if not items:\n            return 0\n        return sum(items)\n\ndef helper():\n    return 1\n",
    );
    write(&repo, "src/users.py", "def find(uid):\n    return uid\n");
    write(
        &repo,
        "tests/test_orders.py",
        "def test_total():\n    assert True\n",
    );
    write(
        &repo,
        "README.md",
        "# shop\nMaintainer: Ivan Petrenko <ivan.petrenko@corp.example.ua>\n",
    );
    write(&repo, "requirements.txt", "flask\n");
    git(&repo, &["add", "-A"], IVAN);
    git(&repo, &["commit", "-q", "-m", "initial"], IVAN);

    git(&repo, &["checkout", "-q", "-b", "feature/pay"], OLENA);
    write(
        &repo,
        "src/pay.py",
        "SUPPORT = 'help.desk@corp.example.ua'\nPHONE = '+380 (67) 318-42-95'\nDB_PASSWORD = \"s3cr3t-Pa55w0rd\"\ndef pay():\n    return 1\n",
    );
    write(
        &repo,
        "config/settings.py",
        "ADMINS = ['olena@corp.example.ua']\n",
    );
    write(
        &repo,
        "data/customers.csv",
        "name,email\nPetro Sydorenko,petro@gmail.com\n",
    );
    write(
        &repo,
        "logs/app.log",
        "user olena@corp.example.ua logged in\n",
    );
    write(
        &repo,
        "web/node_modules/lib/index.js",
        "module.exports = 1\n",
    );
    git(&repo, &["add", "-A"], OLENA);
    git(
        &repo,
        &[
            "commit",
            "-q",
            "-m",
            "PAY-12 add payments\n\nReviewed-by: Ivan Petrenko <vanya1987@gmail.com>\nthanks @ivanko",
        ],
        OLENA,
    );
    git(&repo, &["checkout", "-q", "main"], IVAN);
    git(
        &repo,
        &[
            "merge",
            "-q",
            "--no-ff",
            "feature/pay",
            "-m",
            "Merge pull request #7 from team/feature/pay\n\nPAY-12 add payments",
        ],
        IVAN_HOME,
    );
    write(
        &repo,
        "src/users.py",
        "def find(uid):\n    # ask ivan.petrenko@corp.example.ua\n    return uid\n",
    );
    git(
        &repo,
        &["commit", "-q", "-am", "fix lookup (#8)"],
        IVAN_HOME,
    );
    git(
        &repo,
        &["tag", "-a", "v1.0", "-m", "release by Ivan Petrenko"],
        IVAN,
    );

    // PR metadata as `codepilot prs` would store it
    let merge = git(&repo, &["rev-parse", "HEAD~1"], IVAN)
        .trim()
        .to_string();
    let prs = format!(
        r#"{{"source":"github","repo":"team/shop-api","prs":[
        {{"id":"7","title":"PAY-12 add payments","body":"cc @ivanko, ask olena@corp.example.ua","state":"merged","author":{{"login":"olenak","name":"Олена Коваль"}},"merge_sha":"{merge}","discussion":3,"discussion_chars":400,"linked_issues":1,"participants":[{{"login":"ivanko","name":"Ivan Petrenko"}}]}},
        {{"id":"9","title":"wip","state":"open","author":{{"login":"ivanko","name":"Ivan Petrenko"}},"discussion":0}}]}}"#
    );
    write(&repo, ".git/codepilot/prs.json", &prs);
    repo
}

/// A rename that only changes letter case and a submodule turned into a directory must survive
/// the rewrite. Case: also on a case-insensitive
/// file system (macOS), where `git init` turns core.ignorecase on.
#[test]
fn scrub_keeps_renamed_and_converted_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    let repo = root.join("team/billing");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"], IVAN);
    write(&repo, "app/model/msisdnInfo.java", "class msisdnInfo {}\n");
    write(&repo, "api/PM.yaml", "openapi: 3.0.0\n");
    write(&repo, "app/Keep.java", "class Keep {}\n");
    git(&repo, &["add", "-A"], IVAN);
    git(&repo, &["commit", "-q", "-m", "initial"], IVAN);
    git(
        &repo,
        &[
            "mv",
            "-f",
            "app/model/msisdnInfo.java",
            "app/model/MsisdnInfo.java",
        ],
        IVAN,
    );
    git(&repo, &["mv", "-f", "api/PM.yaml", "api/pm.yaml"], IVAN);
    git(&repo, &["commit", "-q", "-m", "rename by case"], IVAN);
    // a submodule that later becomes a plain directory
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,0123456789abcdef0123456789abcdef01234567,lib/zmq",
        ],
        IVAN,
    );
    git(&repo, &["commit", "-q", "-m", "add submodule"], IVAN);
    git(&repo, &["rm", "-q", "--cached", "lib/zmq"], IVAN);
    write(&repo, "lib/zmq/zmq.hpp", "// zmq\n");
    git(&repo, &["add", "lib/zmq/zmq.hpp"], IVAN);
    git(&repo, &["commit", "-q", "-m", "vendor zmq"], IVAN);

    let out = tmp.path().join("out");
    let dest = tmp.path().join("clean");
    let (ok, log) = codepilot(&[
        "scrub",
        root.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--dest",
        dest.to_str().unwrap(),
    ]);
    assert!(ok, "{log}");
    let files = git(
        &dest.join("team/billing.git"),
        &["ls-tree", "-r", "--name-only", "main"],
        IVAN,
    );
    let files: Vec<&str> = files.lines().collect();
    assert_eq!(
        files,
        [
            "api/pm.yaml",
            "app/Keep.java",
            "app/model/MsisdnInfo.java",
            "lib/zmq/zmq.hpp"
        ],
        "{log}"
    );
}

#[test]
fn metrics_authors_scrub() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    let repo = make_repo(&root);
    let out = tmp.path().join("out");
    let dest = tmp.path().join("clean");
    let (root_s, out_s, dest_s) = (
        root.to_str().unwrap(),
        out.to_str().unwrap(),
        dest.to_str().unwrap(),
    );

    // metrics
    let (ok, log) = codepilot(&["metrics", root_s, "-o", out_s]);
    assert!(ok, "{log}");
    let csv = std::fs::read_to_string(out.join("metrics.csv")).unwrap();
    let mut lines = csv.lines();
    assert!(lines.next().unwrap().starts_with("Project Name,Category,Primary Coding Language,Total LoC,# of Repos,# of PRs,# of Merged PRs,Avg LoC per PR,% Simple PRs"));
    let row: Vec<&str> = lines.next().unwrap().split(',').collect();
    assert_eq!(
        &row[..3],
        ["team", "Backend service / API", "PYTHON"],
        "{csv}"
    );
    // code lines: 7 in orders.py, 2 in users.py, 5 in pay.py, 1 in settings.py; comments, tests and node_modules are out
    assert_eq!(row[3], "15", "{csv}");
    assert_eq!(&row[4..7], ["1", "2", "1"], "{csv}");
    // the one merged PR has a linked issue and a real discussion
    assert_eq!(&row[8..11], ["0.0", "0.0", "100.0"], "{csv}");
    assert_eq!(row[11], "4", "{csv}");
    assert_eq!(&row[12..14], ["4", "1"], "functions, classes: {csv}");
    let md = std::fs::read_to_string(out.join("metrics.md")).unwrap();
    assert!(
        md.contains("## CODE METRICS") && md.contains("| team |"),
        "{md}"
    );
    assert!(
        std::fs::read_to_string(out.join("prs.csv"))
            .unwrap()
            .contains("team/shop-api,7,merged,rich,")
    );

    // scrub (builds the registry on the way)
    let (ok, log) = codepilot(&["scrub", root_s, "-o", out_s, "--dest", dest_s]);
    assert!(ok, "{log}");
    let registry = std::fs::read_to_string(out.join("authors.json")).unwrap();
    let registry: serde_json::Value = serde_json::from_str(&registry).unwrap();
    let persons = registry["persons"].as_array().unwrap();
    // Ivan's two addresses, his login and both spellings are one person; Olena is the other
    assert_eq!(persons.len(), 2, "{registry:#}");
    let ivan = persons
        .iter()
        .find(|p| {
            p["emails"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e == "vanya1987@gmail.com")
        })
        .unwrap();
    assert!(
        ivan["emails"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == IVAN.1),
        "{ivan:#}"
    );
    assert!(
        ivan["logins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l == "ivanko"),
        "{ivan:#}"
    );

    let clean = dest.join("team/shop-api.git");
    let none = ("x", "x@x");
    assert_eq!(
        git(&clean, &["rev-list", "--all", "--count"], none).trim(),
        "4"
    );
    assert_eq!(
        git(&repo, &["rev-list", "--all", "--count"], none).trim(),
        "4",
        "the source is untouched"
    );
    let idents = git(
        &clean,
        &["log", "--all", "--format=%an <%ae> %cn <%ce>"],
        none,
    );
    for line in idents.lines() {
        assert!(
            line.matches("@example.invalid>").count() == 2 && line.starts_with("Developer 0"),
            "{idents}"
        );
    }
    let everything = git(
        &clean,
        &["log", "--all", "-p", "--format=%an %ae %cn %ce%n%B"],
        none,
    ) + &git(&clean, &["cat-file", "-p", "v1.0"], none);
    for secret in [
        "Petrenko",
        "petrenko",
        "vanya1987",
        "Коваль",
        "olena@",
        "@ivanko",
        "help.desk@",
        "318-42-95",
        "s3cr3t",
        "Sydorenko",
    ] {
        assert!(
            !everything.contains(secret),
            "{secret} survived:\n{everything}"
        );
    }
    assert!(everything.contains("PAY-12 add payments"), "{everything}");
    assert!(
        everything.contains("DB_PASSWORD = \"REDACTED\""),
        "{everything}"
    );
    let tree = git(&clean, &["ls-tree", "-r", "--name-only", "HEAD"], none);
    for gone in ["data/customers.csv", "logs/app.log", "node_modules"] {
        assert!(!tree.contains(gone), "{tree}");
    }
    assert!(
        tree.contains("src/pay.py") && tree.contains("tests/test_orders.py"),
        "{tree}"
    );
    // nothing of the removed files is left in the object store
    let objects = git(
        &clean,
        &["cat-file", "--batch-all-objects", "--batch-check"],
        none,
    );
    assert_eq!(
        objects.lines().filter(|l| l.contains(" blob ")).count(),
        tree.lines().count() + 1,
        "{objects}\n{tree}"
    );

    // PR metadata follows the rewritten history
    let prs = std::fs::read_to_string(dest.join("team/shop-api.prs.json")).unwrap();
    assert!(
        !prs.contains("ivanko") && !prs.contains("Коваль") && !prs.contains("olena@"),
        "{prs}"
    );
    let prs: serde_json::Value = serde_json::from_str(&prs).unwrap();
    let new_merge = prs["prs"][0]["merge_sha"].as_str().unwrap();
    assert_eq!(
        git(&clean, &["cat-file", "-t", new_merge], none).trim(),
        "commit"
    );
    assert_eq!(prs["prs"][0]["author"]["name"], "Developer 002");

    // metrics of the clean copy match the source, except for the removed files
    let out2 = tmp.path().join("out2");
    let (ok, log) = codepilot(&["metrics", dest_s, "-o", out2.to_str().unwrap()]);
    assert!(ok, "{log}");
    let csv2 = std::fs::read_to_string(out2.join("metrics.csv")).unwrap();
    let row2: Vec<&str> = csv2.lines().nth(1).unwrap().split(',').collect();
    assert_eq!(row2[3], "15");
    assert_eq!(row2[11], "4");
    // the clean PR metadata is picked up and still points at real commits
    assert_eq!(&row2[5..7], ["2", "1"], "{csv2}");
    assert_eq!(&row2[8..11], ["0.0", "0.0", "100.0"], "{csv2}");

    let report = std::fs::read_to_string(out.join("scrub-report.csv")).unwrap();
    assert!(
        report
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("team/shop-api,clean,4,"),
        "{report}"
    );
}

/// A fake GitLab + GitHub Enterprise API on localhost: just enough for `codepilot prs`.
fn fake_api(merge_sha: String) -> u16 {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let (mut length, mut token) = (0usize, false);
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let lower = header.to_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                token |= lower.starts_with("private-token: glpat-test")
                    || lower.starts_with("authorization: bearer ghp-test");
                if header.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let path = request.split(' ').nth(1).unwrap_or("");
            let reply = if !token {
                r#"{"message":"401 Unauthorized"}"#.to_string()
            } else if path.starts_with("/api/v4/projects?") {
                r#"[{"path_with_namespace":"grp/app","namespace":{"kind":"group"},"ssh_url_to_repo":"","http_url_to_repo":"","archived":false}]"#.into()
            } else if path.starts_with("/api/v4/projects/grp%2Fapp/merge_requests?") {
                format!(
                    r#"[{{"iid":5,"title":"add payments","description":"Closes #3","state":"merged","author":{{"username":"olenak","name":"Olena Koval"}},"source_branch":"3-payments","merge_commit_sha":"{merge_sha}","sha":"","user_notes_count":3}},
                    {{"iid":6,"title":"wip","description":"","state":"opened","author":{{"username":"ivanko","name":"Ivan Petrenko"}},"source_branch":"wip","sha":"","user_notes_count":0}}]"#
                )
            } else if path.starts_with("/api/v4/projects/grp%2Fapp/merge_requests/5/notes") {
                r#"[{"system":true,"body":"merged","author":{"username":"olenak","name":"Olena Koval"}},
                {"system":false,"body":"Please split the retry logic out of the handler, it hides the timeout path.","author":{"username":"ivanko","name":"Ivan Petrenko"}},
                {"system":false,"body":"done","author":{"username":"olenak","name":"Olena Koval"}},
                {"system":false,"body":"LGTM now","author":{"username":"ivanko","name":"Ivan Petrenko"}}]"#.into()
            } else if path.starts_with("/api/v3/user/repos") {
                r#"[{"full_name":"org/web","owner":{"type":"Organization"},"ssh_url":"","clone_url":"","archived":false,"fork":false}]"#.into()
            } else if path == "/api/graphql" {
                assert!(String::from_utf8_lossy(&body).contains("\"owner\":\"org\""));
                format!(
                    r#"{{"data":{{"repository":{{"pullRequests":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[
                    {{"number":11,"title":"bump deps","body":"","state":"MERGED","headRefName":"deps","baseRefOid":"","headRefOid":"","changedFiles":1,"additions":2,"deletions":2,
                      "mergeCommit":{{"oid":"{merge_sha}"}},"author":{{"login":"dependabot[bot]"}},"closingIssuesReferences":{{"totalCount":0}},
                      "comments":{{"nodes":[{{"author":{{"login":"codecov-commenter"}},"body":"coverage report"}}]}},"reviews":{{"nodes":[{{"author":{{"login":"ivanko","name":"Ivan Petrenko"}},"body":"","comments":{{"nodes":[]}}}}]}}}},
                    {{"number":12,"title":"refunds","body":"Fixes #4","state":"MERGED","headRefName":"refunds","baseRefOid":"","headRefOid":"","changedFiles":40,"additions":900,"deletions":10,
                      "mergeCommit":null,"author":{{"login":"olenak","name":"Olena Koval"}},"closingIssuesReferences":{{"totalCount":1}},
                      "comments":{{"nodes":[]}},"reviews":{{"nodes":[{{"author":{{"login":"ivanko","name":"Ivan Petrenko"}},"body":"Two things before this can go in.","comments":{{"nodes":[{{"body":"this loses the currency"}},{{"body":"needs a test"}}]}}}}]}}}}
                    ]}}}}}}}}"#
                )
            } else {
                "[]".into()
            };
            let status = if token { "200 OK" } else { "401 Unauthorized" };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    port
}

#[test]
fn prs_from_api() {
    let tmp = tempfile::tempdir().unwrap();
    let source = make_repo(&tmp.path().join("seed"));
    let merge = git(&source, &["rev-parse", "HEAD~1"], IVAN)
        .trim()
        .to_string();
    let port = fake_api(merge);
    let root = tmp.path().join("root");
    let host = format!("127.0.0.1:{port}");
    // the same repository stands in for a GitLab project and a GitHub one
    for (dir, path) in [("gl", "grp/app"), ("gh", "org/web")] {
        let target = root.join(dir).join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let cloned = Command::new("git")
            .args(["clone", "-q"])
            .arg(&source)
            .arg(&target)
            .output()
            .unwrap();
        assert!(cloned.status.success());
    }
    let run = |args: &[&str], gl_token: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_codepilot"))
            .args(args)
            .current_dir(tmp.path())
            .env("GITALL_ACCOUNTS", "gl,gh")
            .env("GITALL_ROOT", &root)
            .env("GITALL_GL_TYPE", "gitlab")
            .env("GITALL_GL_URL", format!("http://{host}"))
            .env("GITALL_GL_TOKEN", gl_token)
            .env("GITALL_GL_DIR", "gl")
            .env("GITALL_GH_TYPE", "github")
            .env("GITALL_GH_URL", format!("http://{host}"))
            .env("GITALL_GH_TOKEN", "ghp-test")
            .env("GITALL_GH_DIR", "gh")
            .output()
            .unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let (ok, log) = run(&["prs", "-a", "gl"], "wrong");
    assert!(!ok && log.contains("401"), "{log}");
    let (ok, log) = run(&["prs"], "glpat-test");
    assert!(ok, "{log}");

    let read = |path: &str| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(root.join(path)).unwrap()).unwrap()
    };
    let gl = read("gl/grp/app/.git/codepilot/prs.json");
    assert_eq!(gl["source"], "gitlab");
    let mr = &gl["prs"][0];
    // the author's own reply and the system note are not discussion
    assert_eq!(
        (
            mr["id"].as_str(),
            mr["state"].as_str(),
            mr["discussion"].as_u64()
        ),
        (Some("5"), Some("merged"), Some(2)),
        "{mr:#}"
    );
    assert!(mr["linked_issues"].as_u64().unwrap() >= 1);
    assert_eq!(mr["participants"][0]["login"], "ivanko");
    assert_eq!(gl["prs"][1]["state"], "open");
    let gh = read("gh/org/web/.git/codepilot/prs.json");
    // bots are neither discussion nor participants; an approval without text is not a remark
    assert_eq!(gh["prs"][0]["discussion"], 0, "{gh:#}");
    assert_eq!(gh["prs"][1]["discussion"], 3, "{gh:#}");
    assert_eq!(gh["prs"][1]["changed_files"], 40);

    let out = tmp.path().join("out");
    let (ok, log) = codepilot(&[
        "metrics",
        root.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--group-depth",
        "2",
    ]);
    assert!(ok, "{log}");
    let prs = std::fs::read_to_string(out.join("prs.csv")).unwrap();
    assert!(prs.contains("gl/grp/app,5,merged,rich,"), "{prs}");
    assert!(prs.contains("gl/grp/app,6,open,,"), "{prs}");
    // not in the clone: the API's own counters are used
    assert!(prs.contains("gh/org/web,12,merged,rich,40,910,"), "{prs}");
    let repos = std::fs::read_to_string(out.join("repos.csv")).unwrap();
    assert!(
        repos.contains("gitlab API") && repos.contains("github API"),
        "{repos}"
    );
    let metrics = std::fs::read_to_string(out.join("metrics.csv")).unwrap();
    assert!(
        metrics.lines().any(|l| l.starts_with("gl/grp,")),
        "{metrics}"
    );

    // commenters known only from the API end up in the registry, merged with their commits by name
    let (ok, log) = codepilot(&[
        "authors",
        root.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert!(ok, "{log}");
    let registry: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("authors.json")).unwrap()).unwrap();
    let ivan = registry["persons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| {
            p["logins"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l == "ivanko")
        })
        .unwrap();
    assert!(
        ivan["emails"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == IVAN.1),
        "{ivan:#}"
    );
}

/// --rename changes a name in contents, paths, branch names, messages and the repository name.
#[test]
fn scrub_renames_everywhere() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    let repo = root.join("acme-world/world_acme");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"], IVAN);
    write(
        &repo,
        "README.md",
        "# Acme World\nSee https://github.com/acme-world/world_acme\n",
    );
    write(
        &repo,
        "src/acme_api.ts",
        "export const ACME_URL = 'https://api.acme.world';\n",
    );
    write(&repo, "package-lock.json", "{\"name\": \"world-acme\"}\n");
    write(
        &repo,
        ".env.prod.db",
        "POSTGRES_USER=world\nPOSTGRES_PASSWORD=s3cr3tPa55\n",
    );
    write(
        &repo,
        "logo.svg",
        "<svg><title>Acme</title><path d=\"M0 0\"/></svg>\n",
    );
    git(&repo, &["add", "-A"], IVAN);
    git(&repo, &["commit", "-q", "-m", "Acme: first version"], IVAN);
    git(&repo, &["checkout", "-q", "-b", "feature/acme-menu"], IVAN);
    write(&repo, "menu.txt", "acme menu\n");
    git(&repo, &["add", "-A"], IVAN);
    git(&repo, &["commit", "-q", "-m", "menu"], IVAN);

    let out = tmp.path().join("out");
    let dest = tmp.path().join("clean");
    let (ok, log) = codepilot(&[
        "scrub",
        root.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--dest",
        dest.to_str().unwrap(),
        "--rename",
        "acme=globex",
        "--rename",
        "acme-world=globex",
    ]);
    assert!(ok, "{log}");
    let clean = dest.join("globex/world_globex.git");
    assert!(clean.is_dir(), "{log}");
    let files = git(&clean, &["ls-tree", "-r", "--name-only", "main"], IVAN);
    assert!(files.contains("src/globex_api.ts"), "{files}");
    let readme = git(&clean, &["show", "main:README.md"], IVAN);
    assert_eq!(
        readme,
        "# Globex\nSee https://github.com/globex/world_globex\n"
    );
    let api = git(&clean, &["show", "main:src/globex_api.ts"], IVAN);
    assert!(
        api.contains("GLOBEX_URL") && api.contains("api.globex.world"),
        "{api}"
    );
    let lock = git(&clean, &["show", "main:package-lock.json"], IVAN);
    assert!(lock.contains("world-globex"), "{lock}");
    let env = git(&clean, &["show", "main:.env.prod.db"], IVAN);
    assert_eq!(env, "POSTGRES_USER=world\nPOSTGRES_PASSWORD=REDACTED\n");
    let svg = git(&clean, &["show", "main:logo.svg"], IVAN);
    assert!(svg.contains("<title>Globex</title>"), "{svg}");
    let branches = git(&clean, &["branch", "--format=%(refname:short)"], IVAN);
    assert!(branches.contains("feature/globex-menu"), "{branches}");
    let log_msgs = git(&clean, &["log", "--all", "--format=%s"], IVAN);
    assert!(log_msgs.contains("Globex: first version"), "{log_msgs}");
    assert!(!log_msgs.to_lowercase().contains("acme"), "{log_msgs}");
    let report = std::fs::read_to_string(out.join("scrub-report.md")).unwrap();
    assert!(
        report.contains("| Leftovers found by the final check | 0 |"),
        "{report}"
    );
}

/// A GitLab project export made on the spot: bundle, project.json, merge requests.
fn make_gitlab_export(root: &Path, dir: &Path) -> PathBuf {
    let repo = make_repo(root);
    let merge = git(&repo, &["rev-parse", "HEAD~1"], IVAN)
        .trim()
        .to_string();
    let x = root.join("export-src");
    std::fs::create_dir_all(x.join("tree/project")).unwrap();
    git(
        &repo,
        &[
            "bundle",
            "create",
            "-q",
            &x.join("project.bundle").to_string_lossy(),
            "--all",
        ],
        IVAN,
    );
    write(&x, "VERSION", "0.2.4");
    write(
        &x,
        "tree/project.json",
        r#"{"description": "Shop API that takes orders and payments for the web store", "default_branch": "main"}"#,
    );
    let mrs = [
        format!(
            r#"{{"iid": 7, "title": "PAY-12 add payments", "description": "", "state": "merged", "source_branch": "feature/pay", "author_id": 2, "merge_commit_sha": "{merge}", "notes": [{{"note": "please add a test for refunds", "author_id": 1, "system": false, "author": {{"name": "Ivan"}}}}]}}"#
        ),
        r#"{"iid": 9, "title": "draft: refunds", "description": "", "state": "opened", "source_branch": "refunds", "author_id": 1, "notes": []}"#.to_string(),
    ];
    write(
        &x,
        "tree/project/merge_requests.ndjson",
        &(mrs.join("\n") + "\n"),
    );
    std::fs::create_dir_all(dir).unwrap();
    let archive = dir.join("team__shop-api.tar.gz");
    let out = Command::new("tar")
        // macOS: no `._name` companions, a GitLab export has none
        .env("COPYFILE_DISABLE", "1")
        .arg("czf")
        .arg(&archive)
        .arg("-C")
        .arg(&x)
        .arg(".")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    archive
}

#[test]
fn bundle_of_exports() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exports = root.join("exports");
    let original = make_gitlab_export(root, &exports);
    let groups = root.join("groups.tsv");
    write(root, "groups.tsv", "shop\tShop and payments\tteam\n");
    let out = root.join("bundles");
    let (ok, log) = codepilot(&[
        "bundle",
        &exports.to_string_lossy(),
        "-o",
        &out.to_string_lossy(),
        "--groups",
        &groups.to_string_lossy(),
        "--base-url",
        "https://git.example.com",
    ]);
    assert!(ok, "{log}");

    let package = out.join("shop.tar.gz");
    let list = Command::new("tar")
        .arg("tzf")
        .arg(&package)
        .output()
        .unwrap();
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    let names: Vec<&str> = list.lines().map(|l| l.trim_start_matches("./")).collect();
    for want in [
        "README.md",
        "metrics.md",
        "metrics.csv",
        "repos.csv",
        "prs.csv",
        "team/shop-api/project.bundle",
        "team/shop-api/tree/project.json",
        "team/shop-api/tree/project/merge_requests.ndjson",
    ] {
        assert!(names.contains(&want), "{want} missing in {names:?}");
    }
    assert!(
        !names
            .iter()
            .any(|n| n.ends_with(".tar.gz") || n.ends_with(".zip")),
        "an archive inside the archive: {names:?}"
    );

    // the export is copied unchanged
    let unpacked = root.join("unpacked");
    std::fs::create_dir_all(&unpacked).unwrap();
    let status = Command::new("tar")
        .arg("xzf")
        .arg(&package)
        .arg("-C")
        .arg(&unpacked)
        .status()
        .unwrap();
    assert!(status.success());
    let src = root.join("export-src/project.bundle");
    assert_eq!(
        std::fs::read(&src).unwrap(),
        std::fs::read(unpacked.join("team/shop-api/project.bundle")).unwrap()
    );
    assert!(original.is_file());

    let readme = std::fs::read_to_string(unpacked.join("README.md")).unwrap();
    assert!(readme.starts_with("# Shop and payments"), "{readme}");
    assert!(
        readme.contains(
            "**`team/shop-api`**: Shop API that takes orders and payments for the web store."
        ),
        "{readme}"
    );
    let metrics = std::fs::read_to_string(unpacked.join("metrics.csv")).unwrap();
    let row = metrics.lines().find(|l| l.starts_with("team,")).unwrap();
    let cells: Vec<&str> = row.split(',').collect();
    // # of PRs and # of Merged PRs come from merge_requests.ndjson
    assert_eq!((cells[5], cells[6]), ("2", "1"), "{metrics}");
    let repos = std::fs::read_to_string(unpacked.join("repos.csv")).unwrap();
    assert!(
        repos.contains("https://git.example.com/team/shop-api"),
        "{repos}"
    );

    // the draft of the descriptions and the index are next to the packages
    let drafts = std::fs::read_to_string(out.join("descriptions.csv")).unwrap();
    assert!(drafts.contains("team/shop-api"), "{drafts}");
    let index = std::fs::read_to_string(out.join("INDEX.csv")).unwrap();
    assert!(
        index.contains("shop.tar.gz,Shop and payments,1,1,"),
        "{index}"
    );

    // an edited description wins on the next run
    let edited = root.join("edited.csv");
    write(
        root,
        "edited.csv",
        "repo,description\nteam/shop-api,Order and payment API.\n",
    );
    let (ok, log) = codepilot(&[
        "bundle",
        &exports.to_string_lossy(),
        "-o",
        &out.to_string_lossy(),
        "--groups",
        &groups.to_string_lossy(),
        "--descriptions",
        &edited.to_string_lossy(),
    ]);
    assert!(ok, "{log}");
    let again = root.join("again");
    std::fs::create_dir_all(&again).unwrap();
    Command::new("tar")
        .arg("xzf")
        .arg(&package)
        .arg("-C")
        .arg(&again)
        .arg("./README.md")
        .status()
        .unwrap();
    let readme = std::fs::read_to_string(again.join("README.md"))
        .or_else(|_| {
            Command::new("tar")
                .arg("xzf")
                .arg(&package)
                .arg("-C")
                .arg(&again)
                .arg("README.md")
                .status()
                .unwrap();
            std::fs::read_to_string(again.join("README.md"))
        })
        .unwrap();
    assert!(
        readme.contains("**`team/shop-api`**: Order and payment API."),
        "{readme}"
    );
}

#[test]
fn bundle_rejects_a_broken_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let exports = tmp.path().join("exports");
    std::fs::create_dir_all(&exports).unwrap();
    std::fs::write(exports.join("team__broken.tar.gz"), b"not a gzip file").unwrap();
    let (ok, log) = codepilot(&[
        "bundle",
        &exports.to_string_lossy(),
        "-o",
        &tmp.path().join("out").to_string_lossy(),
    ]);
    assert!(!ok, "{log}");
    assert!(log.contains("team/broken"), "{log}");
}

fn tar_list(archive: &Path) -> String {
    let out = Command::new("tar")
        .arg("tzf")
        .arg(archive)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn scrub_export_keeps_the_structure() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exports = root.join("exports");
    let original = make_gitlab_export(root, &exports);
    let clean = root.join("clean");
    let out = root.join("out");
    let (ok, log) = codepilot(&[
        "scrub-export",
        &exports.to_string_lossy(),
        "--dest",
        &clean.to_string_lossy(),
        "-o",
        &out.to_string_lossy(),
    ]);
    assert!(ok, "{log}");

    // the same entries in the same order
    let result = clean.join("team__shop-api.tar.gz");
    assert_eq!(tar_list(&original), tar_list(&result));

    let x = root.join("unpacked");
    std::fs::create_dir_all(&x).unwrap();
    let status = Command::new("tar")
        .arg("xzf")
        .arg(&result)
        .arg("-C")
        .arg(&x)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(std::fs::read_to_string(x.join("VERSION")).unwrap(), "0.2.4");

    // the history: every branch and tag is there, nobody is named
    let repo = root.join("check.git");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "--bare"], IVAN);
    git(
        &repo,
        &[
            "fetch",
            "-q",
            &x.join("project.bundle").to_string_lossy(),
            "+refs/*:refs/*",
        ],
        IVAN,
    );
    let people = git(
        &repo,
        &["log", "--all", "--format=%an <%ae> %cn <%ce>"],
        IVAN,
    );
    assert!(!people.is_empty());
    for line in people.lines() {
        assert!(
            !line.contains("Petrenko") && !line.contains("corp.example.ua"),
            "{line}"
        );
    }
    let refs = |dir: &Path| {
        git(
            dir,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads",
                "refs/tags",
            ],
            IVAN,
        )
    };
    assert_eq!(refs(&root.join("team/shop-api")), refs(&repo));

    // the metadata: the note author is a pseudonym, the merge commit is one of the new history
    let mrs = std::fs::read_to_string(x.join("tree/project/merge_requests.ndjson")).unwrap();
    assert_eq!(mrs.lines().count(), 2);
    let first = mrs.lines().next().unwrap();
    assert!(!first.contains(r#""name":"Ivan""#), "{first}");
    assert!(!first.contains(r#""name": "Ivan""#), "{first}");
    let sha = first
        .split(r#""merge_commit_sha":""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("no merge commit id in {first}"));
    assert_eq!(
        git(&repo, &["cat-file", "-t", sha], IVAN).trim(),
        "commit",
        "the merge commit id does not follow the rewrite"
    );
    let report = std::fs::read_to_string(out.join("scrub-export-report.csv")).unwrap();
    assert!(report.contains("team__shop-api.tar.gz,clean"), "{report}");
}

#[test]
fn scrub_export_removes_listed_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exports = root.join("exports");
    make_gitlab_export(root, &exports);
    let clean = root.join("clean");
    let out = root.join("out");
    // one value from a file of the history, one from a merge request title
    write(
        root,
        "secrets.txt",
        "return sum(items)\nPAY-12 add payments\n",
    );
    let (ok, log) = codepilot(&[
        "scrub-export",
        &exports.to_string_lossy(),
        "--dest",
        &clean.to_string_lossy(),
        "-o",
        &out.to_string_lossy(),
        "--secrets",
        &root.join("secrets.txt").to_string_lossy(),
    ]);
    assert!(ok, "{log}");

    let x = root.join("unpacked");
    std::fs::create_dir_all(&x).unwrap();
    let status = Command::new("tar")
        .arg("xzf")
        .arg(clean.join("team__shop-api.tar.gz"))
        .arg("-C")
        .arg(&x)
        .status()
        .unwrap();
    assert!(status.success());
    let mrs = std::fs::read_to_string(x.join("tree/project/merge_requests.ndjson")).unwrap();
    assert!(!mrs.contains("PAY-12 add payments"), "{mrs}");
    assert!(mrs.contains("REDACTED"), "{mrs}");

    let repo = root.join("check.git");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "--bare"], IVAN);
    git(
        &repo,
        &[
            "fetch",
            "-q",
            &x.join("project.bundle").to_string_lossy(),
            "+refs/*:refs/*",
        ],
        IVAN,
    );
    let all = git(&repo, &["log", "--all", "-p", "--format=%B"], IVAN);
    assert!(!all.contains("return sum(items)"), "{all}");
    assert!(all.contains("REDACTED"), "{all}");

    let report = std::fs::read_to_string(out.join("scrub-export-report.csv")).unwrap();
    let mut lines = report.lines();
    let header: Vec<&str> = lines.next().unwrap().split(',').collect();
    let row: Vec<&str> = lines.next().unwrap().split(',').collect();
    let col = header
        .iter()
        .position(|h| *h == "leftover_secrets")
        .unwrap();
    assert_eq!(row[col], "0", "{report}");
    assert_eq!(row[1], "clean", "{report}");
}

#[test]
fn scrub_export_newest_default() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exports = root.join("exports");
    let archive = make_gitlab_export(root, &exports);
    // the current code moves to a release branch; the project still calls main the default
    let repo = root.join("team/shop-api");
    git(
        &repo,
        &["checkout", "-q", "-b", "release/2.0", "main"],
        IVAN,
    );
    write(
        &repo,
        "src/refunds.py",
        "def refund(order):\n    return order\n",
    );
    // the release branch also brings a submodule
    write(
        &repo,
        ".gitmodules",
        "[submodule \"deps\"]\n\tpath = deps\n\turl = ../deps.git\n",
    );
    git(&repo, &["add", "."], IVAN);
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,1111111111111111111111111111111111111111,deps",
        ],
        IVAN,
    );
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["commit", "-q", "-m", "refunds"])
        .env("GIT_AUTHOR_NAME", IVAN.0)
        .env("GIT_AUTHOR_EMAIL", IVAN.1)
        .env("GIT_COMMITTER_NAME", IVAN.0)
        .env("GIT_COMMITTER_EMAIL", IVAN.1)
        .env("GIT_COMMITTER_DATE", "2035-01-01T00:00:00Z")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success());
    git(&repo, &["checkout", "-q", "main"], IVAN);
    let x = root.join("export-src");
    std::fs::remove_file(x.join("project.bundle")).unwrap();
    git(
        &repo,
        &[
            "bundle",
            "create",
            "-q",
            &x.join("project.bundle").to_string_lossy(),
            "--all",
        ],
        IVAN,
    );
    let packed = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("czf")
        .arg(&archive)
        .arg("-C")
        .arg(&x)
        .arg(".")
        .status()
        .unwrap();
    assert!(packed.success());

    let unpack = |dir: &Path| {
        let x = dir.join("unpacked");
        std::fs::create_dir_all(&x).unwrap();
        let status = Command::new("tar")
            .arg("xzf")
            .arg(dir.join("team__shop-api.tar.gz"))
            .arg("-C")
            .arg(&x)
            .status()
            .unwrap();
        assert!(status.success());
        let heads = Command::new("git")
            .args(["bundle", "list-heads"])
            .arg(x.join("project.bundle"))
            .output()
            .unwrap();
        let heads = String::from_utf8_lossy(&heads.stdout).into_owned();
        let id = |name: &str| {
            heads
                .lines()
                .find(|l| l.ends_with(name))
                .and_then(|l| l.split(' ').next())
                .unwrap_or_default()
                .to_string()
        };
        let project = std::fs::read_to_string(x.join("tree/project.json")).unwrap();
        (
            id(" HEAD"),
            id(" refs/heads/main"),
            id(" refs/heads/release/2.0"),
            project,
        )
    };

    // without the option the default branch stays what the export says
    let plain = root.join("plain");
    let (ok, log) = codepilot(&[
        "scrub-export",
        &exports.to_string_lossy(),
        "--dest",
        &plain.to_string_lossy(),
        "-o",
        &root.join("out1").to_string_lossy(),
    ]);
    assert!(ok, "{log}");
    let (head, main, _, project) = unpack(&plain);
    assert_eq!(head, main);
    assert!(project.contains(r#""default_branch": "main""#), "{project}");

    let newest = root.join("newest");
    let (ok, log) = codepilot(&[
        "scrub-export",
        &exports.to_string_lossy(),
        "--dest",
        &newest.to_string_lossy(),
        "-o",
        &root.join("out2").to_string_lossy(),
        "--newest-default",
    ]);
    assert!(ok, "{log}");
    let (head, main, release, project) = unpack(&newest);
    assert_eq!(head, release);
    assert_ne!(head, main);
    assert!(
        project.contains(r#""default_branch":"release/2.0""#),
        "{project}"
    );
    let report = std::fs::read_to_string(root.join("out2/scrub-export-report.csv")).unwrap();
    assert!(report.contains(",release/2.0,main,"), "{report}");

    // the new default branch has a submodule: a final commit in the archive removes it
    let stripped = root.join("stripped");
    let (ok, log) = codepilot(&[
        "scrub-export",
        &exports.to_string_lossy(),
        "--dest",
        &stripped.to_string_lossy(),
        "-o",
        &root.join("out3").to_string_lossy(),
        "--newest-default",
        "--strip-submodules",
    ]);
    assert!(ok, "{log}");
    let (head, _, with_commit, _) = unpack(&stripped);
    assert_eq!(head, with_commit);
    assert_ne!(head, release, "no commit was added");
    let check = root.join("check.git");
    std::fs::create_dir_all(&check).unwrap();
    git(&check, &["init", "-q", "--bare"], IVAN);
    for (dir, name) in [(&newest, "before"), (&stripped, "after")] {
        git(
            &check,
            &[
                "fetch",
                "-q",
                &dir.join("unpacked/project.bundle").to_string_lossy(),
                &format!("+refs/heads/release/2.0:refs/heads/{name}"),
            ],
            IVAN,
        );
    }
    let before = git(&check, &["ls-tree", "-r", "before"], IVAN);
    let after = git(&check, &["ls-tree", "-r", "after"], IVAN);
    assert!(before.contains("160000 commit") && before.contains(".gitmodules"));
    assert!(
        !after.contains("160000") && !after.contains(".gitmodules"),
        "{after}"
    );
    assert!(after.contains("src/refunds.py"), "{after}");
    // one commit more than before, and it is the last one (the two runs have their own
    // pseudonyms, so the commit ids themselves differ)
    let count = |rev: &str| -> u32 {
        git(&check, &["rev-list", "--count", rev], IVAN)
            .trim()
            .parse()
            .unwrap()
    };
    assert_eq!(count("after"), count("before") + 1);
    assert_eq!(
        git(&check, &["log", "-1", "--format=%s", "after"], IVAN).trim(),
        "Remove submodules"
    );
    let report = std::fs::read_to_string(root.join("out3/scrub-export-report.csv")).unwrap();
    let mut lines = report.lines();
    let header: Vec<&str> = lines.next().unwrap().split(',').collect();
    let row: Vec<&str> = lines.next().unwrap().split(',').collect();
    let col = header
        .iter()
        .position(|h| *h == "submodules_removed")
        .unwrap();
    assert_eq!(row[col], "1", "{report}");
}
