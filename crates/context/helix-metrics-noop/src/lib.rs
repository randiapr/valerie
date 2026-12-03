// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! No-op Apache-2.0 replacement for `HelixDB/helix-db`'s `helix-metrics` crate.
//!
//! TODO: Replace with a permissive (Apache-2.0 / MIT) metrics/observability alternative
//! (e.g. `metrics` / OpenTelemetry exported from `valerie-context`) or switch back to upstream
//! once `HelixDB/helix-db` removes the stale `AGPL-3.0` license and `MPL-2.0` (`option-ext`)
//! transitive dependency from `crates/metrics/Cargo.toml`.

pub mod attribution {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DeploymentId(String);

    impl DeploymentId {
        pub fn for_s3(bucket: &str, database: &str, endpoint: Option<&str>) -> Option<Self> {
            endpoint
                .is_none()
                .then(|| Self(format!("s3://{bucket}/{database}")))
        }

        pub fn for_gcs(bucket: &str, database: &str) -> Self {
            Self(format!("gs://{bucket}/{database}"))
        }

        pub fn for_azure(account: &str, container: &str, database: &str) -> Self {
            Self(format!("az://{account}/{container}/{database}"))
        }
    }
}

pub mod telemetry {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Source {
        Embedded,
        Server,
        Cli,
    }
}

pub mod query {
    use serde::Serialize;
    use serde_json::Value;

    #[derive(Debug, Clone, Default)]
    pub struct RequestContext;

    #[derive(Debug, Clone)]
    pub struct QueryName(String);

    impl QueryName {
        pub fn new(name: &str) -> Result<Self, &'static str> {
            if name.is_empty() {
                Err("empty query name")
            } else {
                Ok(Self(name.to_owned()))
            }
        }

        pub fn as_str(&self) -> &str {
            &self.0
        }
    }

    #[derive(Debug, Clone)]
    pub struct CanonicalQuery;

    impl CanonicalQuery {
        pub fn from_telemetry_serializable<T: Serialize + ?Sized>(
            _value: &T,
        ) -> Result<Self, &'static str> {
            Ok(Self)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum QueryType {
        Read,
        Write,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum QueryErrorType {
        InvalidRequest,
        Planning,
        Conflict,
        Execution,
    }

    #[derive(Debug, Clone)]
    pub struct QueryError {
        pub error_type: QueryErrorType,
        pub message: String,
    }

    #[derive(Debug, Clone)]
    pub enum QueryOutcome {
        Succeeded { warnings: Vec<String> },
        Failed { errors: Vec<QueryError> },
    }

    #[derive(Debug, Clone)]
    pub struct QueryEvent;

    impl QueryEvent {
        pub fn now(
            _name: Option<QueryName>,
            _raw_query: CanonicalQuery,
            _query_type: QueryType,
            _latency_us: u64,
            _context: RequestContext,
            _outcome: QueryOutcome,
            _planner_diagnostics: Option<Value>,
        ) -> Self {
            Self
        }
    }

    pub mod transport {
        use std::fmt;

        use crate::attribution::DeploymentId;
        use crate::telemetry::Source;

        use super::QueryEvent;

        #[derive(Debug, Clone)]
        pub struct OssQueryMetrics;

        impl OssQueryMetrics {
            pub fn record(&self, _event: QueryEvent) -> Result<(), MetricsError> {
                Ok(())
            }
        }

        #[derive(Debug)]
        pub struct QueryMetricsRuntime;

        impl QueryMetricsRuntime {
            pub async fn shutdown(self) {}
        }

        #[derive(Debug)]
        pub struct StartedOssQueryMetrics {
            pub recorder: OssQueryMetrics,
            pub runtime: QueryMetricsRuntime,
        }

        #[derive(Debug)]
        pub struct MetricsError;

        impl fmt::Display for MetricsError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("metrics disabled")
            }
        }

        impl std::error::Error for MetricsError {}

        /// Always returns `Ok(None)` (telemetry disabled; see module-level TODO).
        pub fn start_oss_from_env(
            _source: Source,
            _version: &str,
            _deployment_id: Option<DeploymentId>,
        ) -> Result<Option<StartedOssQueryMetrics>, MetricsError> {
            Ok(None)
        }
    }
}
