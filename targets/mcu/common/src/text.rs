//! Text compared in `const` code (a definition's names, built into
//! constants), where `==` on `str` is not available.

/// Whether `a` and `b` hold the same bytes.
pub const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_compare_by_their_bytes() {
        assert!(same("crystal", "crystal"));
        assert!(!same("crystal", "crystals"));
        assert!(!same("internal", "external"));
        assert!(same("", ""));
    }
}
