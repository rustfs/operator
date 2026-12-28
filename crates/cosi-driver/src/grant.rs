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

//! Grant provisioning state machine (durable secrets + atomic CAS ownership).

use std::collections::HashMap;

use kube::Client;
use rustfs_admin::RustfsAdminClient;
use snafu::Snafu;
use tracing::info;
use uuid::Uuid;

use crate::credentials::{
    CredentialStoreError, access_key_hash, credential_secret_name, load_or_create_credentials,
};
use crate::ownership::{
    AccessCondition, Binding, ClaimState, GrantChange, OwnershipError, OwnershipStore, PolicyCreate,
};
use crate::parameters::{self, BackendParameters, bucket_policy_document_for, grant_policy_name};

#[derive(Debug, Snafu)]
pub enum GrantError {
    #[snafu(transparent)]
    Ownership { source: OwnershipError },
    #[snafu(transparent)]
    Credentials { source: CredentialStoreError },
    #[snafu(display("rustfs admin error: {msg}"))]
    Admin { msg: String },
    #[snafu(display(
        "access key `{account_id}` exists in RustFS without a matching ownership proof for \
         grant `{grant_name}`; refusing to adopt a user this driver did not create"
    ))]
    OrphanUserConflict {
        account_id: String,
        grant_name: String,
    },
    #[snafu(display("external policy `{policy}` does not exist"))]
    MissingExternalPolicy { policy: String },
    #[snafu(display("generated policy `{policy}` conflicts with a different document"))]
    GeneratedPolicyConflict { policy: String },
}

impl GrantError {
    /// Conflicts that a COSI retry should see as `ALREADY_EXISTS`.
    pub fn is_conflict(&self) -> bool {
        matches!(
            self,
            Self::OrphanUserConflict { .. }
                | Self::GeneratedPolicyConflict { .. }
                | Self::Ownership {
                    source: OwnershipError::AccountConflict { .. }
                }
                | Self::Ownership {
                    source: OwnershipError::AccountRetired { .. }
                }
        )
    }

    /// A grant retried with a different `preferredAccessKey` than its first
    /// successful claim — a client bug, not a transient race.
    pub fn is_access_key_immutable(&self) -> bool {
        matches!(
            self,
            Self::Ownership {
                source: OwnershipError::AccessKeyImmutable { .. }
            }
        )
    }
}

fn admin_err(err: rustfs_admin::RustfsClientError) -> GrantError {
    GrantError::Admin {
        msg: err.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationAction {
    /// No RustFS user exists yet under this access key.
    AddUser,
    /// A RustFS user exists but the credential Secret was just (re)created —
    /// the driver no longer knows the password RustFS has, so it must be
    /// reset with the observed user revision.
    RotatePassword,
    /// A RustFS user exists and the credential Secret's password is the one
    /// already known to be in effect — only (re)attach policies.
    AttachPoliciesOnly,
}

/// Choose between creation, conditional reset and policy attachment. Pure so it can be
/// exhaustively table-tested without a live RustFS/kube client.
pub fn resolve_password_rotation(user_exists: bool, credential_changed: bool) -> RotationAction {
    match (user_exists, credential_changed) {
        (false, _) => RotationAction::AddUser,
        (true, true) => RotationAction::RotatePassword,
        (true, false) => RotationAction::AttachPoliciesOnly,
    }
}

#[derive(Debug, Clone)]
pub struct GrantResult {
    pub account_id: String,
    #[allow(dead_code)]
    pub secret_key: String,
    pub secrets: HashMap<String, String>,
}

pub fn state_namespace(kube: &Client) -> String {
    std::env::var("POD_NAMESPACE")
        .or_else(|_| std::env::var("COSI_STATE_NAMESPACE"))
        .unwrap_or_else(|_| kube.default_namespace().to_string())
}

fn credential_map(
    access_key: &str,
    secret_key: &str,
    params: &BackendParameters,
    policy_buckets: &[String],
) -> HashMap<String, String> {
    let mut secrets = HashMap::new();
    secrets.insert("accessKeyID".to_string(), access_key.to_string());
    secrets.insert("accessSecretKey".to_string(), secret_key.to_string());
    secrets.insert("AWS_ACCESS_KEY_ID".to_string(), access_key.to_string());
    secrets.insert("AWS_SECRET_ACCESS_KEY".to_string(), secret_key.to_string());
    secrets.insert("accesskey".to_string(), access_key.to_string());
    secrets.insert("secretkey".to_string(), secret_key.to_string());
    secrets.insert("endpoint".to_string(), params.client_endpoint().to_string());
    secrets.insert("region".to_string(), params.region.clone());
    secrets.insert(
        "BUCKETS".to_string(),
        params
            .buckets
            .clone()
            .unwrap_or_else(|| policy_buckets.join(",")),
    );
    secrets
}

/// Resolve the policy name attached to this grant.
///
/// - Generated policies are unique per grant (`cosi-pol-{grant}`).
/// - External BAC `policy` names are referenced only (never replaced).
pub fn resolve_policy_name(params: &BackendParameters, grant_name: &str) -> (String, bool) {
    match params.policy.as_deref() {
        Some(external) => (external.to_string(), true),
        None => (grant_policy_name(grant_name), false),
    }
}

/// Whether the driver may create a policy for this grant.
///
/// External BAC policy names are validate-only — never overwritten.
pub fn should_write_canned_policy(external_policy: bool) -> bool {
    !external_policy
}

async fn policy_needs_create(
    client: &RustfsAdminClient,
    grant_name: &str,
    params: &BackendParameters,
    policy_buckets: &[String],
) -> Result<bool, GrantError> {
    let (policy_name, external) = resolve_policy_name(params, grant_name);
    if external {
        // External policies are referenced by name only.
        client
            .get_canned_policy(&policy_name)
            .await
            .map_err(|err| {
                if err.is_not_found() {
                    GrantError::MissingExternalPolicy {
                        policy: policy_name.clone(),
                    }
                } else {
                    admin_err(err)
                }
            })?;
    } else {
        debug_assert!(should_write_canned_policy(false));
        let doc = bucket_policy_document_for(policy_buckets);
        let desired = rustfs_admin::normalize_canned_policy_document(&doc)
            .map_err(|_| admin_err(rustfs_admin::RustfsClientError::InvalidPolicyDocument))?;
        // Generated names can collide. A matching policy may be reused, but
        // the grant has no proof that it owns a different document.
        match client.get_canned_policy_snapshot(&policy_name).await {
            Ok(policy) if policy.document == desired => {}
            Ok(_) => {
                return Err(GrantError::GeneratedPolicyConflict {
                    policy: policy_name,
                });
            }
            Err(err) if err.is_not_found() => return Ok(true),
            Err(err) => return Err(admin_err(err)),
        }
    }

    Ok(false)
}

/// Provision or resume a grant with durable credentials and atomic CAS
/// ownership.
///
/// Flow: claim `{backend_id, account_id}` (atomic, race-free even under
/// retries) → durable Secret (create-once) → add_user/rotate + policies →
/// Ready. Orphan RustFS users (no matching claim) are not adopted.
pub async fn grant_bucket_access(
    kube: &Client,
    client: &RustfsAdminClient,
    params: &BackendParameters,
    grant_name: &str,
    bucket_id: &str,
) -> Result<GrantResult, GrantError> {
    let namespace = state_namespace(kube);
    let backend_id = parameters::backend_id(params);
    let access_key = params
        .preferred_access_key
        .clone()
        .unwrap_or_else(|| grant_name.to_string());
    let policy_buckets = params.buckets_for_policy(bucket_id);
    let ak_hash = access_key_hash(&access_key);
    let cred_name = credential_secret_name(grant_name);
    let store = OwnershipStore::new(kube.clone(), namespace.clone());

    let mut claim = store
        .claim_account(&backend_id, grant_name, &access_key, &ak_hash, &cred_name)
        .await?;
    let invalid = || admin_err(rustfs_admin::RustfsClientError::ParseResponseFailed);
    let user_info = client.grant_user(&access_key).await.map_err(admin_err)?;
    let (policy, external) = resolve_policy_name(params, grant_name);
    let caller_hash = client.operation_caller_hash();
    let policy_document = bucket_policy_document_for(&policy_buckets);
    let document_hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
        policy_document.as_bytes(),
    ));
    if let Some(change) = &claim.pending_policy
        && (external
            || change.policy != policy
            || change.caller_hash != caller_hash
            || change.document_hash != document_hash)
    {
        return Err(invalid());
    }
    if claim.access_key_hash != ak_hash || claim.cred_secret_name != cred_name {
        return Err(invalid());
    }
    if let Some(binding) = claim.binding.as_ref() {
        let user = user_info.as_ref().ok_or_else(invalid)?;
        if binding.policy != policy
            || binding.caller_hash != caller_hash
            || user.policy_names != [policy.as_str()]
            || (claim.pending.is_none()
                && (user.etag.as_ref() != Some(&binding.user_etag)
                    || user.access_etag.as_ref() != Some(&binding.access_etag)))
        {
            return Err(invalid());
        }
    } else if user_info.is_some() && claim.pending.is_none() {
        // A previous lookup or rejected attempt can leave a claim behind.
        // Only a persisted create request and its receipt prove ownership.
        return Err(GrantError::OrphanUserConflict {
            account_id: access_key,
            grant_name: grant_name.to_string(),
        });
    }

    let creds = load_or_create_credentials(kube, &namespace, grant_name, &claim.account_id).await?;
    let action = resolve_password_rotation(
        claim.binding.is_some(),
        claim
            .binding
            .as_ref()
            .is_some_and(|b| b.secret_version != creds.resource_version),
    );
    if claim.pending.is_none() && action != RotationAction::AttachPoliciesOnly {
        let pending = GrantChange {
            policy: policy.clone(),
            caller_hash: caller_hash.clone(),
            secret_version: creds.resource_version.clone(),
            credential_id: Uuid::new_v4(),
            access_id: Uuid::new_v4(),
            access: None,
        };
        claim = store.save_pending(&claim, pending).await?;
    }

    info!(
        grant = %grant_name,
        account = %creds.access_key,
        state = ?claim.state,
        buckets = %policy_buckets.join(","),
        "granting bucket access"
    );

    let mut pending = claim.pending.clone();
    let principal = if let Some(change) = &pending {
        if change.caller_hash != caller_hash
            || change.secret_version != creds.resource_version
            || change.policy != policy
        {
            return Err(invalid());
        }
        if let Some(access) = &change.access {
            access.user_etag.clone()
        } else if let Some(binding) = &claim.binding {
            client
                .reset_user_secret_with_id(
                    &access_key,
                    &creds.secret_key,
                    &binding.user_etag,
                    change.credential_id,
                )
                .await
                .map_err(admin_err)?
        } else {
            client
                .create_user_with_id(&access_key, &creds.secret_key, change.credential_id)
                .await
                .map_err(admin_err)?
        }
    } else {
        claim
            .binding
            .as_ref()
            .ok_or_else(invalid)?
            .user_etag
            .clone()
    };
    let current = client
        .grant_user(&access_key)
        .await
        .map_err(admin_err)?
        .ok_or_else(invalid)?;
    if current.etag.as_ref() != Some(&principal) {
        return Err(invalid());
    }
    let current_access = current.access_etag.ok_or_else(invalid)?;
    if let Some(change) = &mut pending {
        if let Some(condition) = &change.access {
            if condition.user_etag != principal
                || (current.policy_names.is_empty() && condition.access_etag != current_access)
                || (!current.policy_names.is_empty() && current.policy_names != [policy.as_str()])
            {
                return Err(invalid());
            }
        } else if claim.binding.is_some() {
            if current.policy_names != [policy.as_str()] {
                return Err(invalid());
            }
        } else {
            if !current.policy_names.is_empty() {
                return Err(invalid());
            }
            change.access = Some(AccessCondition {
                user_etag: principal.clone(),
                access_etag: current_access.clone(),
            });
            claim = store.save_pending(&claim, change.clone()).await?;
        }
    } else {
        let binding = claim.binding.as_ref().ok_or_else(invalid)?;
        if current_access != binding.access_etag || current.policy_names != [policy.as_str()] {
            return Err(invalid());
        }
    }
    if claim.pending_policy.is_none()
        && policy_needs_create(client, grant_name, params, &policy_buckets).await?
    {
        let change = PolicyCreate {
            policy: policy.clone(),
            document_hash,
            caller_hash: caller_hash.clone(),
            request_id: Uuid::new_v4(),
        };
        claim = store.save_policy_create(&claim, Some(change)).await?;
    }
    if let Some(change) = &claim.pending_policy {
        client
            .write_canned_policy_with_id(&policy, &policy_document, None, change.request_id)
            .await
            .map_err(admin_err)?;
        claim = store.save_policy_create(&claim, None).await?;
    }
    let expected_access = if let Some(change) = &pending
        && let Some(condition) = &change.access
    {
        client
            .set_user_access_with_id(
                &access_key,
                std::slice::from_ref(&policy),
                &principal,
                &condition.access_etag,
                change.access_id,
            )
            .await
            .map_err(admin_err)?
    } else {
        current_access
    };

    let user = client
        .grant_user(&access_key)
        .await
        .map_err(admin_err)?
        .ok_or_else(invalid)?;
    if user.policy_names != [policy.as_str()]
        || user.etag.as_ref() != Some(&principal)
        || user.access_etag.as_ref() != Some(&expected_access)
    {
        return Err(invalid());
    }
    let binding = if claim.pending.is_some() {
        Binding {
            policy,
            user_etag: principal,
            access_etag: expected_access,
            secret_version: creds.resource_version.clone(),
            caller_hash,
            detach_id: Uuid::new_v4(),
            delete_id: Uuid::new_v4(),
        }
    } else {
        claim.binding.clone().ok_or_else(invalid)?
    };
    store.mark_ready(&claim, binding).await?;

    Ok(GrantResult {
        account_id: creds.access_key.clone(),
        secret_key: creds.secret_key.clone(),
        secrets: credential_map(
            &creds.access_key,
            &creds.secret_key,
            params,
            &policy_buckets,
        ),
    })
}

pub async fn revoke_bucket_access(
    kube: &Client,
    client: &RustfsAdminClient,
    params: &BackendParameters,
    account_id: &str,
) -> Result<(), GrantError> {
    let namespace = state_namespace(kube);
    let backend_id = parameters::backend_id(params);
    let store = OwnershipStore::new(kube.clone(), namespace);

    let invalid = || OwnershipError::InvalidProof {
        grant: account_id.into(),
        detail: "no matching COSI grant and policy binding".into(),
    };
    let claim = store
        .get_account_claim(&backend_id, account_id)
        .await?
        .ok_or_else(invalid)?;
    let record = store
        .get_grant_record(&claim.grant_name)
        .await?
        .ok_or_else(invalid)?;
    if claim.backend_id != backend_id
        || claim.account_id != account_id
        || claim.access_key_hash != access_key_hash(account_id)
        || record.backend_id != backend_id
        || record.account_id != account_id
        || record.grant_name != claim.grant_name
        || record.state != ClaimState::Ready
        || record.cred_secret_name != claim.cred_secret_name
    {
        return Err(invalid().into());
    }
    if claim.state == ClaimState::Revoked {
        return Ok(());
    }
    let binding = claim.binding.clone().ok_or_else(invalid)?;
    if claim.pending.is_some()
        || claim.pending_policy.is_some()
        || binding.caller_hash != client.operation_caller_hash()
    {
        return Err(invalid().into());
    }
    let claim = match claim.state {
        ClaimState::Ready => {
            let user = client
                .grant_user(account_id)
                .await
                .map_err(admin_err)?
                .ok_or_else(invalid)?;
            if user.policy_names != [binding.policy.as_str()]
                || user.etag.as_ref() != Some(&binding.user_etag)
                || user.access_etag.as_ref() != Some(&binding.access_etag)
            {
                return Err(invalid().into());
            }
            store.advance_revocation(&claim).await?
        }
        ClaimState::Revoking => claim,
        _ => return Err(invalid().into()),
    };
    client
        .revoke_grant_with_ids(
            account_id,
            &binding.policy,
            &binding.user_etag,
            &binding.access_etag,
            binding.detach_id,
            binding.delete_id,
        )
        .await
        .map_err(admin_err)?;
    store.advance_revocation(&claim).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        RotationAction, credential_map, resolve_password_rotation, resolve_policy_name,
        should_write_canned_policy,
    };
    use crate::parameters::BackendParameters;
    use std::collections::HashMap;

    fn params_with_policy(policy: Option<&str>) -> BackendParameters {
        let mut map = HashMap::new();
        map.insert("endpoint".into(), "http://rustfs".into());
        map.insert("objectStoreUserSecretName".into(), "s".into());
        map.insert("objectStoreUserSecretNamespace".into(), "ns".into());
        if let Some(p) = policy {
            map.insert("policy".into(), p.into());
        }
        BackendParameters::from_map(&map).unwrap()
    }

    #[tokio::test]
    async fn generated_policy_cannot_take_over_a_different_document() {
        use axum::{Json, Router, http::Method};
        use serde_json::json;
        let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().fallback(move |method: Method| {
            let tx = tx.clone();
            async move {
                tx.send(method).unwrap();
                Json(json!({"name":"policies/cosi-pol-ba-1","document":{"Statement":[{"Effect":"Deny","Action":["s3:*"],"Resource":["arn:aws:s3:::photos/*"]}]},"etag":"foreign"}))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = rustfs_admin::RustfsAdminClient::new_with_base_url(
            format!("http://{}", listener.local_addr().unwrap()),
            "access",
            "secret",
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = super::policy_needs_create(
            &client,
            "ba-1",
            &params_with_policy(None),
            &["photos".into()],
        )
        .await;
        assert_eq!(calls.try_recv().unwrap(), Method::GET);
        assert!(
            calls.try_recv().is_err(),
            "existing policy must not be patched"
        );
        assert!(result.unwrap_err().is_conflict());
        server.abort();
    }

    #[test]
    fn generated_policy_is_unique_per_grant() {
        let params = params_with_policy(None);
        let (name, external) = resolve_policy_name(&params, "ba-1");
        assert!(!external);
        assert_eq!(name, "cosi-pol-ba-1");
        let (other, _) = resolve_policy_name(&params, "ba-2");
        assert_ne!(name, other);
    }

    #[test]
    fn external_policy_is_reference_only() {
        let params = params_with_policy(Some("shared-readonly"));
        let (name, external) = resolve_policy_name(&params, "ba-1");
        assert!(external);
        assert_eq!(name, "shared-readonly");
    }

    #[test]
    fn external_policy_is_never_written() {
        let params = params_with_policy(Some("shared-readonly"));
        let (_, external) = resolve_policy_name(&params, "ba-1");
        assert!(!should_write_canned_policy(external));
        assert!(should_write_canned_policy(false));
    }

    #[test]
    fn retry_reuses_stable_credential_secret_name() {
        use crate::credentials::credential_secret_name;
        assert_eq!(
            credential_secret_name("ba-1"),
            credential_secret_name("ba-1")
        );
        assert_ne!(
            credential_secret_name("ba-1"),
            credential_secret_name("ba-2")
        );
    }

    /// Regression test: retry when the internal Secret is missing but the
    /// RustFS user still exists must rotate the password, never silently
    /// return credentials RustFS never learned.
    #[test]
    fn missing_secret_with_existing_user_forces_password_rotation() {
        assert_eq!(
            resolve_password_rotation(true, true),
            RotationAction::RotatePassword
        );
    }

    #[test]
    fn password_rotation_matrix() {
        assert_eq!(
            resolve_password_rotation(false, false),
            RotationAction::AddUser
        );
        assert_eq!(
            resolve_password_rotation(false, true),
            RotationAction::AddUser
        );
        assert_eq!(
            resolve_password_rotation(true, false),
            RotationAction::AttachPoliciesOnly
        );
        assert_eq!(
            resolve_password_rotation(true, true),
            RotationAction::RotatePassword
        );
    }

    #[test]
    fn credentials_use_public_endpoint_when_set() {
        let buckets = vec!["b".to_string()];
        let params = params_with_policy(None);
        let secrets = credential_map("ak", "sk", &params, &buckets);
        assert_eq!(secrets["endpoint"], "http://rustfs");

        let mut map = HashMap::new();
        map.insert("endpoint".into(), "http://rustfs".into());
        map.insert("publicEndpoint".into(), "https://s3.example.com".into());
        map.insert("objectStoreUserSecretName".into(), "s".into());
        map.insert("objectStoreUserSecretNamespace".into(), "ns".into());
        let params = BackendParameters::from_map(&map).unwrap();
        let secrets = credential_map("ak", "sk", &params, &buckets);
        assert_eq!(secrets["endpoint"], "https://s3.example.com");
        assert_eq!(params.endpoint, "http://rustfs");
    }
}
