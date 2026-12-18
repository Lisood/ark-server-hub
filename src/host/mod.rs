//! Host interface contract primitives (LINUX_RELEASE_PLAN.md, "Host interface contract").
//! Time and randomness come in through `Clock` and `Random` so every rule is testable without
//! sleeps or the wall clock.

pub(crate) mod api;
pub mod audit;
pub mod capabilities;
pub mod error;
pub mod events;
pub mod jobs;
pub mod plans;
pub mod questions;
pub mod requests;
pub mod revisions;
pub mod state;

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// UTC time in milliseconds since the Unix epoch.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// Fills a buffer with random bytes.
pub trait Random: Send + Sync {
    fn fill(&self, buf: &mut [u8]);
}

/// The real clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// The OS random source.
pub struct SystemRandom(ring::rand::SystemRandom);

impl SystemRandom {
    pub fn new() -> Self {
        Self(ring::rand::SystemRandom::new())
    }
}

impl Default for SystemRandom {
    fn default() -> Self {
        Self::new()
    }
}

impl Random for SystemRandom {
    fn fill(&self, buf: &mut [u8]) {
        ring::rand::SecureRandom::fill(&self.0, buf).expect("the OS random source failed");
    }
}

/// A clock tests move by hand.
pub struct TestClock(AtomicI64);

impl TestClock {
    pub fn new(now_ms: i64) -> Self {
        Self(AtomicI64::new(now_ms))
    }
    pub fn set(&self, now_ms: i64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }
    pub fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Deterministic bytes for tests: each call yields a different, repeatable sequence.
pub struct TestRandom(AtomicU64);

impl TestRandom {
    pub fn new(seed: u64) -> Self {
        Self(AtomicU64::new(seed))
    }
}

impl Random for TestRandom {
    fn fill(&self, buf: &mut [u8]) {
        let mut x = self.0.fetch_add(1, Ordering::SeqCst).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for b in buf {
            // xorshift64
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
    }
}

/// A random 128-bit id as 32 lowercase hex digits (host epochs, plan, question and job ids).
pub fn new_id(random: &dyn Random) -> String {
    let mut bytes = [0u8; 16];
    random.fill(&mut bytes);
    hex(&bytes)
}

/// Lowercase hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of `bytes` as lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

/// SHA-256 of a JSON value's canonical form: object keys sorted, no whitespace.
/// shortcut: relies on serde_json's sorted `Map` (no `preserve_order` feature in Cargo.lock);
/// `canonical_digest_ignores_key_order` fails if that feature is ever switched on.
pub fn canonical_digest(value: &serde_json::Value) -> String {
    sha256_hex(&serde_json::to_vec(value).expect("a JSON value always serializes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_digest_ignores_key_order() {
        let a: serde_json::Value = serde_json::from_str(r#"{"b":1,"a":{"y":[1,2],"x":null}}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{ "a": {"x": null, "y": [1, 2]}, "b": 1 }"#).unwrap();
        assert_eq!(canonical_digest(&a), canonical_digest(&b));
        assert_ne!(
            canonical_digest(&a),
            canonical_digest(&json!({"b": 2, "a": {"x": null, "y": [1, 2]}}))
        );
        assert_eq!(canonical_digest(&json!({})), sha256_hex(b"{}"));
    }

    #[test]
    fn new_id_is_128_bits_and_repeatable_under_test_random() {
        let (r1, r2) = (TestRandom::new(7), TestRandom::new(7));
        let id = new_id(&r1);
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(id, new_id(&r2));
        assert_ne!(id, new_id(&r1));
    }

    #[test]
    fn test_clock_moves_only_by_hand() {
        let clock = TestClock::new(1_000);
        assert_eq!(clock.now_ms(), 1_000);
        clock.advance(500);
        assert_eq!(clock.now_ms(), 1_500);
        clock.set(42);
        assert_eq!(clock.now_ms(), 42);
    }
}
