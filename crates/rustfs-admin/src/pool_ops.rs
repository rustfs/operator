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

//! Pool identity, observed topology revisions and decommission controls.
use super::admin_ops::{field, member};
use super::{
    RustfsAdminClient, RustfsClientError, RustfsDriveInfo, RustfsPoolDecommissionInfo,
    RustfsPoolListItem, RustfsServerInfo, RustfsServerProperties, RustfsServerUsage,
};
use RustfsClientError::ParseResponseFailed as Invalid;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

fn count(value: &Value, key: &str) -> Result<Option<u64>, RustfsClientError> {
    value
        .get(key)
        .map(|v| v.as_str().ok_or(Invalid)?.parse().map_err(|_| Invalid))
        .transpose()
}

fn decommission(
    value: &Value,
    pool: &str,
) -> Result<RustfsPoolDecommissionInfo, RustfsClientError> {
    let name = field(value, "name")?;
    member(name, "decommissions/")?;
    if value["pools"] != json!([pool]) {
        return Err(Invalid);
    }
    let progress = &value["progress"];
    let state = field(progress, "state")?;
    if !matches!(
        state,
        "QUEUED" | "RUNNING" | "COMPLETE" | "FAILED" | "CANCELLED"
    ) {
        return Err(Invalid);
    }
    Ok(RustfsPoolDecommissionInfo {
        name: name.to_owned(),
        etag: field(value, "etag")?.to_owned(),
        start_time: progress["startTime"].as_str().map(str::to_owned),
        complete: Some(state == "COMPLETE"),
        failed: Some(state == "FAILED"),
        canceled: Some(state == "CANCELLED"),
        bytes_decommissioned: count(progress, "completed")?,
        objects_decommissioned: count(progress, "objectsDecommissioned")?,
        objects_decommissioned_failed: count(progress, "objectsDecommissionedFailed")?,
        bytes_decommissioned_failed: count(progress, "bytesDecommissionedFailed")?,
        ..Default::default()
    })
}

fn pools(pages: Vec<Value>, detailed: bool) -> Result<Vec<RustfsPoolListItem>, RustfsClientError> {
    let mut result = Vec::new();
    let (mut ids, mut names, mut hashes) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let mut snapshot = None;
    for page in &pages {
        let etag = if detailed {
            let tag = field(page, "snapshotEtag")?;
            if page["decommissionStatus"]["state"] != "AVAILABLE"
                || snapshot.replace(tag).is_some_and(|old| old != tag)
            {
                return Err(Invalid);
            }
            tag
        } else {
            ""
        };
        for pool in page["pools"].as_array().ok_or(Invalid)? {
            let name = field(pool, "name")?;
            member(name, "pools/")?;
            let id =
                usize::try_from(pool["poolIndex"].as_u64().ok_or(Invalid)?).map_err(|_| Invalid)?;
            let hash = field(pool, "endpointSetHash")?;
            if !ids.insert(id) || !names.insert(name) || !hashes.insert(hash) {
                return Err(Invalid);
            }
            let status = field(pool, "state")?;
            let record = pool
                .get("decommission")
                .map(|v| decommission(v, name))
                .transpose()?;
            if detailed
                && (status == "UNKNOWN"
                    || (record.is_none() && status != "CONFIGURED")
                    || (status == "DECOMMISSIONED")
                        != record.as_ref().is_some_and(|r| r.complete == Some(true)))
            {
                return Err(Invalid);
            }
            result.push(RustfsPoolListItem {
                id,
                name: name.to_owned(),
                endpoint_set_hash: hash.to_owned(),
                snapshot_etag: etag.to_owned(),
                status: status.to_owned(),
                decommission: record,
            });
        }
    }
    Ok(result)
}

impl RustfsAdminClient {
    /// The tenant uses static root credentials without a parent or session.
    /// Match the V5 receipt namespace across secret rotations.
    pub fn pool_caller_hash(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(b"rustfs.admin.v5.operation.caller.v1\0");
        for field in [self.access_key.as_str(), "", ""] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        hex::encode(digest.finalize())
    }

    pub async fn list_pools(&self) -> Result<Vec<RustfsPoolListItem>, RustfsClientError> {
        pools(self.pages("pools", None).await?, false)
    }

    pub async fn pool_status(
        &self,
        expected: &RustfsPoolListItem,
    ) -> Result<RustfsPoolListItem, RustfsClientError> {
        pools(self.pages("pools", Some("OPERATIONS")).await?, true)?
            .into_iter()
            .find(|row| {
                row.name == expected.name
                    && row.id == expected.id
                    && row.endpoint_set_hash == expected.endpoint_set_hash
            })
            .ok_or(Invalid)
    }

    pub async fn start_pool_decommission(
        &self,
        pool: &RustfsPoolListItem,
        request_id: Uuid,
    ) -> Result<RustfsPoolDecommissionInfo, RustfsClientError> {
        if pool.snapshot_etag.is_empty() {
            return Err(Invalid);
        }
        let result = self
            .admin_json(
                "POST",
                "decommissions",
                &[("requestId", &request_id.to_string())],
                Some(json!({"pools":[pool.name],"etag":pool.snapshot_etag})),
            )
            .await?;
        decommission(&result, &pool.name)
    }

    pub async fn cancel_pool_decommission(
        &self,
        pool: &RustfsPoolListItem,
        request_id: Uuid,
    ) -> Result<RustfsPoolDecommissionInfo, RustfsClientError> {
        let record = pool.decommission.as_ref().ok_or(Invalid)?;
        let id = member(&record.name, "decommissions/")?;
        let result = self
            .admin_json(
                "POST",
                &format!("decommissions/{}:cancel", super::helpers::uri_encode(id)),
                &[],
                Some(json!({"etag":record.etag,"requestId":request_id.to_string()})),
            )
            .await?;
        let run = decommission(&result, &pool.name)?;
        if run.name != record.name {
            return Err(Invalid);
        }
        Ok(run)
    }

    pub async fn server_info(&self) -> Result<RustfsServerInfo, RustfsClientError> {
        let snapshot = self
            .admin_json(
                "GET",
                "clusterSnapshot",
                &[
                    ("sections", "system"),
                    ("sections", "storage"),
                    ("sections", "usage"),
                ],
                None,
            )
            .await?;
        server_info(&snapshot)
    }
}

fn server_info(snapshot: &Value) -> Result<RustfsServerInfo, RustfsClientError> {
    if snapshot["systemStatus"]["state"] != "AVAILABLE"
        || snapshot["storageStatus"]["state"] != "AVAILABLE"
    {
        return Err(Invalid);
    }
    let storage = &snapshot["storage"];
    let mut info = RustfsServerInfo {
        backend: Some(serde_json::from_value(storage.clone()).map_err(|_| Invalid)?),
        partial: snapshot["partial"] != false || storage["unknownDisks"] != 0,
        ..Default::default()
    };
    info.storage.raw_capacity = count(storage, "totalBytes")?.unwrap_or_default();
    info.storage.raw_usage = count(storage, "usedBytes")?.unwrap_or_default();
    if snapshot["usageStatus"]["state"] == "AVAILABLE" {
        info.usage = count(&snapshot["usage"], "usedBytes")?.map(|size| RustfsServerUsage { size });
    }
    for node in snapshot["inventory"].as_array().ok_or(Invalid)? {
        let endpoint = field(node, "endpoint")?.to_owned();
        let mut drives = Vec::new();
        for drive in node["drives"].as_array().ok_or(Invalid)? {
            if drive["healing"] == true {
                info.storage.heal_disks += 1;
            }
            let index = |key: &str| drive[key].as_i64().and_then(|i| i32::try_from(i).ok());
            drives.push(RustfsDriveInfo {
                endpoint: endpoint.clone(),
                state: field(drive, "state")?.to_owned(),
                pool_index: index("poolIndex"),
                set_index: index("setIndex"),
            });
        }
        info.servers
            .push(RustfsServerProperties { endpoint, drives });
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pool_changes_require_a_consistent_available_snapshot() {
        let page = json!({"snapshotEtag":"generation","decommissionStatus":{"state":"AVAILABLE"},"pools":[{"poolIndex":1,"endpointSetHash":"hash","state":"CONFIGURED","name":"pools/one"}]});
        assert_eq!(pools(vec![page.clone()], true).unwrap()[0].id, 1);
        for (path, value) in [
            ("/decommissionStatus/state", json!("UNAVAILABLE")),
            ("/pools/0/state", json!("UNKNOWN")),
            ("/pools/0/state", json!("DECOMMISSIONING")),
            ("/pools/0/poolIndex", Value::Null),
            ("/pools/0/endpointSetHash", Value::Null),
        ] {
            let mut broken = page.clone();
            *broken.pointer_mut(path).unwrap() = value;
            assert!(pools(vec![broken], true).is_err());
        }
        let mut next = page.clone();
        next["snapshotEtag"] = json!("different");
        next["pools"] = json!([]);
        assert!(pools(vec![page.clone(), next], true).is_err());
        assert!(pools(vec![page.clone(), page], true).is_err());
    }
    #[test]
    fn cluster_snapshot_preserves_erasure_placement_and_exact_counts() {
        let snapshot = json!({"systemStatus":{"state":"AVAILABLE"},"storageStatus":{"state":"AVAILABLE"},"usageStatus":{"state":"AVAILABLE"},"usage":{"usedBytes":"123"},"partial":false,"storage":{"unknownDisks":0,"onlineDisks":1,"offlineDisks":0,"totalBytes":"9007199254740993","usedBytes":"456"},"inventory":[{"endpoint":"node:9000","drives":[{"poolIndex":3,"setIndex":1,"state":"ONLINE","healing":true}]}]});
        let info = server_info(&snapshot).unwrap();
        assert_eq!(info.storage.raw_capacity, 9007199254740993);
        assert_eq!(info.storage.heal_disks, 1);
        assert_eq!(info.usage.unwrap().size, 123);
        let drive = &info.servers[0].drives[0];
        assert_eq!(
            (drive.pool_index, drive.set_index, drive.endpoint.as_str()),
            (Some(3), Some(1), "node:9000")
        );
    }
}
