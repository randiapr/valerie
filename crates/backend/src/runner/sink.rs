// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The backend's [`EventSink`]: publishes to the run's hub (live readers) and queues the event
//! for persistence.

use std::sync::Arc;

use tokio::sync::mpsc;
use valerie_core::EventSink;
use valerie_types::{AgentEvent, RunEvent};

use super::hub::Hub;

pub struct RunSink {
    pub hub: Arc<Hub>,
    pub persist: mpsc::UnboundedSender<RunEvent>,
}

impl EventSink for RunSink {
    fn emit(&self, event: AgentEvent) {
        let ev = self.hub.publish(event);
        // The persister only stops after the run task drops this sink.
        let _ = self.persist.send(ev);
    }
}
