// Copyright 2025 RustFS Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Pool boundary:
//!   - list/status and decommission lifecycle operations for tenant pools.

use super::helpers::build_canonical_query;
use super::{
    POOLS_CANCEL_PATH, POOLS_DECOMMISSION_PATH, POOLS_LIST_PATH, POOLS_STATUS_PATH,
    RustfsAdminClient, RustfsClientError, RustfsPoolListItem, RustfsPoolStatus,
};

impl RustfsAdminClient {
    // Pool duties: list/status and decommission lifecycle operations.

    pub async fn list_pools(&self) -> Result<Vec<RustfsPoolListItem>, RustfsClientError> {
        let body = self
            .send_admin_request("GET", POOLS_LIST_PATH, "", "", None)
            .await?;

        serde_json::from_str::<Vec<RustfsPoolListItem>>(&body)
            .map_err(|_| RustfsClientError::ParseResponseFailed)
    }

    pub async fn pool_status_by_id(
        &self,
        pool_id: &str,
    ) -> Result<RustfsPoolStatus, RustfsClientError> {
        let query = build_canonical_query(&[("by-id", "true"), ("pool", pool_id)]);
        let body = self
            .send_admin_request("GET", POOLS_STATUS_PATH, &query, "", None)
            .await?;

        parse_pool_status(&body, pool_id)
    }

    pub async fn start_pool_decommission_by_id(
        &self,
        pool_id: &str,
    ) -> Result<(), RustfsClientError> {
        let query = build_canonical_query(&[("by-id", "true"), ("pool", pool_id)]);
        self.send_admin_request("POST", POOLS_DECOMMISSION_PATH, &query, "", None)
            .await?;
        Ok(())
    }

    pub async fn cancel_pool_decommission_by_id(
        &self,
        pool_id: &str,
    ) -> Result<(), RustfsClientError> {
        let query = build_canonical_query(&[("by-id", "true"), ("pool", pool_id)]);
        self.send_admin_request("POST", POOLS_CANCEL_PATH, &query, "", None)
            .await?;
        Ok(())
    }
}

// Current v3 servers wrap the pool alongside admin_discovery. Older servers
// return the pool directly. Never treat unavailable metadata as an idle pool.
fn parse_pool_status(
    body: &str,
    requested_id: &str,
) -> Result<RustfsPoolStatus, RustfsClientError> {
    let mut response: serde_json::Value =
        serde_json::from_str(body).map_err(|_| RustfsClientError::ParseResponseFailed)?;
    let pool = match response.get_mut("pool") {
        Some(pool) => pool.take(),
        None => response,
    };
    if pool
        .get("poolMetadataStatus")
        .is_some_and(|status| status != "fresh")
        || pool["status"] == "unknown"
        || pool["decommissionStatus"] == "unknown"
        || (pool["decommissionInfo"].is_null()
            && (pool.get("status").is_some_and(|status| status != "active")
                || pool
                    .get("decommissionStatus")
                    .is_some_and(|status| status != "none")))
    {
        return Err(RustfsClientError::ParseResponseFailed);
    }

    let status: RustfsPoolStatus =
        serde_json::from_value(pool).map_err(|_| RustfsClientError::ParseResponseFailed)?;
    if status.id.to_string() != requested_id {
        return Err(RustfsClientError::ParseResponseFailed);
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::parse_pool_status;
    use serde_json::json;

    #[test]
    fn pool_status_accepts_legacy_and_current_responses_only_for_the_requested_pool() {
        let pool = json!({"id":1, "cmdline":"pool-b", "lastUpdate":"2026-05-20T00:00:10Z"});
        let legacy = parse_pool_status(&pool.to_string(), "1").unwrap();
        let mut wrapped = json!({"pool":pool, "admin_discovery":{}});
        assert_eq!(
            parse_pool_status(&wrapped.to_string(), "1").unwrap(),
            legacy
        );
        assert!(parse_pool_status(&wrapped.to_string(), "0").is_err());
        for key in ["poolMetadataStatus", "status", "decommissionStatus"] {
            wrapped["pool"][key] = json!("unknown");
            assert!(parse_pool_status(&wrapped.to_string(), "1").is_err());
            wrapped["pool"] = pool.clone();
        }
        wrapped["pool"]["decommissionStatus"] = json!("running");
        assert!(parse_pool_status(&wrapped.to_string(), "1").is_err());
        wrapped["pool"] = pool.clone();
        wrapped["pool"]["poolMetadataStatus"] = json!("stale");
        assert!(parse_pool_status(&wrapped.to_string(), "1").is_err());
        let ambiguous =
            json!({"id":1, "cmdline":"pool-b", "lastUpdate":"2026-05-20T00:00:10Z", "pool":null});
        assert!(parse_pool_status(&ambiguous.to_string(), "1").is_err());
    }
}
