use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;

/// The local cargo project (workspace) we are operating on.
#[derive(Debug)]
pub struct Project {
    /// Workspace root directory.
    pub root: PathBuf,
    /// Directory name used as the project key on the remote.
    pub name: String,
}

impl Project {
    /// Find the workspace root containing `dir` (via `cargo locate-project`,
    /// falling back to walking up the directory tree).
    pub fn discover(dir: PathBuf) -> anyhow::Result<Project> {
        let located = locate_workspace(&dir);
        if located.is_none()
            && let Some(w) = walk_up(&dir)
        {
            // Fallback without cargo's confirmation: the crowned root may be
            // a parent dir that merely happens to contain a Cargo.toml.
            eprintln!(
                "cargo-remote: warning: cargo locate-project failed; using {} \
                 found by scanning upwards — verify this is your workspace root",
                w.display()
            );
            return Ok(Project {
                name: remote_safe_name(&w
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "project".to_string())),
                root: w,
            });
        }
        let root = located
            .or_else(|| walk_up(&dir))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "could not find a Cargo.toml in {} or any parent directory",
                    dir.display()
                )
            })?;

        let name = root
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "project".to_string());
        let name = remote_safe_name(&name);

        Ok(Project { root, name })
    }

    /// Local target/<profile> dir for copy-back.
    pub fn local_profile_dir(&self, profile: &str) -> PathBuf {
        self.root.join("target").join(profile)
    }
}

/// The project's name on `host`: its directory's, unless another checkout in
/// a directory of the same name got there first; then with a tag of its path.
/// (With one name, each would keep overwriting the other's sources.)
/// `claim` records it.
pub fn claim_name(host: &str, project: &Project, claim: bool) -> String {
    let Some(home) = std::env::home_dir() else { return project.name.clone() };
    claim_name_in(&home.join(".cache/cargo-remote/projects"), host, project, claim)
}

fn claim_name_in(dir: &Path, host: &str, project: &Project, claim: bool) -> String {
    let root = project.root.to_string_lossy().into_owned();
    let tagged = format!("{}-{}", project.name, short_tag(&root));
    let file = |name: &str| dir.join(format!("{}-{name}", crate::file_safe(host)));
    let owner = |name: &str| std::fs::read_to_string(file(name)).ok();
    if owner(&tagged).is_some() {
        return tagged;
    }
    let name = match owner(&project.name) {
        // Its checkout may have been deleted or moved: then the name is free.
        Some(o) if o != root && Path::new(&o).join("Cargo.toml").is_file() => tagged,
        _ => project.name.clone(),
    };
    if claim {
        // Only a convenience: not worth failing the run.
        let _ = crate::private_dir(dir).and_then(|()| std::fs::write(file(&name), &root));
    }
    name
}

/// Derive the remote project key from the local directory name. The name is
/// embedded in remote paths, so
/// anything outside `[A-Za-z0-9._-]` is replaced with `_`; a short content
/// tag is appended to keep distinct directories distinct and detectable.
fn remote_safe_name(raw: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    if !raw.is_empty()
        && raw.chars().all(safe)
        && raw.chars().any(|c| c.is_ascii_alphanumeric())
    {
        return raw.to_string();
    }
    let mapped: String = raw
        .chars()
        .map(|c| if safe(c) { c } else { '_' })
        .take(40)
        .collect();
    let mapped = mapped.trim_matches(&['.', '_'][..]);
    let base = if mapped.is_empty() { "project" } else { mapped };
    format!("{base}-{}", short_tag(raw))
}

/// First 8 hex chars of BLAKE2b-512 of `s`; a deterministic disambiguation
/// tag for names that needed sanitizing.
pub(crate) fn short_tag(s: &str) -> String {
    use blake2::Digest;
    let digest = blake2::Blake2b512::digest(s.as_bytes());
    digest[..4].iter().map(|b| format!("{b:02x}")).collect()
}

fn locate_workspace(dir: &Path) -> Option<PathBuf> {
    let out = ProcCommand::new("cargo")
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let manifest = String::from_utf8(out.stdout).ok()?;
    let manifest = manifest.trim();
    if manifest.is_empty() {
        return None;
    }
    Path::new(manifest).parent().map(|p| p.to_path_buf())
}

fn walk_up(dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.join("Cargo.toml").is_file() {
            return Some(d.to_path_buf());
        }
        cur = d.parent();
    }
    None
}

/// Cargo subcommands we know how to run remotely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CargoSubcommand {
    Build,
    Check,
    Clippy,
    Test,
    Run,
    Bench,
    Doc,
    Clean,
}

impl CargoSubcommand {
    pub fn as_str(&self) -> &'static str {
        match self {
            CargoSubcommand::Build => "build",
            CargoSubcommand::Check => "check",
            CargoSubcommand::Clippy => "clippy",
            CargoSubcommand::Test => "test",
            CargoSubcommand::Run => "run",
            CargoSubcommand::Bench => "bench",
            CargoSubcommand::Doc => "doc",
            CargoSubcommand::Clean => "clean",
        }
    }
}

/// Where `cargo build <args>` puts its binaries, under `target/`: "debug",
/// "release", "x86_64-unknown-linux-musl/release". The parts land in a remote
/// shell line and a local path, so they are restricted to the characters of
/// cargo's own names.
pub fn profile_from_args(args: &[String]) -> anyhow::Result<String> {
    let mut profile = None;
    let mut target = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut value = |name: &str| -> Option<String> {
            if a == name {
                i += 1;
                return args.get(i).cloned();
            }
            a.strip_prefix(name).and_then(|r| r.strip_prefix('=')).map(str::to_string)
        };
        if a == "--" {
            break; // everything after `--` belongs to the test/binary harness
        } else if a == "--release" || a == "-r" {
            profile = Some("release".to_string());
        } else if let Some(p) = value("--profile") {
            profile = Some(p);
        } else if let Some(t) = value("--target") {
            target = Some(t);
        } else if a == "--target-dir" || a.starts_with("--target-dir=") {
            anyhow::bail!(
                "--target-dir is not supported: the remote build cache is always the project's \
                 target/ there. Use --remote-dir to put it elsewhere."
            );
        }
        i += 1;
    }
    let profile = profile.unwrap_or_else(|| "debug".to_string());
    anyhow::ensure!(
        !profile.is_empty()
            && profile
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')),
        "invalid --profile name '{profile}': expected [A-Za-z0-9_-]+"
    );
    // Cargo's built-in profiles share two directories.
    let dir = match profile.as_str() {
        "dev" | "test" => "debug",
        "bench" => "release",
        p => p,
    };
    let Some(t) = target else { return Ok(dir.to_string()) };
    // A custom target's directory is its file's name: "specs/x.json" -> "x".
    let t = t.rsplit('/').next().unwrap_or("");
    let t = t.strip_suffix(".json").unwrap_or(t);
    anyhow::ensure!(
        t.starts_with(|c: char| c.is_ascii_alphanumeric()) && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
        "invalid --target name '{t}'"
    );
    Ok(format!("{t}/{dir}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn default_profile_is_debug() {
        assert_eq!(profile_from_args(&args(&[])).unwrap(), "debug");
        assert_eq!(profile_from_args(&args(&["--features", "x"])).unwrap(), "debug");
    }

    #[test]
    fn release_flag() {
        assert_eq!(profile_from_args(&args(&["--release"])).unwrap(), "release");
        assert_eq!(
            profile_from_args(&args(&["-j4", "--release", "--features", "y"])).unwrap(),
            "release"
        );
    }

    #[test]
    fn explicit_profile() {
        assert_eq!(profile_from_args(&args(&["--profile", "dev"])).unwrap(), "debug");
        assert_eq!(profile_from_args(&args(&["--profile=custom"])).unwrap(), "custom");
    }

    #[test]
    fn built_in_profiles_and_targets_use_cargos_directories() {
        for (a, want) in [
            (&["-r"][..], "release"),
            (&["--profile=test"], "debug"),
            (&["--profile", "bench"], "release"),
            (&["--target", "x86_64-unknown-linux-musl", "--release"], "x86_64-unknown-linux-musl/release"),
            (&["--target=aarch64-apple-darwin"], "aarch64-apple-darwin/debug"),
            (&["--target", "specs/my-board.json"], "my-board/debug"),
        ] {
            assert_eq!(profile_from_args(&args(a)).unwrap(), want, "{a:?}");
        }
        for bad in [&["--target", "x;id"][..], &["--target", ".."], &["--target-dir", "/x"], &["--target", ""]] {
            assert!(profile_from_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn same_named_checkouts_stay_apart() {
        let dir = std::env::temp_dir().join(format!("cr-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let make = |at: &str| {
            let root = dir.join(at).join("app");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("Cargo.toml"), "").unwrap();
            Project { root, name: "app".into() }
        };
        let (a, b) = (make("a"), make("b"));
        let names = dir.join("names");
        assert_eq!(claim_name_in(&names, "h", &a, true), "app");
        let tagged = claim_name_in(&names, "h", &b, true);
        assert!(tagged.starts_with("app-"), "{tagged}");
        assert_eq!(claim_name_in(&names, "h", &a, true), "app");
        assert_eq!(claim_name_in(&names, "other-host", &b, true), "app");
        // b keeps its name (and build cache) when a goes.
        std::fs::remove_dir_all(&a.root).unwrap();
        assert_eq!(claim_name_in(&names, "h", &b, true), tagged);
        assert_eq!(claim_name_in(&names, "h", &make("c"), true), "app");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stops_at_double_dash() {
        // `--profile` after `--` belongs to the test harness, not cargo.
        assert_eq!(profile_from_args(&args(&["--", "--release"])).unwrap(), "debug");
        assert_eq!(
            profile_from_args(&args(&["--", "--profile", "x;id"])).unwrap(),
            "debug"
        );
    }

    #[test]
    fn rejects_shell_metachar_profiles() {
        for bad in [
            "release;id",
            "rel ease",
            "rel$(id)",
            "rel`id`",
            "a|b",
            "a&b",
            "a<b",
            "a>b",
            "a'b",
            "a\"b",
            "a\\b",
        ] {
            assert!(
                profile_from_args(&args(&["--profile", bad])).is_err(),
                "should reject {bad:?}"
            );
        }
        // `--profile=` form is validated too.
        assert!(profile_from_args(&args(&["--profile=x;id"])).is_err());
        // Empty name via `--profile ""`.
        assert!(profile_from_args(&args(&["--profile", ""])).is_err());
    }

    #[test]
    fn rejects_path_traversal_profiles() {
        for bad in ["../../out", "..", ".", "a/b", "a/./b"] {
            assert!(
                profile_from_args(&args(&["--profile", bad])).is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn accepts_realistic_profiles() {
        for good in ["release", "release-lto", "ci_test-2", "BENCH3"] {
            assert_eq!(
                profile_from_args(&args(&["--profile", good])).unwrap(),
                good
            );
        }
    }

    #[test]
    fn remote_safe_name_passthrough() {
        for name in ["demo", "my-crate", "crate_2", "a.b.c", "x"] {
            assert_eq!(remote_safe_name(name), name, "{name} unchanged");
        }
    }

    #[test]
    fn remote_safe_name_maps_payloads() {
        for (raw, expect_prefix) in [
            ("a$(id)", "a__id-"),
            ("a`id`", "a_id-"),
            ("a b", "a_b"),
            ("a;id|b", "a_id_b"),
            ("proj\nname", "proj_name"),
            ("a/b\\c", "a_b_c"),
        ] {
            let got = remote_safe_name(raw);
            assert!(got.starts_with(expect_prefix), "{raw:?} -> {got}");
            assert!(
                got.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
                "{got} must be shell/path-safe"
            );
        }
    }

    #[test]
    fn remote_safe_name_disambiguates() {
        // Two payloads mapping to the same base get different tags.
        let a = remote_safe_name("a$b");
        let b = remote_safe_name("a b");
        assert!(a.starts_with("a_b-") && b.starts_with("a_b-"));
        assert_ne!(a, b);
        // Deterministic across calls.
        assert_eq!(a, remote_safe_name("a$b"));
    }

    #[test]
    fn remote_safe_name_degenerate_inputs() {
        for raw in [".", "..", "...", "$(...)", "///"] {
            let got = remote_safe_name(raw);
            assert!(!got.is_empty());
            assert!(
                got.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
                "{raw:?} -> {got} must be safe"
            );
            assert!(!got.starts_with('.'), "{got} must not be dotfile-ish");
        }
    }

    #[test]
    fn remote_safe_name_caps_length() {
        let long = format!("{}$({})", "a".repeat(200), "b".repeat(200));
        let got = remote_safe_name(&long);
        assert!(got.len() <= 49, "mapped(40) + '-' + tag(8): {}", got.len());
    }

    #[test]
    fn project_name_is_sanitized_on_discover() {
        // A workspace dir named with shell substitution must not keep its
        // raw name as the remote project key.
        let raw = format!("proj$(touch cr-pwn-{})", std::process::id());
        let root = std::env::temp_dir().join(&raw);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        let p = Project::discover(root.clone()).unwrap();
        assert_ne!(p.name, raw);
        assert!(
            p.name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
            "name {:?} must be shell/path-safe",
            p.name
        );
        assert!(p.name.starts_with("proj__touch_cr-pwn-"), "{}", p.name);
        let _ = std::fs::remove_dir_all(&root);
    }
}
