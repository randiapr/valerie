// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The `retrieve` tool's source: tool output the backend's gateway shortened in this session,
//! fetched back from the backend by hash.

use valerie_core::OutputSource;
use valerie_types::RunId;

use crate::client::Client;

pub struct Outputs {
    pub client: Client,
    pub run_id: RunId,
}

impl OutputSource for Outputs {
    fn retrieve(
        &self,
        hash: String,
        query: Option<String>,
    ) -> futures::future::BoxFuture<'static, Result<String, String>> {
        let (client, run_id) = (self.client.clone(), self.run_id);
        Box::pin(async move {
            client
                .retrieve(run_id, &hash, query.as_deref())
                .await
                .map_err(|e| format!("{e:#}"))
        })
    }
}
