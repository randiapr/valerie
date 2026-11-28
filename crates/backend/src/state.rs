// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use crate::auth::{AuthStore, LoginLimiter};
use crate::gateway::Gateway;
use crate::memory::MemoryService;
use crate::runner::RunManager;
use crate::storage::RunStore;

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<dyn RunStore>,
    pub runs: Arc<RunManager>,
    /// The model gateway and its open CLI sessions.
    pub llm: Arc<Gateway>,
    /// Accounts and CLI tokens (built-in login).
    pub auth: Arc<AuthStore>,
    /// Sign-in lockouts after repeated failures.
    pub login: Arc<LoginLimiter>,
    /// Long-term project memory for CLI sessions.
    pub memory: Arc<MemoryService>,
    /// The admin token. With neither this nor any account, auth is off (dev only; a warning is
    /// logged at startup).
    pub api_token: Option<Arc<str>>,
}
