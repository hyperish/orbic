//! Credential values: 256 bits from the OS's CSPRNG, base64url (43
//! characters). Stores keep only their SHA-256, so a leaked store holds no
//! usable credential (`hyperish/docs` `02-core-contracts.md` §6).

use hyve::HyveError;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// A new credential value.
pub fn new() -> Result<String, HyveError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| {
        HyveError::infra(
            "service_unavailable",
            format!("the OS random source failed: {e}"),
        )
        .retryable(true)
    })?;
    Ok(base64url(&bytes))
}

fn base64url(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
        }
    }
    out
}

/// The store key of a credential: a namespace and the hex SHA-256.
pub fn key(namespace: &str, token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(namespace.len() + 65);
    out.push_str(namespace);
    out.push(':');
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Byte equality of a sent and a stored credential. Different lengths are
/// unequal at once; equal lengths are compared by `subtle`, which keeps the
/// compiler from branching on the contents. That is best effort: neither
/// Rust nor LLVM can guarantee constant time (`std::hint::black_box`).
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_long_random_and_hashed() {
        let (a, b) = (new().unwrap(), new().unwrap());
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| ALPHABET.contains(&c)));
        assert_eq!(base64url(&[0xff, 0xff, 0xff]), "____");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
        assert_eq!(key("s", "x").len(), 2 + 64);
        assert_ne!(key("s", "x"), key("r", "x"));
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
    }

    // Behaviour only: whether the time is independent of the contents is a
    // property of the generated machine code and cannot be unit-tested.
    #[test]
    fn same_compares_whole_values() {
        let t = new().unwrap();
        assert!(same(&t, &t.clone()));
        assert!(same("", ""));
        // A difference at the first, a middle and the last byte.
        for i in [0, t.len() / 2, t.len() - 1] {
            let mut other = t.clone().into_bytes();
            other[i] = if other[i] == b'A' { b'B' } else { b'A' };
            assert!(!same(&t, std::str::from_utf8(&other).unwrap()), "{i}");
        }
        // Different lengths, either side, including a prefix and empty.
        assert!(!same(&t, &t[..t.len() - 1]) && !same(&t[..t.len() - 1], &t));
        assert!(!same("", "a") && !same("a", ""));
        // Bytes, not characters: equal-looking text is not equal.
        assert!(!same("\u{e9}", "e\u{301}"));
    }
}
