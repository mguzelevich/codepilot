//! Generic personal-data detectors and path rules.
//! Values are replaced by neutral ones of the same shape, never left as an empty string.

use std::collections::BTreeMap;
use std::sync::{LazyLock, OnceLock};

use regex::Regex;

#[derive(Default, Clone, Debug)]
pub struct Counts(pub BTreeMap<&'static str, u64>);

impl Counts {
    pub fn add(&mut self, kind: &'static str, n: u64) {
        if n > 0 {
            *self.0.entry(kind).or_default() += n;
        }
    }

    pub fn get(&self, kind: &str) -> u64 {
        self.0.get(kind).copied().unwrap_or(0)
    }

    pub fn merge(&mut self, other: &Counts) {
        for (k, v) in &other.0 {
            *self.0.entry(k).or_default() += v;
        }
    }

    pub fn total(&self) -> u64 {
        self.0.values().sum()
    }
}

fn parts(path: &str) -> Vec<String> {
    path.replace('\\', "/")
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .map(str::to_lowercase)
        .collect()
}

fn suffix(name: &str) -> &str {
    name.rfind('.').map_or("", |i| &name[i..])
}

const DROP_DIRS: [&str; 15] = [
    "vendor",
    "node_modules",
    "bower_components",
    "jspm_packages",
    "pods",
    "carthage",
    "site-packages",
    "dist-packages",
    "__pycache__",
    "venv",
    ".venv",
    ".tox",
    "third_party",
    "elm-stuff",
    "godeps",
];
const IMAGE_EXT: [&str; 9] = [
    ".jpg", ".jpeg", ".png", ".gif", ".webp", ".heic", ".bmp", ".tif", ".tiff",
];
const BINARY_EXT: [&str; 36] = [
    ".zip", ".gz", ".tgz", ".bz2", ".7z", ".rar", ".pdf", ".woff", ".woff2", ".ttf", ".otf",
    ".eot", ".mp3", ".mp4", ".mov", ".avi", ".webm", ".wav", ".ico", ".exe", ".dll", ".so",
    ".dylib", ".wasm", ".jar", ".class", ".pyc", ".sqlite", ".db", ".mmdb", ".pack", ".idx",
    ".psd", ".ai", ".svg", ".svgz",
];
/// data directories of database servers, committed by mistake together with a docker-compose setup
const DB_DATA_DIRS: [&str; 10] = [
    "postgres_data",
    "postgres-data",
    "pgdata",
    "pg_data",
    "mysql_data",
    "mysql-data",
    "mariadb_data",
    "mongo_data",
    "mongodb_data",
    "redis_data",
];
const DUMP_DIRS: [&str; 12] = [
    "dumps",
    "dump",
    "backups",
    "backup",
    "exports",
    "export",
    "analytics",
    "fixtures",
    "fixture",
    "seeds",
    "seed",
    "seeders",
];
const CONFIG_DATA_NAMES: [&str; 9] = [
    "package.json",
    "package-lock.json",
    "composer.json",
    "composer.lock",
    "tsconfig.json",
    "jsconfig.json",
    "angular.json",
    "nest-cli.json",
    "manifest.json",
];
const PHOTO_DIRS: [&str; 12] = [
    "avatar",
    "avatars",
    "profile",
    "profiles",
    "kyc",
    "passport",
    "passports",
    "documents",
    "private",
    "selfie",
    "selfies",
    "faces",
];

pub fn is_binary_ext(path: &str) -> bool {
    let lower = path.to_lowercase();
    let ext = suffix(&lower);
    BINARY_EXT.contains(&ext) || IMAGE_EXT.contains(&ext)
}

fn asset_vendor_at(p: &[String], index: usize) -> bool {
    p[..index].iter().any(|a| {
        matches!(
            a.as_str(),
            "assets" | "js" | "css" | "less" | "scss" | "sass" | "formwidgets" | "widgets" | "ui"
        )
    })
}

fn is_language_file(p: &[String]) -> bool {
    const DIRS: [&str; 12] = [
        "lang",
        "langs",
        "language",
        "languages",
        "locale",
        "locales",
        "l10n",
        "i18n",
        "intl",
        "translations",
        "translation",
        "gettext",
    ];
    if p.iter().any(|part| DIRS.contains(&part.as_str())) {
        return true;
    }
    let name = p.last().map(String::as_str).unwrap_or("");
    matches!(suffix(name), ".po" | ".pot" | ".xlf" | ".xliff")
        || name.ends_with(".l10n.php")
        || name.ends_with(".lang.php")
}

fn is_code_sql(p: &[String]) -> bool {
    let Some(name) = p.last() else { return false };
    if p.iter().any(|part| {
        matches!(
            part.as_str(),
            "migrations" | "migration" | "init.d" | "supabase"
        )
    }) {
        return true;
    }
    const NAMES: [&str; 8] = [
        "schema.sql",
        "tables.sql",
        "up.sql",
        "down.sql",
        "init.sql",
        "roles.sql",
        "structure.sql",
        "ddl.sql",
    ];
    name.contains("schema")
        || NAMES.contains(&name.as_str())
        || name.contains("example")
        || name.contains("countries")
        || name.contains("cities")
}

/// A database dump by its path: compressed, in a dump directory, or named as a dump.
fn is_sql_dump(p: &[String]) -> bool {
    let Some(name) = p.last() else { return false };
    if name.ends_with(".sql.gz") {
        return true;
    }
    if p[..p.len() - 1]
        .iter()
        .any(|part| DUMP_DIRS.contains(&part.as_str()) || part.ends_with("fixtures"))
    {
        return true;
    }
    let stem = name.strip_suffix(".sql").unwrap_or(name);
    // words about people (customer, subscriber, users) name tables and functions far more often
    // than dumps, so they do not count here
    const DUMP_WORDS: [&str; 7] = [
        "dump", "dumps", "backup", "backups", "bak", "exported", "snapshot",
    ];
    stem.split(['_', '-', '.']).any(|t| DUMP_WORDS.contains(&t))
}

/// A database file of an embedded engine: holds the application's data, not its code.
fn is_database_file(name: &str) -> bool {
    // `.env.prod.db` is the environment of a database container, not a database
    !name.starts_with(".env")
        && matches!(
            suffix(name),
            ".sqlite" | ".sqlite3" | ".db" | ".db3" | ".mdb" | ".accdb" | ".fdb" | ".frm" | ".ibd"
        )
}

/// Configuration files whose values are read as plain text, without quotes: `.env`,
/// properties, YAML, INI, TOML.
pub fn is_config_file(path: &str) -> bool {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_lowercase();
    name.starts_with(".env")
        || name.ends_with(".env")
        || matches!(
            suffix(&name),
            ".properties" | ".yml" | ".yaml" | ".conf" | ".cfg" | ".ini" | ".toml" | ".env"
        )
}

static CONFIG_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(\s*(?:(?:[#;]+|//)\s*)?(?:-\s+)?(?:export\s+)?["']?([A-Za-z][A-Za-z0-9_.\-]*)["']?\s*[=:]\s*)(["']?)([^\s"']+)(["']?)(?:\s+#.*)?\s*$"#,
    )
    .unwrap()
});

/// `ENC(...)`, `env('X')`, `os.environ.get(...)`: a reference, not a value
static CALL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_.]*\(").unwrap());

/// A key that names a secret by its last word: `SQL_PASSWORD`, `spring.datasource.password`,
/// `SECRET_KEY`, `clientSecret`, `API_TOKEN`; not `TOKEN_URL` or `PRIMARY_KEY`.
fn secret_key(key: &str) -> bool {
    let mut snake = String::new();
    let mut prev_lower = false;
    for c in key.chars() {
        if c.is_ascii_uppercase() && prev_lower {
            snake.push('_');
        }
        prev_lower = c.is_ascii_lowercase();
        snake.push(c.to_ascii_lowercase());
    }
    let words: Vec<&str> = snake
        .split(['_', '.', '-'])
        .filter(|w| !w.is_empty())
        .collect();
    let (Some(last), prev) = (words.last(), words.iter().rev().nth(1)) else {
        return false;
    };
    matches!(
        *last,
        "password"
            | "passwd"
            | "pwd"
            | "pass"
            | "secret"
            | "token"
            | "secretkey"
            | "apikey"
            | "passphrase"
            | "credentials"
    ) || (*last == "key" && prev.is_none())
        || (*last == "key"
            && prev.is_some_and(|p| {
                // in a configuration file a *_KEY is a credential unless it names something else
                !matches!(
                    *p,
                    "primary"
                        | "foreign"
                        | "public"
                        | "publishable"
                        | "sort"
                        | "cache"
                        | "partition"
                        | "routing"
                        | "lookup"
                        | "map"
                        | "unique"
                        | "row"
                        | "object"
                        | "idempotency"
                        | "hot"
                        | "short"
                        | "shortcut"
                        | "group"
                        | "message"
                        | "i18n"
                        | "translation"
                )
            }))
}

/// A key with a secret word anywhere in it: `PROJECT_TOKEN_OVERRIDE`, `password_cdm`.
fn secret_word(key: &str) -> bool {
    key.to_lowercase()
        .split(['_', '.', '-'])
        .any(|w| matches!(w, "password" | "passwd" | "secret" | "token" | "apikey"))
}

/// letters and digits mixed, long, and nothing that makes it a path, an address or a phrase
fn random_looking(value: &str) -> bool {
    value.len() >= 16
        && value.bytes().any(|b| b.is_ascii_digit())
        && value.bytes().any(|b| b.is_ascii_alphabetic())
        && !value.contains(['/', '.', ':', ',', '(', '$', '{'])
}

static BASE64_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(\s*(?:(?:[#;]+|//)\s*)?(?:-\s+)?(?:["']?[A-Za-z][A-Za-z0-9_.\-]*["']?\s*[=:]\s*)?["']?)([A-Za-z0-9+/]{60,}={0,2})(["']?\s*)$"#,
    )
    .unwrap()
});

/// `scheme://user:password@host`
static URL_CREDENTIALS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(://[^/\s:@'"]+:)([^/\s@'"]+)(@)"#).unwrap());

/// Secret values of configuration files, quoted or not. One line at a time.
pub fn redact_config_line(line: &str) -> Option<String> {
    if let Some(c) = URL_CREDENTIALS_RE.captures(line)
        && !(c[2].starts_with('$')
            || c[2].starts_with('{')
            || &c[2] == "REDACTED"
            || skip_placeholder(&c[2]))
    {
        let out = URL_CREDENTIALS_RE
            .replace(line, "${1}REDACTED${3}")
            .into_owned();
        return Some(redact_config_line(&out).unwrap_or(out));
    }
    let bare = line.trim_end_matches(['\n', '\r']);
    // a long base64 value, alone on its line or after a key: an encoded credential or key
    if let Some(c) = BASE64_VALUE_RE.captures(bare) {
        let v = &c[2];
        if v.bytes().any(|b| b.is_ascii_uppercase())
            && v.bytes().any(|b| b.is_ascii_lowercase())
            && v.bytes().any(|b| b.is_ascii_digit())
        {
            let mut out = format!("{}REDACTED{}", &c[1], &c[3]);
            out.push_str(&line[bare.len()..]);
            return Some(out);
        }
    }
    let caps = CONFIG_SECRET_RE.captures(bare)?;
    if caps[3] != caps[5] {
        return None;
    }
    let value = &caps[4];
    if !secret_key(&caps[2]) && !(secret_word(&caps[2]) && random_looking(value)) {
        return None;
    }
    let lower = value.to_lowercase();
    if value.len() < 4
        || value == "REDACTED"
        // `$VAR`, `${VAR}`, `$(cmd)` are references; `$2y$10$...` is a password hash
        || (value.starts_with('$')
            && value[1..].starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '{' | '(')))
        || value.starts_with(['<', '['])
        || value.contains("${")
        || value.contains("{{")
        || CALL_RE.is_match(value)
        || matches!(
            lower.as_str(),
            "true" | "false" | "null" | "none" | "nil" | "empty" | "required" | "optional"
        )
        || skip_placeholder(value)
    {
        return None;
    }
    let end = caps.get(5).unwrap().end();
    let mut out = format!("{}{}REDACTED{}", &caps[1], &caps[3], &caps[5]);
    out.push_str(&line[end..]);
    Some(out)
}

/// Lines of a configuration file with their secret values replaced. `None` when nothing changed.
pub fn redact_config(text: &str, counts: &mut Counts) -> Option<String> {
    let mut hits = 0;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        match redact_config_line(line) {
            Some(new) => {
                hits += 1;
                out.push_str(&new);
            }
            None => out.push_str(line),
        }
    }
    (hits > 0).then(|| {
        counts.add("secret", hits);
        out
    })
}

fn skip_placeholder(value: &str) -> bool {
    static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)your[_-]|placeholder|changeme|change[_-]me|example|xxxx|\*\*\*|\.\.\.|^test[-_]|do[_-]not|^dummy").unwrap()
    });
    PLACEHOLDER.is_match(value)
}

fn is_crash_file(name: &str) -> bool {
    matches!(
        suffix(name),
        ".dmp" | ".mdmp" | ".crash" | ".hprof" | ".stackdump"
    ) || name
        .strip_prefix("core.")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
}

fn is_data_dump(p: &[String]) -> bool {
    let Some(name) = p.last() else { return false };
    if CONFIG_DATA_NAMES.contains(&name.as_str()) || is_language_file(p) {
        return false;
    }
    if !matches!(
        suffix(name),
        ".csv" | ".tsv" | ".json" | ".jsonl" | ".xlsx" | ".xls"
    ) {
        return false;
    }
    if ["countries", "cities", "locale", "translation", "i18n"]
        .iter()
        .any(|t| name.contains(t))
    {
        return false;
    }
    if p[..p.len() - 1]
        .iter()
        .any(|part| DUMP_DIRS.contains(&part.as_str()) || part.ends_with("fixtures"))
    {
        return true;
    }
    let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
    let personal = [
        "dump",
        "export",
        "customer",
        "customers",
        "lead",
        "leads",
        "subscriber",
        "subscribers",
    ];
    stem.split(['_', '-', '.']).any(|t| personal.contains(&t))
        || matches!(
            stem,
            "user" | "users" | "client" | "clients" | "contact" | "contacts"
        )
}

fn photo_hit(p: &[String]) -> bool {
    let Some(name) = p.last() else { return false };
    if !IMAGE_EXT.contains(&suffix(name)) {
        return false;
    }
    let asset = p.iter().any(|part| {
        matches!(
            part.as_str(),
            "plugins"
                | "themes"
                | "wp-content"
                | "assets"
                | "vendor"
                | "node_modules"
                | "docs"
                | "documentation"
                | "public"
                | "static"
                | "res"
                | "resources"
                | "drawable"
        ) || part.ends_with(".xcassets")
            || part.ends_with(".imageset")
            || part.ends_with(".appiconset")
            || part.starts_with("drawable-")
            || part.starts_with("mipmap-")
    });
    let document = [
        "passport",
        "selfie",
        "паспорт",
        "селфі",
        "id_card",
        "id-card",
    ]
    .iter()
    .any(|h| name.contains(h));
    if document {
        return true;
    }
    !asset
        && p[..p.len() - 1]
            .iter()
            .any(|part| PHOTO_DIRS.contains(&part.as_str()))
}

static EXTRA_DROP_DIRS: OnceLock<Vec<String>> = OnceLock::new();

/// Directory names given with `--drop-dir`: removed from the history wherever they appear.
pub fn set_extra_drop_dirs(names: &[String]) {
    let _ = EXTRA_DROP_DIRS.set(names.iter().map(|n| n.to_lowercase()).collect());
}

/// Why a path is removed from the history: (kind, removed prefix). `None` keeps the path.
pub fn drop_path(path: &str) -> Option<(&'static str, String)> {
    let p = parts(path);
    let name = p.last()?.clone();
    if let Some(extra) = EXTRA_DROP_DIRS.get()
        && let Some(index) = p[..p.len() - 1]
            .iter()
            .position(|part| extra.contains(&part.to_lowercase()))
    {
        let original: Vec<&str> = path
            .split(['/', '\\'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        return Some(("data", original[..=index].join("/")));
    }
    for (index, part) in p.iter().enumerate().take(p.len() - 1) {
        if DROP_DIRS.contains(&part.as_str()) {
            if part == "vendor" && asset_vendor_at(&p, index) {
                continue;
            }
            let original: Vec<&str> = path
                .split(['/', '\\'])
                .filter(|s| !s.is_empty() && *s != ".")
                .collect();
            return Some(("dependency", original[..=index].join("/")));
        }
    }
    let whole = || path.replace('\\', "/").trim_start_matches("./").to_string();
    if let Some(index) = p[..p.len() - 1]
        .iter()
        .position(|part| DB_DATA_DIRS.contains(&part.to_lowercase().as_str()))
    {
        let original: Vec<&str> = path
            .split(['/', '\\'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        return Some(("dump", original[..=index].join("/")));
    }
    if name.ends_with(".sql") || name.ends_with(".sql.gz") {
        // SQL is code (functions, procedures, updates) unless the path says it is a dump; what is
        // kept still goes through the detectors like any other text
        return (is_sql_dump(&p) && !is_code_sql(&p)).then(|| ("sql", whole()));
    }
    if is_data_dump(&p) || is_database_file(&name) {
        return Some(("dump", whole()));
    }
    if name.ends_with(".log") || name.contains(".log.") {
        return Some(("log", whole()));
    }
    if is_crash_file(&name) {
        return Some(("crash", whole()));
    }
    if photo_hit(&p) {
        return Some(("photo", whole()));
    }
    None
}

/// Text formats that hold rows of data: over the rewrite limit they are exports, not sources.
pub fn is_bulk_data(path: &str) -> bool {
    let lower = path.to_lowercase();
    [".sql", ".csv", ".tsv", ".jsonl", ".ndjson"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Files whose text is never rewritten: lock files and minified bundles.
pub fn is_frozen(path: &str) -> bool {
    let lower = path.to_lowercase();
    crate::loc::is_lock(path)
        || lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.ends_with(".bundle.js")
        || lower.ends_with(".map")
}

const SKIP_EMAIL_DOMAINS: [&str; 16] = [
    "example.com",
    "example.org",
    "example.net",
    "localhost",
    "test.test",
    "email.com",
    "test.com",
    "domain.com",
    "github.com",
    "symfony.com",
    "laravel.com",
    "php.net",
    "openssl.org",
    "resend.dev",
    "sentry.io",
    "company.com",
];

/// what follows the last dot when `a@b.c` is code, not an address: `this@Outer.name`, `x@list.size`
const CODE_TLDS: [&str; 40] = [
    "length", "size", "value", "name", "id", "get", "set", "java", "kt", "swift", "py", "ts", "js",
    "json", "xml", "html", "md", "txt", "yml", "yaml", "class", "self", "instance", "count",
    "text", "data", "type", "key", "items", "map", "list", "string", "first", "last", "png", "jpg",
    "jpeg", "gif", "svg", "css",
];

/// placeholders, package metadata and things that only look like an address (`logo@2x.png`,
/// Kotlin's `this@Outer.field`)
pub fn skip_email(value: &str) -> bool {
    let Some((raw_local, raw_domain)) = value.rsplit_once('@') else {
        return true;
    };
    let tld = raw_domain.rsplit('.').next().unwrap_or("");
    let uniform =
        tld.bytes().all(|b| b.is_ascii_lowercase()) || tld.bytes().all(|b| b.is_ascii_uppercase());
    if !uniform || tld.len() > 12 || CODE_TLDS.contains(&tld.to_lowercase().as_str()) {
        return true;
    }
    // labels of code: `return@forEach`, `this@MainActivity`
    if matches!(
        raw_local,
        "this" | "super" | "return" | "break" | "continue"
    ) {
        return true;
    }
    let (local, domain) = (raw_local.to_lowercase(), raw_domain.to_lowercase());
    let (local, domain) = (local.as_str(), domain.as_str());
    if SKIP_EMAIL_DOMAINS.contains(&domain)
        || [
            ".tld",
            ".local",
            ".test",
            ".invalid",
            ".example",
            ".sentry.io",
        ]
        .iter()
        .any(|s| domain.ends_with(s))
        || domain.contains("sentry")
    {
        return true;
    }
    matches!(
        local,
        "example"
            | "foo"
            | "bar"
            | "alice"
            | "bob"
            | "user"
            | "test"
            | "demo"
            | "noreply"
            | "no-reply"
            | "someone"
            | "git"
    )
}

static EMAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z0-9][A-Za-z0-9._%+\-]{0,64}@[A-Za-z0-9][A-Za-z0-9.\-]*\.[A-Za-z]{2,24}")
        .unwrap()
});
static PHONE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\+?\(?\d[\d \t\-().]{8,24}\d\)?").unwrap());
static CARD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:\d[ -]?){12,18}\d").unwrap());
static CARD_HINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(card|credit|debit|\bpan\b|\bcc\b|visa|mastercard|maestro|amex|карт)").unwrap()
});
static IBAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Z]{2}\d{2}(?: ?[A-Za-z0-9]){11,30}").unwrap());
static SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)["']?\b(?:[a-z0-9]+_)*(password|passwd|pwd|secret|api[_-]?key|access[_-]?token|auth[_-]?token|private[_-]?key|db[_-]?password|client[_-]?secret)(?:_key)?["']?\s*(?:=>|=|:)\s*["']([^"'\n]{3,500})["']"#,
    )
    .unwrap()
});
static TAX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:\bіпн\b|\bинн\b|\bipn\b|\binn\b|\btax[_\s-]?id\b|ідентифікаційн\w*)\s*[:=#]?\s*["']?(\d{12}|\d{10})\b"#).unwrap()
});
static PEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----")
        .unwrap()
});
static KNOWN_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{60,}|glpat-[A-Za-z0-9_\-]{20,}|xox[baprs]-[A-Za-z0-9\-]{20,}|AKIA[0-9A-Z]{16}|sk_live_[A-Za-z0-9]{20,}|AIza[0-9A-Za-z_\-]{35}|GOCSPX-[A-Za-z0-9_\-]{20,}|eyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}|https://hooks\.slack\.com/services/[A-Za-z0-9/]{20,})\b").unwrap()
});

const TEST_PANS: [&str; 8] = [
    "4111111111111111",
    "4242424242424242",
    "4000000000000002",
    "4000000000000069",
    "5555555555554444",
    "378282246310005",
    "6011111111111117",
    "0000000000000000",
];

fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

fn luhn_ok(d: &str) -> bool {
    let mut total = 0;
    for (i, c) in d.bytes().rev().enumerate() {
        let mut n = (c - b'0') as u32;
        if i % 2 == 1 {
            n *= 2;
            if n > 9 {
                n -= 9;
            }
        }
        total += n;
    }
    total % 10 == 0
}

pub fn looks_like_card(text: &str, line: &str) -> bool {
    let d = digits(text);
    let len = d.len();
    if !(13..=19).contains(&len)
        || d.bytes().all(|b| b == d.as_bytes()[0])
        || TEST_PANS.contains(&d.as_str())
    {
        return false;
    }
    static GROUPED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{4}[ -]\d{4}").unwrap());
    if !GROUPED.is_match(text) && !CARD_HINT_RE.is_match(line) {
        return false;
    }
    let p2: u32 = d[..2].parse().unwrap_or(0);
    let p4: u32 = d[..4].parse().unwrap_or(0);
    let brand = (d.starts_with('4') && matches!(len, 13 | 16 | 19))
        || (len == 16 && (51..=55).contains(&p2))
        || (len == 16 && (2221..=2720).contains(&p4))
        || (len == 15 && matches!(p2, 34 | 37))
        || (len == 16 && (p4 == 6011 || p2 == 65 || p2 == 62))
        || (len == 16 && (3528..=3589).contains(&p4))
        || (len == 16 && (2200..=2204).contains(&p4));
    brand && luhn_ok(&d)
}

fn iban_length(country: &str) -> Option<usize> {
    const LENGTHS: &str = "AL28 AD24 AT20 AZ28 BH22 BE16 BA20 BR29 BG22 CR22 HR21 CY28 CZ24 DK18 DO28 EE20 FO18 FI18 FR27 GE22 DE22 GI23 GR27 GL18 GT28 HU28 IS26 IE22 IL23 IT27 JO30 KZ20 XK20 KW30 LV21 LB28 LI21 LT20 LU20 MK19 MT31 MR27 MU30 MD24 MC27 ME22 NL18 NO15 PK24 PS29 PL28 PT25 QA29 RO24 LC32 SM27 ST25 SA24 RS22 SC31 SK24 SI19 ES24 SE24 CH21 TL23 TN24 TR26 UA29 AE23 GB22 VA22 VG24";
    LENGTHS
        .split(' ')
        .find(|e| e.starts_with(country))
        .and_then(|e| e[2..].parse().ok())
}

/// byte length of a valid IBAN at the start of `text` (spaces allowed inside)
pub fn iban_at(text: &str) -> Option<usize> {
    let want = iban_length(text.get(..2)?)?;
    let mut compact = String::new();
    let mut end = 0;
    for (i, c) in text.char_indices() {
        if c == ' ' {
            continue;
        }
        if !c.is_ascii_alphanumeric() {
            break;
        }
        compact.push(c.to_ascii_uppercase());
        end = i + 1;
        if compact.len() == want {
            break;
        }
    }
    if compact.len() != want || compact.contains("123456789") {
        return None;
    }
    if text[end..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    let rearranged = format!("{}{}", &compact[4..], &compact[..4]);
    let mut rem: u32 = 0;
    for c in rearranged.chars() {
        let v = c.to_digit(36)?;
        rem = if v >= 10 {
            (rem * 100 + v) % 97
        } else {
            (rem * 10 + v) % 97
        };
    }
    (rem == 1).then_some(end)
}

pub fn looks_like_phone(text: &str) -> bool {
    let d = digits(text);
    if !(10..=15).contains(&d.len()) {
        return false;
    }
    static DOTTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d\.\d").unwrap());
    if DOTTED.is_match(text) {
        return false;
    }
    if text.trim_start().starts_with('+') {
        return true;
    }
    if (d.len() == 10 && d.starts_with('0')) || (d.len() == 12 && d.starts_with("380")) {
        return true;
    }
    text.contains(['(', ')', '-', ' '])
}

fn skip_phone(value: &str, line: &str) -> bool {
    static CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(<svg|viewbox|<path\b|stroke-|timeIntervalSince1970|placeholder|\bexample\s*[:=]|fontbbox|version|sha\d*|checksum|integrity|uuid|\bid\b\s*[:=])").unwrap()
    });
    static DATE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}|^\d{2}[./-]\d{2}[./-]\d{4}").unwrap());
    static NUMS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").unwrap());
    let compact = value.trim();
    if CONTEXT.is_match(line) || DATE.is_match(compact) {
        return true;
    }
    let d = digits(compact);
    if d.is_empty() {
        return true;
    }
    let most = (b'0'..=b'9')
        .map(|c| d.bytes().filter(|b| *b == c).count())
        .max()
        .unwrap_or(0);
    if most >= (d.len().saturating_sub(3)).max(6) {
        return true;
    }
    if d.starts_with("123456789")
        || d.ends_with("1234567")
        || d.ends_with("000000")
        || d == "0123456789"
    {
        return true;
    }
    if d.len() >= 8 && d.len().is_multiple_of(2) && d[..2].repeat(d.len() / 2) == d {
        return true;
    }
    if let Ok(n) = d.parse::<u64>()
        && (n.is_power_of_two()
            || (d.len() == 10
                && !compact.contains(['+', '(', '-', ' '])
                && (946_684_800..=2_000_000_000).contains(&n)))
    {
        return true;
    }
    // a run of many separate numbers is a table row or coordinates, not a phone
    NUMS.find_iter(compact).count() >= 6 && !compact.contains(['+', '('])
}

fn skip_secret_value(value: &str) -> bool {
    static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[\{\[<$%].*|your[_-]|placeholder|changeme|example|xxxx|\*\*\*|\.\.\.|^env\(|process\.env|^test[-_]|^sk-test|do[_-]not").unwrap()
    });
    static IDENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_.]*$").unwrap());
    static VERSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\^~>=<]*v?\d+(\.\d+){0,3}").unwrap());
    static RULE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[a-z][a-z0-9_]*(:[^|\s]+)?(\|[a-z][a-z0-9_]*(:[^|\s]+)?)+$").unwrap()
    });
    let v = value.trim();
    if PLACEHOLDER.is_match(v) || VERSION.is_match(v) || RULE.is_match(v) {
        return true;
    }
    const WEAK: [&str; 14] = [
        "password",
        "passwd",
        "pass",
        "secret",
        "admin",
        "root",
        "qwerty",
        "test",
        "password123",
        "123456",
        "12345678",
        "admin123",
        "пароль",
        "string",
    ];
    if WEAK.contains(&v.to_lowercase().as_str()) {
        return true;
    }
    // a bare identifier without digits is a variable or a field name, not a value
    if IDENT.is_match(v)
        && !v.bytes().any(|b| b.is_ascii_digit())
        && (v.len() < 12 || v.contains(['_', '.']))
    {
        return true;
    }
    v.contains('/') && !v.contains("==")
        || v.split_whitespace().count() >= 3
        || v.chars()
            .any(|c| ('а'..='я').contains(&c.to_lowercase().next().unwrap_or(c)))
}

fn zero_digits(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_digit() { '0' } else { c })
        .collect()
}

fn word_before(line: &str, at: usize, extra: &[char]) -> bool {
    line[..at]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || c == '_' || extra.contains(&c))
}

fn word_after(line: &str, at: usize, extra: &[char]) -> bool {
    line[at..]
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_' || extra.contains(&c))
}

/// Applies `replace` to regex matches; a replacement of `None` keeps the match as it is.
fn rewrite(
    line: &mut String,
    re: &Regex,
    group: usize,
    mut replace: impl FnMut(&str, &str, usize, usize) -> Option<String>,
) -> u64 {
    let mut out = String::new();
    let mut last = 0;
    let mut hits = 0;
    for caps in re.captures_iter(line) {
        let m = caps.get(group).unwrap();
        if m.start() < last {
            continue;
        }
        if let Some(new) = replace(m.as_str(), line, m.start(), m.end()) {
            out.push_str(&line[last..m.start()]);
            out.push_str(&new);
            last = m.end();
            hits += 1;
        }
    }
    if hits > 0 {
        out.push_str(&line[last..]);
        *line = out;
    }
    hits
}

fn redact_line(line: &mut String, counts: &mut Counts, anon_email: &dyn Fn(&str) -> String) {
    if line.contains('@') {
        let n = rewrite(line, &EMAIL_RE, 0, |m, l, s, e| {
            // a call or a longer identifier right after it: code, not an address
            let code = l[e..].starts_with(['(', '_'])
                || l[e..].chars().next().is_some_and(char::is_alphanumeric)
                || word_before(l, s, &['.', '$']);
            (!code && !skip_email(m)).then(|| anon_email(m))
        });
        counts.add("email", n);
    }
    let n = rewrite(line, &KNOWN_TOKEN_RE, 0, |_, _, _, _| {
        Some("REDACTED_TOKEN".into())
    });
    counts.add("secret", n);
    if line.contains(['=', ':']) {
        let n = rewrite(line, &SECRET_RE, 2, |m, _, _, _| {
            (!skip_secret_value(m) && m != "REDACTED").then(|| "REDACTED".to_string())
        });
        counts.add("secret", n);
        let n = rewrite(line, &TAX_RE, 1, |m, _, _, _| {
            (!m.bytes().all(|b| b == b'0') && !m.starts_with("12345")).then(|| zero_digits(m))
        });
        counts.add("tax_id", n);
    }
    let digit_count = line.bytes().filter(u8::is_ascii_digit).count();
    if digit_count < 10 {
        return;
    }
    if digit_count >= 13 {
        let n = rewrite(line, &IBAN_RE, 0, |m, l, s, _| {
            if word_before(l, s, &[]) {
                return None;
            }
            let end = iban_at(m)?;
            Some(format!(
                "{}{}{}",
                &m[..2],
                zero_digits(&m[2..end]).replace(|c: char| c.is_ascii_alphabetic(), "0"),
                &m[end..]
            ))
        });
        counts.add("iban", n);
        let snapshot = line.clone();
        let n = rewrite(line, &CARD_RE, 0, |m, l, s, e| {
            let m = m.trim_end_matches([' ', '-']);
            (!word_before(l, s, &[])
                && !l[e..].starts_with(|c: char| c.is_ascii_digit())
                && looks_like_card(m, &snapshot))
            .then(|| zero_digits(m) + &l[s + m.len()..e])
        });
        counts.add("card", n);
    }
    let snapshot = line.clone();
    let n = rewrite(line, &PHONE_RE, 0, |m, l, s, e| {
        (!word_before(l, s, &['.'])
            && !word_after(l, e, &['.'])
            && looks_like_phone(m)
            && !skip_phone(m, &snapshot))
        .then(|| zero_digits(m))
    });
    counts.add("phone", n);
}

const LONG_LINE: usize = 4000;

/// Splits a line into pieces of at most `max` bytes, cut after white space where there is any
/// and on a character boundary otherwise.
fn pieces(line: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = line;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        if let Some(at) = rest[..cut].rfind(char::is_whitespace) {
            let end = at + rest[at..].chars().next().map_or(1, char::len_utf8);
            if end > max / 2 {
                cut = end;
            }
        }
        let (head, tail) = rest.split_at(cut);
        out.push(head);
        rest = tail;
    }
    out.push(rest);
    out
}

/// Redacts personal data in a text. Returns the new text when something changed.
pub fn redact(
    text: &str,
    counts: &mut Counts,
    anon_email: &dyn Fn(&str) -> String,
) -> Option<String> {
    let mut local = Counts::default();
    let stripped;
    let mut source = text;
    if text.contains("PRIVATE KEY-----") {
        let n = PEM_RE.find_iter(text).count() as u64;
        if n > 0 {
            stripped = PEM_RE
                .replace_all(text, "-----REDACTED PRIVATE KEY-----")
                .into_owned();
            source = &stripped;
            local.add("private_key", n);
        }
    }
    let mut out = String::with_capacity(source.len());
    let wanted = |part: &str| {
        part.bytes()
            .any(|b| b == b'@' || b.is_ascii_digit() || b == b'=' || b == b':')
    };
    for raw in source.split_inclusive('\n') {
        // a long line (a CSV row with free text, a one-line JSON export) is handled in pieces cut
        // at white space, so that the detectors keep their per-line cost and context
        for part in pieces(raw, LONG_LINE) {
            if !wanted(part) {
                out.push_str(part);
                continue;
            }
            let mut line = part.to_string();
            redact_line(&mut line, &mut local, anon_email);
            out.push_str(&line);
        }
    }
    if local.total() == 0 {
        return None;
    }
    counts.merge(&local);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str) -> (String, Counts) {
        let mut counts = Counts::default();
        let out = redact(text, &mut counts, &|_| "anon@example.invalid".to_string());
        (out.unwrap_or_else(|| text.to_string()), counts)
    }

    #[test]
    fn long_lines_are_redacted_in_pieces() {
        let filler = "word ".repeat(1500);
        let (out, c) = run(&format!(
            "{filler}write to ivan.petrov@corp.ua now {filler}\n"
        ));
        assert!(!out.contains("ivan.petrov"));
        assert_eq!(c.get("email"), 1);
        assert_eq!(
            out.len(),
            filler.len() * 2 + "write to anon@example.invalid now \n".len()
        );
        // no white space at all: cut on a character boundary, nothing lost
        let solid = "я".repeat(5000);
        assert_eq!(pieces(&solid, LONG_LINE).concat(), solid);
    }

    #[test]
    fn emails() {
        let (out, c) = run("to: ivan.petrov@corp.ua, cc: test@example.com\n");
        assert_eq!(out, "to: anon@example.invalid, cc: test@example.com\n");
        assert_eq!(c.get("email"), 1);
        for code in [
            "img logo@2x.png\n",
            "userAgentProvider = this@ClientFactoryImpl.userAgentProvider\n",
            "append(id@withoutVerificationId.substring(withoutFragment.length))\n",
            "items.forEach { if (it == null) return@forEach.also {} }\n",
            "val n = other@list.size\n",
            "pod 'x', :git => 'git@github.com:org/repo.git'\n",
        ] {
            assert_eq!(run(code).1.total(), 0, "{code}");
        }
        assert_eq!(
            run("mail IVAN@CORP.UA.\n").0,
            "mail anon@example.invalid.\n"
        );
    }

    #[test]
    fn cards_and_ibans() {
        let (out, c) = run("card = 4539 1488 0343 6467\n");
        assert_eq!(out, "card = 0000 0000 0000 0000\n");
        assert_eq!(c.get("card"), 1);
        assert_eq!(run("card 4111 1111 1111 1111\n").1.get("card"), 0);
        let (out, c) = run("iban: GB82 WEST 1234 5698 7654 32 ok\n");
        assert_eq!(c.get("iban"), 1, "{out}");
        assert!(
            out.starts_with("iban: GB00 0000 0000 0000 0000 00 ok"),
            "{out}"
        );
        assert_eq!(run("iban DE89370400440532013001\n").1.get("iban"), 0);
    }

    #[test]
    fn phones() {
        let (out, c) = run("call +380 (67) 318-42-95 now\n");
        assert_eq!(out, "call +000 (00) 000-00-00 now\n");
        assert_eq!(c.get("phone"), 1);
        for line in [
            "created 2024-01-15 10:22:33\n",
            "ts = 1700000000\n",
            "d=\"M1.506-1.73 2.4 3.5\" <path\n",
            "id: 1234567890123\n",
            "size 1073741824\n",
        ] {
            assert_eq!(run(line).1.get("phone"), 0, "{line}");
        }
    }

    #[test]
    fn config_secrets() {
        let mut c = Counts::default();
        let env = "DEBUG=0\nSECRET_KEY='9j3k@x!(q0)z'\nSQL_PASSWORD=s3cr3tPa55\nSQL_USER=shop\nEMAIL_HOST_PASSWORD=Xy7pQw2Z\nDJANGO_SECRET=k%2(x)9$q\n";
        let out = redact_config(env, &mut c).unwrap();
        assert_eq!(
            out,
            "DEBUG=0\nSECRET_KEY='REDACTED'\nSQL_PASSWORD=REDACTED\nSQL_USER=shop\nEMAIL_HOST_PASSWORD=REDACTED\nDJANGO_SECRET=REDACTED\n"
        );
        assert_eq!(c.get("secret"), 4);
        assert_eq!(
            redact_config_line("DJANGO_SECRET_KEY=-l#k9x!q2@w(p)z\n").unwrap(),
            "DJANGO_SECRET_KEY=REDACTED\n"
        );
        assert_eq!(
            redact_config_line("TELEGRAM_KEY=5312345678:AAF0abcdefGhIJ  # bot\n").unwrap(),
            "TELEGRAM_KEY=REDACTED  # bot\n"
        );
        assert_eq!(
            redact_config_line("DATABASE_URL=postgres://shop:s3cr3tPa55@db:5432/shop\n").unwrap(),
            "DATABASE_URL=postgres://shop:REDACTED@db:5432/shop\n"
        );
        assert_eq!(
            redact_config_line("PORTAINER_PASS=$2y$05$abcdefghijABCDEFGHIJ012345\n").unwrap(),
            "PORTAINER_PASS=REDACTED\n"
        );
        assert_eq!(
            redact_config_line("KEY=1d2c3b4a-1111-2222-3333-444455556666\n").unwrap(),
            "KEY=REDACTED\n"
        );
        for kept in [
            "PASSWORD=$DB_PASSWORD\n",
            "STRIPE_PUBLISHABLE_KEY=pk_live_abc123def\n",
            "DATABASE_URL=postgres://${DB_USER}:${DB_PASS}@db/x\n",
            "password: ENC(abc123def)\n",
            "SECRET_KEY=os.environ.get('K')\n",
        ] {
            assert_eq!(redact_config_line(kept), None, "{kept}");
        }
        assert_eq!(
            redact_config_line("  spring.datasource.password: s3cr3tPa55\n").unwrap(),
            "  spring.datasource.password: REDACTED\n"
        );
        assert_eq!(
            redact_config_line("      - POSTGRES_PASSWORD=s3cr3tPa55\n").unwrap(),
            "      - POSTGRES_PASSWORD=REDACTED\n"
        );
        assert_eq!(
            redact_config_line("clientSecret: \"a8F3kq92LmZ\"").unwrap(),
            "clientSecret: \"REDACTED\""
        );
        for kept in [
            "password: ${DB_PASSWORD}\n",
            "TOKEN_URL=https://auth.example.org/token\n",
            "PRIMARY_KEY=id\n",
            "password: '{{ .Values.db.password }}'\n",
            "password: changeme\n",
            "PASSWORD_MIN_LENGTH=8\n",
            "secret: true\n",
        ] {
            assert_eq!(redact_config_line(kept), None, "{kept}");
        }
        assert!(is_config_file(".env.prod") && is_config_file("app/application.yml"));
        assert!(!is_config_file("src/settings.py"));
    }

    #[test]
    fn config_secrets_in_comments_and_encoded() {
        assert_eq!(
            redact_config_line("#   password: Qw7xPl2m\n").unwrap(),
            "#   password: REDACTED\n"
        );
        assert_eq!(
            redact_config_line("  CHART_PROJECT_TOKEN_OVERRIDE: 02f1a9c47b3d58e60a1b2c3d4e5f67\n")
                .unwrap(),
            "  CHART_PROJECT_TOKEN_OVERRIDE: REDACTED\n"
        );
        assert!(redact_config_line("  TOKEN_URL: https://sso.example.com/token\n").is_none());
        assert!(redact_config_line("  secret_name: billing-service-credentials\n").is_none());
        let blob = "dXNlcm5hbWU6IGJpbGxpbmcKcGFzc3dvcmQ6IFF3N3hQbDJtWnk5IQo0dXNlcm5hbWU2";
        assert_eq!(
            redact_config_line(&format!("  application-secrets.yml: {blob}\n")).unwrap(),
            "  application-secrets.yml: REDACTED\n"
        );
        assert_eq!(
            redact_config_line(&format!("    {blob}\n")).unwrap(),
            "    REDACTED\n"
        );
        // a digest is hexadecimal: no upper case letters, so it stays
        let digest = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        assert!(redact_config_line(&format!("checksum: {digest}\n")).is_none());
    }

    #[test]
    fn known_tokens() {
        let mut c = Counts::default();
        let text = format!(
            "notify: https://hooks.slack.com/{}/T01ABCDEF/B02GHIJKL/abcdefGHIJKL0123456789xy\njwt eyJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJzaG9wIn0.c2lnbmF0dXJlLXZhbHVl done\n",
            "services"
        );
        let out = redact(&text, &mut c, &|e| e.to_string()).unwrap();
        assert!(!out.contains("hooks.slack.com/services/T01"), "{out}");
        assert!(!out.contains("eyJhbGci"), "{out}");
    }

    #[test]
    fn secrets() {
        let (out, c) = run("DB_PASSWORD = \"s3cr3t-Pa55w0rd\"\n");
        assert_eq!(out, "DB_PASSWORD = \"REDACTED\"\n");
        assert_eq!(c.get("secret"), 1);
        // prefixed keys and SECRET_KEY, in code too
        let (out, _) = run("SECRET_KEY = 'q8!x(2)zz-9kd'\nEMAIL_HOST_PASSWORD: \"Xy7pQw2Z\"\n");
        assert_eq!(
            out,
            "SECRET_KEY = 'REDACTED'\nEMAIL_HOST_PASSWORD: \"REDACTED\"\n"
        );
        for line in [
            "password: 'required|min:8'\n",
            "'password' => env('DB_PASSWORD')\n",
            "password = \"changeme\"\n",
            "secret: \"${SECRET}\"\n",
            "password: \"Enter your password\"\n",
            "token = \"access_token\"\n",
        ] {
            assert_eq!(run(line).1.get("secret"), 0, "{line}");
        }
        let (out, _) = run("key ghp_abcdefghijklmnopqrstuvwxyz0123456789AB\n");
        assert_eq!(out, "key REDACTED_TOKEN\n");
        let (out, c) =
            run("a\n-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----\nb\n");
        assert_eq!(out, "a\n-----REDACTED PRIVATE KEY-----\nb\n");
        assert_eq!(c.get("private_key"), 1);
    }

    #[test]
    fn drops() {
        assert_eq!(
            drop_path("web/node_modules/a/b.js"),
            Some(("dependency", "web/node_modules".into()))
        );
        assert_eq!(drop_path("assets/vendor/jquery.js"), None);
        assert_eq!(
            drop_path("db/dump.sql"),
            Some(("sql", "db/dump.sql".into()))
        );
        assert_eq!(drop_path("db/migrations/001.sql"), None);
        assert_eq!(drop_path("db/migrations/users_dump.sql"), None);
        // stored code and update scripts are source, not dumps
        assert_eq!(
            drop_path("app/src/main/resources/sql/repository/function/add_operation.sql"),
            None
        );
        assert_eq!(drop_path("misc/Chat/add_users_to_chat.sql"), None);
        assert_eq!(
            drop_path("backup/prod.sql"),
            Some(("sql", "backup/prod.sql".into()))
        );
        assert_eq!(
            drop_path("db/prod_dump_2024-01-01.sql"),
            Some(("sql", "db/prod_dump_2024-01-01.sql".into()))
        );
        assert_eq!(
            drop_path("sql/function/utils/insert_to_subscriber_log.sql"),
            None
        );
        assert_eq!(
            drop_path("sql/updates/create.index.basket_customer_id.sql"),
            None
        );
        assert_eq!(
            drop_path("db/all.sql.gz"),
            Some(("sql", "db/all.sql.gz".into()))
        );
        assert_eq!(
            drop_path("data/users.csv"),
            Some(("dump", "data/users.csv".into()))
        );
        assert_eq!(
            drop_path("logs/app.log"),
            Some(("log", "logs/app.log".into()))
        );
        assert_eq!(
            drop_path("uploads/kyc/passport_1.jpg"),
            Some(("photo", "uploads/kyc/passport_1.jpg".into()))
        );
        assert_eq!(drop_path("assets/img/profile/default.png"), None);
        assert_eq!(drop_path("package.json"), None);
        assert_eq!(drop_path("src/users.rs"), None);
        assert_eq!(drop_path(".env.prod.db"), None);
        assert_eq!(
            drop_path("postgres_data/base/16384/16421"),
            Some(("dump", "postgres_data".into()))
        );
        assert_eq!(
            drop_path("shop/db.sqlite3"),
            Some(("dump", "shop/db.sqlite3".into()))
        );
        assert_eq!(
            drop_path("shop/bash.exe.stackdump"),
            Some(("crash", "shop/bash.exe.stackdump".into()))
        );
    }
}
