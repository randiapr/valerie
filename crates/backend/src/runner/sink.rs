// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The backend's [`EventSink`]: publishes to the run's hub (live readers) and queues the event
//! for persistence.

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use valerie_core::EventSink;
use valerie_types::{AgentEvent, RunEvent};

use super::hub::Hub;

pub struct RunSink {
    pub hub: Arc<Hub>,
    /// Live `(input_tokens, output_tokens, cost_micros)` updated in lockstep with `hub` so
    /// readers never see a `Usage` event ahead of the run's summary totals.
    pub totals: Arc<Mutex<(u64, u64, i64)>>,
    pub persist: mpsc::UnboundedSender<RunEvent>,
}

impl EventSink for RunSink {
    fn emit(&self, event: AgentEvent) {
        if let AgentEvent::Usage(u) = &event {
            let mut t = self.totals.lock().unwrap_or_else(|e| e.into_inner());
            t.0 += u.input_tokens;
            t.1 += u.output_tokens;
            t.2 += u.cost_micros;
        }
        let ev = self.hub.publish(event);
        // The persister only stops after the run task drops this sink.
        let _ = self.persist.send(ev);
    }
}
