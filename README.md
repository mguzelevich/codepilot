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

When the delivery must be the platform's own exports instead of clones:

```sh
codepilot export group/ -o ~/exports             # one unmodified .tar.gz per repository
codepilot bundle ~/exports -o ~/bundles --groups groups.tsv   # one .tar.gz per group
```

| Command | Reads | Writes |
|---|---|---|
| `sync [prefix...]` | hosting APIs | clones under `GITALL_ROOT` |
| `prs [prefix...]` | hosting APIs | `<repo>/.git/codepilot/prs.json` |
| `metrics <dir...>` | repositories | `<out>/metrics.md`, `metrics.csv`, `repos.csv`, `prs.csv` |
| `authors <dir...>` | repositories, `prs.json` | `<out>/authors.json`, `authors.csv`, `authors.md` |
| `scrub <dir...>` | repositories, registry | `<dest>/<path>.git`, `<dest>/<path>.prs.json`, `<out>/scrub-report.{md,csv}` |
| `export [prefix...]` | hosting export APIs | `<out>/<path>.tar.gz`, `<out>/export-status.csv` |
| `scrub-export <dir...>` | export archives, registry | `<dest>/<same path>.tar.gz`, `<out>/scrub-export-report.{md,csv}` |
| `bundle <dir...>` | export archives | `<out>/<group>.tar.gz`, `INDEX.csv`, `descriptions.csv`, overall `metrics.*` |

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

Known limits: lock files, minified bundles and binaries are not rewritten. A file over 64 MB is too big to check and loses its content: its path stays, with a one-line note in place of the data (with `--aliases-only` only row-data files of that size do). Single
word names are replaced in commit identities only, not inside files. Phone-like test data is zeroed
too, so tests of phone parsers may fail in the clean copy.

## Export

`export` takes gitall's options like `sync` and asks the platform for its own export of every
repository: the GitLab Project Export API, or the GitHub Migrations API with one repository per
migration. Bitbucket has no export API. Each archive is saved exactly as the server sends it, as
`<out>/<server path with / as __>.tar.gz`, and is only read to check that it is complete: GitLab
needs `VERSION` and `project.bundle`, GitHub `repositories_*.json` and a `.git` directory.

Before a repository is exported it is checked: the default branch must have a commit and no
`.gitmodules`. A repository with submodules is skipped with status `submodules`: remove them in a
final commit, or pass `--include-submodules`. Starts are kept 10 s apart per account (GitLab allows
6 a minute), `-j` exports run at once (default 4), and `--timeout` minutes are waited for one
export (default 180). A complete archive that is already there is kept; `--force` exports again.
`export-status.csv` lists every repository with `ok`, `empty`, `submodules` or `failed`.

`--strip-submodules` (GitLab) is the third way to treat such a repository, and the only option of
`export` that writes to the server. Before the export it pushes the branch `export/no-submodules`:
one commit that removes `.gitmodules` and every submodule entry, on top of the newest of the 20
most recently updated branches that has the default branch in its history (the default branch
itself when there is none). No other branch is changed and the default branch stays what it was,
so the archive, which always holds every branch, has both the old branches and the new one. A
branch of that name that is already there is left as it is. The commit is made in the name of
the token's user, which a `member_check` push rule asks for; the token needs `write_repository`.
Without the option nothing is pushed.

GitLab answers 404 to an export request when project export is turned off for the server (admin
setting `project_export_enabled`) or the token lacks the Maintainer role. The token needs the
`api` scope.

## Scrub export

`scrub-export` writes a clean copy of every GitLab export archive it finds, under the same
relative path in `--dest`. An archive keeps its entries, their names and their order, so it is
still a GitLab project export:

- **`project.bundle`.** The history is rewritten like `scrub` does it: pseudonyms, messages,
  file contents in every commit, removed paths. Every ref of the bundle is kept, the merge
  request heads and keep-around refs too; a keep-around ref is renamed after its new commit.
- **`tree/**/*.json`, `*.ndjson`.** Members, authors and commit identities become the same
  pseudonyms as in the history. Titles, descriptions, notes and diffs go through the detectors;
  the diff of a removed path is emptied, the diff of a configuration file follows the
  configuration rules. Commit ids follow the rewrite, the eight character ids in system notes
  too. A line that needs no change is copied byte for byte.
- **`uploads/`.** Attachments are left out: nobody can check an image for personal data.

`--drop-dir NAME` removes directories with that name from the history, `--secrets FILE` replaces
each value listed in the file (one per line, 8 characters or more) by `REDACTED` wherever it is
written (files of any kind, binary and lock files too, and every value of the metadata; the run
then reads every object of the clean history, the ref names and the metadata once more and counts
what still holds a value in `leftover_secrets`), and `--keep-repos DIR` keeps the clean bare repositories for checks and metrics. The
registry is shared with `scrub` (`--registry`). `scrub-export-report.csv` has one row per archive
with what was changed and what the final check still found; leftovers make the exit code `1`.

`--newest-default` makes the branch with the newest commits the default branch of the clean
archive, when those commits are not in the default branch of the export already: `HEAD` of
`project.bundle` and `default_branch` of `tree/project.json` then name that branch (a `release/*`,
`develop` or any other, whatever its name). No branch is moved or removed, and nothing changes on
the server. The report has both names in `default_branch` and `default_branch_in_export`.

`--strip-submodules` ends the default branch of the clean archive (the newest one with
`--newest-default`) with one commit that removes `.gitmodules` and every submodule entry. The
commit exists in the archive only: unlike `export --strip-submodules` nothing is pushed.
`submodules_removed` in the report counts the entries.

An archive with a wiki or design bundle, or with LFS objects, is refused: those parts cannot be
cleaned. A value that only a secret scanner recognises (a base64 block inside a string, a token
in a script) is not found by the detectors: run the scanner over `--keep-repos`, put what it
reports into the `--secrets` file and run again.

## Bundle

`bundle` packs export archives by group. A group archive holds every export of the group unpacked
into a folder named after the repository path, byte for byte, with no archive inside another one,
and at its root `README.md` (English: what is inside, totals, how to use a folder, one line per
repository), `metrics.md`, `metrics.csv` (one row per product), `repos.csv` and `prs.csv`.

The repository path comes from the archive name. Groups come from `--groups`, a TSV file of
`slug<TAB>title<TAB>path prefixes separated by spaces`; the longest matching prefix wins and is
the product of the repository. Without a match the group is the first `--group-depth` path
components; `--only-groups` leaves such archives out. For the metrics every archive is opened as a
bare clone of its branches and tags, with merge requests and their discussions read from
`merge_requests.ndjson` (GitHub: `pull_requests_*.json` with comments and reviews). An archive
that cannot be measured is still packed; its Note in `repos.csv` says why.

The descriptions in the README come from `<out>/descriptions.csv`. The first run writes it as a
draft: the description on the hosting service or the first paragraph of the README when it is in
English, followed by the facts (category, language, lines of code, commits, merge requests).
`needs_review` marks repositories with no English text or with text to translate. Edit the
`description` column and run again; `--descriptions file` names another file. The GitHub archive
reader follows the documented migration format and is covered by no live test yet.
