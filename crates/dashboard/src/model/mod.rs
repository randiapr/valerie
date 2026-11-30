// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Shared Model infrastructure: HTTP transport, credential/CSRF storage, typed errors, clock,
//! and request-ordering helpers.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub mod error;
pub mod http;
pub mod storage;
pub mod time;

/// Monotonic ticket generator that lets async ViewModel actions discard stale out-of-order
/// responses.
#[derive(Clone, Default)]
pub struct RequestGate(Arc<AtomicU64>);

impl RequestGate {
    pub fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn is_latest(&self, ticket: u64) -> bool {
        self.0.load(Ordering::Relaxed) == ticket
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_gate_tracks_only_latest_ticket() {
        let gate = RequestGate::default();
        let t1 = gate.next();
        let t2 = gate.next();
        assert!(t2 > t1);
        assert!(!gate.is_latest(t1));
        assert!(gate.is_latest(t2));
    }
}
