//! What is left out of a sync — one rule shared by the local walk, the
//! remote walk and the deletions, so the two sides can never disagree.
//!
//!  * `hard`: `target`, `.git` (opt-in) and the user's `exclude` list. Paths
//!    are root-anchored; `*` matches within one path component.
//!  * `ignored`: what git ignores (`.env`, `uploads/`, ...), from git itself.
//!  * `include`: exceptions to `ignored` — files a build needs although git
//!    ignores them.
//!
//! Excluded paths are never sent and never deleted on the remote.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Filter {
    pub hard: Vec<String>,
    #[serde(default)]
    pub ignored: HashSet<String>,
    #[serde(default)]
    pub include: Vec<String>,
}

/// `pattern` matches all of `s`; `*` stands for any run within a component.
fn glob(pattern: &str, s: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == s,
        Some((head, rest)) => {
            let Some(tail) = s.strip_prefix(head) else { return false };
            let end = tail.find('/').unwrap_or(tail.len());
            (0..=end).filter(|i| tail.is_char_boundary(*i)).any(|i| glob(rest, &tail[i..]))
        }
    }
}

/// `rel` and each directory above it, deepest first.
fn and_parents(rel: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(rel), |p| p.rfind('/').map(|i| &p[..i]))
}

/// A path as users write it ("./a/", "a") in the form the walk uses ("a").
fn clean(p: &str) -> Result<String> {
    let parts: Vec<&str> = p.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    anyhow::ensure!(
        !p.starts_with('/') && !parts.is_empty() && !parts.contains(&".."),
        "invalid exclude/include path '{p}': expected a path inside the project, relative to its root"
    );
    Ok(parts.join("/"))
}

impl Filter {
    pub fn new(hard: &[String], include: &[String]) -> Result<Filter> {
        Ok(Filter {
            hard: hard.iter().map(|p| clean(p)).collect::<Result<_>>()?,
            ignored: HashSet::new(),
            include: include.iter().map(|p| clean(p)).collect::<Result<_>>()?,
        })
    }

    /// Whether `rel` (root-relative, `/`-separated) is left out.
    pub fn excluded(&self, rel: &str) -> bool {
        if self.hard.iter().any(|e| and_parents(rel).any(|p| glob(e, p))) {
            return true;
        }
        if self.ignored.is_empty() || !and_parents(rel).any(|p| self.ignored.contains(p)) {
            return false;
        }
        // Included, inside something included, or on the way to it.
        !self.include.iter().any(|i| {
            and_parents(rel).any(|p| glob(i, p))
                || i.strip_prefix(rel).is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

/// What git ignores under `root`, relative to it; whole directories as one
/// entry. None when `root` is in no git checkout. Tracked files are never
/// listed, whatever .gitignore says.
pub fn git_ignored(root: &Path) -> Result<Option<HashSet<String>>> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
    };
    let has_rules = root.join(".gitignore").exists();
    let inside = match git(&["rev-parse", "--is-inside-work-tree"]) {
        Ok(o) => o.status.success() && o.stdout.starts_with(b"true"),
        Err(_) => false,
    };
    if !inside {
        // Sending what the project says is private would be the wrong guess.
        anyhow::ensure!(
            !has_rules,
            "{} has a .gitignore, but git can't read it here (git missing, not a checkout, or \
             not yours). Refusing to send files that may be private.\n  \
             Fix git, or pass --no-gitignore and list what to leave out with --exclude.",
            root.display()
        );
        return Ok(None);
    }
    let out = git(&["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"])
        .context("run git ls-files")?;
    anyhow::ensure!(
        out.status.success(),
        "git ls-files failed: {}\n  Pass --no-gitignore to sync without it.",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let paths = out
        .stdout
        .split(|b| *b == 0)
        .map(|p| String::from_utf8_lossy(p).trim_end_matches('/').to_string())
        .filter(|p| !p.is_empty() && p != "." && !p.starts_with(".."))
        .collect();
    Ok(Some(paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn hard_excludes_are_root_anchored() {
        let f = Filter::new(&s(&["target", ".git", "./data/big/", ".env*"]), &[]).unwrap();
        for p in ["target", "target/x/y", ".git/HEAD", "data/big/a", ".env", ".env.prod"] {
            assert!(f.excluded(p), "{p}");
        }
        for p in ["src/target", "data", "data/bigger", "src/.env", "targets", "env"] {
            assert!(!f.excluded(p), "{p}");
        }
        for bad in ["/etc", "../x", "a/../../b", "", "."] {
            assert!(Filter::new(&s(&[bad]), &[]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn globs_stay_in_one_component() {
        assert!(glob("*.bak", "x.bak") && !glob("*.bak", "a/x.bak"));
        assert!(glob("a/*/c", "a/b/c") && !glob("a/*/c", "a/b/b/c"));
        assert!(glob("*é", "caféé") && !glob("a*b", "ac"));
    }

    #[test]
    fn include_wins_over_gitignore_only() {
        let mut f = Filter::new(&s(&["target"]), &s(&["gen/api/out.rs", "target/x"])).unwrap();
        f.ignored = s(&["gen", ".env"]).into_iter().collect();
        assert!(f.excluded(".env") && f.excluded("gen/other.rs") && f.excluded("gen/api/b.rs"));
        assert!(!f.excluded("gen") && !f.excluded("gen/api") && !f.excluded("gen/api/out.rs"));
        assert!(f.excluded("target/x"), "a hard exclude always holds");
    }

    #[test]
    fn git_says_what_is_ignored() {
        let dir = std::env::temp_dir().join(format!("cr-gi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("uploads")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(".gitignore"), "/uploads\n.env\n*.bak\n").unwrap();
        for f in ["uploads/a", ".env", "src/x.bak", "src/main.rs"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        // Rules we can't read: refuse rather than send everything.
        assert!(git_ignored(&dir).is_err());
        assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(["init", "-q"]).status().unwrap().success());
        let got = git_ignored(&dir).unwrap().unwrap();
        assert_eq!(got, s(&["uploads", ".env", "src/x.bak"]).into_iter().collect());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
