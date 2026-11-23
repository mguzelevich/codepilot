# codepilot

A Rust CLI that collects repositories from
GitHub, GitLab and Bitbucket, computes the CODE METRICS sheet as Markdown and CSV, and writes clean
copies of the repositories in which people are pseudonyms and personal data is gone.

Listing, cloning and configuration come from the [gitall-cli](https://crates.io/crates/gitall-cli)
crate (library `gitall`). Needs `git` 2.36 or newer. No Docker, cloc or ctags.

```sh
cargo install --path .        # installs `codepilot`
cargo test                    # unit tests and end-to-end tests, no network
```

## Pipeline

```sh
cp .env.example .env                              # tokens and the clone root
codepilot sync                                    # 1. clone what is missing, update the rest
codepilot prs                                     # 2. PR / MR state, discussion, linked issues
codepilot metrics ~/src/codepilot                 # 3. metrics.md, metrics.csv, repos.csv, prs.csv
codepilot authors ~/src/codepilot                 # 4. author registry: review and edit it
codepilot scrub ~/src/codepilot --dest ~/clean    # 5. clean copies and scrub-report.md
codepilot metrics ~/clean -o clean-metrics        #    the same sheet for what is delivered
```

Steps 3 to 5 work on any directory of git repositories, working clones or bare, without tokens.
Steps 1 and 2 are optional: without step 2 the PR columns come from merge and squash commit messages.

| Command | Reads | Writes |
|---|---|---|
| `sync [prefix...]` | hosting APIs | clones under `GITALL_ROOT` |
| `prs [prefix...]` | hosting APIs | `<repo>/.git/codepilot/prs.json` |
| `metrics <dir...>` | repositories | `<out>/metrics.md`, `metrics.csv`, `repos.csv`, `prs.csv` |
| `authors <dir...>` | repositories, `prs.json` | `<out>/authors.json`, `authors.csv`, `authors.md` |
| `scrub <dir...>` | repositories, registry | `<dest>/<path>.git`, `<dest>/<path>.prs.json`, `<out>/scrub-report.{md,csv}` |

`sync` and `prs` take gitall's options: `-e file`, `-r root`, `-a account`, `-j jobs`,
`--skip-archived`, `--skip-forks`, `-n`. The local commands take `-o out` (default `codepilot-out`),
`--depth` and `-j`. Exit code: `0` ok, `1` something failed or leftovers were found, `2` usage or
configuration error.

## Metrics

`metrics.csv` and the first table of `metrics.md` have one row per project group and a total, in the
column order of the CODE METRICS sheet. A group is the first path component under the scanned
directory; change it with `--group-depth`. `repos.csv` has one row per repository, `prs.csv` one row
per PR with the inputs of its class.

| Column | How it is computed |
|---|---|
| Category | Inferred from manifests and layout: mobile app, full stack web, web frontend, backend service, library, CLI, infrastructure, data |
| Primary Coding Language | Most code lines, as a portal token |
| Total LoC | Code lines by tokei on the branch with the newest commits (the default branch unless another branch is ahead; `--head-only` keeps HEAD). Tests, lock files, minified, generated and vendored files, and data or prose formats are left out |
| # of PRs, # of Merged PRs | Hosting API after `codepilot prs`, otherwise merged PRs found in commit messages |
| Avg LoC per PR | Added plus removed code lines of merged PRs, from the commits in the clone |
| % Simple PRs | 1-2 files and no discussion |
| % Standard PRs | Everything between simple and rich |
| % Rich PRs | A linked issue and substantive review comments: two or more remarks by other people, or one longer than 200 characters |
| # of Commits | `git rev-list --all --count` |
| # of Functions, # of Classes | Declarations matched by per-language line patterns in non-test code. An estimate |
| % Test-to-Code Ratio | Code lines in test files per 100 code lines elsewhere |
| % Untested Files | Source files with no test file named after them |
| Comment Ratio | Comment lines per 100 code lines |
| Sample code | Build entry points found: docker-compose, Dockerfile, Makefile, manifests, README |
| References | Origin URL without credentials |
| Business systems | Tools referenced in commit messages, PR texts and CI files: Jira, Confluence, Slack, Notion, GitLab CI and others |
| Price | Left empty |

Without API data reviews are unknown. Then up to 2 files without tests is simple, and a linked issue
together with more than 10 files stands in for rich. Run `codepilot prs` for the real classes.

## Author registry

`authors.json` lists every person found in the repositories with all of their aliases and the
pseudonym that replaces them. Sources: commit authors and committers, taggers, `Co-authored-by` and
other `*-by` trailers, `.mailmap`, PR authors, commenters and reviewers.

Identities are merged when they share an address, an account login, a hosting no-reply address of
that login, or a full name of two or more words. `--no-name-merge` turns the last rule off.
Bots are recognised and kept as they are. A person who also committed under a bot's name stays a person.

The file is meant to be edited: move aliases between people, set `"keep": true` for someone who may
stay named, or change a pseudonym. Later runs keep numbers and pseudonyms and only add what is new.
The registry maps real people to pseudonyms. Keep it private and never ship it with the clean data.

## Scrub

`scrub` never changes the source. Each repository is rewritten through
`git fast-export | filter | git fast-import` into a new bare repository:

- **Commit identities.** Author, committer and tagger become the pseudonym of the person. Somebody
  missing from the registry gets a stable hashed stand-in.
- **Messages.** Commit and tag messages go through the same replacement as files, trailers included.
- **Files, in every commit.** Registry aliases are replaced: addresses, full names, `@login` mentions.
  Then generic detectors replace other addresses, phone numbers, card numbers (Luhn), IBANs (mod 97),
  tax ids, secrets in assignments, well-known token formats and private key blocks. Replacements keep
  the shape of the value: digits become zeros, an address becomes `anon-<hash>@example.invalid`.
- **Paths removed from history.** Dependency directories, SQL dumps by path (SQL source stays),
  data exports, logs, crash dumps and personal photos. Their content is not left in the object store.
- **PR metadata.** People become pseudonyms, texts are scrubbed, commit ids follow the new history.
- **Branches.** Server branches (`origin/*`) become the branches of the clean repository.

- **Renaming.** `--rename OLD=NEW` (repeatable) replaces a name everywhere: file contents (lock
  files included, binaries not), file and directory names, branch and tag names, commit and tag
  messages, PR texts and the name of the clean repository. The name is matched in its usual
  spellings (`aaa-bbb`, `aaa_bbb`, `AaaBbb`, `AAABBB`, `Aaa Bbb`) and replaced in the
  same spelling; the spelling given on the command line maps to the new name exactly as given.
- **Configuration secrets.** In `.env*`, properties, YAML, INI, TOML and conf files, values of keys
  named like a secret (`SQL_PASSWORD`, `SECRET_KEY`, `spring.datasource.password`) are replaced
  even without quotes. Embedded database files (`.sqlite3`, `.db`) are removed as data.

After each repository a check compares the commit count with the source, lists identities that are
not pseudonyms, and searches HEAD for registry addresses. Anything found is reported as a leftover
and makes the exit code `1`. `--keep-paths` and `--aliases-only` narrow what is done; `--bundle`
writes one `.bundle` file per repository.

Known limits: lock files, minified bundles, binaries and blobs over 64 MB are not rewritten (row-data files of that size lose their content). Single
word names are replaced in commit identities only, not inside files. Phone-like test data is zeroed
too, so tests of phone parsers may fail in the clean copy.
