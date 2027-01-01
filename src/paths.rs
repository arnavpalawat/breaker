//! Path canonicalization that other programs can use.
//!
//! On Windows, `std::fs::canonicalize` returns verbatim paths (`\\?\C:\repo`). Git for
//! Windows (MSYS) can't spawn programs from them, and they never compare equal to the
//! ordinary `C:\repo` form that git, agents and users write. `canonicalize` here returns the
//! ordinary form whenever it means the same file (the `dunce` approach); elsewhere it is
//! `std::fs::canonicalize`.

use std::io;
use std::path::{Path, PathBuf};

/// `std::fs::canonicalize`, without Windows' `\\?\` prefix when it isn't needed.
pub fn canonicalize(p: impl AsRef<Path>) -> io::Result<PathBuf> {
    std::fs::canonicalize(p).map(simplify)
}

/// Strips a Windows verbatim prefix when the plain form names the same path:
/// `\\?\C:\a` → `C:\a`, `\\?\UNC\server\share\a` → `\\server\share\a`. Paths over the
/// classic 260-character limit, or with components Win32 would reinterpret, keep it.
pub fn simplify(p: PathBuf) -> PathBuf {
    let Some(s) = p.to_str() else {
        return p;
    };
    match strip_verbatim(s) {
        Some(plain) => PathBuf::from(plain),
        None => p,
    }
}

fn strip_verbatim(s: &str) -> Option<String> {
    let plain = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        let rest = s.strip_prefix(r"\\?\")?;
        let b = rest.as_bytes();
        if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
            return None;
        }
        rest.to_string()
    };
    if plain.len() >= 260 {
        return None;
    }
    // Win32 path parsing would change these: forward slashes are separators, "." and ".."
    // collapse, trailing dots and spaces are dropped, and device names alias devices.
    let tail = plain.trim_start_matches('\\');
    // A root like `C:\` ends in a separator: that empty last component is fine.
    let tail = tail.strip_suffix('\\').unwrap_or(tail);
    for comp in tail.split('\\').skip(1) {
        let upper = comp.to_ascii_uppercase();
        let stem = upper.split('.').next().unwrap_or("");
        let reserved = matches!(stem, "CON" | "PRN" | "AUX" | "NUL")
            || ((stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit());
        if comp.is_empty()
            || comp == "."
            || comp == ".."
            || comp.ends_with('.')
            || comp.ends_with(' ')
            || comp.contains('/')
            || reserved
        {
            return None;
        }
    }
    Some(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_only_when_the_plain_form_is_equivalent() {
        let s = |x: &str| strip_verbatim(x);
        assert_eq!(
            s(r"\\?\C:\Users\me\repo").as_deref(),
            Some(r"C:\Users\me\repo")
        );
        assert_eq!(s(r"\\?\C:\").as_deref(), Some(r"C:\"));
        assert_eq!(s(r"\\?\UNC\srv\share\x").as_deref(), Some(r"\\srv\share\x"));
        assert_eq!(s(r"C:\plain"), None);
        assert_eq!(s("/unix/path"), None);
        assert_eq!(s(r"\\?\Volume{abc}\x"), None);
        assert_eq!(s(r"\\?\C:\a\con.txt"), None);
        assert_eq!(s(r"\\?\C:\a\COM1"), None);
        assert_eq!(s(r"\\?\C:\a\trailing."), None);
        assert_eq!(s(r"\\?\C:\a\trailing "), None);
        assert_eq!(s(r"\\?\C:\a\b/c"), None);
        assert_eq!(s(r"\\?\C:\a\..\b"), None);
        assert_eq!(s(&format!(r"\\?\C:\{}", "x".repeat(300))), None);
        assert_eq!(
            s(r"\\?\C:\a\COMMON\console"),
            Some(r"C:\a\COMMON\console".into())
        );
    }

    #[test]
    fn canonicalize_matches_std_on_this_platform_apart_from_the_prefix() {
        let d = tempfile::tempdir().unwrap();
        let ours = canonicalize(d.path()).unwrap();
        let std = std::fs::canonicalize(d.path()).unwrap();
        assert_eq!(simplify(std), ours);
        assert!(!ours.to_string_lossy().starts_with(r"\\?\"));
    }
}
