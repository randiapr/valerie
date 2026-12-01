// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Per-run in-memory event log + broadcast. Live and recently-finished runs are served from
//! here, so readers never wait for an Iceberg commit.

use std::sync::Mutex;

use jiff::{RoundMode, Timestamp, TimestampRound, Unit};
use tokio::sync::broadcast;
use valerie_types::{AgentEvent, RunEvent, RunId};

const BROADCAST_CAPACITY: usize = 1_024;

pub struct Hub {
    run_id: RunId,
    log: Mutex<Vec<RunEvent>>,
    tx: broadcast::Sender<RunEvent>,
}

impl Hub {
    pub fn new(run_id: RunId) -> Self {
        Self::resume(run_id, Vec::new())
    }

    /// A hub that continues `history` (a run's stored events, by `seq`): replays include it,
    /// and new events are numbered after its last.
    pub fn resume(run_id: RunId, mut history: Vec<RunEvent>) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        history.sort_by_key(|e| e.seq);
        Self {
            run_id,
            log: Mutex::new(history),
            tx,
        }
    }

    /// Appends an event with the next sequence number and broadcasts it.
    pub fn publish(&self, event: AgentEvent) -> RunEvent {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let ev = RunEvent {
            run_id: self.run_id,
            seq: log.last().map_or(0, |e| e.seq + 1),
            // Iceberg stores timestamps with microsecond precision; truncate here so live events
            // served from memory match the stored events on platforms with nanosecond clocks.
            ts: Timestamp::now()
                .round(
                    TimestampRound::new()
                        .smallest(Unit::Microsecond)
                        .mode(RoundMode::Trunc),
                )
                .expect("truncating now to microseconds stays in range"),
            event,
        };
        log.push(ev.clone());
        // No subscribers is fine.
        let _ = self.tx.send(ev.clone());
        ev
    }

    /// Events after `after_seq`, plus a receiver for everything published afterwards. Taken
    /// under the log lock so nothing falls between the replay and the live stream.
    pub fn subscribe(
        &self,
        after_seq: Option<u64>,
    ) -> (Vec<RunEvent>, broadcast::Receiver<RunEvent>) {
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let rx = self.tx.subscribe();
        (since(&log, after_seq), rx)
    }

    pub fn events(&self, after_seq: Option<u64>) -> Vec<RunEvent> {
        since(
            &self.log.lock().unwrap_or_else(|e| e.into_inner()),
            after_seq,
        )
    }
}

/// Events after `after_seq`. By `seq`, not position: a resumed log may have gaps (events lost
/// in a crash before they were committed).
fn since(log: &[RunEvent], after_seq: Option<u64>) -> Vec<RunEvent> {
    let start = after_seq.map_or(0, |s| log.partition_point(|e| e.seq <= s));
    log[start..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replay_then_live_without_gaps() {
        let hub = Hub::new(RunId::new());
        hub.publish(AgentEvent::AssistantMessage { text: "a".into() });
        hub.publish(AgentEvent::AssistantMessage { text: "b".into() });
        let (replay, mut rx) = hub.subscribe(Some(0));
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].seq, 1);
        hub.publish(AgentEvent::AssistantMessage { text: "c".into() });
        assert_eq!(rx.recv().await.unwrap().seq, 2);
        assert!(hub.events(Some(5)).is_empty());
    }

    #[test]
    fn resumes_numbering_after_stored_events_with_gaps() {
        let id = RunId::new();
        let stored = |seq| RunEvent {
            run_id: id,
            seq,
            ts: Timestamp::now(),
            event: AgentEvent::AssistantMessage {
                text: seq.to_string(),
            },
        };
        let hub = Hub::resume(id, vec![stored(3), stored(0), stored(1)]);
        assert_eq!(
            hub.publish(AgentEvent::Error {
                message: "x".into()
            })
            .seq,
            4
        );
        let seqs = |evs: Vec<RunEvent>| evs.iter().map(|e| e.seq).collect::<Vec<_>>();
        assert_eq!(seqs(hub.events(None)), [0, 1, 3, 4]);
        assert_eq!(seqs(hub.events(Some(1))), [3, 4], "the gap at 2 is skipped");
        assert_eq!(seqs(hub.events(Some(2))), [3, 4]);
    }

    #[test]
    fn published_timestamps_match_iceberg_microsecond_precision() {
        let hub = Hub::new(RunId::new());
        let ev = hub.publish(AgentEvent::AssistantMessage { text: "hi".into() });
        assert_eq!(ev.ts.subsec_nanosecond() % 1_000, 0);
        assert_eq!(
            Timestamp::from_microsecond(ev.ts.as_microsecond()).ok(),
            Some(ev.ts)
        );
    }
}
