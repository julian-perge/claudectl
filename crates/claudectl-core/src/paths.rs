//! Path normalization shared by everything that compares a path a tool was
//! given with a path git or a role binding reported (#596).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// `std::fs::canonicalize`, but on Windows without the `\\?\` prefix it adds.
/// A Claude Code session records its cwd as `C:\Users\me\code`, and git
/// prints `C:/Users/me/code`; neither ever equals `\\?\C:\Users\me\code`.
pub fn canonicalize(p: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(p).map(strip_verbatim)
}

/// `p` without a Windows `\\?\` prefix: `\\?\C:\x` is `C:\x`, and
/// `\\?\UNC\server\share` is `\\server\share`. Any other path is unchanged.
pub fn strip_verbatim(p: PathBuf) -> PathBuf {
    let Some(s) = p.to_str() else {
        return p;
    };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    p
}

/// `p` with its longest existing ancestor resolved on disk and the rest
/// re-appended. `std::fs::canonicalize` fails on a path that does not exist
/// yet, so a file about to be created under a symlinked root (macOS `/tmp`
/// → `/private/tmp`, a symlinked home) would otherwise never match a
/// selector or a worktree root that *was* canonicalized. A path with no
/// existing ancestor comes back verbatim.
pub fn canonicalize_deep(p: &Path) -> PathBuf {
    if let Ok(c) = canonicalize(p) {
        return c;
    }
    let mut rest: Vec<OsString> = Vec::new();
    let mut cur = p;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            rest.push(name.to_os_string());
        }
        if let Ok(c) = canonicalize(parent) {
            let mut out = c;
            for seg in rest.iter().rev() {
                out.push(seg);
            }
            return out;
        }
        cur = parent;
    }
    p.to_path_buf()
}

/// `s` with every `\` turned into `/` on Windows, and unchanged elsewhere.
/// Path comparisons in the tree are string prefix tests on a `/` boundary,
/// and Windows accepts both separators, so comparison strings use `/` there.
pub fn slashes(s: &str) -> String {
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.to_string()
    }
}

/// The ways a path may be spelled when compared against a canonical
/// directory, most literal first and deduplicated: as given; with its
/// *parent* resolved and the final name re-appended, which is the file as it
/// sits in its directory even when the file itself is a symlink elsewhere;
/// and fully resolved. A role bound to `/repo/config` should own
/// `/repo/config/prod.toml` whether or not that file links out to
/// `/etc/app/prod.toml`, and whether `/repo` is reached through a symlink.
/// Each spelling is in [`slashes`] form.
pub fn spellings(p: &Path) -> Vec<String> {
    let normalized = normalize_lexically(p);
    let mut out = vec![slashes(&normalized.to_string_lossy())];
    for s in canonical_spellings(&normalized) {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// The on-disk spellings of an already normalized path: its parent resolved
/// with the final name re-appended, then the whole path resolved. The
/// costly half of [`spellings`], for callers that try the literal spelling
/// first and only pay for these when it matched nothing. Each spelling is in
/// [`slashes`] form.
pub fn canonical_spellings(normalized: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(2);
    let mut push = |candidate: PathBuf| {
        let s = slashes(&candidate.to_string_lossy());
        if !out.contains(&s) {
            out.push(s);
        }
    };
    if let (Some(parent), Some(name)) = (normalized.parent(), normalized.file_name()) {
        push(canonicalize_deep(parent).join(name));
    }
    push(canonicalize_deep(normalized));
    out
}

/// `p` with `.` segments dropped and `..` segments folded into the segment
/// before them, without touching the disk. A prefix test on the raw string
/// would otherwise let `/repo/../sibling/x.rs` pass as being under `/repo`,
/// and count `/repo/./src` twice at the root. A leading `..` with nothing
/// to fold into is kept.
pub fn normalize_lexically(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                let popped =
                    matches!(out.components().next_back(), Some(Component::Normal(_))) && out.pop();
                if !popped {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    // Some tests below are Unix-only, so Windows does not use every import.
    #[cfg_attr(not(unix), allow(unused_imports))]
    use super::{canonicalize, canonicalize_deep, spellings};
    #[cfg_attr(not(unix), allow(unused_imports))]
    use std::path::Path;

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_keeps_its_place_in_the_tree_as_one_spelling() {
        let tmp = std::env::temp_dir().join(format!("spell-{}", std::process::id()));
        let dir = tmp.join("config");
        let real = tmp.join("elsewhere").join("prod.toml");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "x\n").unwrap();
        let link = dir.join("prod.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let got = spellings(&link);
        let in_place = canonicalize(&dir).unwrap().join("prod.toml");
        let resolved = canonicalize(&real).unwrap();
        assert_eq!(got[0], link.to_string_lossy());
        assert!(
            got.contains(&in_place.to_string_lossy().into_owned()),
            "{got:?}"
        );
        assert!(
            got.contains(&resolved.to_string_lossy().into_owned()),
            "{got:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // Expects Unix path spellings.
    #[cfg(unix)]
    #[test]
    fn dot_and_dotdot_segments_are_folded_without_touching_the_disk() {
        use super::normalize_lexically;
        let n = |s: &str| {
            normalize_lexically(Path::new(s))
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(n("/repo/../sibling/x.rs"), "/sibling/x.rs");
        assert_eq!(n("/repo/./src/./x.rs"), "/repo/src/x.rs");
        assert_eq!(n("/repo/src/../src/x.rs"), "/repo/src/x.rs");
        assert_eq!(n("/../x"), "/../x", "nothing to fold into is kept");
        assert_eq!(n("../x"), "../x");
        assert_eq!(
            spellings(Path::new("/repo/../sibling/x.rs"))[0],
            "/sibling/x.rs"
        );
    }

    // Expects Unix path spellings.
    #[cfg(unix)]
    #[test]
    fn a_plain_path_has_no_duplicate_spellings() {
        let got = spellings(Path::new("/definitely-not-a-real-root-xyz/a/b"));
        assert_eq!(got, vec!["/definitely-not-a-real-root-xyz/a/b".to_string()]);
    }

    #[test]
    fn an_existing_path_is_canonicalized_as_usual() {
        let tmp = std::env::temp_dir();
        assert_eq!(canonicalize_deep(&tmp), canonicalize(&tmp).unwrap());
    }

    #[test]
    fn a_missing_child_takes_its_existing_ancestors_canonical_form() {
        let tmp = std::env::temp_dir();
        let missing = tmp.join("canon-deep-missing-dir").join("new.rs");
        let want = canonicalize(&tmp)
            .unwrap()
            .join("canon-deep-missing-dir")
            .join("new.rs");
        assert_eq!(canonicalize_deep(&missing), want);
    }

    // Expects Unix path spellings.
    #[cfg(unix)]
    #[test]
    fn a_path_under_the_root_only_keeps_its_spelling() {
        // `/` always exists, so the result is `/` plus the missing segments,
        // which is the input itself.
        let p = Path::new("/definitely-not-a-real-root-xyz/a/b");
        assert_eq!(canonicalize_deep(p), p.to_path_buf());
    }
}

#[cfg(test)]
mod verbatim_tests {
    use super::*;

    #[test]
    fn the_windows_verbatim_prefix_is_dropped_and_other_paths_are_kept() {
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\C:\Users\me")),
            PathBuf::from(r"C:\Users\me")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\UNC\host\share\x")),
            PathBuf::from(r"\\host\share\x")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from("/repo/x")),
            PathBuf::from("/repo/x")
        );
    }
}
