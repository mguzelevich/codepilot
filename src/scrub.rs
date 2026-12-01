//! Rewrites a repository into a clean bare copy: identities, commit and tag messages, file
//! contents and unwanted paths, through `git fast-export | filter | git fast-import`.
//! The source repository is only read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

use crate::authors::{PSEUDO_DOMAIN, Replacer};
use crate::gitx::{self, RepoDir};
use crate::pii::{self, Counts};
use crate::prs::PrFile;
use crate::rename::Renamer;

const DROP_NS: &str = "refs/codepilot-drop/";
/// larger blobs are copied as they are: they are media or data, not text people wrote
const MAX_BLOB: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct Options {
    /// remove dependency directories, dumps, logs, crash files and personal photos
    pub delete_paths: bool,
    /// run the generic detectors (addresses, phones, cards, secrets) over file contents
    pub redact_blobs: bool,
}

#[derive(Default, Debug)]
pub struct Outcome {
    pub commits: u64,
    pub identities: u64,
    pub messages: u64,
    pub blobs: u64,
    pub blobs_emptied: u64,
    /// removed path prefix -> kind
    pub deleted: BTreeMap<String, &'static str>,
    pub counts: Counts,
    /// old commit id -> new commit id
    pub sha_map: HashMap<String, String>,
    /// identities in the result that are neither pseudonyms nor kept bots
    pub leftover_identities: Vec<String>,
    /// files at HEAD that still contain an address from the registry
    pub leftover_files: u64,
    /// places that still hold an old name of --rename: files at HEAD, paths, refs, messages
    pub leftover_renames: Vec<String>,
}

struct RefPlan {
    /// source refs that end up in the result
    kept: Vec<String>,
    shadowed: BTreeSet<String>,
}

fn plan_refs(dir: &Path) -> Result<RefPlan> {
    let out = gitx::run(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
    )?;
    let refs: Vec<String> = gitx::lossy(&out).lines().map(str::to_string).collect();
    let remote_branches: BTreeSet<&str> = refs
        .iter()
        .filter_map(|r| r.strip_prefix("refs/remotes/origin/"))
        .collect();
    let mut plan = RefPlan {
        kept: Vec::new(),
        shadowed: BTreeSet::new(),
    };
    for r in &refs {
        if let Some(branch) = r.strip_prefix("refs/heads/")
            && remote_branches.contains(branch)
        {
            // the server's branch is the one that is delivered
            plan.shadowed.insert(r.clone());
        } else if !(r.starts_with("refs/remotes/") && r.ends_with("/HEAD")) {
            plan.kept.push(r.clone());
        }
    }
    Ok(plan)
}

fn rename_ref(name: &str, plan: &RefPlan) -> String {
    if plan.shadowed.contains(name) {
        return format!("{DROP_NS}{}", &name[5..]);
    }
    match name.strip_prefix("refs/remotes/") {
        Some(rest) if rest.ends_with("/HEAD") || rest == "HEAD" => {
            format!("{DROP_NS}remotes/{rest}")
        }
        Some(rest) => format!(
            "refs/heads/{}",
            rest.strip_prefix("origin/").unwrap_or(rest)
        ),
        None => name.to_string(),
    }
}

fn count_commits(dir: &Path, refs: Option<&[String]>) -> Result<u64> {
    let mut cmd = gitx::command(dir);
    cmd.args(["rev-list", "--count"]);
    match refs {
        Some(_) => cmd.arg("--stdin"),
        None => cmd.arg("--all"),
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    if let Some(refs) = refs {
        stdin.write_all((refs.join("\n") + "\n").as_bytes())?;
    }
    drop(stdin);
    let out = child.wait_with_output()?;
    Ok(gitx::lossy(&out.stdout).trim().parse().unwrap_or(0))
}

/// blob id -> paths it had anywhere in the history (a few are enough to judge it)
fn blob_paths(dir: &Path, refs: &[String]) -> Result<HashMap<String, Vec<String>>> {
    let mut child = gitx::command(dir)
        .args(["rev-list", "--objects", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let list = refs.join("\n") + "\n";
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(list.as_bytes());
    });
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for line in BufReader::new(child.stdout.take().unwrap()).split(b'\n') {
        let line = line?;
        let Some(space) = line.iter().position(|b| *b == b' ') else {
            continue;
        };
        let paths = map.entry(gitx::lossy(&line[..space])).or_default();
        if paths.len() < 8 {
            paths.push(gitx::lossy(&line[space + 1..]));
        }
    }
    let _ = writer.join();
    child.wait()?;
    Ok(map)
}

/// path of a filechange command: C-style quoted when it has special characters
fn unquote(token: &[u8]) -> String {
    if token.len() < 2 || token[0] != b'"' || token[token.len() - 1] != b'"' {
        return gitx::lossy(token);
    }
    let inner = &token[1..token.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] != b'\\' || i + 1 >= inner.len() {
            out.push(inner[i]);
            i += 1;
            continue;
        }
        i += 1;
        match inner[i] {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'0'..=b'7' => {
                let end = (i + 3).min(inner.len());
                let digits: Vec<u8> = inner[i..end]
                    .iter()
                    .copied()
                    .take_while(|b| (b'0'..=b'7').contains(b))
                    .collect();
                out.push(u8::from_str_radix(&gitx::lossy(&digits), 8).unwrap_or(b'?'));
                i += digits.len() - 1;
            }
            other => out.push(other),
        }
        i += 1;
    }
    gitx::lossy(&out)
}

struct Filter<'a> {
    replacer: &'a Replacer,
    renamer: Option<&'a Renamer>,
    options: Options,
    plan: &'a RefPlan,
    paths: HashMap<String, Vec<String>>,
    drop_cache: HashMap<String, bool>,
    out: Outcome,
    /// commit mark -> original id
    originals: HashMap<String, String>,
}

impl Filter<'_> {
    /// --rename applied to a piece of the stream
    fn ren(&mut self, data: Vec<u8>) -> Vec<u8> {
        match self.renamer.and_then(|r| r.apply(&data)) {
            Some((new, n)) => {
                self.out.counts.add("renamed", n);
                new
            }
            None => data,
        }
    }

    fn dropped(&mut self, path: &str) -> bool {
        if !self.options.delete_paths {
            return false;
        }
        if let Some(hit) = self.drop_cache.get(path) {
            return *hit;
        }
        let hit = match pii::drop_path(path) {
            Some((kind, prefix)) => {
                self.out.deleted.insert(prefix, kind);
                true
            }
            None => false,
        };
        self.drop_cache.insert(path.to_string(), hit);
        hit
    }

    fn blob(&mut self, oid: &str, data: Vec<u8>) -> Vec<u8> {
        let paths = self.paths.get(oid).cloned().unwrap_or_default();
        if !paths.is_empty() && paths.iter().all(|p| self.dropped(p)) {
            // no commit will refer to it; its content must not end up in the pack either
            self.out.blobs_emptied += 1;
            return Vec::new();
        }
        // a listed secret goes from every kind of file: binary, lock file or text
        let data = match self.options.redact_blobs {
            true => match self.replacer.replace_literals(&data, &mut self.out.counts) {
                Some(new) => {
                    self.out.blobs += 1;
                    new
                }
                None => data,
            },
            false => data,
        };
        if data.is_empty() || data[..data.len().min(8000)].contains(&0) {
            return data;
        }
        if paths
            .iter()
            .any(|p| pii::is_binary_ext(p) && !pii::is_config_file(p))
        {
            // SVG is XML: a name in it is renamed, but it is not scrubbed like prose
            if paths.iter().all(|p| p.to_lowercase().ends_with(".svg")) {
                return self.ren(data);
            }
            return data;
        }
        if paths.iter().any(|p| pii::is_frozen(p)) {
            // lock files and bundles are not scrubbed, but a name is renamed everywhere
            return self.ren(data);
        }
        let mut counts = Counts::default();
        let mut new = if self.options.redact_blobs {
            self.replacer.scrub_text(&data, &mut counts)
        } else {
            self.replacer.replace_aliases(&data, &mut counts)
        };
        // configuration files keep secrets without quotes, which the generic detectors skip
        if self.options.redact_blobs && paths.iter().any(|p| pii::is_config_file(p)) {
            let current = new.as_deref().unwrap_or(&data);
            if let Ok(text) = std::str::from_utf8(current)
                && let Some(redacted) = pii::redact_config(text, &mut counts)
            {
                new = Some(redacted.into_bytes());
            }
        }
        let text = match new {
            Some(new) => {
                self.out.blobs += 1;
                self.out.counts.merge(&counts);
                new
            }
            None => data,
        };
        self.ren(text)
    }

    /// `author Name <email> 1700000000 +0200`
    fn ident(&mut self, line: &[u8]) -> Vec<u8> {
        let text = gitx::lossy(line);
        let (Some(open), Some(close)) = (text.rfind('<'), text.rfind('>')) else {
            return line.to_vec();
        };
        let Some(space) = text.find(' ') else {
            return line.to_vec();
        };
        if open < space || close < open {
            return line.to_vec();
        }
        let (name, email) = (text[space + 1..open].trim(), &text[open + 1..close]);
        let (new_name, new_email) = self.replacer.ident(name, email);
        if new_name != name || new_email != email {
            self.out.identities += 1;
        }
        format!(
            "{} {} <{}>{}",
            &text[..space],
            new_name,
            new_email,
            &text[close + 1..]
        )
        .into_bytes()
    }

    fn run(&mut self, input: impl Read, output: impl Write) -> Result<()> {
        let mut rd = BufReader::with_capacity(1 << 16, input);
        let mut wr = BufWriter::with_capacity(1 << 16, output);
        let mut line: Vec<u8> = Vec::new();
        let (mut in_blob, mut in_commit) = (false, false);
        let (mut mark, mut oid) = (String::new(), String::new());
        // File changes of the current commit, written with the deletions first: when a submodule
        // becomes a directory, fast-export emits `M dir/file` before `D dir`, and fast-import
        // would then delete the new files.
        let (mut deletes, mut changes): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
        let flush = |wr: &mut BufWriter<_>, d: &mut Vec<Vec<u8>>, c: &mut Vec<Vec<u8>>| {
            for l in d.drain(..).chain(c.drain(..)) {
                wr.write_all(&l)?;
            }
            Ok::<_, std::io::Error>(())
        };
        loop {
            line.clear();
            if rd.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let body = line.strip_suffix(b"\n").unwrap_or(&line);
            if !(body.starts_with(b"M ") || body.starts_with(b"D ")) {
                flush(&mut wr, &mut deletes, &mut changes)?;
            }
            if body == b"blob" {
                (in_blob, in_commit) = (true, false);
                oid.clear();
                wr.write_all(&line)?;
            } else if let Some(name) = body.strip_prefix(b"commit ") {
                (in_blob, in_commit) = (false, true);
                self.out.commits += 1;
                let name = rename_ref(&gitx::lossy(name), self.plan);
                let name = self.ren(name.into_bytes());
                wr.write_all(b"commit ")?;
                wr.write_all(&name)?;
                wr.write_all(b"\n")?;
            } else if let Some(name) = body.strip_prefix(b"reset ") {
                (in_blob, in_commit) = (false, false);
                let name = rename_ref(&gitx::lossy(name), self.plan);
                let name = self.ren(name.into_bytes());
                wr.write_all(b"reset ")?;
                wr.write_all(&name)?;
                wr.write_all(b"\n")?;
            } else if body.starts_with(b"tag ") {
                (in_blob, in_commit) = (false, false);
                let line = self.ren(line.clone());
                wr.write_all(&line)?;
            } else if let Some(m) = body.strip_prefix(b"mark ") {
                mark = gitx::lossy(m);
                wr.write_all(&line)?;
            } else if let Some(o) = body.strip_prefix(b"original-oid ") {
                // not passed on: the new repository has its own ids
                oid = gitx::lossy(o);
                if in_commit {
                    self.originals.insert(mark.clone(), oid.clone());
                }
            } else if body.starts_with(b"author ")
                || body.starts_with(b"committer ")
                || body.starts_with(b"tagger ")
            {
                let new = self.ident(body);
                let new = self.ren(new);
                wr.write_all(&new)?;
                wr.write_all(b"\n")?;
            } else if let Some(size) = body.strip_prefix(b"data ") {
                let size: usize = gitx::lossy(size)
                    .trim()
                    .parse()
                    .map_err(|_| anyhow!("unexpected data header in the export stream"))?;
                if in_blob && size > MAX_BLOB {
                    let paths = self.paths.get(&oid).cloned().unwrap_or_default();
                    if !paths.is_empty() && paths.iter().all(|p| self.dropped(p)) {
                        self.out.blobs_emptied += 1;
                        std::io::copy(&mut (&mut rd).take(size as u64), &mut std::io::sink())?;
                        wr.write_all(b"data 0\n")?;
                    } else if self.options.redact_blobs
                        || paths.iter().any(|p| pii::is_bulk_data(p))
                    {
                        // too big to read: an export, an image of a build, an archive. What
                        // cannot be checked is not delivered: the path stays, the content
                        // does not
                        self.out.blobs_emptied += 1;
                        std::io::copy(&mut (&mut rd).take(size as u64), &mut std::io::sink())?;
                        let note = b"removed: file over 64 MB, too big to check\n";
                        writeln!(wr, "data {}", note.len())?;
                        wr.write_all(note)?;
                    } else {
                        wr.write_all(&line)?;
                        std::io::copy(&mut (&mut rd).take(size as u64), &mut wr)?;
                    }
                } else {
                    let mut data = vec![0u8; size];
                    rd.read_exact(&mut data)?;
                    let data = if in_blob {
                        self.blob(&oid.clone(), data)
                    } else {
                        // commit or tag message
                        let mut counts = Counts::default();
                        let message = match self.replacer.scrub_text(&data, &mut counts) {
                            Some(new) => {
                                self.out.messages += 1;
                                self.out.counts.merge(&counts);
                                new
                            }
                            None => data,
                        };
                        self.ren(message)
                    };
                    writeln!(wr, "data {}", data.len())?;
                    wr.write_all(&data)?;
                }
                // the newline after the payload is optional in the stream; always written here
                if rd.fill_buf()?.first() == Some(&b'\n') {
                    rd.consume(1);
                }
                wr.write_all(b"\n")?;
                in_blob = false;
            } else if body.starts_with(b"M ") {
                let mut fields = body.splitn(4, |b| *b == b' ');
                let (_, _mode, dataref, path) =
                    (fields.next(), fields.next(), fields.next(), fields.next());
                if dataref == Some(b"inline") {
                    bail!("inline file data in the export stream is not supported");
                }
                match path {
                    Some(p) if self.dropped(&unquote(p)) => {}
                    // mode and data reference cannot hold a name: the whole line is renamed
                    _ => {
                        let line = self.ren(line.clone());
                        changes.push(line);
                    }
                }
            } else if let Some(path) = body.strip_prefix(b"D ") {
                if !self.dropped(&unquote(path)) {
                    let line = self.ren(line.clone());
                    deletes.push(line);
                }
            } else {
                wr.write_all(&line)?;
            }
        }
        flush(&mut wr, &mut deletes, &mut changes)?;
        wr.flush()?;
        Ok(())
    }
}

fn git_at_least(major: u32, minor: u32) -> bool {
    let Ok(out) = Command::new("git").arg("version").output() else {
        return false;
    };
    let text = gitx::lossy(&out.stdout);
    let mut nums = text
        .split_whitespace()
        .nth(2)
        .unwrap_or("")
        .split('.')
        .map(|n| n.parse::<u32>().unwrap_or(0));
    (nums.next().unwrap_or(0), nums.next().unwrap_or(0)) >= (major, minor)
}

fn is_bare_repo(dir: &Path) -> bool {
    dir.join("HEAD").is_file() && dir.join("objects").is_dir() && !dir.join(".git").exists()
}

pub fn scrub_repo(
    repo: &RepoDir,
    dest: &Path,
    replacer: &Replacer,
    options: Options,
    renamer: Option<&Renamer>,
) -> Result<Outcome> {
    let src = &repo.path;
    let plan = plan_refs(src)?;
    if plan.kept.is_empty() {
        bail!("no branches or tags");
    }
    let expected = count_commits(src, Some(&plan.kept))?;
    if dest.exists() {
        if !is_bare_repo(dest) {
            bail!(
                "{} exists and is not a repository made by scrub",
                dest.display()
            );
        }
        std::fs::remove_dir_all(dest)?;
    }
    std::fs::create_dir_all(dest)?;
    let init = Command::new("git")
        .args(["init", "--bare", "--quiet"])
        .arg(dest)
        .output()?;
    if !init.status.success() {
        bail!("git init: {}", gitx::lossy(&init.stderr).trim());
    }
    // On macOS `git init` sets core.ignorecase, and fast-import then applies the deletion in a
    // case-only rename (`D foo.java` next to `M Foo.java`) to the new file: the file is lost.
    for key in ["core.ignorecase", "core.precomposeunicode"] {
        gitx::run(dest, &["config", key, "false"])?;
    }
    let result = rewrite(repo, dest, replacer, options, renamer, &plan, expected);
    if result.is_err() {
        // a half-written repository must not be taken for a clean one
        let _ = std::fs::remove_dir_all(dest);
    }
    result
}

fn rewrite(
    repo: &RepoDir,
    dest: &Path,
    replacer: &Replacer,
    options: Options,
    renamer: Option<&Renamer>,
    plan: &RefPlan,
    expected: u64,
) -> Result<Outcome> {
    let src = &repo.path;
    let mut all_refs = plan.kept.clone();
    all_refs.extend(plan.shadowed.iter().cloned());
    let paths = blob_paths(src, &all_refs)?;

    let mut export = gitx::command(src);
    export.args([
        "-c",
        "core.ignorecase=false",
        "-c",
        "core.precomposeunicode=false",
        "fast-export",
        "--show-original-ids",
        "--signed-tags=strip",
        "--tag-of-filtered-object=rewrite",
        "--reencode=yes",
    ]);
    if git_at_least(2, 50) {
        export.arg("--signed-commits=strip");
    }
    export.args(["--branches", "--remotes", "--tags"]);
    let mut exporter = export
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git fast-export")?;
    let marks = dest.join("codepilot-marks");
    let mut importer = gitx::command(dest)
        .args(["fast-import", "--force", "--quiet"])
        .arg(format!("--export-marks={}", marks.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git fast-import")?;
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    };
    let export_err = drain(Box::new(exporter.stderr.take().unwrap()));
    let import_err = drain(Box::new(importer.stderr.take().unwrap()));

    let mut filter = Filter {
        replacer,
        renamer,
        options,
        plan,
        paths,
        drop_cache: HashMap::new(),
        out: Outcome::default(),
        originals: HashMap::new(),
    };
    let piped = filter.run(
        exporter.stdout.take().unwrap(),
        importer.stdin.take().unwrap(),
    );
    let export_ok = exporter.wait()?.success();
    let import_ok = importer.wait()?.success();
    let errors = format!(
        "{}{}",
        export_err.join().unwrap_or_default(),
        import_err.join().unwrap_or_default()
    );
    let errors: Vec<&str> = errors
        .lines()
        .filter(|l| l.starts_with("fatal") || l.starts_with("error"))
        .collect();
    if !export_ok || !import_ok {
        let reason = errors
            .first()
            .map(|e| e.to_string())
            .or_else(|| piped.as_ref().err().map(|e| format!("{e:#}")));
        bail!(
            "history rewrite failed: {}",
            reason.unwrap_or_else(|| "git fast-export / fast-import failed".into())
        );
    }
    piped?;
    let missing = tree_mismatches(src, dest, plan, &mut filter)?;
    if !missing.is_empty() {
        bail!(
            "files differ from the source at {} branch or tag tips, e.g. {}",
            missing.len(),
            missing
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    let mut out = filter.out;

    if let Ok(text) = std::fs::read_to_string(&marks) {
        for line in text.lines() {
            if let Some((mark, sha)) = line.split_once(' ')
                && let Some(old) = filter.originals.get(mark)
            {
                out.sha_map.insert(old.clone(), sha.to_string());
            }
        }
    }
    let _ = std::fs::remove_file(&marks);

    // refs that only carried commits through the stream
    if let Ok(list) = gitx::run(
        dest,
        &[
            "for-each-ref",
            "--format=%(refname)",
            DROP_NS.trim_end_matches('/'),
        ],
    ) {
        for name in gitx::lossy(&list).lines() {
            gitx::run(dest, &["update-ref", "-d", name])?;
        }
    }
    let head = gitx::text(src, &["symbolic-ref", "-q", "HEAD"])
        .into_iter()
        .chain(
            gitx::text(src, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
                .map(|r| rename_ref(&r, plan)),
        )
        .chain(gitx::text(
            dest,
            &[
                "for-each-ref",
                "--count=1",
                "--format=%(refname)",
                "refs/heads",
            ],
        ))
        .find(|r| gitx::text(dest, &["rev-parse", "--verify", "-q", r]).is_some());
    if let Some(head) = head {
        let head = renamer.map_or(head.clone(), |r| r.apply_str(&head));
        gitx::run(dest, &["symbolic-ref", "HEAD", &head])?;
    }
    // the dropped refs may have left unreachable commits and blobs with the old content
    gitx::run(
        dest,
        &["-c", "gc.reflogExpire=now", "gc", "--prune=now", "--quiet"],
    )?;

    let got = count_commits(dest, None)?;
    if got != expected {
        bail!("commit count changed: {expected} in the source, {got} after the rewrite");
    }

    let idents = gitx::run(dest, &["log", "--all", "--format=%an <%ae>%n%cn <%ce>"])?;
    let mut seen: BTreeSet<String> = gitx::lossy(&idents).lines().map(str::to_string).collect();
    if let Ok(tags) = gitx::run(
        dest,
        &[
            "for-each-ref",
            "--format=%(taggername) %(taggeremail)",
            "refs/tags",
        ],
    ) {
        seen.extend(
            gitx::lossy(&tags)
                .lines()
                .filter(|l| l.contains('<'))
                .map(str::to_string),
        );
    }
    let forbidden: BTreeSet<String> = replacer.forbidden().into_iter().collect();
    for ident in seen {
        let email = ident
            .rsplit_once('<')
            .map_or("", |(_, e)| e.trim_end_matches('>'))
            .to_lowercase();
        if forbidden.contains(&email)
            || !(email.ends_with(PSEUDO_DOMAIN) || replacer.ident("", &email).1 == email)
        {
            out.leftover_identities.push(ident);
        }
    }
    if !forbidden.is_empty() && gitx::text(dest, &["rev-parse", "--verify", "-q", "HEAD"]).is_some()
    {
        let list = dest.join("codepilot-forbidden");
        std::fs::write(
            &list,
            forbidden.iter().cloned().collect::<Vec<_>>().join("\n"),
        )?;
        let found = gitx::command(dest)
            .args(["grep", "-I", "-i", "-l", "-F", "-f"])
            .arg(&list)
            .arg("HEAD")
            .output()?;
        let _ = std::fs::remove_file(&list);
        out.leftover_files = gitx::lossy(&found.stdout)
            .lines()
            .filter(|l| !pii::is_frozen(l))
            .count() as u64;
    }
    if let Some(r) = renamer {
        out.leftover_renames = rename_leftovers(dest, r);
    }
    Ok(out)
}

/// whether a path of the result was removed on purpose; with --rename the path is already renamed,
/// and the drop rules see the same kinds of names either way
fn original_dropped(filter: &mut Filter, path: &str) -> bool {
    filter.dropped(path)
}

/// Places in the result that still hold an old name: text files at HEAD, paths at HEAD, refs and
/// commit messages. Searched without regard to case.
fn rename_leftovers(dest: &Path, renamer: &Renamer) -> Vec<String> {
    let patterns = renamer.leftover_patterns();
    let mut found = Vec::new();
    let list = dest.join("codepilot-renamed");
    if std::fs::write(&list, patterns.join("\n")).is_err() {
        return found;
    }
    let has_head = gitx::text(dest, &["rev-parse", "--verify", "-q", "HEAD"]).is_some();
    if has_head
        && let Ok(out) = gitx::command(dest)
            .args(["grep", "-I", "-i", "-c", "-F", "-f"])
            .arg(&list)
            .arg("HEAD")
            .output()
    {
        for l in gitx::lossy(&out.stdout).lines() {
            let path = l.trim_start_matches("HEAD:");
            let path = path.rsplit_once(':').map_or(path, |(p, _)| p);
            // a match inside embedded base64 (an image in an SVG, a key) is random text
            let real = gitx::run(dest, &["show", &format!("HEAD:{path}")])
                .map(|blob| outside_base64(&blob, &patterns))
                .unwrap_or(true);
            if real {
                found.push(format!("file {path}"));
            }
        }
    }
    let _ = std::fs::remove_file(&list);
    let hit = |s: &str| {
        let l = s.to_lowercase();
        patterns.iter().any(|p| l.contains(p.as_str()))
    };
    if has_head && let Some(paths) = tree_paths(dest, "HEAD") {
        found.extend(
            paths
                .into_iter()
                .filter(|p| hit(p))
                .map(|p| format!("path {p}")),
        );
    }
    if let Some(refs) = gitx::text(dest, &["for-each-ref", "--format=%(refname)"]) {
        found.extend(refs.lines().filter(|r| hit(r)).map(|r| format!("ref {r}")));
    }
    if let Ok(log) = gitx::run(dest, &["log", "--all", "--format=%H %B%x00"]) {
        let n = gitx::lossy(&log).split('\0').filter(|m| hit(m)).count();
        if n > 0 {
            found.push(format!("{n} commit messages"));
        }
    }
    found
}

/// Whether one of the words occurs, without regard to case, outside a long base64 run.
fn outside_base64(data: &[u8], words: &[String]) -> bool {
    let lower = data.to_ascii_lowercase();
    for w in words {
        let w = w.as_bytes();
        let mut from = 0;
        while let Some(pos) = lower[from..].windows(w.len()).position(|x| x == w) {
            let (start, end) = (from + pos, from + pos + w.len());
            let base64 = crate::rename::opaque_run(data, start, end);
            if !base64 {
                return true;
            }
            from = end;
        }
    }
    false
}

fn tree_paths(dir: &Path, rev: &str) -> Option<BTreeSet<String>> {
    let tree = gitx::text(
        dir,
        &["rev-parse", "--verify", "-q", &format!("{rev}^{{tree}}")],
    )?;
    let out = gitx::run(dir, &["ls-tree", "-r", "-z", "--name-only", &tree]).ok()?;
    Some(
        out.split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(gitx::lossy)
            .collect(),
    )
}

/// Files at the tip of every kept branch and tag, source against result. A file may only be
/// missing when it was removed on purpose; anything else is lost data. One line per differing
/// tip.
fn tree_mismatches(
    src: &Path,
    dest: &Path,
    plan: &RefPlan,
    filter: &mut Filter,
) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for name in &plan.kept {
        let Some(tree) = gitx::text(
            src,
            &["rev-parse", "--verify", "-q", &format!("{name}^{{tree}}")],
        ) else {
            continue;
        };
        if !seen.insert(tree) {
            continue;
        }
        let Some(before) = tree_paths(src, name) else {
            continue;
        };
        let ren = |s: &str| filter.renamer.map_or(s.to_string(), |r| r.apply_str(s));
        let after = tree_paths(dest, &ren(&rename_ref(name, plan))).unwrap_or_default();
        let before: BTreeSet<String> = before.iter().map(|p| ren(p)).collect();
        let missing: Vec<&String> = before
            .iter()
            .filter(|p| !after.contains(*p) && !original_dropped(filter, p))
            .collect();
        let extra: Vec<&String> = after.iter().filter(|p| !before.contains(*p)).collect();
        if !missing.is_empty() || !extra.is_empty() {
            let short = name
                .trim_start_matches("refs/remotes/origin/")
                .trim_start_matches("refs/");
            let sample = missing
                .first()
                .map(|p| format!("missing {p}"))
                .or_else(|| extra.first().map(|p| format!("unexpected {p}")))
                .unwrap_or_default();
            found.push(format!(
                "{short}: {} missing, {} unexpected ({sample})",
                missing.len(),
                extra.len()
            ));
        }
    }
    Ok(found)
}

/// PR metadata for the cleaned repository: people become pseudonyms, texts are scrubbed and
/// commit ids follow the rewritten history.
pub fn scrub_prs(
    file: &PrFile,
    replacer: &Replacer,
    renamer: Option<&Renamer>,
    sha_map: &HashMap<String, String>,
    counts: &mut Counts,
) -> PrFile {
    let ren = |s: &str| renamer.map_or(s.to_string(), |r| r.apply_str(s));
    let remap = |sha: &str| sha_map.get(sha).cloned().unwrap_or_default();
    let mut out = file.clone();
    for pr in &mut out.prs {
        pr.author = replacer.person(&pr.author);
        pr.participants = pr.participants.iter().map(|p| replacer.person(p)).collect();
        pr.title = ren(&replacer.scrub_str(&pr.title, counts));
        pr.body = ren(&replacer.scrub_str(&pr.body, counts));
        pr.source_branch = ren(&pr.source_branch);
        pr.author.login = ren(&pr.author.login);
        pr.author.name = ren(&pr.author.name);
        pr.merge_sha = remap(&pr.merge_sha);
        pr.base_sha = remap(&pr.base_sha);
        pr.head_sha = remap(&pr.head_sha);
    }
    out.repo = ren(&out.repo);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_are_not_leftovers() {
        let words = vec!["acme".to_string()];
        let img = b"<image href=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkAcMeV6+YZp0gE0+5NvHT7LN1357up3Mk00\"/>";
        assert!(!outside_base64(img, &words));
        assert!(outside_base64(b"<title>Acme</title>", &words));
    }

    #[test]
    fn quoted_paths() {
        assert_eq!(unquote(b"plain/path.txt"), "plain/path.txt");
        assert_eq!(unquote(b"\"a b\\\"c\\\\d\\tx\""), "a b\"c\\d\tx");
        assert_eq!(unquote(b"\"\\321\\204.txt\""), "ф.txt");
    }

    #[test]
    fn refs() {
        let plan = RefPlan {
            kept: vec![],
            shadowed: ["refs/heads/main".to_string()].into(),
        };
        assert_eq!(
            rename_ref("refs/remotes/origin/main", &plan),
            "refs/heads/main"
        );
        assert_eq!(
            rename_ref("refs/remotes/origin/feature/x", &plan),
            "refs/heads/feature/x"
        );
        assert_eq!(
            rename_ref("refs/remotes/upstream/dev", &plan),
            "refs/heads/upstream/dev"
        );
        assert_eq!(
            rename_ref("refs/heads/main", &plan),
            "refs/codepilot-drop/heads/main"
        );
        assert_eq!(
            rename_ref("refs/heads/local-only", &plan),
            "refs/heads/local-only"
        );
        assert_eq!(
            rename_ref("refs/remotes/origin/HEAD", &plan),
            "refs/codepilot-drop/remotes/origin/HEAD"
        );
        assert_eq!(rename_ref("refs/tags/v1", &plan), "refs/tags/v1");
    }
}
