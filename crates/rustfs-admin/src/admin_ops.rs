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

//! Signed management calls. Each mutation is sent once, against the observed revision.

use super::helpers::{build_canonical_query, uri_encode};
use super::{
    ADMIN, JSON_CONTENT_TYPE, RustfsAdminClient, RustfsClientError, RustfsPolicySnapshot,
    RustfsTier, RustfsTierConfig, RustfsUserInfo, normalize_canned_policy_document,
};
use RustfsClientError::ParseResponseFailed as Invalid;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, RustfsClientError> {
    value[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or(Invalid)
}

pub(super) fn member<'a>(name: &'a str, prefix: &str) -> Result<&'a str, RustfsClientError> {
    name.strip_prefix(prefix)
        .filter(|id| valid_id(id))
        .ok_or(Invalid)
}

pub(super) fn validate_request_id(id: Uuid) -> Result<(), RustfsClientError> {
    if id.get_version_num() != 4 || id.get_variant() != uuid::Variant::RFC4122 {
        return Err(Invalid);
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty()
        && !matches!(id, "." | "..")
        && !id.contains(['/', '\\'])
        && !id.chars().any(char::is_control)
}

fn user_path(id: &str) -> Result<String, RustfsClientError> {
    if !valid_id(id) {
        return Err(RustfsClientError::InvalidCredentialValue { key: "accesskey" });
    }
    Ok(format!("users/{}", uri_encode(id)))
}

fn policy_path(id: &str) -> Result<String, RustfsClientError> {
    if !valid_id(id) {
        return Err(RustfsClientError::InvalidPolicyName);
    }
    Ok(format!("policies/{}", uri_encode(id)))
}

impl RustfsAdminClient {
    /// The tenant uses static root credentials without a parent or session.
    /// Match the V5 receipt namespace across secret rotations.
    pub fn operation_caller_hash(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(b"rustfs.admin.v5.operation.caller.v1\0");
        for field in [self.access_key.as_str(), "", ""] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        hex::encode(digest.finalize())
    }

    pub(super) async fn admin_json(
        &self,
        method: &str,
        path: &str,
        params: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, RustfsClientError> {
        let content = body.as_ref().map(|_| JSON_CONTENT_TYPE);
        let payload = body.map(|b| b.to_string()).unwrap_or_default();
        let raw = self
            .send_admin_request(
                method,
                &format!("{ADMIN}/{path}"),
                &build_canonical_query(params),
                &payload,
                content,
            )
            .await?;
        serde_json::from_str(&raw).map_err(|_| Invalid)
    }

    pub(super) async fn pages(
        &self,
        collection: &str,
        view: Option<&str>,
    ) -> Result<Vec<Value>, RustfsClientError> {
        let mut pages = Vec::new();
        let mut seen = BTreeSet::new();
        let mut token = String::new();
        loop {
            let mut query = vec![("pageSize", "100")];
            if let Some(view) = view {
                query.push(("view", view));
            }
            if !token.is_empty() {
                query.push(("pageToken", &token));
            }
            let page = self.admin_json("GET", collection, &query, None).await?;
            if !page[collection].is_array() {
                return Err(Invalid);
            }
            token = match page.get("nextPageToken") {
                None => String::new(),
                Some(Value::String(t)) => t.clone(),
                _ => return Err(Invalid),
            };
            pages.push(page);
            if token.is_empty() {
                return Ok(pages);
            }
            if !seen.insert(token.clone()) {
                return Err(Invalid);
            }
        }
    }

    async fn policy(&self, id: &str) -> Result<Value, RustfsClientError> {
        let policy = self.admin_json("GET", &policy_path(id)?, &[], None).await?;
        if policy["name"] != format!("policies/{id}") || !policy["document"].is_object() {
            return Err(Invalid);
        }
        Ok(policy)
    }

    pub async fn get_canned_policy(&self, id: &str) -> Result<String, RustfsClientError> {
        Ok(self.policy(id).await?["document"].to_string())
    }

    pub async fn get_canned_policy_snapshot(
        &self,
        id: &str,
    ) -> Result<RustfsPolicySnapshot, RustfsClientError> {
        let policy = self.policy(id).await?;
        Ok(RustfsPolicySnapshot {
            document: normalize_canned_policy_document(&policy["document"].to_string())
                .map_err(|_| RustfsClientError::InvalidPolicyDocument)?,
            etag: field(&policy, "etag").ok().map(str::to_owned),
        })
    }

    /// Apply the caller's original decision. Absence only permits creation and
    /// an observed policy only permits replacing its exact revision.
    pub async fn write_canned_policy(
        &self,
        id: &str,
        raw: &str,
        observed: Option<&RustfsPolicySnapshot>,
    ) -> Result<RustfsPolicySnapshot, RustfsClientError> {
        let etag = observed
            .map(|policy| {
                policy
                    .etag
                    .as_deref()
                    .ok_or(RustfsClientError::PolicyRevisionMismatch)
            })
            .transpose()?;
        self.write_canned_policy_with_id(id, raw, etag, Uuid::new_v4())
            .await
    }

    /// Replay the original POST or PATCH so a partially published revision
    /// can finish propagation before the controller records it as applied.
    pub async fn write_canned_policy_with_id(
        &self,
        id: &str,
        raw: &str,
        etag: Option<&str>,
        request_id: Uuid,
    ) -> Result<RustfsPolicySnapshot, RustfsClientError> {
        validate_request_id(request_id)?;
        let path = policy_path(id)?;
        let document = serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .ok_or(RustfsClientError::InvalidPolicyDocument)?;
        let desired = normalize_canned_policy_document(raw)
            .map_err(|_| RustfsClientError::InvalidPolicyDocument)?;
        let request = request_id.to_string();
        let name = format!("policies/{id}");
        let written = match etag {
            Some(etag) => {
                if etag.trim().is_empty() {
                    return Err(RustfsClientError::PolicyRevisionMismatch);
                }
                self.admin_json(
                    "PATCH",
                    &path,
                    &[("updateMask", "document"), ("requestId", &request)],
                    Some(json!({"name":name,"etag":etag,"document":document})),
                )
                .await?
            }
            None => {
                self.admin_json(
                    "POST",
                    "policies",
                    &[("policyId", id), ("requestId", &request)],
                    Some(json!({"document":document})),
                )
                .await?
            }
        };
        if written["name"] != name || written["builtIn"] != false {
            return Err(Invalid);
        }
        let etag = field(&written, "etag")?;
        let confirmed = self.get_canned_policy_snapshot(id).await?;
        if confirmed.etag.as_deref() != Some(etag) || confirmed.document != desired {
            return Err(RustfsClientError::PolicyRevisionMismatch);
        }
        Ok(confirmed)
    }

    /// Direct administrative upsert. Reconcilers that already checked ownership
    /// must pass that original snapshot to write_canned_policy.
    pub async fn add_canned_policy(&self, id: &str, raw: &str) -> Result<(), RustfsClientError> {
        let desired = normalize_canned_policy_document(raw)
            .map_err(|_| RustfsClientError::InvalidPolicyDocument)?;
        let observed = match self.get_canned_policy_snapshot(id).await {
            Ok(current) if current.document == desired => return Ok(()),
            Ok(current) => Some(current),
            Err(err) if err.is_not_found() => None,
            Err(err) => return Err(err),
        };
        self.write_canned_policy(id, raw, observed.as_ref())
            .await
            .map(drop)
    }

    pub async fn list_canned_policies(
        &self,
    ) -> Result<BTreeMap<String, String>, RustfsClientError> {
        Ok(self
            .list_canned_policy_snapshots()
            .await?
            .into_iter()
            .map(|(name, policy)| (name, policy.document))
            .collect())
    }

    pub async fn list_canned_policy_snapshots(
        &self,
    ) -> Result<BTreeMap<String, RustfsPolicySnapshot>, RustfsClientError> {
        let mut result = BTreeMap::new();
        for page in self.pages("policies", None).await? {
            for row in page["policies"].as_array().ok_or(Invalid)? {
                let id = member(field(row, "name")?, "policies/")?;
                if result.contains_key(id) {
                    return Err(Invalid);
                }
                result.insert(id.to_owned(), self.get_canned_policy_snapshot(id).await?);
            }
        }
        Ok(result)
    }

    pub async fn get_user_info(
        &self,
        id: &str,
    ) -> Result<Option<RustfsUserInfo>, RustfsClientError> {
        let user = match self
            .admin_json("GET", &user_path(id)?, &[("view", "DETAIL")], None)
            .await
        {
            Ok(user) => user,
            Err(err) if err.is_not_found() => return Ok(None),
            Err(err) => return Err(err),
        };
        Self::user_info(id, &user).map(Some)
    }

    fn user_info(id: &str, user: &Value) -> Result<RustfsUserInfo, RustfsClientError> {
        if user["name"] != format!("users/{id}")
            || user["accessKey"] != id
            || user["policyStatus"]["state"] != "AVAILABLE"
        {
            return Err(Invalid);
        }
        let policy_names = user["policies"]
            .as_array()
            .ok_or(Invalid)?
            .iter()
            .map(|p| member(p.as_str().ok_or(Invalid)?, "policies/").map(str::to_owned))
            .collect::<Result<_, _>>()?;
        Ok(RustfsUserInfo {
            policy_names,
            etag: field(user, "etag").ok().map(str::to_owned),
            access_etag: field(user, "accessEtag").ok().map(str::to_owned),
        })
    }

    pub async fn user_exists(&self, id: &str) -> Result<bool, RustfsClientError> {
        Ok(self.get_user_info(id).await?.is_some())
    }

    pub async fn add_user(&self, id: &str, secret: &str) -> Result<(), RustfsClientError> {
        self.create_user_with_id(id, secret, Uuid::new_v4())
            .await
            .map(drop)
    }

    /// Return the revision of the created principal, including on receipt replay.
    pub async fn create_user_with_id(
        &self,
        id: &str,
        secret: &str,
        request_id: Uuid,
    ) -> Result<String, RustfsClientError> {
        validate_request_id(request_id)?;
        user_path(id)?;
        if secret.is_empty() {
            return Err(RustfsClientError::EmptyCredentialValue { key: "secretkey" });
        }
        let user = self
            .admin_json(
                "POST",
                "users",
                &[("userId", id), ("requestId", &request_id.to_string())],
                Some(json!({"secretKey":secret})),
            )
            .await?;
        if user["name"] != format!("users/{id}") || user["accessKey"] != id {
            return Err(Invalid);
        }
        Ok(field(&user, "etag")?.to_owned())
    }

    pub async fn reset_user_secret(
        &self,
        id: &str,
        secret: &str,
        observed: &RustfsUserInfo,
    ) -> Result<(), RustfsClientError> {
        let etag = observed.etag.as_deref().ok_or(Invalid)?;
        self.reset_user_secret_with_id(id, secret, etag, Uuid::new_v4())
            .await
            .map(drop)
    }

    /// A lost reset response must be recovered with its original precondition.
    pub async fn reset_user_secret_with_id(
        &self,
        id: &str,
        secret: &str,
        etag: &str,
        request_id: Uuid,
    ) -> Result<String, RustfsClientError> {
        validate_request_id(request_id)?;
        if secret.is_empty() {
            return Err(RustfsClientError::EmptyCredentialValue { key: "secretkey" });
        }
        if etag.is_empty() {
            return Err(Invalid);
        }
        let receipt = self
            .admin_json(
                "POST",
                &format!("{}:resetSecret", user_path(id)?),
                &[],
                Some(json!({"newSecretKey":secret,"etag":etag,"requestId":request_id.to_string()})),
            )
            .await?;
        receipt["sessionsRevoked"].as_bool().ok_or(Invalid)?;
        Ok(field(&receipt, "etag")?.to_owned())
    }

    pub async fn set_user_policy(
        &self,
        id: &str,
        policies: &[String],
    ) -> Result<(), RustfsClientError> {
        if policies.is_empty() || policies.iter().any(|p| !valid_id(p)) {
            return Err(RustfsClientError::InvalidPolicyName);
        }
        let prior = self.get_user_info(id).await?.ok_or(Invalid)?;
        if prior.policy_names.iter().collect::<BTreeSet<_>>()
            == policies.iter().collect::<BTreeSet<_>>()
        {
            return Ok(());
        }
        self.set_user_access_with_id(
            id,
            policies,
            prior.etag.as_deref().ok_or(Invalid)?,
            prior.access_etag.as_deref().ok_or(Invalid)?,
            Uuid::new_v4(),
        )
        .await
        .map(drop)
    }

    /// Replace direct policies for the exact principal and access revision.
    pub async fn set_user_access_with_id(
        &self,
        id: &str,
        policies: &[String],
        user_etag: &str,
        access_etag: &str,
        request_id: Uuid,
    ) -> Result<String, RustfsClientError> {
        validate_request_id(request_id)?;
        if policies.iter().any(|p| !valid_id(p)) {
            return Err(RustfsClientError::InvalidPolicyName);
        }
        if user_etag.is_empty() || access_etag.is_empty() {
            return Err(Invalid);
        }
        let refs = policies
            .iter()
            .map(|id| format!("policies/{id}"))
            .collect::<Vec<_>>();
        let response = self
            .admin_json(
                "POST",
                &format!("{}:setAccess", user_path(id)?),
                &[],
                Some(
                    json!({"etag":access_etag,"policies":refs,"requestId":request_id.to_string()}),
                ),
            )
            .await?;
        if response["name"] != format!("users/{id}")
            || response["accessKey"] != id
            || response["etag"] != user_etag
        {
            return Err(Invalid);
        }
        Ok(field(&response, "accessEtag")?.to_owned())
    }

    /// COSI owns a dedicated user. Only a V5 not-found receipt proves absence,
    /// and neither hidden sections nor additional memberships are safe to revoke.
    pub async fn grant_user(&self, id: &str) -> Result<Option<RustfsUserInfo>, RustfsClientError> {
        let path = format!("{ADMIN}/{}", user_path(id)?);
        let response = self
            .send_admin_response("GET", &path, "view=DETAIL", "", None)
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            let error: Value = response.json().await.map_err(|_| Invalid)?;
            let info = &error["error"]["details"][0];
            if error["error"]["code"] == 404
                && error["error"]["status"] == "NOT_FOUND"
                && info["reason"] == "NOT_FOUND"
                && info["domain"] == "admin.rustfs.com"
            {
                return Ok(None);
            }
            return Err(Invalid);
        }
        if response.status() != reqwest::StatusCode::OK {
            return Err(RustfsClientError::unexpected_response(response).await);
        }
        let user: Value = response.json().await.map_err(|_| Invalid)?;
        if user["groupStatus"]["state"] != "AVAILABLE"
            || user["groupNames"] != json!([])
            || user["keyStatus"]["state"] != "AVAILABLE"
            || user["serviceAccountCount"] != "0"
        {
            return Err(Invalid);
        }
        let info = Self::user_info(id, &user)?;
        if info.etag.is_none() || info.access_etag.is_none() {
            return Err(Invalid);
        }
        Ok(Some(info))
    }

    /// One-shot cleanup for a known principal. Controllers with durable
    /// revocation requests must use revoke_grant_with_ids.
    pub async fn revoke_grant(
        &self,
        id: &str,
        policy: &str,
        user_etag: &str,
        access_etag: &str,
    ) -> Result<(), RustfsClientError> {
        self.revoke_grant_inner(id, policy, user_etag, access_etag, None)
            .await
    }

    pub async fn revoke_grant_with_ids(
        &self,
        id: &str,
        policy: &str,
        user_etag: &str,
        access_etag: &str,
        detach_id: Uuid,
        delete_id: Uuid,
    ) -> Result<(), RustfsClientError> {
        validate_request_id(detach_id)?;
        validate_request_id(delete_id)?;
        if detach_id == delete_id {
            return Err(Invalid);
        }
        self.revoke_grant_inner(
            id,
            policy,
            user_etag,
            access_etag,
            Some((detach_id, delete_id)),
        )
        .await
    }

    async fn revoke_grant_inner(
        &self,
        id: &str,
        policy: &str,
        user_etag: &str,
        access_etag: &str,
        requests: Option<(Uuid, Uuid)>,
    ) -> Result<(), RustfsClientError> {
        if user_etag.trim().is_empty() || access_etag.trim().is_empty() || !valid_id(policy) {
            return Err(Invalid);
        }
        let (detach_id, delete_id) = requests.unwrap_or_else(|| (Uuid::new_v4(), Uuid::new_v4()));
        if let Some(user) = self.grant_user(id).await? {
            let bound = !user.policy_names.is_empty();
            if user.etag.as_deref() != Some(user_etag)
                || (bound
                    && (user.policy_names != [policy]
                        || user.access_etag.as_deref() != Some(access_etag)))
            {
                return Err(Invalid);
            }
            // A locally visible detach is not a publication receipt. Replay
            // only the durable request, against the original access revision.
            if bound || requests.is_some() {
                let next = self
                    .set_user_access_with_id(id, &[], user_etag, access_etag, detach_id)
                    .await?;
                let current = self.grant_user(id).await?.ok_or(Invalid)?;
                if current.etag.as_deref() != Some(user_etag)
                    || !current.policy_names.is_empty()
                    || current.access_etag.as_deref() != Some(&next)
                {
                    return Err(Invalid);
                }
            }
        } else if requests.is_none() {
            return Ok(());
        }
        // A local 404 may follow a delete whose acknowledgement was lost.
        let query =
            build_canonical_query(&[("etag", user_etag), ("requestId", &delete_id.to_string())]);
        let response = self
            .send_admin_response(
                "DELETE",
                &format!("{ADMIN}/{}", user_path(id)?),
                &query,
                "",
                None,
            )
            .await?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(RustfsClientError::unexpected_response(response).await);
        }
        let receipt: Value = response.json().await.map_err(|_| Invalid)?;
        if receipt != json!({}) || self.grant_user(id).await?.is_some() {
            return Err(Invalid);
        }
        Ok(())
    }

    pub async fn list_tier_names(&self) -> Result<BTreeSet<String>, RustfsClientError> {
        let mut names = BTreeSet::new();
        for page in self.pages("tiers", Some("BASIC")).await? {
            for row in page["tiers"].as_array().ok_or(Invalid)? {
                if !names.insert(field(row, "name")?.to_owned()) {
                    return Err(Invalid);
                }
            }
        }
        Ok(names)
    }

    pub async fn list_tiers(&self) -> Result<Vec<RustfsTier>, RustfsClientError> {
        let mut tiers = BTreeMap::new();
        for page in self.pages("tiers", Some("WITH_STATS")).await? {
            for row in page["tiers"].as_array().ok_or(Invalid)? {
                let tier = parse_tier(row)?;
                if tiers.insert(tier.config.name.clone(), tier).is_some() {
                    return Err(Invalid);
                }
            }
        }
        Ok(tiers.into_values().collect())
    }

    pub async fn add_tier(
        &self,
        config: &RustfsTierConfig,
        access_key: &str,
        secret_key: &str,
        force: bool,
    ) -> Result<String, RustfsClientError> {
        if !valid_id(&config.name) || config.tier_type.trim().is_empty() {
            return Err(RustfsClientError::InvalidTierName);
        }
        let credentials = tier_credentials(access_key, secret_key)?;
        let source = json!({"provider":config.tier_type,"endpoint":config.endpoint,"bucket":config.bucket,"region":config.region,"prefix":config.prefix});
        let result = self
            .admin_json(
                "POST",
                "tiers",
                &[
                    ("tierId", &config.name),
                    ("requestId", &Uuid::new_v4().to_string()),
                ],
                Some(json!({"source":source,"credentials":credentials,"force":force})),
            )
            .await?;
        check_tier(&result, &config.name)
    }

    pub async fn edit_tier_credentials(
        &self,
        tier: &RustfsTier,
        access_key: &str,
        secret_key: &str,
    ) -> Result<String, RustfsClientError> {
        if !valid_id(&tier.config.name) {
            return Err(RustfsClientError::InvalidTierName);
        }
        let name = format!("tiers/{}", uri_encode(&tier.config.name));
        let credentials = tier_credentials(access_key, secret_key)?;
        let etag = tier.etag.as_deref().ok_or(Invalid)?;
        let result = self
            .admin_json(
                "PATCH",
                &name,
                &[
                    ("updateMask", "credentials"),
                    ("requestId", &Uuid::new_v4().to_string()),
                ],
                Some(json!({"name":name,"etag":etag,"credentials":credentials})),
            )
            .await?;
        check_tier(&result, &tier.config.name)
    }
}

fn check_tier(result: &Value, name: &str) -> Result<String, RustfsClientError> {
    if result["name"] != format!("tiers/{}", uri_encode(name))
        || result["state"] != "ACTIVE"
        || result["credentialsConfigured"] != true
    {
        return Err(Invalid);
    }
    Ok(field(result, "credentialEtag")?.to_owned())
}

fn tier_credentials(access: &str, secret: &str) -> Result<Value, RustfsClientError> {
    if access.trim().is_empty() {
        return Err(RustfsClientError::InvalidCredentialValue { key: "accesskey" });
    }
    if secret.is_empty() {
        return Err(RustfsClientError::EmptyCredentialValue { key: "secretkey" });
    }
    Ok(json!({"accessKey":access,"secretKey":secret}))
}

fn parse_tier(row: &Value) -> Result<RustfsTier, RustfsClientError> {
    let optional = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
    Ok(RustfsTier {
        config: RustfsTierConfig {
            tier_type: field(row, "provider")?.to_lowercase(),
            name: field(row, "name")?.to_owned(),
            endpoint: optional("endpoint"),
            bucket: optional("bucket"),
            prefix: optional("prefix"),
            region: optional("region"),
        },
        etag: field(row, "etag").ok().map(str::to_owned),
        credential_etag: field(row, "credentialEtag").ok().map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_readback_discards_credentials_and_requires_an_identified_provider() {
        let mut value = json!({"name":"COLD","provider":"S3","endpoint":"https://example.org","accessKey":"fixture-access","secretKey":"fixture-secret","credentialEtag":" ","etag":"revision"});
        let tier = parse_tier(&value).unwrap();
        assert_eq!(tier.config.tier_type, "s3");
        assert!(tier.credential_etag.is_none());
        assert!(!format!("{tier:?}").contains("fixture-"));
        value["name"] = json!(" ");
        assert!(parse_tier(&value).is_err());
        value["name"] = json!("COLD");
        value["provider"] = Value::Null;
        assert!(parse_tier(&value).is_err());
    }
}
