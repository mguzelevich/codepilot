//! Renaming a name everywhere in a repository: `--rename acme-world=globex`.
//!
//! An old name is matched in its common spellings, and each match is replaced by the new name
//! in the same spelling: `acme-world`, `acme_world`, `acmeworld`, `acme world`, each in lower
//! case, upper case and title case, plus `AcmeWorld` and `acmeWorld`. The spelling the old name
//! was given in maps to the new name exactly as given (`nova-solution=nova_tokens` turns
//! `nova-solution` into `nova_tokens`, `NovaSolution` into `NovaTokens`). Matching is case-sensitive
//! per spelling, so random text such as hashes is very unlikely to be touched; the final check
//! of scrub searches for the old names without regard to case.

use aho_corasick::{AhoCorasick, MatchKind};
use anyhow::{Result, bail};

/// Whether `data[start..end]` lies inside a hash or a base64 payload: a run of 32 or more hex
/// digits, or a run of 64 or more base64 characters of which at least two in five are capitals
/// or digits (paths and identifiers are mostly lower case).
pub fn opaque_run(data: &[u8], start: usize, end: usize) -> bool {
    let b64 = |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
    let mut a = start;
    while a > 0 && b64(data[a - 1]) {
        a -= 1;
    }
    let mut z = end;
    while z < data.len() && b64(data[z]) {
        z += 1;
    }
    let run = &data[a..z];
    let digits = run.iter().filter(|b| b.is_ascii_digit()).count();
    if run.len() >= 32 && digits > 0 && run.iter().all(u8::is_ascii_hexdigit) {
        return true;
    }
    let upper = run.iter().filter(|b| b.is_ascii_uppercase()).count();
    run.len() >= 64
        && run.iter().any(u8::is_ascii_lowercase)
        && (upper + digits) * 5 >= run.len() * 2
}

#[derive(Clone, Debug)]
pub struct Renamer {
    ac: AhoCorasick,
    outputs: Vec<String>,
    /// the old names as given, for the final check
    olds: Vec<String>,
}

fn words(name: &str) -> Vec<String> {
    name.split(['-', '_', ' ', '.'])
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn separator(name: &str) -> &'static str {
    for sep in ["-", "_", " ", "."] {
        if name.contains(sep) {
            return sep;
        }
    }
    ""
}

fn cap(w: &str) -> String {
    let mut c = w.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Lower,
    Upper,
    Title,
    Camel,
    /// `NOVA Solutions`: the first word in capitals, the rest in title case
    Acronym,
}

fn render(words: &[String], sep: &str, style: Style) -> String {
    let parts: Vec<String> = words
        .iter()
        .enumerate()
        .map(|(i, w)| match style {
            Style::Lower => w.clone(),
            Style::Upper => w.to_uppercase(),
            Style::Title => cap(w),
            Style::Camel if i == 0 => w.clone(),
            Style::Camel => cap(w),
            Style::Acronym if i == 0 => w.to_uppercase(),
            Style::Acronym => cap(w),
        })
        .collect();
    parts.join(sep)
}

impl Renamer {
    /// `pairs`: (old, new) as given on the command line
    pub fn new(pairs: &[(String, String)]) -> Result<Self> {
        let mut patterns: Vec<String> = Vec::new();
        let mut outputs: Vec<String> = Vec::new();
        for (old, new) in pairs {
            let (ow, nw) = (words(old), words(new));
            if ow.is_empty() || nw.is_empty() {
                bail!("--rename needs OLD=NEW with both names given");
            }
            // the new name becomes part of file and directory names
            if [old, new]
                .iter()
                .any(|n| n.contains(['/', '\\']) || n.contains(".."))
            {
                bail!("--rename {old}={new}: a name must not contain `/`, `\\` or `..`");
            }
            let (osep, nsep) = (separator(old), separator(new));
            // the spelling given maps to the new name as given
            patterns.push(old.clone());
            outputs.push(new.clone());
            let seps: &[&str] = if ow.len() > 1 {
                &["-", "_", "", " "]
            } else {
                &[""]
            };
            for &sep in seps {
                let out_sep = if sep == osep { nsep } else { sep };
                let mut styles = vec![Style::Lower, Style::Upper, Style::Title];
                if ow.len() > 1 && sep.is_empty() {
                    styles.push(Style::Camel);
                }
                if ow.len() > 1 {
                    styles.push(Style::Acronym);
                }
                for style in styles {
                    let p = render(&ow, sep, style);
                    let o = render(&nw, out_sep, style);
                    if !patterns.contains(&p) {
                        patterns.push(p);
                        outputs.push(o);
                    }
                }
            }
        }
        let ac = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostLongest)
            .build(&patterns)?;
        Ok(Self {
            ac,
            outputs,
            olds: pairs.iter().map(|(o, _)| o.clone()).collect(),
        })
    }

    /// Parses `OLD=NEW` arguments.
    pub fn from_args(args: &[String]) -> Result<Option<Self>> {
        if args.is_empty() {
            return Ok(None);
        }
        let mut pairs = Vec::new();
        for a in args {
            let Some((old, new)) = a.split_once('=') else {
                bail!("--rename {a}: expected OLD=NEW");
            };
            pairs.push((old.trim().to_string(), new.trim().to_string()));
        }
        // longer names first, so that `acme-world` wins over `acme`
        pairs.sort_by_key(|(o, _)| std::cmp::Reverse(o.len()));
        Self::new(&pairs).map(Some)
    }

    /// The text with every spelling of the old names replaced; `None` when nothing matched.
    pub fn apply(&self, data: &[u8]) -> Option<(Vec<u8>, u64)> {
        let mut out = Vec::with_capacity(data.len());
        let mut last = 0;
        let mut hits = 0;
        for m in self.ac.find_iter(data) {
            // letters of a short name occur by chance in hashes and base64 payloads (object ids
            // in the stream, integrity hashes of lock files, embedded images): never rewritten
            if opaque_run(data, m.start(), m.end()) {
                continue;
            }
            out.extend_from_slice(&data[last..m.start()]);
            out.extend_from_slice(self.outputs[m.pattern().as_usize()].as_bytes());
            last = m.end();
            hits += 1;
        }
        if hits == 0 {
            return None;
        }
        out.extend_from_slice(&data[last..]);
        Some((out, hits))
    }

    pub fn apply_str(&self, text: &str) -> String {
        match self.apply(text.as_bytes()) {
            Some((b, _)) => String::from_utf8_lossy(&b).into_owned(),
            None => text.to_string(),
        }
    }

    /// Words of the old names to search for without regard to case, after the rewrite:
    /// each old name in each spelling that has no separator problems for `git grep -F -i`.
    pub fn leftover_patterns(&self) -> Vec<String> {
        let mut out = Vec::new();
        for old in &self.olds {
            let w = words(old);
            for sep in ["-", "_", "", " "] {
                let p = w.join(sep);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ren(pairs: &[&str]) -> Renamer {
        Renamer::from_args(&pairs.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn spellings() {
        let r = ren(&["acme=globex", "acme-world=globex"]);
        assert_eq!(
            r.apply_str(
                "github.com/acme-world/world_acme, AcmeWorld, ACME_WORLD, Acme World, acme.world"
            ),
            "github.com/globex/world_globex, Globex, GLOBEX, Globex, globex.world"
        );
        assert_eq!(
            r.apply_str("Acme app; ACME_API; acmeApi"),
            "Globex app; GLOBEX_API; globexApi"
        );
        assert_eq!(r.apply_str("bulldozer"), "bulldozer");
    }

    #[test]
    fn hashes_and_base64_are_left_alone() {
        let r = ren(&["cafe=tea", "acme=globex"]);
        // a gitlink line of the export stream and a lock file integrity hash
        let line = "M 160000 0db7521a647a2803640fe02cafe180339d82af49 lib/cafe";
        assert_eq!(
            r.apply_str(line),
            "M 160000 0db7521a647a2803640fe02cafe180339d82af49 lib/tea"
        );
        let lock = "\"integrity\": \"sha512-Zx8ACMEq2LmN7pR4tUv9wXyZaBcD1eFgH3iJkL5mNoP6qRsT8uVwX0yZ2aBcD4eFgH6iJkL8mNoP==\"";
        assert_eq!(r.apply_str(lock), lock);
        assert!(Renamer::from_args(&["a=../b".to_string()]).is_err());
        // a long lower-case path is text, not a payload
        let path = "src/main/java/com/acme/shop/api/v2/controllers/orders/OrderController";
        assert!(r.apply_str(path).contains("com/globex/shop"));
    }

    #[test]
    fn given_spelling_maps_to_given_new() {
        let r = ren(&["nova-solutions=nova_tokens", "nova-solution=nova_tokens"]);
        assert_eq!(
            r.apply_str("nova-solutions/nova-server nova-solution NovaSolutions NOVA_SOLUTIONS nova_solution NOVA Solutions"),
            "nova_tokens/nova-server nova_tokens NovaTokens NOVA_TOKENS nova_tokens NOVA Tokens"
        );
        let g = ren(&["initech=umbra"]);
        assert_eq!(g.apply_str("initech.com IniTech"), "umbra.com IniTech");
        let g = ren(&["initech=umbra", "ini-tech=umbra"]);
        assert_eq!(
            g.apply_str("initech.com IniTech Ini Tech INITECH"),
            "umbra.com Umbra Umbra UMBRA"
        );
    }
}
