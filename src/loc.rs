//! Static metrics of the tree at HEAD: lines by language, tests, functions, classes.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use tokei::{Config, LanguageType};

use crate::gitx;

/// directories that hold third-party or generated code
pub const EXCLUDE_DIRS: [&str; 22] = [
    "node_modules",
    "vendor",
    "dist",
    "build",
    "coverage",
    "storage",
    "bootstrap",
    "bower_components",
    "jspm_packages",
    "pods",
    "carthage",
    "site-packages",
    "dist-packages",
    "__pycache__",
    "venv",
    ".venv",
    "third_party",
    "target",
    ".next",
    ".nuxt",
    ".dart_tool",
    ".git",
];
pub const LOCK_NAMES: [&str; 10] = [
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "composer.lock",
    "gemfile.lock",
    "poetry.lock",
    "cargo.lock",
    "go.sum",
    "npm-shrinkwrap.json",
    "pubspec.lock",
];
const ASSET_SUFFIXES: [&str; 17] = [
    ".min.js",
    ".min.css",
    ".map",
    ".snap",
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".webp",
    ".ico",
    ".woff",
    ".woff2",
    ".ttf",
    ".eot",
    ".pdf",
    ".bundle.js",
    ".svg",
];
const GENERATED_SUFFIXES: [&str; 9] = [
    ".pb.go",
    "_pb2.py",
    "_pb2_grpc.py",
    ".g.dart",
    ".freezed.dart",
    ".generated.ts",
    ".generated.cs",
    ".designer.cs",
    ".gen.go",
];
/// formats that carry data or prose, not code: left out of Total LoC
const DATA_LANGS: [&str; 16] = [
    "JSON",
    "YAML",
    "Markdown",
    "XML",
    "TOML",
    "SVG",
    "Plain Text",
    "ReStructuredText",
    "Org",
    "AsciiDoc",
    "INI",
    "Jupyter Notebooks",
    "TeX",
    "Protocol Buffers",
    "LD Script",
    "MSBuild",
];
/// counted in Total LoC, never the primary language
const STYLE_LANGS: [&str; 5] = ["CSS", "Sass", "LESS", "Stylus", "PostCSS"];
/// language tokens the portal accepts
const ALLOWED: [&str; 53] = [
    "ADA",
    "APEX",
    "ASSEMBLY",
    "BASH",
    "C",
    "CLOJURE",
    "COBOL",
    "CPP",
    "CRYSTAL",
    "CSHARP",
    "DART",
    "DELPHI",
    "ELIXIR",
    "ERLANG",
    "FORTRAN",
    "FSHARP",
    "GDSCRIPT",
    "GO",
    "GROOVY",
    "HASKELL",
    "HTML",
    "JAVA",
    "JAVASCRIPT",
    "JULIA",
    "KOTLIN",
    "LISP",
    "LUA",
    "MATLAB",
    "NIM",
    "OBJECTIVEC",
    "OCAML",
    "PERL",
    "PHP",
    "POWERSHELL",
    "PROLOG",
    "PYTHON",
    "R",
    "RUBY",
    "RUST",
    "SCALA",
    "SOLIDITY",
    "SQL",
    "SWIFT",
    "TYPESCRIPT",
    "UNITY_ASSEMBLY",
    "UNITY_SHADERS",
    "UNITY_WEBGL",
    "UXML",
    "VBA",
    "VISUALBASIC",
    "ZEPHYR",
    "ZIG",
    "HCL",
];
const MAX_SOURCE_BYTES: u64 = 1_500_000;

pub fn norm(path: &str) -> String {
    format!("/{}", path.replace('\\', "/").to_lowercase())
}

pub fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

pub fn is_lock(path: &str) -> bool {
    let name = file_name(path).to_lowercase();
    LOCK_NAMES.contains(&name.as_str()) || name.ends_with(".lock")
}

pub fn in_excluded_dir(path: &str) -> bool {
    path.split(['/', '\\'])
        .rev()
        .skip(1)
        .any(|part| EXCLUDE_DIRS.contains(&part.to_lowercase().as_str()))
}

/// lock files, assets, vendored and generated code: never part of a metric
pub fn is_noise(path: &str) -> bool {
    let lower = path.to_lowercase();
    is_lock(path)
        || in_excluded_dir(path)
        || ASSET_SUFFIXES.iter().any(|s| lower.ends_with(s))
        || GENERATED_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

pub fn is_test_path(path: &str) -> bool {
    let n = norm(path);
    const DIRS: [&str; 10] = [
        "/test/",
        "/tests/",
        "/__tests__/",
        "/spec/",
        "/specs/",
        "/e2e/",
        "/cypress/",
        "/androidtest/",
        "/testing/",
        "/integration_test/",
    ];
    if DIRS.iter().any(|d| n.contains(d)) {
        return true;
    }
    let name = file_name(path);
    let lower = name.to_lowercase();
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    lower.starts_with("test_")
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.contains("_test.")
        || lower.contains("_spec.")
        || stem.ends_with("Test")
        || stem.ends_with("Tests")
        || stem.ends_with("Spec")
        || stem.ends_with("IT")
}

/// what a test file is named after: `test_user.py`, `user.spec.ts`, `UserTest.java` -> `user`
fn subject_stem(path: &str) -> String {
    let name = file_name(path);
    let mut stem = name.split('.').next().unwrap_or(name).to_string();
    for suffix in ["Tests", "Test", "Spec", "IT"] {
        if let Some(s) = stem.strip_suffix(suffix)
            && !s.is_empty()
        {
            stem = s.to_string();
            break;
        }
    }
    let mut stem = stem.to_lowercase();
    for affix in ["test_", "spec_"] {
        if let Some(s) = stem.strip_prefix(affix) {
            stem = s.to_string();
        }
    }
    for affix in ["_test", "_spec", "-test", "-spec"] {
        if let Some(s) = stem.strip_suffix(affix) {
            stem = s.to_string();
        }
    }
    stem.replace(['_', '-'], "")
}

fn language_of(path: &str, config: &Config) -> Option<LanguageType> {
    // a made-up directory: tokei may open an extensionless file to read its shebang
    LanguageType::from_path(
        Path::new("/nonexistent-codepilot").join(file_name(path)),
        config,
    )
}

/// a file whose lines count as code: a known language that is not a data or prose format
pub fn is_code_path(path: &str) -> bool {
    static CONFIG: LazyLock<Config> = LazyLock::new(Config::default);
    !is_noise(path) && language_of(path, &CONFIG).is_some_and(|l| !DATA_LANGS.contains(&l.name()))
}

pub fn portal_language(name: &str) -> Option<&'static str> {
    let mapped = match name {
        "JavaScript" | "JSX" | "Vue" | "Svelte" => "JAVASCRIPT",
        "TypeScript" | "TSX" => "TYPESCRIPT",
        "C" => "C",
        "C++" => "CPP",
        "C#" => "CSHARP",
        "Objective-C" | "Objective-C++" => "OBJECTIVEC",
        "F#" => "FSHARP",
        "BASH" | "Shell" | "Zsh" | "Fish" => "BASH",
        "PowerShell" => "POWERSHELL",
        "Visual Basic" => "VISUALBASIC",
        "Assembly" | "GNU Style Assembly" => "ASSEMBLY",
        "GDScript" => "GDSCRIPT",
        "Emacs Lisp" | "Common Lisp" | "Scheme" => "LISP",
        "FORTRAN Legacy" | "FORTRAN Modern" => "FORTRAN",
        "ShaderLab" | "GLSL" | "HLSL" => "UNITY_SHADERS",
        "Pascal" => "DELPHI",
        "HCL" => "HCL",
        "PL/SQL" | "TSQL" => "SQL",
        other => {
            let token: String = other
                .chars()
                .map(|c| {
                    if c.is_alphanumeric() {
                        c.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            return ALLOWED.iter().find(|a| **a == token).copied();
        }
    };
    Some(mapped)
}

/// programming languages whose files are expected to have tests
fn testable(token: &str) -> bool {
    !matches!(
        token,
        "HTML" | "SQL" | "BASH" | "POWERSHELL" | "HCL" | "UNITY_SHADERS"
    )
}

struct Counters {
    function: Vec<Regex>,
    class: Vec<Regex>,
    /// generic `type name(args) {` method lines need a keyword check
    c_like: bool,
}

fn rx(patterns: &[&str]) -> Vec<Regex> {
    patterns.iter().map(|p| Regex::new(p).unwrap()).collect()
}

static C_LIKE_METHOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:[\w<>\[\],.?*&:~@]+\s+)+[*&]?([\w~:]+)\s*\([^;{}]*\)\s*(?:const\s*)?(?:noexcept\s*)?(?:throws\s+[\w.,\s]+)?(?:async\*?\s*|sync\*\s*)?\{?\s*$",
    )
    .unwrap()
});
static JS_METHOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:(?:public|private|protected|static|async|override|readonly|get|set)\s+)*([\w$]+)\s*(?:<[^>]*>)?\([^)]*\)\s*(?::\s*[^{]+)?\{\s*$",
    )
    .unwrap()
});
const KEYWORDS: [&str; 22] = [
    "if", "for", "while", "switch", "catch", "return", "new", "else", "throw", "case", "do",
    "function", "foreach", "using", "lock", "sizeof", "typeof", "await", "yield", "elif", "when",
    "with",
];

fn counters(token: &str) -> Option<Counters> {
    let (function, class, c_like): (&[&str], &[&str], bool) = match token {
        "PYTHON" => (
            &[r"^\s*(?:async\s+)?def\s+\w+"],
            &[r"^\s*class\s+\w+"],
            false,
        ),
        "JAVASCRIPT" | "TYPESCRIPT" => (
            &[
                r"\bfunction\b\s*\*?\s*[\w$]*\s*(?:<[^>]*>)?\(",
                r"(?:const|let|var)\s+[\w$]+\s*(?::[^=]+)?=\s*(?:async\s*)?(?:\([^)]*\)|[\w$]+)\s*(?::[^=]+)?=>",
            ],
            &[
                r"\bclass\s+[\w$]+",
                r"^\s*(?:export\s+)?(?:declare\s+)?interface\s+\w+",
            ],
            false,
        ),
        "GO" => (
            &[r"^func\b"],
            &[r"^type\s+\w+\s+(?:struct|interface)\b"],
            false,
        ),
        "RUST" => (
            &[r"\bfn\s+\w+"],
            &[r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait)\s+\w+"],
            false,
        ),
        "KOTLIN" => (
            &[r"\bfun\s+"],
            &[r"\b(?:class|interface|object)\s+\w+"],
            false,
        ),
        "SWIFT" => (
            &[r"\bfunc\s+"],
            &[r"\b(?:class|struct|protocol|enum|extension)\s+\w+"],
            false,
        ),
        "SCALA" => (
            &[r"\bdef\s+\w+"],
            &[r"\b(?:class|trait|object)\s+\w+"],
            false,
        ),
        "PHP" => (
            &[r"\bfunction\b\s*&?\s*\w*\s*\("],
            &[r"^\s*(?:abstract\s+|final\s+)*(?:class|interface|trait|enum)\s+\w+"],
            false,
        ),
        "RUBY" | "CRYSTAL" => (&[r"^\s*def\s+"], &[r"^\s*(?:class|module)\s+\w+"], false),
        "ELIXIR" => (&[r"^\s*defp?\s+\w+"], &[r"^\s*defmodule\s+"], false),
        "BASH" => (
            &[r"^\s*(?:function\s+[\w:-]+|[\w:-]+\s*\(\)\s*\{)"],
            &[],
            false,
        ),
        "LUA" => (&[r"\bfunction\b"], &[], false),
        "SQL" => (
            &[r"(?i)\bcreate\s+(?:or\s+replace\s+)?(?:function|procedure)\b"],
            &[r"(?i)\bcreate\s+table\b"],
            false,
        ),
        "PERL" => (&[r"^\s*sub\s+\w+"], &[r"^\s*package\s+[\w:]+"], false),
        "R" => (&[r"<-\s*function\s*\("], &[], false),
        "HASKELL" => (
            &[r"^[a-z]\w*\s*::"],
            &[r"^\s*(?:data|class|newtype)\s+\w+"],
            false,
        ),
        "JAVA" | "CSHARP" | "DART" | "GROOVY" => (
            &[],
            &[r"\b(?:class|interface|enum|record|struct|mixin)\s+\w+"],
            true,
        ),
        "C" | "CPP" | "OBJECTIVEC" => (
            &[],
            &[
                r"^\s*(?:typedef\s+)?(?:class|struct)\s+\w+\s*(?::[^;]*)?\{?\s*$",
                r"^\s*@interface\s+\w+",
            ],
            true,
        ),
        "SOLIDITY" => (
            &[r"\bfunction\s+\w+"],
            &[r"\b(?:contract|interface|library)\s+\w+"],
            false,
        ),
        _ => return None,
    };
    Some(Counters {
        function: rx(function),
        class: rx(class),
        c_like,
    })
}

static COUNTERS: LazyLock<BTreeMap<&'static str, Counters>> = LazyLock::new(|| {
    ALLOWED
        .iter()
        .filter_map(|token| Some((*token, counters(token)?)))
        .collect()
});

/// (functions, classes) declared in a source text: line heuristics, not a parser
pub fn count_symbols(token: &str, text: &str) -> (u64, u64) {
    let Some(c) = COUNTERS.get(token) else {
        return (0, 0);
    };
    let script = matches!(token, "JAVASCRIPT" | "TYPESCRIPT");
    let (mut functions, mut classes) = (0, 0);
    for line in text.lines() {
        if line.len() > 400 {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
            // `#` opens a comment or a preprocessor line; neither declares anything
            continue;
        }
        if c.class.iter().any(|r| r.is_match(line)) {
            classes += 1;
            continue;
        }
        if c.function.iter().any(|r| r.is_match(line)) {
            functions += 1;
            continue;
        }
        let method = if c.c_like {
            C_LIKE_METHOD.captures(line)
        } else if script {
            JS_METHOD.captures(line)
        } else {
            None
        };
        if let Some(m) = method {
            let first = trimmed
                .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .next()
                .unwrap_or("");
            if !KEYWORDS.contains(&first) && !KEYWORDS.contains(&&m[1]) {
                functions += 1;
            }
        }
    }
    (functions, classes)
}

#[derive(Default, Clone, Debug)]
pub struct TreeStats {
    pub primary_language: String,
    /// code lines by tokei language name, tests excluded
    pub languages: BTreeMap<String, u64>,
    pub code_loc: u64,
    pub test_loc: u64,
    pub comment_loc: u64,
    pub functions: u64,
    pub classes: u64,
    pub source_files: u64,
    pub untested_files: u64,
    /// all paths of the tree, for category and tooling detection
    pub paths: Vec<String>,
    /// contents of root-level manifests (package.json, ...)
    pub manifests: BTreeMap<String, String>,
}

const MANIFESTS: [&str; 4] = [
    "package.json",
    "pubspec.yaml",
    "composer.json",
    "pyproject.toml",
];

pub fn pick_language(languages: &BTreeMap<String, u64>) -> String {
    let mut by_token: BTreeMap<&str, u64> = BTreeMap::new();
    for (name, loc) in languages {
        if name.ends_with("Header") || STYLE_LANGS.contains(&name.as_str()) {
            continue;
        }
        if let Some(token) = portal_language(name) {
            *by_token.entry(token).or_default() += loc;
        }
    }
    // markup wins only when nothing else is there
    let best = |skip_markup: bool| {
        by_token
            .iter()
            .filter(|(t, _)| !(skip_markup && matches!(**t, "HTML" | "SQL" | "BASH")))
            .max_by_key(|(t, loc)| (**loc, std::cmp::Reverse(**t)))
            .map(|(t, _)| t.to_string())
    };
    best(true).or_else(|| best(false)).unwrap_or_default()
}

pub fn analyze_tree(dir: &Path, rev: &str) -> Result<TreeStats> {
    let config = Config::default();
    let entries = gitx::ls_tree(dir, rev)?;
    let mut stats = TreeStats::default();
    let mut wanted: Vec<(String, String, Option<LanguageType>)> = Vec::new();
    for e in &entries {
        stats.paths.push(e.path.clone());
        let depth = e.path.matches('/').count();
        if depth <= 1 && MANIFESTS.contains(&file_name(&e.path)) && e.size < 500_000 {
            wanted.push((e.sha.clone(), e.path.clone(), None));
            continue;
        }
        if e.size == 0 || e.size > MAX_SOURCE_BYTES || is_noise(&e.path) {
            continue;
        }
        let Some(lang) = language_of(&e.path, &config) else {
            continue;
        };
        if DATA_LANGS.contains(&lang.name()) {
            continue;
        }
        wanted.push((e.sha.clone(), e.path.clone(), Some(lang)));
    }
    let shas: Vec<String> = wanted.iter().map(|w| w.0.clone()).collect();
    let mut test_stems: HashSet<String> = HashSet::new();
    let mut sources: Vec<String> = Vec::new();
    gitx::cat_blobs(dir, &shas, MAX_SOURCE_BYTES as usize, |index, data| {
        let (_, path, lang) = &wanted[index];
        let Some(lang) = lang else {
            stats
                .manifests
                .insert(path.clone(), String::from_utf8_lossy(&data).into_owned());
            return;
        };
        if data[..data.len().min(8000)].contains(&0) {
            return;
        }
        let counted = lang.parse_from_slice(&data, &config).summarise();
        if counted.code == 0 && counted.comments == 0 {
            return;
        }
        if is_test_path(path) {
            stats.test_loc += counted.code as u64;
            test_stems.insert(subject_stem(path));
            return;
        }
        stats.code_loc += counted.code as u64;
        stats.comment_loc += counted.comments as u64;
        *stats.languages.entry(lang.name().to_string()).or_default() += counted.code as u64;
        if let Some(token) = portal_language(lang.name()) {
            let (functions, classes) = count_symbols(token, &String::from_utf8_lossy(&data));
            stats.functions += functions;
            stats.classes += classes;
            if counted.code > 0 && testable(token) && !STYLE_LANGS.contains(&lang.name()) {
                sources.push(path.clone());
            }
        }
    })?;
    stats.source_files = sources.len() as u64;
    stats.untested_files = sources
        .iter()
        .filter(|p| !test_stems.contains(&subject_stem(p)))
        .count() as u64;
    stats.primary_language = pick_language(&stats.languages);
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_paths() {
        for p in [
            "tests/a.py",
            "src/__tests__/a.js",
            "pkg/user_test.go",
            "app/user.spec.ts",
            "src/UserTest.java",
            "test_user.py",
            "spec/models/user_spec.rb",
        ] {
            assert!(is_test_path(p), "{p}");
        }
        for p in [
            "src/user.py",
            "src/contest.js",
            "latest/main.go",
            "src/Manifest.java",
        ] {
            assert!(!is_test_path(p), "{p}");
        }
    }

    #[test]
    fn stems() {
        assert_eq!(subject_stem("tests/test_user_api.py"), "userapi");
        assert_eq!(subject_stem("src/user-api.spec.ts"), "userapi");
        assert_eq!(subject_stem("src/UserApiTest.java"), "userapi");
        assert_eq!(subject_stem("pkg/user_api_test.go"), "userapi");
        assert_eq!(subject_stem("src/UserApi.java"), "userapi");
    }

    #[test]
    fn noise() {
        assert!(is_noise("web/node_modules/x/index.js"));
        assert!(is_noise("yarn.lock"));
        assert!(is_noise("static/app.min.js"));
        assert!(is_noise("api/user.pb.go"));
        assert!(!is_noise("src/vendor.rs"));
        assert!(!is_noise("src/build.rs"));
    }

    #[test]
    fn symbols() {
        let py = "class A:\n    def f(self):\n        pass\nasync def g():\n    pass\n";
        assert_eq!(count_symbols("PYTHON", py), (2, 1));
        let go = "type S struct {\n}\nfunc (s *S) Run() {\n}\nfunc main() {\n}\n";
        assert_eq!(count_symbols("GO", go), (2, 1));
        let ts = "export class A {\n  run(x: number): void {\n    if (x) {\n    }\n  }\n}\nconst f = async (a) => a;\nfunction g() {}\n";
        assert_eq!(count_symbols("TYPESCRIPT", ts), (3, 1));
        let java = "public class A {\n    public int run(String a) {\n        return 1;\n    }\n    private void x() {\n        if (a) {\n        }\n    }\n}\n";
        assert_eq!(count_symbols("JAVA", java), (2, 1));
    }

    #[test]
    fn languages() {
        assert_eq!(portal_language("TSX"), Some("TYPESCRIPT"));
        assert_eq!(portal_language("C++"), Some("CPP"));
        assert_eq!(portal_language("Rust"), Some("RUST"));
        assert_eq!(portal_language("JSON"), None);
        let mut l = BTreeMap::new();
        l.insert("HTML".to_string(), 900);
        l.insert("Python".to_string(), 100);
        l.insert("CSS".to_string(), 5000);
        assert_eq!(pick_language(&l), "PYTHON");
    }
}
