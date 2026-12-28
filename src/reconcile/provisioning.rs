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

use crate::context::{self, Context};
use crate::sts::rustfs_client::{
    BucketEncryptionAlgorithm as AdminEncryptionAlgorithm,
    BucketEncryptionConfiguration as AdminEncryptionConfiguration,
    BucketLifecycleAbortIncompleteMultipartUpload as AdminLifecycleAbort,
    BucketLifecycleConfiguration as AdminLifecycleConfiguration,
    BucketLifecycleExpiration as AdminLifecycleExpiration,
    BucketLifecycleNoncurrentVersionTransition as AdminLifecycleNoncurrentVersionTransition,
    BucketLifecycleRule as AdminLifecycleRule,
    BucketLifecycleRuleStatus as AdminLifecycleRuleStatus,
    BucketLifecycleTransition as AdminLifecycleTransition,
    BucketObjectLockConfiguration as AdminObjectLockConfiguration,
    BucketObjectLockDefaultRetention as AdminObjectLockDefaultRetention,
    BucketObjectLockRetentionMode as AdminObjectLockRetentionMode,
    BucketObjectLockRetentionPeriod as AdminObjectLockRetentionPeriod, BucketVersioningState,
    BucketVersioningUpdate, CreateBucketResult, RustfsAdminClient, RustfsClientError, RustfsTier,
    RustfsTierConfig, RustfsUserInfo, canonicalize_bucket_lifecycle_xml,
};
use crate::types::v1alpha1::provisioning::{
    BucketAnonymousAccess, BucketEncryptionMode, BucketEncryptionSpec, BucketEncryptionState,
    BucketLifecycleRuleStatus, BucketLifecycleSpec, BucketLifecycleState,
    BucketObjectLockConfigurationState, BucketObjectLockRetentionMode,
    MAX_BUCKET_ENCRYPTION_KMS_KEY_ID_LENGTH, MAX_BUCKET_LIFECYCLE_RULE_ID_LENGTH,
    MAX_BUCKET_LIFECYCLE_RULES, MAX_BUCKET_OBJECT_LOCK_RETENTION_DAYS, PolicyDocumentSource,
    ProvisioningBucket, ProvisioningPolicy, ProvisioningTier, ProvisioningUser,
    duplicate_user_credentials_secret_names,
};
use crate::types::v1alpha1::status::Reason;
use crate::types::v1alpha1::status::provisioning::{
    BucketVersioningStatus, ProvisioningBucketStatus, ProvisioningItemState,
    ProvisioningItemStatus, ProvisioningPhase, ProvisioningPolicyAction, ProvisioningPolicyChange,
    ProvisioningPolicyStatus, ProvisioningStatus, ProvisioningUserAction, ProvisioningUserChange,
    ProvisioningUserOwnershipState, ProvisioningUserOwnershipStatus, ProvisioningUserStatus,
};
use crate::types::v1alpha1::tenant::Tenant;
use base64::Engine as _;
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::{ConfigMap, EnvVarSource, Secret};
use kube::Api;
use kube::api::{Patch, PatchParams};
use rustfs_admin::{
    RustfsPolicySnapshot, normalize_canned_policy_document, normalize_policy_document,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tracing::{info, warn};

const CHECKPOINT_CONFLICT_RETRY: Duration = Duration::from_secs(2);
const CHECKPOINT_TRANSIENT_RETRY: Duration = Duration::from_secs(10);
const SSE_S3_MASTER_KEY_ENV: &str = "RUSTFS_SSE_S3_MASTER_KEY";

pub(super) struct ProvisioningReconcileResult {
    pub status: ProvisioningStatus,
    pub outcome: ProvisioningOutcome,
}

pub(super) enum ProvisioningOutcome {
    Ready,
    Failed {
        reason: Reason,
        message: String,
    },
    Retry {
        message: String,
        retry_after: Duration,
        persist_status: bool,
    },
}

#[derive(Clone, Debug)]
struct CheckpointRetry {
    message: String,
    retry_after: Duration,
}

#[derive(Debug)]
enum CheckpointError {
    Permanent { message: String },
    Retry(CheckpointRetry),
}

#[derive(Clone, Debug)]
struct SpecLoadError {
    reason: Reason,
    message: String,
    transient: bool,
}

struct ProvisioningRun<'a> {
    ctx: &'a Context,
    tenant: &'a Tenant,
    namespace: &'a str,
    previous: ProvisioningStatus,
    now: String,
    status: ProvisioningStatus,
    failures: Vec<(Reason, String)>,
    retry: Option<CheckpointRetry>,
    checkpoint: Option<IamCheckpoint>,
}

struct IamCheckpoint {
    tenant: Tenant,
    can_finalize: bool,
}

#[derive(Clone)]
struct UserCredentials {
    access_key: String,
    secret_key: String,
    secret_name: String,
    resource_version: Option<String>,
}

#[derive(Clone)]
struct TierCredentials {
    access_key: String,
    secret_key: String,
    secret_name: String,
    resource_version: Option<String>,
}

enum UserCredentialsCheck {
    DuplicateSecret,
    Checked {
        policy_error: Option<String>,
        credentials: Result<UserCredentials, SpecLoadError>,
    },
}

struct UserCredentialsPreflight {
    checks: Vec<UserCredentialsCheck>,
    duplicate_access_key_hashes: BTreeSet<String>,
}

enum UserReconcilePlan {
    Complete(Box<ProvisioningUserStatus>),
    Prepared(Box<PreparedUserReconcile>),
}

struct PreparedUserReconcile {
    user: ProvisioningUser,
    credentials: UserCredentials,
    existing_user: Option<RustfsUserInfo>,
    ownership: ProvisioningUserOwnershipStatus,
    checkpoint: Option<ProvisioningUserStatus>,
}

struct PolicyDocument {
    raw: String,
    normalized: String,
}

#[derive(Debug, PartialEq, Eq)]
enum PolicyReconcileAction {
    Ready(&'static str),
    Apply(&'static str),
    Failed(Reason, &'static str),
}

#[derive(Debug, PartialEq, Eq)]
enum LifecycleReconcileAction {
    Ready(&'static str),
    Apply,
    Delete,
    Failed(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
enum ObjectLockConfigurationReconcileAction {
    Ready(&'static str),
    Apply,
    Failed(&'static str),
}

impl PolicyDocument {
    fn parse(raw: &str) -> Result<Self, String> {
        Ok(Self {
            raw: raw.to_string(),
            normalized: normalize_policy_document(raw)?,
        })
    }

    fn hash(&self) -> String {
        hash_document(&self.normalized)
    }
}

impl ProvisioningRun<'_> {
    fn previous_policy(&self, name: &str) -> Option<&ProvisioningPolicyStatus> {
        self.previous.policies.iter().find(|item| item.name == name)
    }

    fn previous_user(&self, name: &str) -> Option<&ProvisioningUserStatus> {
        self.previous.users.iter().find(|item| item.name == name)
    }

    fn previous_bucket_status(&self, name: &str) -> Option<&ProvisioningBucketStatus> {
        self.previous.buckets.iter().find(|item| item.name == name)
    }

    fn previous_bucket(&self, name: &str) -> Option<&ProvisioningItemStatus> {
        self.previous_bucket_status(name).map(AsRef::as_ref)
    }

    fn previous_tier(&self, name: &str) -> Option<&ProvisioningItemStatus> {
        self.previous.tiers.iter().find(|item| item.name == name)
    }

    fn push_policy(&mut self, item: ProvisioningPolicyStatus) {
        self.log_item_transition(
            "policy",
            self.previous_policy(&item.name).map(AsRef::as_ref),
            &item,
        );
        if item.state == ProvisioningItemState::Failed.as_str() {
            self.failures
                .push((reason_from_str(&item.reason), item_message(&item)));
        }
        self.status.policies.push(item);
    }

    fn push_user(&mut self, item: ProvisioningUserStatus) {
        self.log_item_transition(
            "user",
            self.previous_user(&item.name).map(AsRef::as_ref),
            item.as_ref(),
        );
        if item.state == ProvisioningItemState::Failed.as_str() {
            self.failures
                .push((reason_from_str(&item.reason), item_message(&item)));
        }
        self.status.users.push(item);
    }

    fn push_bucket(&mut self, item: ProvisioningBucketStatus) {
        self.log_item_transition("bucket", self.previous_bucket(&item.name), item.as_ref());
        if item.state == ProvisioningItemState::Failed.as_str() {
            self.failures
                .push((reason_from_str(&item.reason), item_message(&item)));
        }
        self.status.buckets.push(item);
    }

    fn push_tier(&mut self, item: ProvisioningItemStatus) {
        self.log_item_transition("tier", self.previous_tier(&item.name), &item);
        if item.state == ProvisioningItemState::Failed.as_str() {
            self.failures
                .push((reason_from_str(&item.reason), item_message(&item)));
        }
        self.status.tiers.push(item);
    }

    fn log_item_transition(
        &self,
        item_type: &'static str,
        previous: Option<&ProvisioningItemStatus>,
        item: &ProvisioningItemStatus,
    ) {
        let changed = match previous {
            Some(previous) => {
                previous.state != item.state
                    || previous.reason != item.reason
                    || previous.message != item.message
            }
            None => true,
        };
        if !changed {
            return;
        }

        let message = item.message.as_deref().unwrap_or("");
        if item.state == ProvisioningItemState::Failed.as_str() {
            warn!(
                tenant = %self.tenant.name(),
                namespace = %self.namespace,
                item_type = %item_type,
                item = %item.name,
                state = %item.state,
                reason = %item.reason,
                message = %message,
                "RustFS provisioning item failed"
            );
        } else {
            info!(
                tenant = %self.tenant.name(),
                namespace = %self.namespace,
                item_type = %item_type,
                item = %item.name,
                state = %item.state,
                reason = %item.reason,
                message = %message,
                "RustFS provisioning item state changed"
            );
        }
    }

    fn item<P>(
        &self,
        previous: Option<&P>,
        name: &str,
        state: ProvisioningItemState,
        reason: Reason,
        message: impl Into<String>,
    ) -> ProvisioningItemStatus
    where
        P: AsRef<ProvisioningItemStatus> + ?Sized,
    {
        let previous = previous.map(AsRef::as_ref);
        let message = message.into();
        let mut item = ProvisioningItemStatus::new(name, state, reason.as_str());
        item.message = Some(message.clone());
        item.last_transition_time = match previous {
            Some(previous)
                if previous.state == item.state
                    && previous.reason == item.reason
                    && previous.message.as_deref() == Some(message.as_str()) =>
            {
                previous.last_transition_time.clone()
            }
            _ => Some(self.now.clone()),
        };
        item
    }

    fn request_retry(&mut self, message: impl Into<String>) {
        if self.retry.is_none() {
            self.retry = Some(CheckpointRetry {
                message: message.into(),
                retry_after: CHECKPOINT_TRANSIENT_RETRY,
            });
        }
    }

    fn item_from_spec_error<P>(
        &mut self,
        previous: Option<&P>,
        name: &str,
        error: SpecLoadError,
    ) -> ProvisioningItemStatus
    where
        P: AsRef<ProvisioningItemStatus> + ?Sized,
    {
        if error.transient {
            self.request_retry(error.message.clone());
            self.item(
                previous,
                name,
                ProvisioningItemState::Pending,
                Reason::ProvisioningPending,
                error.message,
            )
        } else {
            self.item(
                previous,
                name,
                ProvisioningItemState::Failed,
                error.reason,
                error.message,
            )
        }
    }

    fn item_from_admin_error<P>(
        &mut self,
        previous: Option<&P>,
        name: &str,
        permanent_reason: Reason,
        error: RustfsClientError,
        context: impl Into<String>,
    ) -> ProvisioningItemStatus
    where
        P: AsRef<ProvisioningItemStatus> + ?Sized,
    {
        let context = context.into();
        self.item_from_spec_error(
            previous,
            name,
            SpecLoadError {
                reason: permanent_reason,
                message: format!("{context}: {error}"),
                transient: error.is_transient(),
            },
        )
    }

    fn has_pending_items(&self) -> bool {
        let is_pending = |state: &str| state == ProvisioningItemState::Pending.as_str();
        self.status
            .policies
            .iter()
            .any(|item| is_pending(&item.state))
            || self.status.users.iter().any(|item| is_pending(&item.state))
            || self
                .status
                .buckets
                .iter()
                .any(|item| is_pending(&item.state))
            || self.status.tiers.iter().any(|item| is_pending(&item.state))
    }

    fn first_pending_message(&self) -> String {
        self.status
            .policies
            .iter()
            .find(|item| item.state == ProvisioningItemState::Pending.as_str())
            .map(|item| item_message(item))
            .or_else(|| {
                self.status
                    .tiers
                    .iter()
                    .find(|item| item.state == ProvisioningItemState::Pending.as_str())
                    .map(item_message)
            })
            .or_else(|| {
                self.status.buckets.iter().find_map(|item| {
                    (item.state == ProvisioningItemState::Pending.as_str())
                        .then(|| item_message(item))
                })
            })
            .or_else(|| {
                self.status.users.iter().find_map(|item| {
                    (item.state == ProvisioningItemState::Pending.as_str())
                        .then(|| item_message(item))
                })
            })
            .unwrap_or_else(|| {
                "provisioning is waiting for a transient RustFS or Kubernetes failure".to_string()
            })
    }

    fn retained_item(&self, previous: &ProvisioningItemStatus) -> ProvisioningItemStatus {
        let mut item = self.item(
            Some(previous),
            &previous.name,
            ProvisioningItemState::Retained,
            Reason::ProvisioningConfigured,
            "Item was removed from spec and retained in RustFS",
        );
        item.desired_hash = previous.desired_hash.clone();
        item.last_applied_hash = previous.last_applied_hash.clone();
        item.last_applied_generation = previous.last_applied_generation;
        item.observed_secret_resource_version = previous.observed_secret_resource_version.clone();
        item.observed_secret_name = previous.observed_secret_name.clone();
        item.last_applied_access_key_hash = previous.last_applied_access_key_hash.clone();
        item.policies = previous.policies.clone();
        item.region = previous.region.clone();
        item.object_lock = previous.object_lock;
        item
    }

    fn retained_user(&self, previous: &ProvisioningUserStatus) -> ProvisioningUserStatus {
        let mut item = ProvisioningUserStatus::new(self.retained_item(previous.as_ref()));
        item.ownership = previous.ownership.clone();
        item
    }

    fn retained_bucket(&self, previous: &ProvisioningBucketStatus) -> ProvisioningBucketStatus {
        let mut item = ProvisioningBucketStatus::new(self.retained_item(previous.as_ref()));
        item.lifecycle_desired_hash = previous.lifecycle_desired_hash.clone();
        item.lifecycle_last_applied_hash = previous.lifecycle_last_applied_hash.clone();
        copy_bucket_control_status(&mut item, previous);
        item
    }

    fn mark_all_active(&mut self, state: ProvisioningItemState, reason: Reason, message: &str) {
        for policy in &self.tenant.spec.policies {
            let mut item = self.item(
                self.previous_policy(&policy.name),
                &policy.name,
                state.clone(),
                reason,
                message,
            );
            if let Some(previous) = self.previous_policy(&policy.name) {
                item.desired_hash = previous.desired_hash.clone();
                item.last_applied_hash = previous.last_applied_hash.clone();
                item.last_applied_generation = previous.last_applied_generation;
            }
            let pending = self
                .previous_policy(&policy.name)
                .and_then(|previous| previous.pending.clone());
            self.push_policy(ProvisioningPolicyStatus { item, pending });
        }
        for user in &self.tenant.spec.users {
            let mut item = self.item(
                self.previous_user(&user.name),
                &user.name,
                state.clone(),
                reason,
                message,
            );
            if let Some(previous) = self.previous_user(&user.name) {
                item.observed_secret_resource_version =
                    previous.observed_secret_resource_version.clone();
                item.observed_secret_name = previous.observed_secret_name.clone();
                item.last_applied_access_key_hash = previous.last_applied_access_key_hash.clone();
                item.policies = previous.policies.clone();
            }
            let mut item = ProvisioningUserStatus::new(item);
            item.ownership = self
                .previous_user(&user.name)
                .and_then(|previous| previous.ownership.clone());
            self.push_user(item);
        }
        for bucket in &self.tenant.spec.buckets {
            let item = self.item(
                self.previous_bucket(&bucket.name),
                &bucket.name,
                state.clone(),
                reason,
                message,
            );
            let mut item = ProvisioningBucketStatus::new(item);
            if let Some(previous) = self.previous_bucket_status(&bucket.name) {
                item.lifecycle_desired_hash = previous.lifecycle_desired_hash.clone();
                item.lifecycle_last_applied_hash = previous.lifecycle_last_applied_hash.clone();
                copy_bucket_control_status(&mut item, previous);
            }
            self.push_bucket(item);
        }
        for tier in &self.tenant.spec.tiers {
            let mut item = self.item(
                self.previous_tier(&tier.name),
                &tier.name,
                state.clone(),
                reason,
                message,
            );
            if let Some(previous) = self.previous_tier(&tier.name) {
                copy_tier_ownership(&mut item, previous);
            }
            self.push_tier(item);
        }
    }

    fn fail_all_active(&mut self, reason: Reason, message: &str) {
        self.mark_all_active(ProvisioningItemState::Failed, reason, message);
    }

    fn add_retained_items(&mut self) {
        let policies = desired_names(self.tenant.spec.policies.iter().map(|policy| &policy.name));
        for previous in &self.previous.policies {
            if !policies.contains(&previous.name) {
                self.status.policies.push(ProvisioningPolicyStatus {
                    item: self.retained_item(previous),
                    pending: previous.pending.clone(),
                });
            }
        }

        let users = desired_names(self.tenant.spec.users.iter().map(|user| &user.name));
        for previous in &self.previous.users {
            if !users.contains(&previous.name) {
                self.status.users.push(self.retained_user(previous));
            }
        }

        let buckets = desired_names(self.tenant.spec.buckets.iter().map(|bucket| &bucket.name));
        for previous in &self.previous.buckets {
            if !buckets.contains(&previous.name) {
                self.status.buckets.push(self.retained_bucket(previous));
            }
        }

        let tiers = desired_names(self.tenant.spec.tiers.iter().map(|tier| &tier.name));
        for previous in &self.previous.tiers {
            if !tiers.contains(&previous.name) {
                self.status.tiers.push(self.retained_item(previous));
            }
        }
    }

    fn prepare_status(&mut self, phase: ProvisioningPhase) {
        self.add_retained_items();
        self.status.policies.sort_by(|a, b| a.name.cmp(&b.name));
        self.status.users.sort_by(|a, b| a.name.cmp(&b.name));
        self.status.buckets.sort_by(|a, b| a.name.cmp(&b.name));
        self.status.tiers.sort_by(|a, b| a.name.cmp(&b.name));
        if !self.status.is_empty() {
            self.status.observed_generation = self.tenant.metadata.generation;
            self.status.phase = Some(phase);
        }
    }

    fn finish(mut self) -> ProvisioningReconcileResult {
        let pending_items = self.has_pending_items();
        if self.retry.is_some() || pending_items {
            let retry = self.retry.take().unwrap_or_else(|| CheckpointRetry {
                message: self.first_pending_message(),
                retry_after: CHECKPOINT_TRANSIENT_RETRY,
            });
            self.prepare_status(ProvisioningPhase::Pending);
            return ProvisioningReconcileResult {
                status: self.status,
                outcome: ProvisioningOutcome::Retry {
                    message: retry.message,
                    retry_after: retry.retry_after,
                    persist_status: true,
                },
            };
        }
        let outcome = self
            .failures
            .first()
            .map(|(reason, message)| ProvisioningOutcome::Failed {
                reason: *reason,
                message: message.clone(),
            })
            .unwrap_or(ProvisioningOutcome::Ready);
        let phase = match &outcome {
            ProvisioningOutcome::Ready => ProvisioningPhase::Ready,
            ProvisioningOutcome::Failed { .. } => ProvisioningPhase::Failed,
            ProvisioningOutcome::Retry { .. } => ProvisioningPhase::Pending,
        };
        self.prepare_status(phase);

        ProvisioningReconcileResult {
            status: self.status,
            outcome,
        }
    }
}

pub(super) async fn reconcile_provisioning(
    ctx: &Context,
    tenant: &mut Tenant,
    namespace: &str,
) -> ProvisioningReconcileResult {
    let previous = tenant
        .status
        .as_ref()
        .map(|status| status.provisioning.clone())
        .unwrap_or_default();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut run = ProvisioningRun {
        ctx,
        tenant,
        namespace,
        previous,
        now,
        status: ProvisioningStatus::default(),
        failures: Vec::new(),
        retry: None,
        checkpoint: None,
    };

    if !has_active_spec(tenant) {
        run.prepare_status(ProvisioningPhase::Ready);
        return ProvisioningReconcileResult {
            status: run.status,
            outcome: ProvisioningOutcome::Ready,
        };
    }

    let client = match rustfs_admin_client(ctx, tenant).await {
        Ok(client) => client,
        Err(error) => {
            let (reason, message, pending) = client_error_outcome(error);
            warn!(
                tenant = %tenant.name(),
                namespace = %namespace,
                reason = reason.as_str(),
                pending,
                message = %message,
                "RustFS provisioning admin client unavailable"
            );
            if pending {
                run.mark_all_active(ProvisioningItemState::Pending, reason, &message);
                run.request_retry(message);
            } else {
                run.fail_all_active(reason, &message);
            }
            return run.finish();
        }
    };
    let user_credentials = preflight_user_credentials(&run).await;

    let mut live_policies = match load_live_policies(&client, tenant).await {
        Ok(policies) => policies,
        Err(error) => {
            let message = error.message.clone();
            warn!(
                tenant = %tenant.name(),
                namespace = %namespace,
                reason = error.reason.as_str(),
                transient = error.transient,
                message = %message,
                "RustFS provisioning failed to load live policies"
            );
            if error.transient {
                run.mark_all_active(
                    ProvisioningItemState::Pending,
                    Reason::ProvisioningPending,
                    &message,
                );
                run.request_retry(message);
            } else {
                run.fail_all_active(error.reason, &message);
            }
            return run.finish();
        }
    };

    let retry = match reconcile_policies(&mut run, &client, &mut live_policies).await {
        Err(retry) => Some(retry),
        Ok(()) => {
            let live_policy_names = live_policies.into_keys().collect();
            reconcile_users(&mut run, &client, &live_policy_names, &user_credentials).await
        }
    };
    if let Some(retry) = retry {
        return ProvisioningReconcileResult {
            status: run.status,
            outcome: ProvisioningOutcome::Retry {
                message: retry.message,
                retry_after: retry.retry_after,
                persist_status: false,
            },
        };
    }
    reconcile_tiers(&mut run, &client).await;
    reconcile_buckets(&mut run, &client).await;
    let checkpoint = run.checkpoint.take();
    let result = run.finish();
    if let Some(checkpoint) = checkpoint {
        if !checkpoint.can_finalize {
            // Another controller updated Tenant status before our first checkpoint.
            // Its changes must not be overwritten by the original status builder.
            return ProvisioningReconcileResult {
                status: result.status,
                outcome: ProvisioningOutcome::Retry {
                    message: "Tenant status changed before the IAM checkpoint".to_owned(),
                    retry_after: CHECKPOINT_CONFLICT_RETRY,
                    persist_status: false,
                },
            };
        }
        *tenant = checkpoint.tenant;
    }
    result
}

async fn rustfs_admin_client(
    ctx: &Context,
    tenant: &Tenant,
) -> Result<RustfsAdminClient, RustfsClientError> {
    let credentials = RustfsAdminClient::load_tenant_credentials(&ctx.client, tenant).await?;
    if tenant.spec.tls.as_ref().is_some_and(|tls| tls.is_enabled()) {
        RustfsAdminClient::from_tls_tenant_for_sts(
            &ctx.client,
            tenant,
            credentials,
            ctx.cluster_domain(),
        )
        .await
    } else {
        RustfsAdminClient::from_tenant(tenant, credentials)
    }
}

fn client_error_outcome(error: RustfsClientError) -> (Reason, String, bool) {
    match error {
        RustfsClientError::MissingCredsSecret => (
            Reason::ProvisioningUnsupported,
            "configure spec.credsSecret before enabling provisioning".to_string(),
            false,
        ),
        RustfsClientError::TenantTlsClientCertificateRequired => (
            Reason::ProvisioningUnsupported,
            "tenant TLS client certificate authentication is not supported for provisioning yet"
                .to_string(),
            false,
        ),
        RustfsClientError::TenantTlsNotReady => (
            Reason::ProvisioningPending,
            "tenant TLS is not ready for provisioning".to_string(),
            true,
        ),
        error if error.is_transient() => (
            Reason::ProvisioningPending,
            format!("failed to create RustFS admin client: {error}"),
            true,
        ),
        error => (
            Reason::ProvisioningFailed,
            format!("failed to create RustFS admin client: {error}"),
            false,
        ),
    }
}

type LivePolicies = BTreeMap<String, RustfsPolicySnapshot>;

async fn load_live_policies(
    client: &RustfsAdminClient,
    tenant: &Tenant,
) -> Result<LivePolicies, SpecLoadError> {
    if tenant.spec.policies.is_empty()
        && tenant
            .spec
            .users
            .iter()
            .all(|user| user.policies.is_empty())
    {
        return Ok(BTreeMap::new());
    }

    client
        .list_canned_policy_snapshots()
        .await
        .map_err(|error| SpecLoadError {
            reason: Reason::PolicyApplyFailed,
            message: format!("failed to list RustFS canned policies: {error}"),
            transient: error.is_transient(),
        })
}

async fn reconcile_policies(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    live_policies: &mut LivePolicies,
) -> Result<(), CheckpointRetry> {
    let policies = run.tenant.spec.policies.clone();
    for policy in &policies {
        let item = reconcile_policy(run, client, live_policies, policy).await?;
        run.push_policy(item);
    }
    Ok(())
}

async fn reconcile_policy(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    live_policies: &mut LivePolicies,
    policy: &ProvisioningPolicy,
) -> Result<ProvisioningPolicyStatus, CheckpointRetry> {
    let previous = run.previous_policy(&policy.name).cloned();
    let mut pending = previous.as_ref().and_then(|p| p.pending.clone());
    let document = match load_policy_source(
        run,
        &policy.document,
        Reason::PolicyApplyFailed,
        "policy",
        normalize_canned_policy_document,
    )
    .await
    {
        Ok(document) => document,
        Err(error) => {
            let mut item = run.item_from_spec_error(previous.as_ref(), &policy.name, error);
            if let Some(previous) = &previous {
                item.last_applied_hash = previous.last_applied_hash.clone();
                item.last_applied_generation = previous.last_applied_generation;
            }
            return Ok(ProvisioningPolicyStatus { item, pending });
        }
    };

    let desired_hash = document.hash();
    let live = live_policies.get(&policy.name);
    let live_hash = live.map(|live| hash_document(&live.document));
    // A matching local document may still have an outstanding peer publication.
    let action = if pending.is_some() {
        PolicyReconcileAction::Apply("RustFS policy publication was confirmed")
    } else {
        policy_reconcile_action(
            previous.as_deref(),
            live_hash.as_deref(),
            &desired_hash,
            Reason::PolicyConflict,
        )
    };
    let item = match action {
        PolicyReconcileAction::Ready(message) => run.item(
            previous.as_ref(),
            &policy.name,
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured,
            message,
        ),
        PolicyReconcileAction::Apply(message) => {
            let change = policy_change(
                run.tenant,
                client,
                &policy.name,
                &document,
                live,
                pending.as_ref(),
            );
            let result = if let Some(change) = change {
                if pending.is_none() {
                    let item = run.item(
                        previous.as_ref(),
                        &policy.name,
                        ProvisioningItemState::Pending,
                        Reason::ProvisioningPending,
                        "Operator is preparing a conditional RustFS policy change",
                    );
                    let checkpoint = ProvisioningPolicyStatus {
                        item: finalize_policy_item_status(
                            item,
                            previous.as_deref(),
                            desired_hash.clone(),
                            run.tenant.metadata.generation,
                        ),
                        pending: Some(change.clone()),
                    };
                    match persist_iam_checkpoints(run, &[], Some(&checkpoint)).await {
                        Ok(()) => pending = Some(change.clone()),
                        Err(CheckpointError::Retry(retry)) => return Err(retry),
                        Err(CheckpointError::Permanent { message }) => {
                            let mut failed = checkpoint;
                            failed.pending = None;
                            failed.state = ProvisioningItemState::Failed.as_str().to_owned();
                            failed.reason = Reason::PolicyApplyFailed.as_str().to_owned();
                            failed.message = Some(message);
                            return Ok(failed);
                        }
                    }
                }
                apply_policy(client, live_policies, &change, &document.raw).await
            } else {
                Err(RustfsClientError::PolicyRevisionMismatch)
            };
            match result {
                Ok(applied_hash) => {
                    pending = None;
                    let mut item = run.item(
                        previous.as_ref(),
                        &policy.name,
                        ProvisioningItemState::Ready,
                        Reason::ProvisioningConfigured,
                        message,
                    );
                    item.last_applied_hash = Some(applied_hash);
                    item
                }
                Err(error) => run.item_from_admin_error(
                    previous.as_ref(),
                    &policy.name,
                    if error.is_conflict() {
                        Reason::PolicyConflict
                    } else {
                        Reason::PolicyApplyFailed
                    },
                    error,
                    format!("failed to apply RustFS policy '{}'", policy.name),
                ),
            }
        }
        PolicyReconcileAction::Failed(reason, message) => run.item(
            previous.as_ref(),
            &policy.name,
            ProvisioningItemState::Failed,
            reason,
            message,
        ),
    };

    let item = finalize_policy_item_status(
        item,
        previous.as_deref(),
        desired_hash,
        run.tenant.metadata.generation,
    );
    Ok(ProvisioningPolicyStatus { item, pending })
}

fn policy_change(
    tenant: &Tenant,
    client: &RustfsAdminClient,
    name: &str,
    document: &PolicyDocument,
    live: Option<&RustfsPolicySnapshot>,
    pending: Option<&ProvisioningPolicyChange>,
) -> Option<ProvisioningPolicyChange> {
    let tenant_uid = tenant
        .metadata
        .uid
        .as_deref()
        .filter(|uid| !uid.is_empty())?;
    let caller_hash = client.operation_caller_hash();
    // Bind the actual JSON payload. Normalization for semantic comparison
    // may reorder arrays or expand scalar fields, changing the request.
    let payload = serde_json::from_str::<serde_json::Value>(&document.raw).ok()?;
    let document_hash = hash_document(&payload.to_string());
    if let Some(change) = pending {
        let matches_original = match (change.action, change.etag.as_deref()) {
            (ProvisioningPolicyAction::Create, None) => live.is_none(),
            (ProvisioningPolicyAction::Update, Some(tag)) if !tag.trim().is_empty() => {
                live.is_some_and(|policy| policy.etag.as_deref() == Some(tag))
            }
            _ => return None,
        };
        if change.tenant_uid != tenant_uid
            || change.policy_name != name
            || change.caller_hash != caller_hash
            || change.document_hash != document_hash
            || super::operation_request_id(&change.request_id).is_none()
            || (!matches_original && live.is_none_or(|p| p.document != document.normalized))
        {
            return None;
        }
        return Some(change.clone());
    }
    let (action, etag) = match live {
        None => (ProvisioningPolicyAction::Create, None),
        Some(policy) => (
            ProvisioningPolicyAction::Update,
            Some(policy.etag.clone().filter(|tag| !tag.trim().is_empty())?),
        ),
    };
    Some(ProvisioningPolicyChange {
        action,
        request_id: uuid::Uuid::new_v4().to_string(),
        policy_name: name.to_owned(),
        tenant_uid: tenant_uid.to_owned(),
        caller_hash,
        document_hash,
        etag,
    })
}

fn policy_reconcile_action(
    previous: Option<&ProvisioningItemStatus>,
    live_hash: Option<&str>,
    desired_hash: &str,
    conflict: Reason,
) -> PolicyReconcileAction {
    let Some(live_hash) = live_hash else {
        return PolicyReconcileAction::Apply("RustFS policy was created");
    };

    match previous.and_then(|item| item.last_applied_hash.as_deref()) {
        None if live_hash == desired_hash => {
            PolicyReconcileAction::Ready("Existing RustFS policy matches spec and was adopted")
        }
        None => PolicyReconcileAction::Failed(
            conflict,
            "Live RustFS policy differs from spec and is not owned by this status",
        ),
        Some(last_applied_hash) if last_applied_hash == live_hash => {
            if live_hash == desired_hash {
                PolicyReconcileAction::Ready("RustFS policy already matches spec")
            } else {
                PolicyReconcileAction::Apply("RustFS policy was applied")
            }
        }
        Some(_) if live_hash == desired_hash => {
            PolicyReconcileAction::Ready("RustFS policy matches spec")
        }
        Some(_) => PolicyReconcileAction::Failed(
            conflict,
            "Live RustFS policy changed since the operator last applied it",
        ),
    }
}

fn finalize_policy_item_status(
    mut item: ProvisioningItemStatus,
    previous: Option<&ProvisioningItemStatus>,
    desired_hash: String,
    generation: Option<i64>,
) -> ProvisioningItemStatus {
    item.desired_hash = Some(desired_hash);
    if item.last_applied_hash.is_none() && item.state == ProvisioningItemState::Ready.as_str() {
        item.last_applied_hash = item.desired_hash.clone();
    }
    if item.last_applied_hash.is_none() {
        item.last_applied_hash = previous.and_then(|item| item.last_applied_hash.clone());
    }
    item.last_applied_generation = match (
        item.last_applied_hash.as_deref(),
        previous.and_then(|item| item.last_applied_hash.as_deref()),
    ) {
        (Some(current), Some(previous_hash)) if current == previous_hash => {
            previous.and_then(|item| item.last_applied_generation)
        }
        (Some(_), _) if item.state == ProvisioningItemState::Ready.as_str() => generation,
        _ => previous.and_then(|item| item.last_applied_generation),
    };
    item
}

async fn load_policy_source(
    run: &ProvisioningRun<'_>,
    source: &PolicyDocumentSource,
    apply_failed: Reason,
    kind: &str,
    normalize: fn(&str) -> Result<String, String>,
) -> Result<PolicyDocument, SpecLoadError> {
    let reference = &source.config_map_key_ref;
    let config_map: ConfigMap =
        run.ctx
            .get(&reference.name, run.namespace)
            .await
            .map_err(|error| {
                if context::is_kube_not_found(&error) {
                    SpecLoadError {
                        reason: Reason::PolicyDocumentConfigMapNotFound,
                        message: format!("{kind} ConfigMap '{}' was not found", reference.name),
                        transient: false,
                    }
                } else {
                    SpecLoadError {
                        reason: apply_failed,
                        message: format!(
                            "failed to read {kind} ConfigMap '{}': {error}",
                            reference.name
                        ),
                        transient: context::is_transient_kube_error(&error),
                    }
                }
            })?;

    let raw = config_map
        .data
        .as_ref()
        .and_then(|data| data.get(&reference.key))
        .ok_or_else(|| SpecLoadError {
            reason: Reason::PolicyDocumentKeyNotFound,
            message: format!(
                "{kind} ConfigMap '{}' is missing key '{}'",
                reference.name, reference.key
            ),
            transient: false,
        })?;

    normalize(raw)
        .map(|normalized| PolicyDocument {
            raw: raw.clone(),
            normalized,
        })
        .map_err(|message| SpecLoadError {
            reason: apply_failed,
            message,
            transient: false,
        })
}

async fn apply_policy(
    client: &RustfsAdminClient,
    live_policies: &mut LivePolicies,
    change: &ProvisioningPolicyChange,
    document: &str,
) -> Result<String, RustfsClientError> {
    let id = super::operation_request_id(&change.request_id)
        .ok_or(RustfsClientError::PolicyRevisionMismatch)?;
    let confirmed = client
        .write_canned_policy_with_id(&change.policy_name, document, change.etag.as_deref(), id)
        .await?;
    let live_hash = hash_document(&confirmed.document);
    live_policies.insert(change.policy_name.clone(), confirmed);
    Ok(live_hash)
}

async fn reconcile_users(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    live_policies: &BTreeSet<String>,
    credentials_preflight: &UserCredentialsPreflight,
) -> Option<CheckpointRetry> {
    let failed_spec_policies = run
        .status
        .policies
        .iter()
        .filter(|item| item.state == ProvisioningItemState::Failed.as_str())
        .map(|item| item.name.clone())
        .collect::<BTreeSet<_>>();
    let pending_spec_policies = run
        .status
        .policies
        .iter()
        .filter(|item| item.state == ProvisioningItemState::Pending.as_str())
        .map(|item| item.name.clone())
        .collect::<BTreeSet<_>>();
    let users = run.tenant.spec.users.clone();
    let mut plans = Vec::with_capacity(users.len());

    for (user, preflight) in users.iter().zip(credentials_preflight.checks.iter()) {
        let (policy_error, credentials) = match preflight {
            UserCredentialsCheck::DuplicateSecret => {
                let previous = run.previous_user(&user.name);
                let item = run.item(
                    previous,
                    &user.name,
                    ProvisioningItemState::Failed,
                    Reason::UserSecretInvalid,
                    format!(
                        "credentials Secret '{}' is referenced by multiple provisioning users",
                        user.credentials_secret_name()
                    ),
                );
                let item = annotate_user_item(item, user, previous, None);
                plans.push(UserReconcilePlan::Complete(Box::new(item)));
                continue;
            }
            UserCredentialsCheck::Checked {
                policy_error,
                credentials,
            } => (policy_error, credentials),
        };
        if let Ok(credentials) = credentials
            && credentials_preflight
                .duplicate_access_key_hashes
                .contains(&access_key_hash(&credentials.access_key))
        {
            let previous = run.previous_user(&user.name);
            let item = run.item(
                previous,
                &user.name,
                ProvisioningItemState::Failed,
                Reason::UserSecretInvalid,
                format!(
                    "credentials Secret '{}' resolves to an access key used by multiple provisioning users",
                    credentials.secret_name
                ),
            );
            let item = annotate_user_item(item, user, previous, None);
            plans.push(UserReconcilePlan::Complete(Box::new(item)));
            continue;
        }
        if let Some(message) = policy_error {
            let previous = run.previous_user(&user.name);
            let item = run.item(
                previous,
                &user.name,
                ProvisioningItemState::Failed,
                Reason::UserPolicyInvalid,
                message,
            );
            let item = annotate_user_item(item, user, previous, None);
            plans.push(UserReconcilePlan::Complete(Box::new(item)));
            continue;
        }
        let credentials = match credentials {
            Ok(credentials) => credentials,
            Err(error) => {
                let previous = run.previous_user(&user.name).cloned();
                let item = run.item_from_spec_error(previous.as_ref(), &user.name, error.clone());
                let item = annotate_user_item(item, user, previous.as_ref(), None);
                plans.push(UserReconcilePlan::Complete(Box::new(item)));
                continue;
            }
        };

        plans.push(
            prepare_user_reconcile(
                run,
                client,
                live_policies,
                &failed_spec_policies,
                &pending_spec_policies,
                user,
                credentials,
            )
            .await,
        );
    }

    let checkpoints = plans
        .iter()
        .filter_map(|plan| match plan {
            UserReconcilePlan::Prepared(prepared) => prepared.checkpoint.clone(),
            UserReconcilePlan::Complete(_) => None,
        })
        .collect::<Vec<_>>();
    if !checkpoints.is_empty()
        && let Err(error) = persist_user_ownership_checkpoints(run, &checkpoints).await
    {
        match error {
            CheckpointError::Retry(retry) => return Some(retry),
            CheckpointError::Permanent { message } => {
                for plan in &mut plans {
                    let replacement = match plan {
                        UserReconcilePlan::Prepared(prepared) if prepared.checkpoint.is_some() => {
                            let previous = run.previous_user(&prepared.user.name);
                            let item = run.item(
                                previous,
                                &prepared.user.name,
                                ProvisioningItemState::Failed,
                                Reason::UserOwnershipCheckpointFailed,
                                message.clone(),
                            );
                            Some(UserReconcilePlan::Complete(Box::new(annotate_user_item(
                                item,
                                &prepared.user,
                                previous,
                                None,
                            ))))
                        }
                        UserReconcilePlan::Prepared(_) | UserReconcilePlan::Complete(_) => None,
                    };
                    if let Some(replacement) = replacement {
                        *plan = replacement;
                    }
                }
            }
        }
    }

    for plan in plans {
        let item = match plan {
            UserReconcilePlan::Complete(item) => *item,
            UserReconcilePlan::Prepared(prepared) => {
                match execute_prepared_user(run, client, *prepared).await {
                    Ok(item) => item,
                    Err(retry) => return Some(retry),
                }
            }
        };
        run.push_user(item);
    }
    None
}

async fn preflight_user_credentials(run: &ProvisioningRun<'_>) -> UserCredentialsPreflight {
    let duplicate_secret_names = duplicate_user_credentials_secret_names(&run.tenant.spec.users);
    let mut checks = Vec::with_capacity(run.tenant.spec.users.len());
    for user in &run.tenant.spec.users {
        if duplicate_secret_names.contains(user.credentials_secret_name()) {
            checks.push(UserCredentialsCheck::DuplicateSecret);
            continue;
        }
        checks.push(UserCredentialsCheck::Checked {
            policy_error: validate_user_policies(user).err(),
            credentials: load_user_secret(run, user).await,
        });
    }
    let duplicate_access_key_hashes = duplicate_user_access_key_hashes(&checks);
    UserCredentialsPreflight {
        checks,
        duplicate_access_key_hashes,
    }
}

fn duplicate_user_access_key_hashes(
    credentials_preflight: &[UserCredentialsCheck],
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    credentials_preflight
        .iter()
        .filter_map(|preflight| match preflight {
            UserCredentialsCheck::Checked {
                credentials: Ok(credentials),
                ..
            } => Some(credentials),
            UserCredentialsCheck::DuplicateSecret
            | UserCredentialsCheck::Checked {
                credentials: Err(_),
                ..
            } => None,
        })
        .filter_map(|credentials| {
            let hash = access_key_hash(&credentials.access_key);
            (!seen.insert(hash.clone())).then_some(hash)
        })
        .collect()
}

async fn prepare_user_reconcile(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    live_policies: &BTreeSet<String>,
    failed_spec_policies: &BTreeSet<String>,
    pending_spec_policies: &BTreeSet<String>,
    user: &ProvisioningUser,
    credentials: &UserCredentials,
) -> UserReconcilePlan {
    let previous = run.previous_user(&user.name).cloned();
    if user_access_key_changed(previous.as_ref(), credentials) {
        let item = run.item(
            previous.as_ref(),
            &user.name,
            ProvisioningItemState::Failed,
            Reason::ImmutableFieldModified,
            "user access key is immutable after provisioning; create a new user entry to migrate it",
        );
        return UserReconcilePlan::Complete(Box::new(annotate_user_item(
            item,
            user,
            previous.as_ref(),
            None,
        )));
    }

    if let Some(policy_name) = user
        .policies
        .iter()
        .find(|policy_name| failed_spec_policies.contains(*policy_name))
    {
        let item = run.item(
            previous.as_ref(),
            &user.name,
            ProvisioningItemState::Failed,
            Reason::UserPolicySetFailed,
            format!("referenced policy '{policy_name}' is not ready"),
        );
        return UserReconcilePlan::Complete(Box::new(annotate_user_item(
            item,
            user,
            previous.as_ref(),
            None,
        )));
    }

    if let Some(policy_name) = user
        .policies
        .iter()
        .find(|policy_name| pending_spec_policies.contains(*policy_name))
    {
        let message = format!("referenced policy '{policy_name}' is not ready");
        run.request_retry(message.clone());
        let item = run.item(
            previous.as_ref(),
            &user.name,
            ProvisioningItemState::Pending,
            Reason::ProvisioningPending,
            message,
        );
        return UserReconcilePlan::Complete(Box::new(annotate_user_item(
            item,
            user,
            previous.as_ref(),
            None,
        )));
    }

    if let Some(policy_name) = user
        .policies
        .iter()
        .find(|policy_name| !live_policies.contains(*policy_name))
    {
        let item = run.item(
            previous.as_ref(),
            &user.name,
            ProvisioningItemState::Failed,
            Reason::UserPolicyNotFound,
            format!("referenced policy '{policy_name}' does not exist"),
        );
        return UserReconcilePlan::Complete(Box::new(annotate_user_item(
            item,
            user,
            previous.as_ref(),
            None,
        )));
    }

    let existing_user = match client.get_user_info(&credentials.access_key).await {
        Ok(info) => info,
        Err(error) => {
            let item = run.item_from_admin_error(
                previous.as_ref(),
                &user.name,
                Reason::UserSecretInvalid,
                error,
                "failed to query RustFS user",
            );
            return UserReconcilePlan::Complete(Box::new(annotate_user_item(
                item,
                user,
                previous.as_ref(),
                None,
            )));
        }
    };

    let exists = existing_user.is_some();
    let mut ownership = match matching_user_ownership(
        previous.as_ref(),
        run.tenant,
        user,
        credentials,
        existing_user.as_ref(),
    ) {
        Ok(ownership) => ownership,
        Err(message) => {
            let item = run.item(
                previous.as_ref(),
                &user.name,
                ProvisioningItemState::Failed,
                Reason::UserOwnershipConflict,
                message,
            );
            return UserReconcilePlan::Complete(Box::new(annotate_user_item(
                item,
                user,
                previous.as_ref(),
                None,
            )));
        }
    };
    let mut checkpoint_update = None;

    if exists && ownership.is_none() {
        let item = run.item(
            previous.as_ref(),
            &user.name,
            ProvisioningItemState::Failed,
            Reason::UserOwnershipConflict,
            "RustFS user already exists without a matching operator ownership checkpoint. Choose a different access key.",
        );
        return UserReconcilePlan::Complete(Box::new(annotate_user_item(
            item,
            user,
            previous.as_ref(),
            None,
        )));
    }

    if !exists && ownership.is_none() {
        let pending_ownership = match pending_user_ownership(run.tenant, user, credentials) {
            Ok(ownership) => ownership,
            Err(message) => {
                let item = run.item(
                    previous.as_ref(),
                    &user.name,
                    ProvisioningItemState::Failed,
                    Reason::UserOwnershipCheckpointFailed,
                    message,
                );
                return UserReconcilePlan::Complete(Box::new(annotate_user_item(
                    item,
                    user,
                    previous.as_ref(),
                    None,
                )));
            }
        };
        let pending_checkpoint = run.item(
            previous.as_ref(),
            &user.name,
            ProvisioningItemState::Pending,
            Reason::ProvisioningPending,
            "Operator ownership checkpoint was persisted before creating the RustFS user",
        );
        let mut pending_checkpoint = annotate_user_item(
            pending_checkpoint,
            user,
            previous.as_ref(),
            Some(credentials),
        );
        pending_checkpoint.ownership = Some(pending_ownership.clone());
        checkpoint_update = Some(pending_checkpoint);
        ownership = Some(pending_ownership);
    }

    let Some(mut ownership) = ownership else {
        let item = run.item(
            previous.as_ref(),
            &user.name,
            ProvisioningItemState::Failed,
            Reason::UserOwnershipCheckpointFailed,
            "Operator ownership checkpoint is required before synchronizing RustFS user credentials",
        );
        return UserReconcilePlan::Complete(Box::new(annotate_user_item(
            item,
            user,
            previous.as_ref(),
            None,
        )));
    };

    let pending = ownership.pending.as_ref();
    let change = match pending {
        Some(change)
            if change_matches(change, client, user, credentials, existing_user.as_ref()) =>
        {
            Ok(None)
        }
        Some(_) => Err(RustfsClientError::ParseResponseFailed),
        None => next_user_change(
            client,
            user,
            credentials,
            existing_user.as_ref(),
            user_credentials_need_apply(previous.as_ref(), credentials, exists),
        ),
    };
    match change {
        Ok(Some(change)) => {
            if change.action == ProvisioningUserAction::Create {
                ownership.state = ProvisioningUserOwnershipState::PendingCreate;
            }
            ownership.pending = Some(change);
            let checkpoint = checkpoint_update.get_or_insert_with(|| {
                let item = run.item(
                    previous.as_ref(),
                    &user.name,
                    ProvisioningItemState::Pending,
                    Reason::ProvisioningPending,
                    "Operator is preparing a conditional RustFS user change",
                );
                annotate_user_item(item, user, previous.as_ref(), None)
            });
            checkpoint.ownership = Some(ownership.clone());
        }
        Ok(None) => {}
        Err(_) => {
            let item = run.item(
                previous.as_ref(),
                &user.name,
                ProvisioningItemState::Failed,
                Reason::UserOwnershipConflict,
                "RustFS user change requires the original caller, Secret version, principal and access conditions",
            );
            return UserReconcilePlan::Complete(Box::new(annotate_user_item(
                item,
                user,
                previous.as_ref(),
                None,
            )));
        }
    }

    UserReconcilePlan::Prepared(Box::new(PreparedUserReconcile {
        user: user.clone(),
        credentials: credentials.clone(),
        existing_user,
        ownership,
        checkpoint: checkpoint_update,
    }))
}

async fn execute_prepared_user(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    prepared: PreparedUserReconcile,
) -> Result<ProvisioningUserStatus, CheckpointRetry> {
    let PreparedUserReconcile {
        user,
        credentials,
        existing_user,
        mut ownership,
        ..
    } = prepared;
    let previous = run.previous_user(&user.name).cloned();

    let direct_policies_match = existing_user
        .as_ref()
        .is_some_and(|info| direct_policies_match(info, &user));
    let credentials_applied = ownership
        .pending
        .as_ref()
        .is_some_and(|change| change.action != ProvisioningUserAction::SetAccess);
    if let Some(change) = &ownership.pending
        && credentials_applied
    {
        // The original UUID and ETag are replayed even if the first call committed
        // and the GET now shows a newer revision. Only its receipt proves ownership.
        let follow_up = async {
            let etag = sync_user_credentials(client, &credentials, change).await?;
            let current = client
                .get_user_info(&credentials.access_key)
                .await?
                .filter(|info| info.etag.as_ref() == Some(&etag))
                .ok_or(RustfsClientError::ParseResponseFailed)?;
            let access = next_user_change(client, &user, &credentials, Some(&current), false)?;
            Ok::<_, RustfsClientError>((etag, access))
        }
        .await;
        let (principal_etag, follow_up) = match follow_up {
            Ok(change) => change,
            Err(error) => {
                let item = run.item_from_admin_error(
                    previous.as_ref(),
                    &user.name,
                    Reason::UserSecretInvalid,
                    error,
                    "failed to confirm RustFS user credentials",
                );
                let mut item = annotate_user_item(item, &user, previous.as_ref(), None);
                item.ownership = Some(ownership);
                return Ok(item);
            }
        };
        ownership.state = ProvisioningUserOwnershipState::Managed;
        ownership.principal_etag = Some(principal_etag);
        ownership.pending = follow_up;
        if ownership.pending.is_some() {
            let item = run.item(
                previous.as_ref(),
                &user.name,
                ProvisioningItemState::Pending,
                Reason::ProvisioningPending,
                "Operator is preparing a conditional RustFS access change",
            );
            let mut checkpoint =
                annotate_user_item(item, &user, previous.as_ref(), Some(&credentials));
            checkpoint.ownership = Some(ownership.clone());
            match persist_user_ownership_checkpoints(run, std::slice::from_ref(&checkpoint)).await {
                Ok(()) => {}
                Err(CheckpointError::Retry(retry)) => return Err(retry),
                Err(CheckpointError::Permanent { message }) => {
                    checkpoint.state = ProvisioningItemState::Failed.as_str().to_owned();
                    checkpoint.reason = Reason::UserOwnershipCheckpointFailed.as_str().to_owned();
                    checkpoint.message = Some(message);
                    return Ok(checkpoint);
                }
            }
        }
    }
    ownership.state = ProvisioningUserOwnershipState::Managed;
    // A matching local GET does not confirm publication to the other nodes.
    // Finish the original SetAccess request before clearing its checkpoint.
    if let Some(change) = &ownership.pending
        && let Err(error) = apply_user_access(client, &credentials, change).await
    {
        let item = run.item_from_admin_error(
            previous.as_ref(),
            &user.name,
            Reason::UserPolicySetFailed,
            error,
            "failed to set RustFS user policy mapping",
        );
        let mut item = annotate_user_item(item, &user, previous.as_ref(), Some(&credentials));
        item.ownership = Some(ownership);
        return Ok(item);
    }
    ownership.pending = None;

    let message = if existing_user.is_none() {
        "RustFS user was created and direct policy mapping was applied"
    } else if credentials_applied {
        "RustFS user credentials were updated and direct policy mapping was applied"
    } else if direct_policies_match {
        "RustFS user already matched the observed Secret and direct policy mapping"
    } else {
        "RustFS user already matched the observed Secret; direct policy mapping was applied"
    };
    let mut item = ProvisioningItemStatus::new(
        &user.name,
        ProvisioningItemState::Ready,
        Reason::ProvisioningConfigured.as_str(),
    );
    item.message = Some(message.to_string());
    item.last_transition_time = match previous.as_ref() {
        Some(previous)
            if previous.state == item.state
                && previous.reason == item.reason
                && previous.message.as_deref() == item.message.as_deref() =>
        {
            previous.last_transition_time.clone()
        }
        _ => Some(run.now.clone()),
    };
    let mut item = annotate_user_item(item, &user, previous.as_ref(), Some(&credentials));
    item.ownership = Some(ownership);
    Ok(item)
}

#[cfg(test)]
async fn reconcile_user(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    live_policies: &BTreeSet<String>,
    failed_spec_policies: &BTreeSet<String>,
    user: &ProvisioningUser,
    credentials: &UserCredentials,
) -> ProvisioningUserStatus {
    match prepare_user_reconcile(
        run,
        client,
        live_policies,
        failed_spec_policies,
        &BTreeSet::new(),
        user,
        credentials,
    )
    .await
    {
        UserReconcilePlan::Complete(item) => *item,
        UserReconcilePlan::Prepared(prepared) => {
            if let Some(checkpoint) = prepared.checkpoint.as_ref()
                && let Err(error) =
                    persist_user_ownership_checkpoints(run, std::slice::from_ref(checkpoint)).await
            {
                let previous = run.previous_user(&prepared.user.name).cloned();
                let item = run.item(
                    previous.as_ref(),
                    &prepared.user.name,
                    ProvisioningItemState::Failed,
                    Reason::UserOwnershipCheckpointFailed,
                    checkpoint_error_message(error),
                );
                return annotate_user_item(item, &prepared.user, previous.as_ref(), None);
            }
            execute_prepared_user(run, client, *prepared)
                .await
                .expect("checkpoint should succeed")
        }
    }
}

fn matching_user_ownership(
    previous: Option<&ProvisioningUserStatus>,
    tenant: &Tenant,
    user: &ProvisioningUser,
    credentials: &UserCredentials,
    current: Option<&RustfsUserInfo>,
) -> Result<Option<ProvisioningUserOwnershipStatus>, &'static str> {
    let Some(ownership) = previous.and_then(|item| item.ownership.as_ref()) else {
        return Ok(None);
    };
    let Some(tenant_uid) = tenant.metadata.uid.as_deref() else {
        return Err(
            "Tenant UID is unavailable, so the operator cannot verify RustFS user ownership",
        );
    };
    let current_access_key_hash = access_key_hash(&credentials.access_key);
    if ownership.tenant_uid != tenant_uid
        || ownership.user_name != user.name
        || ownership.access_key_hash != current_access_key_hash
    {
        return Err(
            "RustFS user ownership checkpoint does not match this Tenant UID, provisioning user, or access key",
        );
    }

    let pending = ownership.pending.as_ref();
    let action = pending.map(|change| change.action);
    match ownership.state {
        ProvisioningUserOwnershipState::PendingCreate => {
            if action != Some(ProvisioningUserAction::Create) || ownership.principal_etag.is_some()
            {
                return Err("Pending RustFS user creation requires the original creation request");
            }
        }
        ProvisioningUserOwnershipState::Managed => {
            let Some(etag) = ownership
                .principal_etag
                .as_deref()
                .filter(|etag| !etag.trim().is_empty())
            else {
                return Err("Managed RustFS user has no confirmed principal revision");
            };
            // A lost reset response may leave the live revision ahead of the checkpoint.
            // Only the original conditional reset can prove the new revision in that case.
            if action == Some(ProvisioningUserAction::Create)
                || pending.is_some_and(|change| change.user_etag.as_deref() != Some(etag))
                || (action != Some(ProvisioningUserAction::ResetSecret)
                    && current.and_then(|info| info.etag.as_deref()) != Some(etag))
            {
                return Err("RustFS user no longer matches the confirmed principal revision");
            }
        }
    }
    Ok(Some(ownership.clone()))
}

fn pending_user_ownership(
    tenant: &Tenant,
    user: &ProvisioningUser,
    credentials: &UserCredentials,
) -> Result<ProvisioningUserOwnershipStatus, &'static str> {
    let Some(tenant_uid) = tenant.metadata.uid.as_deref() else {
        return Err(
            "Tenant UID is unavailable, so the operator cannot persist a RustFS user ownership checkpoint",
        );
    };
    Ok(ProvisioningUserOwnershipStatus {
        state: ProvisioningUserOwnershipState::PendingCreate,
        tenant_uid: tenant_uid.to_string(),
        user_name: user.name.clone(),
        access_key_hash: access_key_hash(&credentials.access_key),
        principal_etag: None,
        pending: None,
    })
}

async fn persist_user_ownership_checkpoints(
    run: &mut ProvisioningRun<'_>,
    checkpoints: &[ProvisioningUserStatus],
) -> Result<(), CheckpointError> {
    persist_iam_checkpoints(run, checkpoints, None).await
}

async fn persist_iam_checkpoints(
    run: &mut ProvisioningRun<'_>,
    checkpoints: &[ProvisioningUserStatus],
    policy: Option<&ProvisioningPolicyStatus>,
) -> Result<(), CheckpointError> {
    if checkpoints.is_empty() && policy.is_none() {
        return Ok(());
    }
    let api: Api<Tenant> = Api::namespaced(run.ctx.client.clone(), run.namespace);
    // Each later write uses the version returned by our previous status CAS.
    // A concurrent update then conflicts instead of silently replacing a pending request.
    let (latest, can_finalize) = if let Some(checkpoint) = &run.checkpoint {
        (checkpoint.tenant.clone(), checkpoint.can_finalize)
    } else {
        let latest = api
            .get(&run.tenant.name())
            .await
            .map_err(classify_checkpoint_kube_error)?;
        let current = latest.metadata.resource_version == run.tenant.metadata.resource_version;
        (latest, current)
    };
    let mut status = latest.status.unwrap_or_default();
    // This CAS merges completed policies, users and buckets as well as the
    // new request. The first merge must still see the entire original snapshot.
    if latest.metadata.uid != run.tenant.metadata.uid
        || latest.metadata.generation != run.tenant.metadata.generation
        || (policy.is_some() && !can_finalize)
        || (run.checkpoint.is_none() && status.provisioning != run.previous)
    {
        return Err(CheckpointError::Retry(CheckpointRetry {
            message: "Tenant identity, generation or status changed before persisting the RustFS IAM checkpoint"
                .to_string(),
            retry_after: CHECKPOINT_CONFLICT_RETRY,
        }));
    }
    let Some(resource_version) = latest.metadata.resource_version.clone() else {
        return Err(CheckpointError::Permanent {
            message: "Tenant resourceVersion is unavailable, so the operator cannot safely persist the RustFS user ownership checkpoint"
                .to_string(),
        });
    };

    let provisioning = &mut status.provisioning;
    merge_provisioning_items(&mut provisioning.policies, &run.status.policies);
    if let Some(policy) = policy {
        merge_provisioning_items(&mut provisioning.policies, std::slice::from_ref(policy));
    }
    merge_provisioning_user_items(&mut provisioning.users, &run.status.users);
    merge_provisioning_bucket_items(&mut provisioning.buckets, &run.status.buckets);
    merge_provisioning_user_items(&mut provisioning.users, checkpoints);
    provisioning.observed_generation = run.tenant.metadata.generation;
    provisioning.phase = Some(ProvisioningPhase::Pending);
    provisioning
        .policies
        .sort_by(|left, right| left.name.cmp(&right.name));
    provisioning
        .users
        .sort_by(|left, right| left.name.cmp(&right.name));
    provisioning
        .buckets
        .sort_by(|left, right| left.name.cmp(&right.name));

    let status_patch = serde_json::json!({
        "metadata": { "resourceVersion": resource_version },
        "status": status,
    });
    let updated = api
        .patch_status(
            &run.tenant.name(),
            &PatchParams::default(),
            &Patch::Merge(&status_patch),
        )
        .await
        .map_err(classify_checkpoint_kube_error)?;
    if updated
        .metadata
        .resource_version
        .as_deref()
        .is_none_or(str::is_empty)
        || updated.metadata.uid != run.tenant.metadata.uid
        || updated.metadata.generation != run.tenant.metadata.generation
    {
        return Err(CheckpointError::Retry(CheckpointRetry {
            message: "Kubernetes accepted the RustFS user ownership checkpoint but omitted resourceVersion; retrying from fresh state"
                .to_string(),
            retry_after: CHECKPOINT_TRANSIENT_RETRY,
        }));
    }
    if let Some(expected) = policy {
        let persisted = updated.status.as_ref().and_then(|status| {
            status
                .provisioning
                .policies
                .iter()
                .find(|p| p.name == expected.name)
        });
        if persisted != Some(expected) {
            return Err(CheckpointError::Permanent {
                message: "Kubernetes did not persist the expected RustFS policy request. Upgrade the Tenant CRD before the Operator.".to_owned(),
            });
        }
    }
    for checkpoint in checkpoints {
        let persisted_checkpoint = updated.status.as_ref().and_then(|status| {
            status
                .provisioning
                .users
                .iter()
                .find(|item| item.name == checkpoint.name)
        });
        if persisted_checkpoint.is_none_or(|persisted| {
            persisted.state != checkpoint.state || persisted.ownership != checkpoint.ownership
        }) {
            return Err(CheckpointError::Permanent {
                message: format!(
                    "Kubernetes accepted the RustFS user ownership checkpoint request but did not persist the expected state and ownership proof for user '{}'; ensure the Tenant CRD is upgraded before the Operator",
                    checkpoint.name
                ),
            });
        }
    }
    run.checkpoint = Some(IamCheckpoint {
        tenant: updated,
        can_finalize,
    });
    Ok(())
}

fn classify_checkpoint_kube_error(error: kube::Error) -> CheckpointError {
    match error {
        kube::Error::Api(response) if response.code == 409 => {
            CheckpointError::Retry(CheckpointRetry {
                message: "Tenant status changed while persisting the RustFS user ownership checkpoint"
                    .to_string(),
                retry_after: CHECKPOINT_CONFLICT_RETRY,
            })
        }
        kube::Error::Api(response)
            if response.code == 408 || response.code == 429 || response.code >= 500 =>
        {
            CheckpointError::Retry(CheckpointRetry {
                message: format!(
                    "Kubernetes temporarily rejected the RustFS user ownership checkpoint ({} {})",
                    response.code, response.reason
                ),
                retry_after: CHECKPOINT_TRANSIENT_RETRY,
            })
        }
        kube::Error::Api(response) if (400..500).contains(&response.code) => {
            CheckpointError::Permanent {
                message: format!(
                    "Kubernetes rejected the RustFS user ownership checkpoint ({} {})",
                    response.code, response.reason
                ),
            }
        }
        _ => CheckpointError::Retry(CheckpointRetry {
            message: "The Kubernetes result for the RustFS user ownership checkpoint is uncertain; retrying from fresh state"
                .to_string(),
            retry_after: CHECKPOINT_TRANSIENT_RETRY,
        }),
    }
}

#[cfg(test)]
fn checkpoint_error_message(error: CheckpointError) -> String {
    match error {
        CheckpointError::Permanent { message } => message,
        CheckpointError::Retry(retry) => retry.message,
    }
}

fn merge_provisioning_items(
    destination: &mut Vec<ProvisioningPolicyStatus>,
    updates: &[ProvisioningPolicyStatus],
) {
    for update in updates {
        if let Some(item) = destination.iter_mut().find(|item| item.name == update.name) {
            *item = update.clone();
        } else {
            destination.push(update.clone());
        }
    }
}

fn merge_provisioning_user_items(
    destination: &mut Vec<ProvisioningUserStatus>,
    updates: &[ProvisioningUserStatus],
) {
    for update in updates {
        if let Some(item) = destination.iter_mut().find(|item| item.name == update.name) {
            *item = update.clone();
        } else {
            destination.push(update.clone());
        }
    }
}

fn merge_provisioning_bucket_items(
    destination: &mut Vec<ProvisioningBucketStatus>,
    updates: &[ProvisioningBucketStatus],
) {
    for update in updates {
        if let Some(item) = destination.iter_mut().find(|item| item.name == update.name) {
            *item = update.clone();
        } else {
            destination.push(update.clone());
        }
    }
}

fn annotate_user_item(
    mut item: ProvisioningItemStatus,
    user: &ProvisioningUser,
    previous: Option<&ProvisioningUserStatus>,
    applied_credentials: Option<&UserCredentials>,
) -> ProvisioningUserStatus {
    match applied_credentials {
        Some(credentials) => {
            item.observed_secret_resource_version = credentials.resource_version.clone();
            item.observed_secret_name = Some(credentials.secret_name.clone());
            item.last_applied_access_key_hash = Some(access_key_hash(&credentials.access_key));
        }
        None => {
            item.observed_secret_resource_version =
                previous.and_then(|item| item.observed_secret_resource_version.clone());
            item.observed_secret_name = previous.and_then(|item| item.observed_secret_name.clone());
            item.last_applied_access_key_hash =
                previous.and_then(|item| item.last_applied_access_key_hash.clone());
        }
    }
    item.policies = user.policies.clone();
    let mut item = ProvisioningUserStatus::new(item);
    item.ownership = previous.and_then(|item| item.ownership.clone());
    item
}

fn user_access_key_changed(
    previous: Option<&ProvisioningUserStatus>,
    credentials: &UserCredentials,
) -> bool {
    let current_hash = access_key_hash(&credentials.access_key);
    previous
        .and_then(|item| item.last_applied_access_key_hash.as_deref())
        .is_some_and(|previous_hash| previous_hash != current_hash)
}

fn direct_policies_match(info: &RustfsUserInfo, user: &ProvisioningUser) -> bool {
    info.policy_names.iter().collect::<BTreeSet<_>>()
        == user.policies.iter().collect::<BTreeSet<_>>()
}

fn next_user_change(
    client: &RustfsAdminClient,
    user: &ProvisioningUser,
    credentials: &UserCredentials,
    existing: Option<&RustfsUserInfo>,
    update_credentials: bool,
) -> Result<Option<ProvisioningUserChange>, RustfsClientError> {
    use ProvisioningUserAction::{Create, ResetSecret, SetAccess};
    use RustfsClientError::ParseResponseFailed as Invalid;
    let action = match existing {
        None => Create,
        Some(_) if update_credentials => ResetSecret,
        Some(info) if direct_policies_match(info, user) => return Ok(None),
        Some(_) => SetAccess,
    };
    let user_etag = existing
        .map(|info| info.etag.clone().ok_or(Invalid))
        .transpose()?;
    let (access_etag, policies) = if action == SetAccess {
        let etag = existing
            .and_then(|info| info.access_etag.clone())
            .ok_or(Invalid)?;
        (Some(etag), user.policies.clone())
    } else {
        (None, Vec::new())
    };
    Ok(Some(ProvisioningUserChange {
        action,
        request_id: uuid::Uuid::new_v4().to_string(),
        caller_hash: client.operation_caller_hash(),
        secret_name: credentials.secret_name.clone(),
        secret_resource_version: credentials
            .resource_version
            .clone()
            .filter(|v| !v.is_empty())
            .ok_or(Invalid)?,
        user_etag,
        access_etag,
        policies,
    }))
}

fn change_matches(
    change: &ProvisioningUserChange,
    client: &RustfsAdminClient,
    user: &ProvisioningUser,
    credentials: &UserCredentials,
    current: Option<&RustfsUserInfo>,
) -> bool {
    if super::operation_request_id(&change.request_id).is_none()
        || change.caller_hash != client.operation_caller_hash()
        || change.secret_name != credentials.secret_name
        || change.secret_resource_version.is_empty()
        || Some(&change.secret_resource_version) != credentials.resource_version.as_ref()
    {
        return false;
    }
    match change.action {
        ProvisioningUserAction::Create => {
            change.user_etag.is_none() && change.access_etag.is_none() && change.policies.is_empty()
        }
        ProvisioningUserAction::ResetSecret => {
            current.is_some()
                && change.user_etag.is_some()
                && change.access_etag.is_none()
                && change.policies.is_empty()
        }
        ProvisioningUserAction::SetAccess => current.is_some_and(|info| {
            change.policies == user.policies
                && !change.policies.is_empty()
                && change.user_etag.is_some()
                && change.user_etag == info.etag
                && change.access_etag.is_some()
                && (change.access_etag == info.access_etag || direct_policies_match(info, user))
        }),
    }
}

async fn sync_user_credentials(
    client: &RustfsAdminClient,
    credentials: &UserCredentials,
    change: &ProvisioningUserChange,
) -> Result<String, RustfsClientError> {
    use RustfsClientError::ParseResponseFailed as Invalid;
    let id = super::operation_request_id(&change.request_id).ok_or(Invalid)?;
    match change.action {
        ProvisioningUserAction::Create => {
            client
                .create_user_with_id(&credentials.access_key, &credentials.secret_key, id)
                .await
        }
        ProvisioningUserAction::ResetSecret => {
            client
                .reset_user_secret_with_id(
                    &credentials.access_key,
                    &credentials.secret_key,
                    change.user_etag.as_deref().ok_or(Invalid)?,
                    id,
                )
                .await
        }
        ProvisioningUserAction::SetAccess => Err(Invalid),
    }
}

async fn apply_user_access(
    client: &RustfsAdminClient,
    credentials: &UserCredentials,
    change: &ProvisioningUserChange,
) -> Result<(), RustfsClientError> {
    use RustfsClientError::ParseResponseFailed as Invalid;
    client
        .set_user_access_with_id(
            &credentials.access_key,
            &change.policies,
            change.user_etag.as_deref().ok_or(Invalid)?,
            change.access_etag.as_deref().ok_or(Invalid)?,
            super::operation_request_id(&change.request_id).ok_or(Invalid)?,
        )
        .await
        .map(drop)
}

fn user_credentials_need_apply(
    previous: Option<&ProvisioningUserStatus>,
    credentials: &UserCredentials,
    exists: bool,
) -> bool {
    if !exists {
        return true;
    }

    let Some(resource_version) = credentials.resource_version.as_deref() else {
        return true;
    };
    let Some(previous) = previous else {
        return true;
    };
    let current_hash = access_key_hash(&credentials.access_key);

    previous.observed_secret_resource_version.as_deref() != Some(resource_version)
        || previous.observed_secret_name.as_deref() != Some(credentials.secret_name.as_str())
        || previous.last_applied_access_key_hash.as_deref() != Some(current_hash.as_str())
}

fn access_key_hash(access_key: &str) -> String {
    hash_document(access_key)
}

async fn load_user_secret(
    run: &ProvisioningRun<'_>,
    user: &ProvisioningUser,
) -> Result<UserCredentials, SpecLoadError> {
    let secret_name = user.credentials_secret_name();
    let secret: Secret = run
        .ctx
        .get(secret_name, run.namespace)
        .await
        .map_err(|error| {
            if context::is_kube_not_found(&error) {
                SpecLoadError {
                    reason: Reason::UserSecretInvalid,
                    message: format!("user Secret '{secret_name}' was not found"),
                    transient: false,
                }
            } else {
                SpecLoadError {
                    reason: Reason::UserSecretInvalid,
                    message: format!("failed to read user Secret '{secret_name}': {error}"),
                    transient: context::is_transient_kube_error(&error),
                }
            }
        })?;
    let data = secret.data.as_ref().ok_or_else(|| SpecLoadError {
        reason: Reason::UserSecretInvalid,
        message: format!("user Secret '{secret_name}' has no data"),
        transient: false,
    })?;

    let access_key = read_compatible_secret_value(
        data,
        "accesskey",
        "CONSOLE_ACCESS_KEY",
        secret_name,
        "access key",
    )
    .map_err(|message| SpecLoadError {
        reason: Reason::UserSecretInvalid,
        message,
        transient: false,
    })?;
    let secret_key = read_compatible_secret_value(
        data,
        "secretkey",
        "CONSOLE_SECRET_KEY",
        secret_name,
        "secret key",
    )
    .map_err(|message| SpecLoadError {
        reason: Reason::UserSecretInvalid,
        message,
        transient: false,
    })?;

    validate_user_access_key(&access_key).map_err(|message| SpecLoadError {
        reason: Reason::UserSecretInvalid,
        message,
        transient: false,
    })?;
    validate_user_secret_key(&secret_key).map_err(|message| SpecLoadError {
        reason: Reason::UserSecretInvalid,
        message,
        transient: false,
    })?;

    Ok(UserCredentials {
        access_key,
        secret_key,
        secret_name: secret_name.to_string(),
        resource_version: secret.metadata.resource_version,
    })
}

fn read_compatible_secret_value(
    data: &BTreeMap<String, ByteString>,
    native_key: &'static str,
    minio_key: &'static str,
    secret_name: &str,
    label: &str,
) -> Result<String, String> {
    let native = read_optional_secret_value(data, native_key, secret_name)?;
    let minio = read_optional_secret_value(data, minio_key, secret_name)?;

    match (native, minio) {
        (Some(native), Some(minio)) if native == minio => Ok(native),
        (Some(_), Some(_)) => Err(format!(
            "user Secret '{secret_name}' has conflicting {label} values"
        )),
        (Some(value), None) | (None, Some(value)) => Ok(value),
        (None, None) => Err(format!(
            "user Secret '{secret_name}' is missing '{native_key}' or '{minio_key}'"
        )),
    }
}

fn read_optional_secret_value(
    data: &BTreeMap<String, ByteString>,
    key: &'static str,
    secret_name: &str,
) -> Result<Option<String>, String> {
    let Some(raw) = data.get(key) else {
        return Ok(None);
    };
    let value = String::from_utf8(raw.0.clone())
        .map_err(|_| format!("user Secret '{secret_name}' key '{key}' must be valid UTF-8"))?;
    Ok(Some(value.trim().to_string()))
}

fn validate_user_access_key(access_key: &str) -> Result<(), String> {
    if access_key.len() < 8 {
        return Err("user access key must be at least 8 characters".to_string());
    }
    if access_key.chars().any(char::is_whitespace) {
        return Err("user access key must not contain whitespace".to_string());
    }
    if access_key.contains('=') || access_key.contains(',') {
        return Err("user access key must not contain reserved characters '=' or ','".to_string());
    }
    Ok(())
}

fn validate_user_policies(user: &ProvisioningUser) -> Result<(), String> {
    if user.policies.is_empty() {
        return Err("user must reference at least one policy".to_string());
    }
    Ok(())
}

fn validate_user_secret_key(secret_key: &str) -> Result<(), String> {
    if secret_key.len() < 8 {
        return Err("user secret key must be at least 8 characters".to_string());
    }
    Ok(())
}

async fn reconcile_tiers(run: &mut ProvisioningRun<'_>, client: &RustfsAdminClient) {
    let tiers = run.tenant.spec.tiers.clone();
    if tiers.is_empty() {
        return;
    }

    let live = match client.list_tiers().await {
        Ok(live) => live,
        Err(error) => {
            let error = SpecLoadError {
                reason: Reason::TierApplyFailed,
                message: format!("failed to list RustFS tiers: {error}"),
                transient: error.is_transient(),
            };
            for tier in &tiers {
                let previous = run.previous_tier(&tier.name).cloned();
                let mut item =
                    run.item_from_spec_error(previous.as_ref(), &tier.name, error.clone());
                if let Some(previous) = previous.as_ref() {
                    copy_tier_ownership(&mut item, previous);
                }
                run.push_tier(item);
            }
            return;
        }
    };

    for tier in &tiers {
        let credentials = load_tier_secret(run, tier).await;
        let live_tier = live.iter().find(|live| live.config.name == tier.name);
        let item = reconcile_tier(run, client, tier, live_tier, credentials).await;
        run.push_tier(item);
    }
}

async fn reconcile_tier(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    tier: &ProvisioningTier,
    live: Option<&RustfsTier>,
    credentials: Result<TierCredentials, SpecLoadError>,
) -> ProvisioningItemStatus {
    let previous = run.previous_tier(&tier.name).cloned();
    let generation = run.tenant.metadata.generation;
    if let Err(message) = validate_tier_name(&tier.name) {
        let item = run.item(
            previous.as_ref(),
            &tier.name,
            ProvisioningItemState::Failed,
            Reason::TierApplyFailed,
            message,
        );
        return finalize_tier_item(item, previous.as_ref(), None, None, generation);
    }

    let desired = tier_config(tier);
    let desired_hash = tier_config_hash(&desired);
    let credentials = match credentials {
        Ok(credentials) => credentials,
        Err(error) => {
            let item = run.item_from_spec_error(previous.as_ref(), &tier.name, error);
            return finalize_tier_item(
                item,
                previous.as_ref(),
                Some(desired_hash),
                None,
                generation,
            );
        }
    };

    let ready = |run: &ProvisioningRun<'_>, message: &str| {
        run.item(
            previous.as_ref(),
            &tier.name,
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured,
            message,
        )
    };
    let mut written_etag = None;
    let (item, applied) = match live {
        None => match client
            .add_tier(
                &desired,
                &credentials.access_key,
                &credentials.secret_key,
                tier.force,
            )
            .await
        {
            Ok(tag) => {written_etag = Some(tag); (ready(run, "RustFS tier was registered"), true)},
            Err(error) if error.is_conflict() => (
                run.item(
                    previous.as_ref(),
                    &tier.name,
                    ProvisioningItemState::Failed,
                    Reason::TierConflict,
                    format!(
                        "RustFS refused to register the tier because remote bucket '{}' prefix '{}' is in use; set force: true only if this prefix belongs to this Tenant: {error}",
                        desired.bucket, desired.prefix
                    ),
                ),
                false,
            ),
            Err(error) => (
                run.item_from_admin_error(
                    previous.as_ref(),
                    &tier.name,
                    Reason::TierApplyFailed,
                    error,
                    format!("failed to register RustFS tier '{}'", tier.name),
                ),
                false,
            ),
        },
        Some(live) => {
            let differences = tier_config_differences(&live.config, &desired);
            if !differences.is_empty() {
                (
                    run.item(
                        previous.as_ref(),
                        &tier.name,
                        ProvisioningItemState::Failed,
                        Reason::TierConflict,
                        format!(
                            "live RustFS tier differs from spec in {}; RustFS cannot change these fields of a registered tier",
                            differences.join(", ")
                        ),
                    ),
                    false,
                )
            } else if live.credential_etag.as_deref().is_none_or(str::is_empty) {
                (run.item(previous.as_ref(),&tier.name,ProvisioningItemState::Failed, Reason::TierConflict, "RustFS did not provide a tier credential revision"),false)
            } else if tier_credentials_need_apply(previous.as_ref(), &credentials, live.credential_etag.as_deref())
            {
                match client
                    .edit_tier_credentials(
                        live,
                        &credentials.access_key,
                        &credentials.secret_key,
                    )
                    .await
                {
                    Ok(tag) => {
                        written_etag=Some(tag);
                        let message = if previous
                            .as_ref()
                            .and_then(|item| item.last_applied_hash.as_ref())
                            .is_none()
                        {
                            "Existing RustFS tier matches spec and was adopted with the Secret credentials"
                        } else {
                            "RustFS tier credentials were updated from the Secret"
                        };
                        (ready(run, message), true)
                    }
                    Err(error) => (
                        run.item_from_admin_error(
                            previous.as_ref(),
                            &tier.name,
                            Reason::TierApplyFailed,
                            error,
                            format!("failed to update credentials of RustFS tier '{}'", tier.name),
                        ),
                        false,
                    ),
                }
            } else {
                (ready(run, "RustFS tier matches spec"), false)
            }
        }
    };

    let mut item = finalize_tier_item(
        item,
        previous.as_ref(),
        Some(desired_hash),
        applied.then_some(&credentials),
        generation,
    );
    if written_etag.is_some() {
        item.last_applied_credential_etag = written_etag;
    }
    item
}

fn tier_config(tier: &ProvisioningTier) -> RustfsTierConfig {
    RustfsTierConfig {
        tier_type: tier.tier_type.rustfs_type().to_string(),
        name: tier.name.clone(),
        endpoint: tier.endpoint.clone(),
        bucket: tier.bucket.clone(),
        prefix: tier.prefix.clone(),
        region: tier.region.clone(),
    }
}

fn tier_config_hash(config: &RustfsTierConfig) -> String {
    hash_document(
        &serde_json::json!([
            config.tier_type,
            config.endpoint,
            config.bucket,
            config.prefix,
            config.region,
        ])
        .to_string(),
    )
}

fn tier_config_differences(
    live: &RustfsTierConfig,
    desired: &RustfsTierConfig,
) -> Vec<&'static str> {
    [
        ("type", &live.tier_type, &desired.tier_type),
        ("endpoint", &live.endpoint, &desired.endpoint),
        ("bucket", &live.bucket, &desired.bucket),
        ("prefix", &live.prefix, &desired.prefix),
        ("region", &live.region, &desired.region),
    ]
    .into_iter()
    .filter_map(|(field, live, desired)| (live != desired).then_some(field))
    .collect()
}

/// The write ETag covers the entire tier configuration. Only the per-tier
/// credential revision can identify drift without rotating unrelated tiers.
fn tier_credentials_need_apply(
    previous: Option<&ProvisioningItemStatus>,
    credentials: &TierCredentials,
    live_etag: Option<&str>,
) -> bool {
    if previous.and_then(|item| item.last_applied_credential_etag.as_deref()) != live_etag {
        return true;
    }
    let (Some(previous), Some(resource_version)) =
        (previous, credentials.resource_version.as_deref())
    else {
        return true;
    };
    previous.observed_secret_resource_version.as_deref() != Some(resource_version)
        || previous.observed_secret_name.as_deref() != Some(credentials.secret_name.as_str())
        || previous.last_applied_access_key_hash.as_deref()
            != Some(access_key_hash(&credentials.access_key).as_str())
}

fn finalize_tier_item(
    mut item: ProvisioningItemStatus,
    previous: Option<&ProvisioningItemStatus>,
    desired_hash: Option<String>,
    applied_credentials: Option<&TierCredentials>,
    generation: Option<i64>,
) -> ProvisioningItemStatus {
    if let Some(previous) = previous {
        copy_tier_ownership(&mut item, previous);
    }
    if let Some(credentials) = applied_credentials {
        item.observed_secret_resource_version = credentials.resource_version.clone();
        item.observed_secret_name = Some(credentials.secret_name.clone());
        item.last_applied_access_key_hash = Some(access_key_hash(&credentials.access_key));
    }
    if item.state == ProvisioningItemState::Ready.as_str() {
        let changed = applied_credentials.is_some()
            || item.last_applied_hash != desired_hash
            || item.last_applied_generation.is_none();
        item.last_applied_hash = desired_hash.clone();
        if changed {
            item.last_applied_generation = generation;
        }
    }
    item.desired_hash = desired_hash;
    item
}

fn copy_tier_ownership(item: &mut ProvisioningItemStatus, previous: &ProvisioningItemStatus) {
    item.last_applied_credential_etag = previous.last_applied_credential_etag.clone();
    item.desired_hash = previous.desired_hash.clone();
    item.last_applied_hash = previous.last_applied_hash.clone();
    item.last_applied_generation = previous.last_applied_generation;
    item.observed_secret_resource_version = previous.observed_secret_resource_version.clone();
    item.observed_secret_name = previous.observed_secret_name.clone();
    item.last_applied_access_key_hash = previous.last_applied_access_key_hash.clone();
}

/// Mirrors the RustFS tier name checks; the name is also sent as an S3 XML storage class.
fn validate_tier_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("tier name must not be empty".to_string());
    }
    if !name.bytes().all(|byte| {
        byte.is_ascii_uppercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
    }) {
        return Err(format!(
            "tier name '{name}' must contain only uppercase ASCII letters, digits, '_' and '-'"
        ));
    }
    if name.eq_ignore_ascii_case("STANDARD") || name.eq_ignore_ascii_case("REDUCED_REDUNDANCY") {
        return Err(format!(
            "tier name '{name}' is a reserved storage class and cannot name a tier"
        ));
    }
    Ok(())
}

async fn load_tier_secret(
    run: &ProvisioningRun<'_>,
    tier: &ProvisioningTier,
) -> Result<TierCredentials, SpecLoadError> {
    let secret_name = tier.creds_secret.name.as_str();
    let invalid = |message: String| SpecLoadError {
        reason: Reason::TierSecretInvalid,
        message,
        transient: false,
    };
    let secret: Secret = run
        .ctx
        .get(secret_name, run.namespace)
        .await
        .map_err(|error| {
            if context::is_kube_not_found(&error) {
                invalid(format!("tier Secret '{secret_name}' was not found"))
            } else {
                SpecLoadError {
                    reason: Reason::TierSecretInvalid,
                    message: format!("failed to read tier Secret '{secret_name}': {error}"),
                    transient: context::is_transient_kube_error(&error),
                }
            }
        })?;
    let data = secret
        .data
        .as_ref()
        .ok_or_else(|| invalid(format!("tier Secret '{secret_name}' has no data")))?;

    Ok(TierCredentials {
        access_key: read_tier_secret_value(data, "accesskey", secret_name).map_err(invalid)?,
        secret_key: read_tier_secret_value(data, "secretkey", secret_name).map_err(invalid)?,
        secret_name: secret_name.to_string(),
        resource_version: secret.metadata.resource_version,
    })
}

const MIN_TIER_CREDENTIAL_LENGTH: usize = 8;

fn read_tier_secret_value(
    data: &BTreeMap<String, ByteString>,
    key: &'static str,
    secret_name: &str,
) -> Result<String, String> {
    let raw = data
        .get(key)
        .ok_or_else(|| format!("tier Secret '{secret_name}' is missing '{key}'"))?;
    let value = String::from_utf8(raw.0.clone())
        .map_err(|_| format!("tier Secret '{secret_name}' key '{key}' must be valid UTF-8"))?;
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("tier Secret '{secret_name}' key '{key}' is empty"));
    }
    if value.len() < MIN_TIER_CREDENTIAL_LENGTH {
        return Err(format!(
            "tier Secret '{secret_name}' key '{key}' must be at least {MIN_TIER_CREDENTIAL_LENGTH} characters"
        ));
    }
    Ok(value.to_string())
}

async fn reconcile_buckets(run: &mut ProvisioningRun<'_>, client: &RustfsAdminClient) {
    let buckets = run.tenant.spec.buckets.clone();
    for bucket in &buckets {
        let item = reconcile_bucket(run, client, bucket).await;
        run.push_bucket(item);
    }
}

async fn reconcile_bucket(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
) -> ProvisioningBucketStatus {
    let previous = run.previous_bucket_status(&bucket.name).cloned();
    let item = ensure_bucket(run, client, bucket).await;
    let mut status = bucket_status_with_preserved_lifecycle(item, previous.as_ref());
    status.object_lock_configuration_desired_hash = bucket
        .object_lock_configuration
        .as_ref()
        .and_then(object_lock_configuration_desired_hash);
    status.encryption_desired_hash = bucket
        .encryption
        .as_ref()
        .and_then(|spec| bucket_encryption_desired_hash(run.tenant, spec));
    if status.state != ProvisioningItemState::Ready.as_str() {
        status.lifecycle_desired_hash = bucket.lifecycle.as_ref().and_then(lifecycle_desired_hash);
        return status;
    }

    status = reconcile_bucket_versioning(run, client, bucket, previous.as_ref(), status).await;
    if status.state != ProvisioningItemState::Ready.as_str() {
        status.lifecycle_desired_hash = bucket.lifecycle.as_ref().and_then(lifecycle_desired_hash);
        return status;
    }

    status = reconcile_bucket_object_lock(run, client, bucket, previous.as_ref(), status).await;
    if status.state != ProvisioningItemState::Ready.as_str() {
        status.lifecycle_desired_hash = bucket.lifecycle.as_ref().and_then(lifecycle_desired_hash);
        return status;
    }

    let observed_object_lock = status.object_lock;
    status.item = reconcile_bucket_policy_configuration(run, client, bucket, status.item).await;
    status.object_lock = observed_object_lock;
    if status.state != ProvisioningItemState::Ready.as_str() {
        status.lifecycle_desired_hash = bucket.lifecycle.as_ref().and_then(lifecycle_desired_hash);
        return status;
    }

    status = reconcile_bucket_encryption(run, client, bucket, previous.as_ref(), status).await;
    if status.state != ProvisioningItemState::Ready.as_str() {
        status.lifecycle_desired_hash = bucket.lifecycle.as_ref().and_then(lifecycle_desired_hash);
        return status;
    }

    let mut completed =
        reconcile_bucket_lifecycle(run, client, bucket, previous.as_ref(), status.item.clone())
            .await;
    copy_bucket_control_status(&mut completed, &status);
    completed
}

async fn ensure_bucket(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
) -> ProvisioningItemStatus {
    let previous = run.previous_bucket(&bucket.name).cloned();
    if let Err(message) = validate_bucket_name(&bucket.name) {
        let item = run.item(
            previous.as_ref(),
            &bucket.name,
            ProvisioningItemState::Failed,
            Reason::BucketCreateFailed,
            message,
        );
        return annotate_bucket_item(item, bucket);
    }

    if let Err((reason, message)) = validate_bucket_configuration(bucket) {
        let item = run.item(
            previous.as_ref(),
            &bucket.name,
            ProvisioningItemState::Failed,
            reason,
            message,
        );
        return annotate_bucket_item(item, bucket);
    }

    if bucket.has_custom_policy() && bucket.has_non_private_anonymous_access() {
        let item = run.item(
            previous.as_ref(),
            &bucket.name,
            ProvisioningItemState::Failed,
            Reason::BucketPolicyConflict,
            "bucket policy and non-private anonymous access are mutually exclusive",
        );
        return annotate_bucket_item(item, bucket);
    }

    // RustFS takes the bucket's exclusive locks before it finds an existing
    // bucket, so a repeated CreateBucket times out with 503 while objects are written.
    if matches!(client.bucket_exists(&bucket.name).await, Ok(true)) {
        return annotate_bucket_item(
            run.item(
                previous.as_ref(),
                &bucket.name,
                ProvisioningItemState::Ready,
                Reason::ProvisioningConfigured,
                "RustFS bucket already exists",
            ),
            bucket,
        );
    }

    let create_result = match client
        .create_bucket(
            &bucket.name,
            bucket.region.as_deref(),
            bucket.object_lock_enabled(),
        )
        .await
    {
        Ok(result) => result,
        Err(error) => {
            let item = run.item_from_admin_error(
                previous.as_ref(),
                &bucket.name,
                Reason::BucketCreateFailed,
                error,
                "failed to create RustFS bucket",
            );
            return annotate_bucket_item(item, bucket);
        }
    };

    let created_message = match create_result {
        CreateBucketResult::Created => {
            if bucket.object_lock_enabled() {
                "RustFS bucket was created with object lock enabled"
            } else {
                "RustFS bucket was created"
            }
        }
        CreateBucketResult::AlreadyExists | CreateBucketResult::AlreadyOwnedByYou => {
            "RustFS bucket already exists"
        }
    };

    annotate_bucket_item(
        run.item(
            previous.as_ref(),
            &bucket.name,
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured,
            created_message,
        ),
        bucket,
    )
}

async fn reconcile_bucket_versioning(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
    previous: Option<&ProvisioningBucketStatus>,
    mut status: ProvisioningBucketStatus,
) -> ProvisioningBucketStatus {
    let desired = if bucket.object_lock_enabled() {
        Some(BucketVersioningUpdate::Enabled)
    } else {
        bucket.versioning.map(|enabled| {
            if enabled {
                BucketVersioningUpdate::Enabled
            } else {
                BucketVersioningUpdate::Suspended
            }
        })
    };
    let Some(desired) = desired else {
        status.versioning = None;
        return status;
    };

    let live = match client.get_bucket_versioning(&bucket.name).await {
        Ok(live) => live,
        Err(error) => {
            status.item = bucket_item_from_admin_error(
                run,
                previous,
                &status.item,
                Reason::BucketVersioningApplyFailed,
                error,
                "failed to read RustFS bucket versioning",
            );
            return status;
        }
    };
    status.versioning = Some(versioning_status(live));

    if desired == BucketVersioningUpdate::Suspended && live == BucketVersioningState::Enabled {
        match client
            .get_bucket_object_lock_configuration(&bucket.name)
            .await
        {
            Ok(Some(_)) => {
                status.item = replace_bucket_item_state(
                    run,
                    previous,
                    &status.item,
                    ProvisioningItemState::Failed,
                    Reason::BucketVersioningConflict,
                    "Object Lock is enabled on the bucket; versioning cannot be suspended",
                );
                return status;
            }
            Ok(None) => {}
            Err(error) => {
                status.item = bucket_item_from_admin_error(
                    run,
                    previous,
                    &status.item,
                    Reason::BucketVersioningApplyFailed,
                    error,
                    "failed to verify Object Lock before suspending bucket versioning",
                );
                return status;
            }
        }
    }

    let desired_state = BucketVersioningState::from(desired);
    let matches = live == desired_state
        || (desired == BucketVersioningUpdate::Suspended
            && live == BucketVersioningState::Unversioned);
    if matches {
        status.item.message = Some(append_bucket_message(
            &status.item,
            "RustFS bucket versioning matches spec",
        ));
        return status;
    }

    if let Err(error) = client.put_bucket_versioning(&bucket.name, desired).await {
        status.item = bucket_item_from_admin_error(
            run,
            previous,
            &status.item,
            Reason::BucketVersioningApplyFailed,
            error,
            "failed to apply RustFS bucket versioning",
        );
        return status;
    }

    let verified = match client.get_bucket_versioning(&bucket.name).await {
        Ok(verified) => verified,
        Err(error) => {
            status.item = bucket_item_from_admin_error(
                run,
                previous,
                &status.item,
                Reason::BucketVersioningApplyFailed,
                error,
                "failed to verify RustFS bucket versioning after update",
            );
            return status;
        }
    };
    if verified != desired_state {
        status.item = replace_bucket_item_state(
            run,
            previous,
            &status.item,
            ProvisioningItemState::Failed,
            Reason::BucketVersioningApplyFailed,
            "RustFS bucket versioning did not match spec after update",
        );
        status.versioning = Some(versioning_status(verified));
        return status;
    }

    let applied = versioning_status(desired_state);
    status.versioning = Some(applied);
    status.item.message = Some(append_bucket_message(
        &status.item,
        "RustFS bucket versioning was applied",
    ));
    status
}

async fn reconcile_bucket_object_lock(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
    previous: Option<&ProvisioningBucketStatus>,
    mut status: ProvisioningBucketStatus,
) -> ProvisioningBucketStatus {
    if bucket.object_lock.is_none() && bucket.object_lock_configuration.is_none() {
        return status;
    }

    let live = match client
        .get_bucket_object_lock_configuration(&bucket.name)
        .await
    {
        Ok(live) => live,
        Err(error) => {
            status.item = bucket_item_from_admin_error(
                run,
                previous,
                &status.item,
                Reason::BucketObjectLockApplyFailed,
                error,
                "failed to read RustFS bucket Object Lock configuration",
            );
            return status;
        }
    };
    status.object_lock = Some(live.is_some());

    if bucket.object_lock == Some(false) {
        if live.is_some() {
            status.item = replace_bucket_item_state(
                run,
                previous,
                &status.item,
                ProvisioningItemState::Failed,
                Reason::BucketObjectLockConflict,
                "Object Lock is enabled on the bucket and cannot be disabled",
            );
        } else {
            status.item.message = Some(append_bucket_message(
                &status.item,
                "RustFS bucket Object Lock is disabled",
            ));
        }
        return status;
    }

    let explicit_configuration = match bucket.object_lock_configuration.as_ref() {
        Some(spec) => match object_lock_configuration(spec) {
            Ok(configuration) => Some(configuration),
            Err(message) => {
                status.item = replace_bucket_item_state(
                    run,
                    previous,
                    &status.item,
                    ProvisioningItemState::Failed,
                    Reason::BucketObjectLockApplyFailed,
                    message,
                );
                return status;
            }
        },
        None => None,
    };

    if explicit_configuration.is_none() {
        if live.is_some() {
            status.item.message = Some(append_bucket_message(
                &status.item,
                "RustFS bucket Object Lock is enabled",
            ));
            return status;
        }
        let desired = AdminObjectLockConfiguration::enabled_without_default_retention();
        return apply_bucket_object_lock_configuration(
            run, client, bucket, previous, status, &desired, false,
        )
        .await;
    }

    let Some(desired) = explicit_configuration else {
        return status;
    };
    let desired_hash = hash_document(&desired.to_xml());
    status.object_lock_configuration_desired_hash = Some(desired_hash.clone());
    let live_hash = live
        .as_ref()
        .map(|configuration| hash_document(&configuration.to_xml()));
    let action = object_lock_configuration_reconcile_action(
        previous.and_then(|item| item.object_lock_configuration_last_applied_hash.as_deref()),
        live_hash.as_deref(),
        &desired_hash,
        live.as_ref()
            .is_some_and(|configuration| configuration.default_retention.is_none())
            && desired.default_retention.is_some(),
    );
    match action {
        ObjectLockConfigurationReconcileAction::Ready(message) => {
            status.object_lock_configuration_last_applied_hash = Some(desired_hash);
            status.item.message = Some(append_bucket_message(&status.item, message));
            status
        }
        ObjectLockConfigurationReconcileAction::Apply => {
            apply_bucket_object_lock_configuration(
                run, client, bucket, previous, status, &desired, true,
            )
            .await
        }
        ObjectLockConfigurationReconcileAction::Failed(message) => {
            status.item = replace_bucket_item_state(
                run,
                previous,
                &status.item,
                ProvisioningItemState::Failed,
                Reason::BucketObjectLockConfigurationConflict,
                message,
            );
            status
        }
    }
}

async fn apply_bucket_object_lock_configuration(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
    previous: Option<&ProvisioningBucketStatus>,
    mut status: ProvisioningBucketStatus,
    desired: &AdminObjectLockConfiguration,
    owned_configuration: bool,
) -> ProvisioningBucketStatus {
    if let Err(error) = client
        .put_bucket_object_lock_configuration(&bucket.name, desired)
        .await
    {
        status.item = bucket_item_from_admin_error(
            run,
            previous,
            &status.item,
            Reason::BucketObjectLockApplyFailed,
            error,
            "failed to apply RustFS bucket Object Lock configuration",
        );
        return status;
    }

    let verified = match client
        .get_bucket_object_lock_configuration(&bucket.name)
        .await
    {
        Ok(Some(verified)) => verified,
        Ok(None) => {
            status.item = replace_bucket_item_state(
                run,
                previous,
                &status.item,
                ProvisioningItemState::Failed,
                Reason::BucketObjectLockApplyFailed,
                "RustFS bucket Object Lock was not enabled after update",
            );
            status.object_lock = Some(false);
            return status;
        }
        Err(error) => {
            status.item = bucket_item_from_admin_error(
                run,
                previous,
                &status.item,
                Reason::BucketObjectLockApplyFailed,
                error,
                "failed to verify RustFS bucket Object Lock configuration after update",
            );
            return status;
        }
    };
    if &verified != desired {
        status.item = replace_bucket_item_state(
            run,
            previous,
            &status.item,
            ProvisioningItemState::Failed,
            Reason::BucketObjectLockApplyFailed,
            "RustFS bucket Object Lock configuration did not match spec after update",
        );
        status.object_lock = Some(true);
        return status;
    }

    status.object_lock = Some(true);
    if owned_configuration {
        status.object_lock_configuration_last_applied_hash = Some(hash_document(&desired.to_xml()));
    }
    status.item.message = Some(append_bucket_message(
        &status.item,
        "RustFS bucket Object Lock configuration was applied",
    ));
    status
}

async fn reconcile_bucket_policy_configuration(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
    base_item: ProvisioningItemStatus,
) -> ProvisioningItemStatus {
    let previous = run.previous_bucket(&bucket.name).cloned();
    let created_message = base_item
        .message
        .as_deref()
        .unwrap_or("RustFS bucket exists");

    if bucket.policy.is_none()
        && bucket
            .anonymous
            .as_ref()
            .is_some_and(BucketAnonymousAccess::is_private)
    {
        return reconcile_private_bucket_policy(
            run,
            client,
            bucket,
            previous.as_ref(),
            created_message,
        )
        .await;
    }

    let Some(desired) = desired_bucket_policy(run, bucket).await else {
        let mut item = run.item(
            previous.as_ref(),
            &bucket.name,
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured,
            created_message,
        );
        item.last_applied_hash = previous
            .as_ref()
            .and_then(|item| item.last_applied_hash.clone());
        item.last_applied_generation = previous
            .as_ref()
            .and_then(|item| item.last_applied_generation);
        return annotate_bucket_item(item, bucket);
    };
    let desired = match desired {
        Ok(document) => document,
        Err(error) => {
            return annotate_bucket_item(
                run.item_from_spec_error(previous.as_ref(), &bucket.name, error),
                bucket,
            );
        }
    };

    sync_bucket_policy(
        run,
        client,
        bucket,
        previous.as_ref(),
        &desired,
        created_message,
    )
    .await
}

fn validate_bucket_configuration(bucket: &ProvisioningBucket) -> Result<(), (Reason, String)> {
    if bucket.object_lock_configuration.is_some() && bucket.object_lock != Some(true) {
        return Err((
            Reason::BucketObjectLockApplyFailed,
            "objectLockConfiguration requires objectLock: true".to_string(),
        ));
    }
    if bucket.versioning == Some(false) && bucket.object_lock_enabled() {
        return Err((
            Reason::BucketVersioningConflict,
            "versioning cannot be disabled when Object Lock is enabled".to_string(),
        ));
    }
    if let Some(spec) = bucket.object_lock_configuration.as_ref()
        && let Err(message) = object_lock_configuration(spec)
    {
        return Err((Reason::BucketObjectLockApplyFailed, message));
    }
    if let Some(spec) = bucket.lifecycle.as_ref()
        && let Err(message) = lifecycle_configuration(spec)
    {
        return Err((Reason::BucketLifecycleApplyFailed, message));
    }
    if let Some(spec) = bucket.encryption.as_ref()
        && let Err(message) = bucket_encryption_configuration(spec)
    {
        return Err((Reason::BucketEncryptionApplyFailed, message));
    }
    Ok(())
}

fn object_lock_configuration(
    spec: &crate::types::v1alpha1::provisioning::BucketObjectLockConfiguration,
) -> Result<AdminObjectLockConfiguration, String> {
    match spec.state() {
        BucketObjectLockConfigurationState::Absent => {
            if spec.mode.is_some() || spec.days.is_some() {
                return Err(
                    "Absent object lock configuration must not contain mode or days".to_string(),
                );
            }
            Ok(AdminObjectLockConfiguration::enabled_without_default_retention())
        }
        BucketObjectLockConfigurationState::Present => {
            let mode = match spec.mode {
                Some(BucketObjectLockRetentionMode::Governance) => {
                    AdminObjectLockRetentionMode::Governance
                }
                Some(BucketObjectLockRetentionMode::Compliance) => {
                    AdminObjectLockRetentionMode::Compliance
                }
                None => {
                    return Err("Present object lock configuration must contain a mode".to_string());
                }
            };
            let Some(days) = spec.days else {
                return Err(
                    "Present object lock configuration must contain retention days".to_string(),
                );
            };
            if days <= 0 || days > MAX_BUCKET_OBJECT_LOCK_RETENTION_DAYS as i32 {
                return Err(format!(
                    "object lock retention days must be between 1 and {MAX_BUCKET_OBJECT_LOCK_RETENTION_DAYS}"
                ));
            }
            Ok(AdminObjectLockConfiguration {
                default_retention: Some(AdminObjectLockDefaultRetention {
                    mode,
                    period: AdminObjectLockRetentionPeriod::Days(days),
                }),
            })
        }
    }
}

fn object_lock_configuration_desired_hash(
    spec: &crate::types::v1alpha1::provisioning::BucketObjectLockConfiguration,
) -> Option<String> {
    object_lock_configuration(spec)
        .ok()
        .map(|configuration| hash_document(&configuration.to_xml()))
}

fn object_lock_configuration_reconcile_action(
    last_applied_hash: Option<&str>,
    live_hash: Option<&str>,
    desired_hash: &str,
    may_initialize_default_retention: bool,
) -> ObjectLockConfigurationReconcileAction {
    match (last_applied_hash, live_hash) {
        (_, Some(live)) if live == desired_hash => ObjectLockConfigurationReconcileAction::Ready(
            "RustFS bucket Object Lock configuration matches spec",
        ),
        (_, None) => ObjectLockConfigurationReconcileAction::Apply,
        (Some(last), Some(live)) if last == live => ObjectLockConfigurationReconcileAction::Apply,
        (None, Some(_)) if may_initialize_default_retention => {
            ObjectLockConfigurationReconcileAction::Apply
        }
        (None, Some(_)) => ObjectLockConfigurationReconcileAction::Failed(
            "Live RustFS bucket Object Lock configuration is not owned by this status; refusing to replace it",
        ),
        (Some(_), Some(_)) => ObjectLockConfigurationReconcileAction::Failed(
            "Live RustFS bucket Object Lock configuration changed since the operator last applied it",
        ),
    }
}

fn versioning_status(state: BucketVersioningState) -> BucketVersioningStatus {
    match state {
        BucketVersioningState::Unversioned => BucketVersioningStatus::Unversioned,
        BucketVersioningState::Enabled => BucketVersioningStatus::Enabled,
        BucketVersioningState::Suspended => BucketVersioningStatus::Suspended,
    }
}

fn copy_bucket_control_status(
    target: &mut ProvisioningBucketStatus,
    source: &ProvisioningBucketStatus,
) {
    target.versioning = source.versioning;
    target.object_lock_configuration_desired_hash =
        source.object_lock_configuration_desired_hash.clone();
    target.object_lock_configuration_last_applied_hash =
        source.object_lock_configuration_last_applied_hash.clone();
    target.encryption_desired_hash = source.encryption_desired_hash.clone();
    target.encryption_last_applied_hash = source.encryption_last_applied_hash.clone();
}

async fn reconcile_bucket_encryption(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
    previous: Option<&ProvisioningBucketStatus>,
    mut status: ProvisioningBucketStatus,
) -> ProvisioningBucketStatus {
    let Some(spec) = bucket.encryption.as_ref() else {
        return status;
    };
    let desired = match bucket_encryption_configuration(spec)
        .and_then(|desired| resolve_bucket_encryption(run.tenant, desired))
    {
        Ok(desired) => desired,
        Err(message) => {
            status.item = replace_bucket_item_state(
                run,
                previous,
                &status.item,
                ProvisioningItemState::Failed,
                Reason::BucketEncryptionApplyFailed,
                message,
            );
            return status;
        }
    };
    if desired
        .as_ref()
        .is_some_and(|desired| desired.algorithm == AdminEncryptionAlgorithm::Aes256)
        && let Err(error) = check_sse_s3_provider(run).await
    {
        let mut item = run.item_from_spec_error(previous, &status.item.name, error);
        copy_bucket_configuration_status(&mut item, &status.item);
        status.item = item;
        return status;
    }

    let live = match client.get_bucket_encryption(&bucket.name).await {
        Ok(live) => live,
        Err(error) => {
            status.item = bucket_item_from_admin_error(
                run,
                previous,
                &status.item,
                Reason::BucketEncryptionApplyFailed,
                error,
                "failed to read RustFS bucket encryption",
            );
            return status;
        }
    };
    let live_hash = live
        .as_ref()
        .map(|configuration| hash_document(&configuration.to_xml()));
    let last_applied_hash = previous.and_then(|item| item.encryption_last_applied_hash.as_deref());

    let Some(desired) = desired else {
        status.encryption_desired_hash = None;
        let Some(live_hash) = live_hash else {
            status.encryption_last_applied_hash = None;
            status.item.message = Some(append_bucket_message(
                &status.item,
                "RustFS bucket encryption is absent",
            ));
            return status;
        };
        if last_applied_hash != Some(live_hash.as_str()) {
            status.item = replace_bucket_item_state(
                run,
                previous,
                &status.item,
                ProvisioningItemState::Failed,
                Reason::BucketEncryptionConflict,
                bucket_encryption_conflict_message(last_applied_hash, "delete"),
            );
            return status;
        }
        if let Err(error) = client.delete_bucket_encryption(&bucket.name).await {
            status.item = bucket_item_from_admin_error(
                run,
                previous,
                &status.item,
                Reason::BucketEncryptionApplyFailed,
                error,
                "failed to remove RustFS bucket encryption",
            );
            return status;
        }
        status.encryption_last_applied_hash = None;
        status.item.message = Some(append_bucket_message(
            &status.item,
            "RustFS bucket encryption was removed",
        ));
        return status;
    };

    if live.as_ref() == Some(&desired) {
        status.encryption_last_applied_hash = live_hash;
        status.item.message = Some(append_bucket_message(
            &status.item,
            "RustFS bucket encryption matches spec",
        ));
        return status;
    }
    if let Some(live_hash) = live_hash.as_deref()
        && last_applied_hash != Some(live_hash)
    {
        status.item = replace_bucket_item_state(
            run,
            previous,
            &status.item,
            ProvisioningItemState::Failed,
            Reason::BucketEncryptionConflict,
            bucket_encryption_conflict_message(last_applied_hash, "replace"),
        );
        return status;
    }

    if let Err(error) = client.put_bucket_encryption(&bucket.name, &desired).await {
        status.item = bucket_item_from_admin_error(
            run,
            previous,
            &status.item,
            Reason::BucketEncryptionApplyFailed,
            error,
            "failed to apply RustFS bucket encryption",
        );
        return status;
    }
    let verified = match client.get_bucket_encryption(&bucket.name).await {
        Ok(Some(verified)) if verified == desired => verified,
        Ok(_) => {
            status.item = replace_bucket_item_state(
                run,
                previous,
                &status.item,
                ProvisioningItemState::Failed,
                Reason::BucketEncryptionApplyFailed,
                "RustFS bucket encryption did not match spec after update",
            );
            return status;
        }
        Err(error) => {
            status.item = bucket_item_from_admin_error(
                run,
                previous,
                &status.item,
                Reason::BucketEncryptionApplyFailed,
                error,
                "failed to verify RustFS bucket encryption after update",
            );
            return status;
        }
    };
    status.encryption_last_applied_hash = Some(hash_document(&verified.to_xml()));
    status.item.message = Some(append_bucket_message(
        &status.item,
        "RustFS bucket encryption was applied",
    ));
    status
}

fn bucket_encryption_conflict_message(last_applied_hash: Option<&str>, action: &str) -> String {
    if last_applied_hash.is_some() {
        format!(
            "Live RustFS bucket encryption changed since the operator last applied it; refusing to {action} it"
        )
    } else {
        format!(
            "Live RustFS bucket encryption is not owned by this status; refusing to {action} it"
        )
    }
}

/// `Ok(None)` is a valid `Absent` spec.
fn bucket_encryption_configuration(
    spec: &BucketEncryptionSpec,
) -> Result<Option<AdminEncryptionConfiguration>, String> {
    match spec.state() {
        BucketEncryptionState::Absent => {
            if spec.mode.is_some() || spec.kms_key_id.is_some() {
                return Err(
                    "Absent bucket encryption must not contain mode or kmsKeyId".to_string()
                );
            }
            Ok(None)
        }
        BucketEncryptionState::Present => {
            let algorithm = match spec.mode {
                Some(BucketEncryptionMode::SseS3) => AdminEncryptionAlgorithm::Aes256,
                Some(BucketEncryptionMode::SseKms) => AdminEncryptionAlgorithm::AwsKms,
                None => return Err("Present bucket encryption must contain a mode".to_string()),
            };
            if let Some(key_id) = spec.kms_key_id.as_deref() {
                if algorithm != AdminEncryptionAlgorithm::AwsKms {
                    return Err("bucket encryption kmsKeyId requires mode SSE-KMS".to_string());
                }
                if !is_valid_kms_key_id(key_id) {
                    return Err(format!(
                        "bucket encryption kmsKeyId must contain between 1 and {MAX_BUCKET_ENCRYPTION_KMS_KEY_ID_LENGTH} characters from [A-Za-z0-9._:/+=@-]"
                    ));
                }
            }
            Ok(Some(AdminEncryptionConfiguration {
                algorithm,
                kms_master_key_id: spec.kms_key_id.clone(),
                bucket_key_enabled: false,
            }))
        }
    }
}

fn is_valid_kms_key_id(key_id: &str) -> bool {
    !key_id.is_empty()
        && key_id.len() <= MAX_BUCKET_ENCRYPTION_KMS_KEY_ID_LENGTH as usize
        && key_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:/+=@-".contains(&byte))
}

/// SSE-KMS requires Tenant KMS. Without `kmsKeyId` it names the Tenant's `defaultKeyId`, the key
/// RustFS records for such a request, so a changed default key is a spec change.
fn resolve_bucket_encryption(
    tenant: &Tenant,
    desired: Option<AdminEncryptionConfiguration>,
) -> Result<Option<AdminEncryptionConfiguration>, String> {
    let Some(mut desired) = desired else {
        return Ok(None);
    };
    if desired.algorithm != AdminEncryptionAlgorithm::AwsKms {
        return Ok(Some(desired));
    }
    let Some(encryption) = tenant
        .spec
        .encryption
        .as_ref()
        .filter(|encryption| encryption.enabled)
    else {
        return Err(
            "SSE-KMS bucket encryption requires spec.encryption.enabled on the Tenant".to_string(),
        );
    };
    if desired.kms_master_key_id.is_none() {
        let Some(default_key_id) = encryption
            .default_key_id
            .as_deref()
            .filter(|key_id| !key_id.is_empty())
        else {
            return Err(
                "SSE-KMS bucket encryption without kmsKeyId requires spec.encryption.defaultKeyId on the Tenant"
                    .to_string(),
            );
        };
        if !is_valid_kms_key_id(default_key_id) {
            return Err(format!(
                "Tenant spec.encryption.defaultKeyId must contain between 1 and {MAX_BUCKET_ENCRYPTION_KMS_KEY_ID_LENGTH} characters from [A-Za-z0-9._:/+=@-] to be used as a bucket default"
            ));
        }
        desired.kms_master_key_id = Some(default_key_id.to_string());
    }
    Ok(Some(desired))
}

/// Without Tenant KMS, RustFS encrypts SSE-S3 objects with `RUSTFS_SSE_S3_MASTER_KEY` and
/// rejects every upload under an SSE-S3 bucket default when that key is missing or invalid.
async fn check_sse_s3_provider(run: &ProvisioningRun<'_>) -> Result<(), SpecLoadError> {
    if run
        .tenant
        .spec
        .encryption
        .as_ref()
        .is_some_and(|encryption| encryption.enabled)
    {
        return Ok(());
    }
    let invalid = |message: String| SpecLoadError {
        reason: Reason::BucketEncryptionApplyFailed,
        message,
        transient: false,
    };
    let Some(env) = run
        .tenant
        .spec
        .env
        .iter()
        .find(|env| env.name == SSE_S3_MASTER_KEY_ENV)
    else {
        return Err(invalid(format!(
            "SSE-S3 bucket encryption requires spec.encryption.enabled or {SSE_S3_MASTER_KEY_ENV} in spec.env on the Tenant"
        )));
    };
    let value = match (env.value.as_deref(), env.value_from.as_ref()) {
        (Some(value), None) => value.to_string(),
        (
            None,
            Some(EnvVarSource {
                secret_key_ref: Some(selector),
                ..
            }),
        ) => read_sse_s3_master_key_secret(run, &selector.name, &selector.key).await?,
        _ => {
            return Err(invalid(format!(
                "{SSE_S3_MASTER_KEY_ENV} in spec.env must be set by value or from a Secret key"
            )));
        }
    };
    match base64::engine::general_purpose::STANDARD.decode(value.trim()) {
        Ok(key) if key.len() == 32 => Ok(()),
        _ => Err(invalid(format!(
            "{SSE_S3_MASTER_KEY_ENV} must be a base64-encoded 32-byte key for SSE-S3 bucket encryption"
        ))),
    }
}

async fn read_sse_s3_master_key_secret(
    run: &ProvisioningRun<'_>,
    secret_name: &str,
    key: &str,
) -> Result<String, SpecLoadError> {
    let invalid = |message: String| SpecLoadError {
        reason: Reason::BucketEncryptionApplyFailed,
        message,
        transient: false,
    };
    let secret: Secret = run
        .ctx
        .get(secret_name, run.namespace)
        .await
        .map_err(|error| {
            if context::is_kube_not_found(&error) {
                invalid(format!(
                    "{SSE_S3_MASTER_KEY_ENV} Secret '{secret_name}' was not found"
                ))
            } else {
                SpecLoadError {
                    reason: Reason::BucketEncryptionApplyFailed,
                    message: format!(
                        "failed to read {SSE_S3_MASTER_KEY_ENV} Secret '{secret_name}': {error}"
                    ),
                    transient: context::is_transient_kube_error(&error),
                }
            }
        })?;
    let raw = secret
        .data
        .as_ref()
        .and_then(|data| data.get(key))
        .ok_or_else(|| {
            invalid(format!(
                "{SSE_S3_MASTER_KEY_ENV} Secret '{secret_name}' has no key '{key}'"
            ))
        })?;
    String::from_utf8(raw.0.clone()).map_err(|_| {
        invalid(format!(
            "{SSE_S3_MASTER_KEY_ENV} Secret '{secret_name}' key '{key}' must be valid UTF-8"
        ))
    })
}

fn bucket_encryption_desired_hash(tenant: &Tenant, spec: &BucketEncryptionSpec) -> Option<String> {
    bucket_encryption_configuration(spec)
        .and_then(|desired| resolve_bucket_encryption(tenant, desired))
        .ok()
        .flatten()
        .map(|configuration| hash_document(&configuration.to_xml()))
}

async fn reconcile_bucket_lifecycle(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
    previous: Option<&ProvisioningBucketStatus>,
    base_item: ProvisioningItemStatus,
) -> ProvisioningBucketStatus {
    let Some(spec) = bucket.lifecycle.as_ref() else {
        let mut status = bucket_status_with_preserved_lifecycle(base_item, previous);
        status.lifecycle_desired_hash = None;
        return status;
    };

    let desired = match lifecycle_configuration(spec) {
        Ok(configuration) => configuration,
        Err(message) => {
            let item = replace_bucket_item_state(
                run,
                previous,
                &base_item,
                ProvisioningItemState::Failed,
                Reason::BucketLifecycleApplyFailed,
                message,
            );
            let mut status = bucket_status_with_preserved_lifecycle(item, previous);
            status.lifecycle_desired_hash = None;
            return status;
        }
    };
    let desired_document = desired.as_ref().map(AdminLifecycleConfiguration::to_xml);
    let desired_hash = match desired_document.as_deref() {
        Some(document) => match canonicalize_bucket_lifecycle_xml(document) {
            Ok(document) => Some(hash_document(&document)),
            Err(error) => {
                let item = replace_bucket_item_state(
                    run,
                    previous,
                    &base_item,
                    ProvisioningItemState::Failed,
                    Reason::BucketLifecycleApplyFailed,
                    format!("failed to encode RustFS bucket lifecycle configuration: {error}"),
                );
                return bucket_status_with_preserved_lifecycle(item, previous);
            }
        },
        None => None,
    };

    let live_document = match client
        .get_bucket_lifecycle_configuration(&bucket.name)
        .await
    {
        Ok(document) => document,
        Err(error) => {
            let item = bucket_item_from_admin_error(
                run,
                previous,
                &base_item,
                Reason::BucketLifecycleApplyFailed,
                error,
                "failed to read RustFS bucket lifecycle configuration",
            );
            return finalize_bucket_lifecycle_status(item, previous, desired_hash, false);
        }
    };
    let live_hash = match live_document.as_deref() {
        Some(document) => match canonicalize_bucket_lifecycle_xml(document) {
            Ok(document) => Some(hash_document(&document)),
            Err(error) => {
                let item = bucket_item_from_admin_error(
                    run,
                    previous,
                    &base_item,
                    Reason::BucketLifecycleApplyFailed,
                    error,
                    "failed to normalize live RustFS bucket lifecycle configuration",
                );
                return finalize_bucket_lifecycle_status(item, previous, desired_hash, false);
            }
        },
        None => None,
    };

    let action = lifecycle_reconcile_action(
        previous.and_then(|item| item.lifecycle_last_applied_hash.as_deref()),
        live_hash.as_deref(),
        desired_hash.as_deref(),
    );
    let (item, applied) = match action {
        LifecycleReconcileAction::Ready(message) => (
            replace_bucket_item_state(
                run,
                previous,
                &base_item,
                ProvisioningItemState::Ready,
                Reason::ProvisioningConfigured,
                append_bucket_message(&base_item, message),
            ),
            true,
        ),
        LifecycleReconcileAction::Apply => {
            if let Some(configuration) = desired.as_ref() {
                if let Some(waiting) =
                    lifecycle_tiers_pending(run, client, previous, &base_item, configuration).await
                {
                    return finalize_bucket_lifecycle_status(
                        waiting,
                        previous,
                        desired_hash,
                        false,
                    );
                }
                match client
                    .put_bucket_lifecycle_configuration(&bucket.name, configuration)
                    .await
                {
                    Ok(()) => (
                        replace_bucket_item_state(
                            run,
                            previous,
                            &base_item,
                            ProvisioningItemState::Ready,
                            Reason::ProvisioningConfigured,
                            append_bucket_message(
                                &base_item,
                                "RustFS bucket lifecycle configuration was applied",
                            ),
                        ),
                        true,
                    ),
                    Err(error) => (
                        bucket_item_from_admin_error(
                            run,
                            previous,
                            &base_item,
                            Reason::BucketLifecycleApplyFailed,
                            error,
                            "failed to apply RustFS bucket lifecycle configuration",
                        ),
                        false,
                    ),
                }
            } else {
                (
                    replace_bucket_item_state(
                        run,
                        previous,
                        &base_item,
                        ProvisioningItemState::Failed,
                        Reason::BucketLifecycleApplyFailed,
                        "bucket lifecycle apply action is missing a desired configuration",
                    ),
                    false,
                )
            }
        }
        LifecycleReconcileAction::Delete => {
            match client
                .delete_bucket_lifecycle_configuration(&bucket.name)
                .await
            {
                Ok(()) => (
                    replace_bucket_item_state(
                        run,
                        previous,
                        &base_item,
                        ProvisioningItemState::Ready,
                        Reason::ProvisioningConfigured,
                        append_bucket_message(
                            &base_item,
                            "RustFS bucket lifecycle configuration was removed",
                        ),
                    ),
                    true,
                ),
                Err(error) => (
                    bucket_item_from_admin_error(
                        run,
                        previous,
                        &base_item,
                        Reason::BucketLifecycleApplyFailed,
                        error,
                        "failed to remove RustFS bucket lifecycle configuration",
                    ),
                    false,
                ),
            }
        }
        LifecycleReconcileAction::Failed(message) => (
            replace_bucket_item_state(
                run,
                previous,
                &base_item,
                ProvisioningItemState::Failed,
                Reason::BucketLifecycleConflict,
                message,
            ),
            false,
        ),
    };

    finalize_bucket_lifecycle_status(item, previous, desired_hash, applied)
}

/// Transition rules name tiers that are registered outside the operator, often after the
/// Tenant is provisioned. RustFS rejects a lifecycle that references an unknown tier with a
/// generic 400, which would leave the bucket `Failed` until the spec changes, so a missing tier
/// is reported as `Pending` and retried instead.
/// A referenced tier declared in `spec.tiers` must also be `Ready` in the current run; its
/// failure or pending state is propagated to the bucket before any lifecycle write.
async fn lifecycle_tiers_pending(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    previous: Option<&ProvisioningBucketStatus>,
    base_item: &ProvisioningItemStatus,
    configuration: &AdminLifecycleConfiguration,
) -> Option<ProvisioningItemStatus> {
    let referenced = configuration
        .rules
        .iter()
        .flat_map(|rule| {
            rule.transition
                .iter()
                .map(|transition| transition.storage_class.as_str())
                .chain(
                    rule.noncurrent_version_transition
                        .iter()
                        .map(|transition| transition.storage_class.as_str()),
                )
        })
        .collect::<BTreeSet<_>>();
    if referenced.is_empty() {
        return None;
    }

    // A tier declared in spec.tiers must be Ready in this run: a live tier with the same name
    // may point at a different remote destination than the one the Tenant declares.
    let blocked = referenced
        .iter()
        .filter_map(|name| {
            run.status
                .tiers
                .iter()
                .find(|tier| tier.name == *name)
                .filter(|tier| tier.state != ProvisioningItemState::Ready.as_str())
        })
        .map(|tier| (tier.name.clone(), tier.state.clone(), tier.reason.clone()))
        .collect::<Vec<_>>();
    if !blocked.is_empty() {
        let failed = blocked
            .iter()
            .any(|(_, state, _)| state == ProvisioningItemState::Failed.as_str());
        let message = format!(
            "bucket lifecycle references declared tier(s) that are not Ready: {}",
            blocked
                .iter()
                .map(|(name, state, reason)| format!("{name} ({state}: {reason})"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        if failed {
            return Some(replace_bucket_item_state(
                run,
                previous,
                base_item,
                ProvisioningItemState::Failed,
                Reason::BucketLifecycleApplyFailed,
                message,
            ));
        }
        run.request_retry(message.clone());
        return Some(replace_bucket_item_state(
            run,
            previous,
            base_item,
            ProvisioningItemState::Pending,
            Reason::ProvisioningPending,
            message,
        ));
    }

    let registered = match client.list_tier_names().await {
        Ok(names) => names,
        Err(error) => {
            return Some(bucket_item_from_admin_error(
                run,
                previous,
                base_item,
                Reason::BucketLifecycleApplyFailed,
                error,
                "failed to list RustFS tiers referenced by bucket lifecycle",
            ));
        }
    };
    let missing = referenced
        .into_iter()
        .filter(|name| !registered.contains(*name))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return None;
    }

    let message = format!(
        "waiting for RustFS tier(s) {} referenced by bucket lifecycle",
        missing.join(", ")
    );
    run.request_retry(message.clone());
    Some(replace_bucket_item_state(
        run,
        previous,
        base_item,
        ProvisioningItemState::Pending,
        Reason::ProvisioningPending,
        message,
    ))
}

fn lifecycle_configuration(
    spec: &BucketLifecycleSpec,
) -> Result<Option<AdminLifecycleConfiguration>, String> {
    match spec.state {
        BucketLifecycleState::Absent => {
            if spec.rules.is_empty() {
                return Ok(None);
            }
            return Err("Absent bucket lifecycle must not contain rules".to_string());
        }
        BucketLifecycleState::Present if spec.rules.is_empty() => {
            return Err("Present bucket lifecycle must contain at least one rule".to_string());
        }
        BucketLifecycleState::Present => {}
    }
    if spec.rules.len() > MAX_BUCKET_LIFECYCLE_RULES as usize {
        return Err(format!(
            "bucket lifecycle cannot contain more than {MAX_BUCKET_LIFECYCLE_RULES} rules"
        ));
    }

    let mut ids = BTreeSet::new();
    let mut rules = Vec::with_capacity(spec.rules.len());
    for rule in &spec.rules {
        let id_length = rule.id.len();
        if id_length == 0 || id_length > MAX_BUCKET_LIFECYCLE_RULE_ID_LENGTH as usize {
            return Err(format!(
                "bucket lifecycle rule ID must contain between 1 and {MAX_BUCKET_LIFECYCLE_RULE_ID_LENGTH} UTF-8 bytes"
            ));
        }
        if !is_valid_xml_text(&rule.id) {
            return Err(format!(
                "bucket lifecycle rule ID '{}' contains characters that cannot be represented in S3 XML",
                rule.id
            ));
        }
        if !is_valid_xml_text(&rule.filter.prefix) {
            return Err(format!(
                "bucket lifecycle rule '{}' prefix contains characters that cannot be represented in S3 XML",
                rule.id
            ));
        }
        if !ids.insert(rule.id.as_str()) {
            return Err(format!(
                "bucket lifecycle rule ID '{}' must be unique",
                rule.id
            ));
        }
        if rule.expiration.is_none()
            && rule.abort_incomplete_multipart_upload.is_none()
            && rule.transition.is_none()
            && rule.noncurrent_version_transition.is_none()
        {
            return Err(format!(
                "bucket lifecycle rule '{}' must configure expiration, abortIncompleteMultipartUpload, transition, or noncurrentVersionTransition",
                rule.id
            ));
        }
        if rule
            .expiration
            .as_ref()
            .is_some_and(|value| value.days <= 0)
        {
            return Err(format!(
                "bucket lifecycle rule '{}' expiration.days must be greater than zero",
                rule.id
            ));
        }
        if rule
            .abort_incomplete_multipart_upload
            .as_ref()
            .is_some_and(|value| value.days_after_initiation <= 0)
        {
            return Err(format!(
                "bucket lifecycle rule '{}' abortIncompleteMultipartUpload.daysAfterInitiation must be greater than zero",
                rule.id
            ));
        }

        if let Some(transition) = rule.transition.as_ref() {
            if transition.days < 0 {
                return Err(format!(
                    "bucket lifecycle rule '{}' transition.days must not be negative",
                    rule.id
                ));
            }
            validate_lifecycle_storage_class(&rule.id, "transition", &transition.storage_class)?;
        }
        if let Some(transition) = rule.noncurrent_version_transition.as_ref() {
            if transition.noncurrent_days < 0 {
                return Err(format!(
                    "bucket lifecycle rule '{}' noncurrentVersionTransition.noncurrentDays must not be negative",
                    rule.id
                ));
            }
            validate_lifecycle_storage_class(
                &rule.id,
                "noncurrentVersionTransition",
                &transition.storage_class,
            )?;
        }

        rules.push(AdminLifecycleRule {
            id: rule.id.clone(),
            status: match rule.status {
                BucketLifecycleRuleStatus::Enabled => AdminLifecycleRuleStatus::Enabled,
                BucketLifecycleRuleStatus::Disabled => AdminLifecycleRuleStatus::Disabled,
            },
            prefix: rule.filter.prefix.clone(),
            expiration: rule
                .expiration
                .as_ref()
                .map(|value| AdminLifecycleExpiration { days: value.days }),
            abort_incomplete_multipart_upload: rule.abort_incomplete_multipart_upload.as_ref().map(
                |value| AdminLifecycleAbort {
                    days_after_initiation: value.days_after_initiation,
                },
            ),
            transition: rule
                .transition
                .as_ref()
                .map(|value| AdminLifecycleTransition {
                    days: value.days,
                    storage_class: value.storage_class.clone(),
                }),
            noncurrent_version_transition: rule.noncurrent_version_transition.as_ref().map(
                |value| AdminLifecycleNoncurrentVersionTransition {
                    noncurrent_days: value.noncurrent_days,
                    storage_class: value.storage_class.clone(),
                },
            ),
        });
    }
    Ok(Some(AdminLifecycleConfiguration { rules }))
}

/// Mirrors RustFS tier-name rules so a misspelled tier fails with a clear message instead of a
/// generic `invalid tier` response from PutBucketLifecycleConfiguration.
fn validate_lifecycle_storage_class(
    rule_id: &str,
    field: &str,
    storage_class: &str,
) -> Result<(), String> {
    if storage_class.is_empty() {
        return Err(format!(
            "bucket lifecycle rule '{rule_id}' {field}.storageClass must name a RustFS tier"
        ));
    }
    if !is_valid_xml_text(storage_class) {
        return Err(format!(
            "bucket lifecycle rule '{rule_id}' {field}.storageClass contains characters that cannot be represented in S3 XML"
        ));
    }
    if storage_class != storage_class.to_uppercase() {
        return Err(format!(
            "bucket lifecycle rule '{rule_id}' {field}.storageClass '{storage_class}' must be uppercase like RustFS tier names"
        ));
    }
    if storage_class.eq_ignore_ascii_case("STANDARD")
        || storage_class.eq_ignore_ascii_case("REDUCED_REDUNDANCY")
    {
        return Err(format!(
            "bucket lifecycle rule '{rule_id}' {field}.storageClass '{storage_class}' is a reserved storage class, not a tier"
        ));
    }
    Ok(())
}

fn lifecycle_desired_hash(spec: &BucketLifecycleSpec) -> Option<String> {
    lifecycle_configuration(spec)
        .ok()
        .flatten()
        .map(|configuration| configuration.to_xml())
        .and_then(|document| canonicalize_bucket_lifecycle_xml(&document).ok())
        .map(|document| hash_document(&document))
}

fn is_valid_xml_text(value: &str) -> bool {
    value.chars().all(|character| {
        matches!(character, '\u{9}' | '\u{A}' | '\u{D}')
            || ('\u{20}'..='\u{D7FF}').contains(&character)
            || ('\u{E000}'..='\u{FFFD}').contains(&character)
            || ('\u{10000}'..='\u{10FFFF}').contains(&character)
    })
}

fn lifecycle_reconcile_action(
    last_applied_hash: Option<&str>,
    live_hash: Option<&str>,
    desired_hash: Option<&str>,
) -> LifecycleReconcileAction {
    match (desired_hash, last_applied_hash, live_hash) {
        (Some(_), _, None) => LifecycleReconcileAction::Apply,
        (Some(desired), None, Some(live)) if desired == live => {
            LifecycleReconcileAction::Ready("RustFS bucket lifecycle configuration matches spec")
        }
        (Some(_), None, Some(_)) => LifecycleReconcileAction::Failed(
            "Live RustFS bucket lifecycle configuration is not owned by this status; refusing to replace it",
        ),
        (Some(desired), Some(last), Some(live)) if last == live && desired != live => {
            LifecycleReconcileAction::Apply
        }
        (Some(desired), Some(_), Some(live)) if desired == live => {
            LifecycleReconcileAction::Ready("RustFS bucket lifecycle configuration matches spec")
        }
        (Some(_), Some(_), Some(_)) => LifecycleReconcileAction::Failed(
            "Live RustFS bucket lifecycle configuration changed since the operator last applied it",
        ),
        (None, _, None) => {
            LifecycleReconcileAction::Ready("RustFS bucket lifecycle configuration is absent")
        }
        (None, Some(last), Some(live)) if last == live => LifecycleReconcileAction::Delete,
        (None, None, Some(_)) => LifecycleReconcileAction::Failed(
            "Live RustFS bucket lifecycle configuration is not owned by this status; refusing to delete it",
        ),
        (None, Some(_), Some(_)) => LifecycleReconcileAction::Failed(
            "Live RustFS bucket lifecycle configuration changed since the operator last applied it",
        ),
    }
}

fn bucket_status_with_preserved_lifecycle(
    item: ProvisioningItemStatus,
    previous: Option<&ProvisioningBucketStatus>,
) -> ProvisioningBucketStatus {
    let mut status = ProvisioningBucketStatus::new(item);
    status.lifecycle_desired_hash = previous.and_then(|item| item.lifecycle_desired_hash.clone());
    status.lifecycle_last_applied_hash =
        previous.and_then(|item| item.lifecycle_last_applied_hash.clone());
    if let Some(previous) = previous {
        copy_bucket_control_status(&mut status, previous);
    }
    status
}

fn finalize_bucket_lifecycle_status(
    item: ProvisioningItemStatus,
    previous: Option<&ProvisioningBucketStatus>,
    desired_hash: Option<String>,
    applied: bool,
) -> ProvisioningBucketStatus {
    let mut status = ProvisioningBucketStatus::new(item);
    status.lifecycle_desired_hash = desired_hash.clone();
    status.lifecycle_last_applied_hash = if applied {
        desired_hash
    } else {
        previous.and_then(|item| item.lifecycle_last_applied_hash.clone())
    };
    status
}

fn replace_bucket_item_state(
    run: &ProvisioningRun<'_>,
    previous: Option<&ProvisioningBucketStatus>,
    base_item: &ProvisioningItemStatus,
    state: ProvisioningItemState,
    reason: Reason,
    message: impl Into<String>,
) -> ProvisioningItemStatus {
    let mut item = run.item(
        previous.map(AsRef::as_ref),
        &base_item.name,
        state,
        reason,
        message,
    );
    copy_bucket_configuration_status(&mut item, base_item);
    item
}

fn bucket_item_from_admin_error(
    run: &mut ProvisioningRun<'_>,
    previous: Option<&ProvisioningBucketStatus>,
    base_item: &ProvisioningItemStatus,
    reason: Reason,
    error: RustfsClientError,
    context: &'static str,
) -> ProvisioningItemStatus {
    let mut item = run.item_from_admin_error(previous, &base_item.name, reason, error, context);
    copy_bucket_configuration_status(&mut item, base_item);
    item
}

fn copy_bucket_configuration_status(
    target: &mut ProvisioningItemStatus,
    source: &ProvisioningItemStatus,
) {
    target.desired_hash = source.desired_hash.clone();
    target.last_applied_hash = source.last_applied_hash.clone();
    target.last_applied_generation = source.last_applied_generation;
    target.region = source.region.clone();
    target.object_lock = source.object_lock;
}

fn append_bucket_message(item: &ProvisioningItemStatus, lifecycle_message: &str) -> String {
    item.message
        .as_deref()
        .map(|message| format!("{message}; {lifecycle_message}"))
        .unwrap_or_else(|| lifecycle_message.to_string())
}

async fn desired_bucket_policy(
    run: &ProvisioningRun<'_>,
    bucket: &ProvisioningBucket,
) -> Option<Result<PolicyDocument, SpecLoadError>> {
    if let Some(source) = bucket.policy.as_ref() {
        return Some(
            load_policy_source(
                run,
                source,
                Reason::BucketPolicyApplyFailed,
                "bucket policy",
                normalize_policy_document,
            )
            .await,
        );
    }
    bucket
        .anonymous
        .as_ref()
        .and_then(|access| canned_anonymous_bucket_policy(*access, &bucket.name))
        .map(|raw| PolicyDocument::parse(&raw))
        .map(|result| {
            result.map_err(|message| SpecLoadError {
                reason: Reason::BucketPolicyApplyFailed,
                message,
                transient: false,
            })
        })
}

async fn reconcile_private_bucket_policy(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
    previous: Option<&ProvisioningItemStatus>,
    created_message: &str,
) -> ProvisioningItemStatus {
    let live_document = match client.get_bucket_policy(&bucket.name).await {
        Ok(document) => document,
        Err(error) => {
            return finalize_private_bucket_policy_item(
                run.item_from_admin_error(
                    previous,
                    &bucket.name,
                    Reason::BucketPolicyApplyFailed,
                    error,
                    "failed to read RustFS bucket policy",
                ),
                previous,
                bucket,
            );
        }
    };
    let Some(live_document) = live_document else {
        return finalize_private_bucket_policy_item(
            run.item(
                previous,
                &bucket.name,
                ProvisioningItemState::Ready,
                Reason::ProvisioningConfigured,
                format!("{created_message}; RustFS bucket is private"),
            ),
            previous,
            bucket,
        );
    };
    let live_hash = match normalize_policy_document(&live_document) {
        Ok(normalized) => hash_document(&normalized),
        Err(message) => {
            return finalize_private_bucket_policy_item(
                run.item(
                    previous,
                    &bucket.name,
                    ProvisioningItemState::Failed,
                    Reason::BucketPolicyApplyFailed,
                    format!("failed to normalize live RustFS bucket policy: {message}"),
                ),
                previous,
                bucket,
            );
        }
    };

    if previous.and_then(|item| item.last_applied_hash.as_deref()) != Some(live_hash.as_str()) {
        return finalize_private_bucket_policy_item(
            run.item(
                previous,
                &bucket.name,
                ProvisioningItemState::Failed,
                Reason::BucketPolicyConflict,
                "Live RustFS bucket policy is not owned by this status; refusing to delete it",
            ),
            previous,
            bucket,
        );
    }

    let item = match client.delete_bucket_policy(&bucket.name).await {
        Ok(()) => run.item(
            previous,
            &bucket.name,
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured,
            format!("{created_message}; RustFS bucket policy was removed"),
        ),
        Err(error) => run.item_from_admin_error(
            previous,
            &bucket.name,
            Reason::BucketPolicyApplyFailed,
            error,
            "failed to remove RustFS bucket policy",
        ),
    };
    finalize_private_bucket_policy_item(item, previous, bucket)
}

fn finalize_private_bucket_policy_item(
    mut item: ProvisioningItemStatus,
    previous: Option<&ProvisioningItemStatus>,
    bucket: &ProvisioningBucket,
) -> ProvisioningItemStatus {
    item = annotate_bucket_item(item, bucket);
    if item.state != ProvisioningItemState::Ready.as_str() {
        item.last_applied_hash = previous.and_then(|item| item.last_applied_hash.clone());
    }
    item
}

async fn sync_bucket_policy(
    run: &mut ProvisioningRun<'_>,
    client: &RustfsAdminClient,
    bucket: &ProvisioningBucket,
    previous: Option<&ProvisioningItemStatus>,
    desired: &PolicyDocument,
    created_message: &str,
) -> ProvisioningItemStatus {
    let desired_hash = desired.hash();
    let live_document = match client.get_bucket_policy(&bucket.name).await {
        Ok(document) => document,
        Err(error) => {
            return finalize_bucket_policy_item(
                run.item_from_admin_error(
                    previous,
                    &bucket.name,
                    Reason::BucketPolicyApplyFailed,
                    error,
                    "failed to read RustFS bucket policy",
                ),
                bucket,
                Some(desired_hash),
            );
        }
    };
    let live_hash = match live_document.as_deref() {
        None => None,
        Some(document) => match normalize_policy_document(document) {
            Ok(normalized) => Some(hash_document(&normalized)),
            Err(message) => {
                return finalize_bucket_policy_item(
                    run.item(
                        previous,
                        &bucket.name,
                        ProvisioningItemState::Failed,
                        Reason::BucketPolicyApplyFailed,
                        format!("failed to normalize live RustFS bucket policy: {message}"),
                    ),
                    bucket,
                    Some(desired_hash),
                );
            }
        },
    };

    let item = match policy_reconcile_action(
        previous,
        live_hash.as_deref(),
        &desired_hash,
        Reason::BucketPolicyConflict,
    ) {
        PolicyReconcileAction::Ready(message) => run.item(
            previous,
            &bucket.name,
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured,
            format!("{created_message}; {message}"),
        ),
        PolicyReconcileAction::Apply(_) => {
            match client.put_bucket_policy(&bucket.name, &desired.raw).await {
                Ok(()) => {
                    let mut item = run.item(
                        previous,
                        &bucket.name,
                        ProvisioningItemState::Ready,
                        Reason::ProvisioningConfigured,
                        format!("{created_message}; RustFS bucket policy was applied"),
                    );
                    item.last_applied_hash = Some(desired_hash.clone());
                    item
                }
                Err(error) => run.item_from_admin_error(
                    previous,
                    &bucket.name,
                    Reason::BucketPolicyApplyFailed,
                    error,
                    "failed to apply RustFS bucket policy",
                ),
            }
        }
        PolicyReconcileAction::Failed(reason, message) => run.item(
            previous,
            &bucket.name,
            ProvisioningItemState::Failed,
            reason,
            message,
        ),
    };

    finalize_bucket_policy_item(item, bucket, Some(desired_hash))
}

fn canned_anonymous_bucket_policy(access: BucketAnonymousAccess, bucket: &str) -> Option<String> {
    let bucket_arn = format!("arn:aws:s3:::{bucket}");
    let object_arn = format!("arn:aws:s3:::{bucket}/*");
    let (bucket_actions, object_actions): (&[&str], &[&str]) = match access {
        BucketAnonymousAccess::Private => return None,
        BucketAnonymousAccess::Download => (
            &["s3:GetBucketLocation", "s3:ListBucket"],
            &["s3:GetObject"],
        ),
        BucketAnonymousAccess::Upload => (
            &["s3:ListBucketMultipartUploads"],
            &[
                "s3:AbortMultipartUpload",
                "s3:ListMultipartUploadParts",
                "s3:PutObject",
            ],
        ),
        BucketAnonymousAccess::Public => (
            &[
                "s3:GetBucketLocation",
                "s3:ListBucket",
                "s3:ListBucketMultipartUploads",
            ],
            &[
                "s3:AbortMultipartUpload",
                "s3:DeleteObject",
                "s3:GetObject",
                "s3:ListMultipartUploadParts",
                "s3:PutObject",
            ],
        ),
    };
    Some(
        serde_json::json!({
            "Version": "2012-10-17",
            "Statement": [
                {
                    "Effect": "Allow",
                    "Principal": {"AWS": ["*"]},
                    "Action": bucket_actions,
                    "Resource": [bucket_arn]
                },
                {
                    "Effect": "Allow",
                    "Principal": {"AWS": ["*"]},
                    "Action": object_actions,
                    "Resource": [object_arn]
                }
            ]
        })
        .to_string(),
    )
}

fn annotate_bucket_item(
    mut item: ProvisioningItemStatus,
    bucket: &ProvisioningBucket,
) -> ProvisioningItemStatus {
    item.region = bucket.region.clone();
    item.object_lock = Some(bucket.object_lock_enabled());
    item
}

fn finalize_bucket_policy_item(
    mut item: ProvisioningItemStatus,
    bucket: &ProvisioningBucket,
    desired_hash: Option<String>,
) -> ProvisioningItemStatus {
    item = annotate_bucket_item(item, bucket);
    item.desired_hash = desired_hash.clone();
    if item.last_applied_hash.is_none() && item.state == ProvisioningItemState::Ready.as_str() {
        item.last_applied_hash = desired_hash;
    }
    item
}

fn has_active_spec(tenant: &Tenant) -> bool {
    !tenant.spec.policies.is_empty()
        || !tenant.spec.users.is_empty()
        || !tenant.spec.buckets.is_empty()
        || !tenant.spec.tiers.is_empty()
}

fn desired_names<'a>(names: impl Iterator<Item = &'a String>) -> BTreeSet<String> {
    names.cloned().collect()
}

fn validate_bucket_name(bucket_name: &str) -> Result<(), String> {
    if bucket_name.trim() != bucket_name {
        return Err("bucket name must not contain leading or trailing whitespace".to_string());
    }
    if bucket_name.is_empty() {
        return Err("bucket name cannot be empty".to_string());
    }
    if bucket_name.len() < 3 {
        return Err("bucket name cannot be shorter than 3 characters".to_string());
    }
    if bucket_name.len() > 63 {
        return Err("bucket name cannot be longer than 63 characters".to_string());
    }
    if bucket_name == "rustfs" {
        return Err("bucket name cannot be rustfs".to_string());
    }
    if is_ipv4_address_like(bucket_name) {
        return Err("bucket name cannot be an IP address".to_string());
    }
    if bucket_name.contains("..") || bucket_name.contains(".-") || bucket_name.contains("-.") {
        return Err("bucket name contains invalid dot or hyphen sequence".to_string());
    }
    let mut chars = bucket_name.chars();
    let Some(first) = chars.next() else {
        return Err("bucket name cannot be empty".to_string());
    };
    let Some(last) = bucket_name.chars().next_back() else {
        return Err("bucket name cannot be empty".to_string());
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err("bucket name must start with a lowercase letter or digit".to_string());
    }
    if !last.is_ascii_lowercase() && !last.is_ascii_digit() {
        return Err("bucket name must end with a lowercase letter or digit".to_string());
    }
    if !bucket_name
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '.' || ch == '-')
    {
        return Err(
            "bucket name must contain only lowercase letters, digits, dots, or hyphens".to_string(),
        );
    }
    Ok(())
}

fn is_ipv4_address_like(value: &str) -> bool {
    let mut parts = value.split('.');
    (0..4).all(|_| {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
    }) && parts.next().is_none()
}

fn hash_document(document: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(document.as_bytes());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn item_message(item: &ProvisioningItemStatus) -> String {
    item.message
        .clone()
        .unwrap_or_else(|| "Tenant provisioning failed".to_string())
}

fn reason_from_str(reason: &str) -> Reason {
    match reason {
        "ProvisioningUnsupported" => Reason::ProvisioningUnsupported,
        "ImmutableFieldModified" => Reason::ImmutableFieldModified,
        "PolicyDocumentConfigMapNotFound" => Reason::PolicyDocumentConfigMapNotFound,
        "PolicyDocumentKeyNotFound" => Reason::PolicyDocumentKeyNotFound,
        "PolicyApplyFailed" => Reason::PolicyApplyFailed,
        "PolicyConflict" => Reason::PolicyConflict,
        "UserSecretInvalid" => Reason::UserSecretInvalid,
        "UserPolicyNotFound" => Reason::UserPolicyNotFound,
        "UserPolicyInvalid" => Reason::UserPolicyInvalid,
        "UserPolicySetFailed" => Reason::UserPolicySetFailed,
        "UserOwnershipConflict" => Reason::UserOwnershipConflict,
        "UserOwnershipCheckpointFailed" => Reason::UserOwnershipCheckpointFailed,
        "BucketCreateFailed" => Reason::BucketCreateFailed,
        "BucketVersioningApplyFailed" => Reason::BucketVersioningApplyFailed,
        "BucketVersioningConflict" => Reason::BucketVersioningConflict,
        "BucketObjectLockApplyFailed" => Reason::BucketObjectLockApplyFailed,
        "BucketObjectLockConflict" => Reason::BucketObjectLockConflict,
        "BucketObjectLockConfigurationConflict" => Reason::BucketObjectLockConfigurationConflict,
        "BucketPolicyApplyFailed" => Reason::BucketPolicyApplyFailed,
        "BucketPolicyConflict" => Reason::BucketPolicyConflict,
        "BucketEncryptionApplyFailed" => Reason::BucketEncryptionApplyFailed,
        "BucketEncryptionConflict" => Reason::BucketEncryptionConflict,
        "BucketLifecycleApplyFailed" => Reason::BucketLifecycleApplyFailed,
        "BucketLifecycleConflict" => Reason::BucketLifecycleConflict,
        "TierSecretInvalid" => Reason::TierSecretInvalid,
        "TierApplyFailed" => Reason::TierApplyFailed,
        "TierConflict" => Reason::TierConflict,
        _ => Reason::ProvisioningFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::v1alpha1::provisioning::{
        BucketLifecycleNoncurrentVersionTransition, ConfigMapKeyReference,
    };
    use axum::{
        Router,
        body::Body,
        extract::State,
        http::{Request, StatusCode},
        response::{IntoResponse, Response},
        routing::{any, get, head, post, put},
    };
    use http_body_util::BodyExt;
    use k8s_openapi::ByteString;
    use k8s_openapi::api::core::v1::{EnvVar, SecretKeySelector};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use kube::{Client, client::Body as KubeBody};
    use serde_json::Value;
    use std::convert::Infallible;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::Mutex;
    use tower::service_fn;

    #[derive(Clone, Default)]
    struct PolicyApplyCapture {
        body: Arc<Mutex<String>>,
    }

    #[derive(Clone, Default)]
    struct UserCredentialCapture {
        body: Arc<Mutex<String>>,
    }

    #[derive(Clone, Default)]
    struct LifecycleCapture {
        live: Arc<Mutex<Option<String>>>,
        tiers: Arc<Mutex<String>>,
        tier_count: Arc<AtomicUsize>,
        put_body: Arc<Mutex<String>>,
        get_count: Arc<AtomicUsize>,
        put_count: Arc<AtomicUsize>,
        delete_count: Arc<AtomicUsize>,
        get_error_status: Arc<AtomicUsize>,
    }

    #[derive(Clone)]
    struct BucketControlCapture {
        existing: bool,
        ignore_versioning_put: bool,
        ignore_object_lock_put: bool,
        ignore_encryption_put: bool,
        versioning: Arc<Mutex<BucketVersioningState>>,
        object_lock: Arc<Mutex<Option<AdminObjectLockConfiguration>>>,
        encryption: Arc<Mutex<Option<AdminEncryptionConfiguration>>>,
        requests: Arc<Mutex<Vec<String>>>,
        put_requests: Arc<Mutex<Vec<BucketControlPutRequest>>>,
        create_object_lock_header: Arc<Mutex<Option<String>>>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct BucketControlPutRequest {
        query: String,
        body: String,
        content_md5: Option<String>,
        authorization: Option<String>,
    }

    impl Default for BucketControlCapture {
        fn default() -> Self {
            Self {
                existing: false,
                ignore_versioning_put: false,
                ignore_object_lock_put: false,
                ignore_encryption_put: false,
                versioning: Arc::new(Mutex::new(BucketVersioningState::Unversioned)),
                object_lock: Arc::new(Mutex::new(None)),
                encryption: Arc::new(Mutex::new(None)),
                requests: Arc::new(Mutex::new(Vec::new())),
                put_requests: Arc::new(Mutex::new(Vec::new())),
                create_object_lock_header: Arc::new(Mutex::new(None)),
            }
        }
    }

    async fn capture_bucket_control_put(
        capture: &BucketControlCapture,
        query: &str,
        request: Request<Body>,
    ) -> String {
        let content_md5 = request
            .headers()
            .get("content-md5")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let authorization = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = axum::body::to_bytes(request.into_body(), usize::MAX)
            .await
            .expect("bucket control request body");
        let body = String::from_utf8(body.to_vec()).expect("bucket control body is UTF-8");
        capture
            .put_requests
            .lock()
            .await
            .push(BucketControlPutRequest {
                query: query.to_string(),
                body: body.clone(),
                content_md5,
                authorization,
            });
        body
    }

    fn assert_signed_content_md5(
        request: &BucketControlPutRequest,
        expected_body: &str,
        expected_content_md5: &str,
    ) {
        assert_eq!(request.body, expected_body);
        assert_eq!(request.content_md5.as_deref(), Some(expected_content_md5));
        assert!(
            request
                .authorization
                .as_deref()
                .is_some_and(|authorization| authorization.contains(
                    "SignedHeaders=content-md5;content-type;host;x-amz-content-sha256;x-amz-date"
                ))
        );
    }

    async fn bucket_control_handler(
        State(capture): State<BucketControlCapture>,
        request: Request<Body>,
    ) -> Response {
        let method = request.method().clone();
        let query = request.uri().query().unwrap_or("").to_string();
        capture
            .requests
            .lock()
            .await
            .push(format!("{method} {query}"));

        match (method, query.as_str()) {
            (axum::http::Method::PUT, "") => {
                let header = request
                    .headers()
                    .get("x-amz-bucket-object-lock-enabled")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                *capture.create_object_lock_header.lock().await = header.clone();
                if capture.existing {
                    return (
                        StatusCode::CONFLICT,
                        "<Error><Code>BucketAlreadyOwnedByYou</Code></Error>",
                    )
                        .into_response();
                }
                if header.as_deref() == Some("true") {
                    *capture.versioning.lock().await = BucketVersioningState::Enabled;
                    *capture.object_lock.lock().await =
                        Some(AdminObjectLockConfiguration::enabled_without_default_retention());
                }
                StatusCode::OK.into_response()
            }
            (axum::http::Method::GET, "versioning=") => {
                let state = *capture.versioning.lock().await;
                match state {
                    BucketVersioningState::Unversioned => {
                        (StatusCode::OK, "<VersioningConfiguration/>").into_response()
                    }
                    BucketVersioningState::Enabled => (
                        StatusCode::OK,
                        "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
                    )
                        .into_response(),
                    BucketVersioningState::Suspended => (
                        StatusCode::OK,
                        "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>",
                    )
                        .into_response(),
                }
            }
            (axum::http::Method::PUT, "versioning=") => {
                let body = capture_bucket_control_put(&capture, &query, request).await;
                if !capture.ignore_versioning_put {
                    *capture.versioning.lock().await = if body.contains("<Status>Enabled</Status>")
                    {
                        BucketVersioningState::Enabled
                    } else {
                        BucketVersioningState::Suspended
                    };
                }
                StatusCode::OK.into_response()
            }
            (axum::http::Method::GET, "object-lock=") => {
                match capture.object_lock.lock().await.clone() {
                    Some(configuration) => (StatusCode::OK, configuration.to_xml()).into_response(),
                    None => (
                        StatusCode::NOT_FOUND,
                        "<Error><Code>ObjectLockConfigurationNotFoundError</Code></Error>"
                            .to_string(),
                    )
                        .into_response(),
                }
            }
            (axum::http::Method::PUT, "object-lock=") => {
                let body = capture_bucket_control_put(&capture, &query, request).await;
                let default_retention = if body.contains("<Rule>") {
                    Some(AdminObjectLockDefaultRetention {
                        mode: if body.contains("<Mode>COMPLIANCE</Mode>") {
                            AdminObjectLockRetentionMode::Compliance
                        } else {
                            AdminObjectLockRetentionMode::Governance
                        },
                        period: AdminObjectLockRetentionPeriod::Days(
                            body.split_once("<Days>")
                                .and_then(|(_, tail)| tail.split_once("</Days>"))
                                .and_then(|(days, _)| days.parse().ok())
                                .expect("Object Lock days are present"),
                        ),
                    })
                } else {
                    None
                };
                if !capture.ignore_object_lock_put {
                    *capture.object_lock.lock().await =
                        Some(AdminObjectLockConfiguration { default_retention });
                }
                StatusCode::OK.into_response()
            }
            (axum::http::Method::GET, "encryption=") => {
                match capture.encryption.lock().await.clone() {
                    // RustFS omits the namespace on GetBucketEncryption.
                    Some(configuration) => (
                        StatusCode::OK,
                        configuration
                            .to_xml()
                            .replace(" xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"", ""),
                    )
                        .into_response(),
                    // RustFS answers a missing configuration with 400, not 404.
                    None => (
                        StatusCode::BAD_REQUEST,
                        "<Error><Code>ServerSideEncryptionConfigurationNotFoundError</Code><Message>The server-side encryption configuration was not found.</Message></Error>",
                    )
                        .into_response(),
                }
            }
            (axum::http::Method::PUT, "encryption=") => {
                let body = capture_bucket_control_put(&capture, &query, request).await;
                let kms = body.contains("<SSEAlgorithm>aws:kms</SSEAlgorithm>");
                let kms_master_key_id = body
                    .split_once("<KMSMasterKeyID>")
                    .and_then(|(_, tail)| tail.split_once("</KMSMasterKeyID>"))
                    .map(|(key, _)| key.to_string())
                    .or_else(|| kms.then(|| "rustfs-default-key".to_string()));
                if !capture.ignore_encryption_put {
                    *capture.encryption.lock().await = Some(AdminEncryptionConfiguration {
                        algorithm: if kms {
                            AdminEncryptionAlgorithm::AwsKms
                        } else {
                            AdminEncryptionAlgorithm::Aes256
                        },
                        kms_master_key_id,
                        bucket_key_enabled: false,
                    });
                }
                StatusCode::OK.into_response()
            }
            (axum::http::Method::DELETE, "encryption=") => {
                *capture.encryption.lock().await = None;
                StatusCode::NO_CONTENT.into_response()
            }
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        }
    }

    async fn bucket_control_test_client(
        capture: BucketControlCapture,
    ) -> (RustfsAdminClient, tokio::task::JoinHandle<()>) {
        let router = Router::new()
            .route("/secure-bucket", any(bucket_control_handler))
            .with_state(capture);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        (
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret"),
            server,
        )
    }

    fn object_lock_bucket() -> ProvisioningBucket {
        serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "versioning": true,
            "objectLock": true,
            "objectLockConfiguration": {
                "mode": "Compliance",
                "days": 30
            }
        }))
        .expect("Object Lock bucket should deserialize")
    }

    async fn lifecycle_bucket_handler(
        State(capture): State<LifecycleCapture>,
        request: Request<Body>,
    ) -> Response {
        let method = request.method().clone();
        let lifecycle = request.uri().query().unwrap_or("") == "lifecycle=";
        if !lifecycle {
            return StatusCode::OK.into_response();
        }
        match method {
            axum::http::Method::GET => {
                capture.get_count.fetch_add(1, Ordering::SeqCst);
                let error_status = capture.get_error_status.load(Ordering::SeqCst);
                if error_status != 0 {
                    return StatusCode::from_u16(error_status as u16)
                        .expect("configured test status is valid")
                        .into_response();
                }
                match capture.live.lock().await.clone() {
                    Some(document) => (StatusCode::OK, document).into_response(),
                    None => (
                        StatusCode::NOT_FOUND,
                        "<Error><Code>NoSuchLifecycleConfiguration</Code></Error>",
                    )
                        .into_response(),
                }
            }
            axum::http::Method::PUT => {
                capture.put_count.fetch_add(1, Ordering::SeqCst);
                let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                    .await
                    .expect("lifecycle request body");
                *capture.put_body.lock().await =
                    String::from_utf8(body.to_vec()).expect("lifecycle body is UTF-8");
                StatusCode::OK.into_response()
            }
            axum::http::Method::DELETE => {
                capture.delete_count.fetch_add(1, Ordering::SeqCst);
                StatusCode::NO_CONTENT.into_response()
            }
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        }
    }

    async fn lifecycle_tier_handler(State(capture): State<LifecycleCapture>) -> Response {
        capture.tier_count.fetch_add(1, Ordering::SeqCst);
        axum::Json(serde_json::json!({"tiers":serde_json::from_str::<Vec<Value>>(&capture.tiers.lock().await).unwrap_or_default()})).into_response()
    }

    async fn lifecycle_test_client(
        capture: LifecycleCapture,
    ) -> (RustfsAdminClient, tokio::task::JoinHandle<()>) {
        let router = Router::new()
            .route("/app-data", any(lifecycle_bucket_handler))
            .route("/rustfs/admin/v5/tiers", get(lifecycle_tier_handler))
            .with_state(capture);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        (
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret"),
            server,
        )
    }

    fn present_lifecycle_bucket(days: i32) -> ProvisioningBucket {
        serde_json::from_value(serde_json::json!({
            "name": "app-data",
            "lifecycle": {
                "state": "Present",
                "rules": [{
                    "id": "expire-logs",
                    "status": "Enabled",
                    "filter": {"prefix": "logs/"},
                    "expiration": {"days": days}
                }]
            }
        }))
        .expect("lifecycle bucket should deserialize")
    }

    fn transition_lifecycle_bucket(days: i32, storage_class: &str) -> ProvisioningBucket {
        serde_json::from_value(serde_json::json!({
            "name": "app-data",
            "lifecycle": {
                "state": "Present",
                "rules": [{
                    "id": "to-cold",
                    "status": "Enabled",
                    "filter": {"prefix": ""},
                    "transition": {"days": days, "storageClass": storage_class}
                }]
            }
        }))
        .expect("transition lifecycle bucket should deserialize")
    }

    fn absent_lifecycle_bucket() -> ProvisioningBucket {
        serde_json::from_value(serde_json::json!({
            "name": "app-data",
            "lifecycle": {"state": "Absent"}
        }))
        .expect("Absent lifecycle bucket should deserialize")
    }

    #[test]
    fn compatible_secret_values_are_trimmed_and_must_match() {
        let data = BTreeMap::from([
            ("accesskey".to_string(), ByteString(b" app ".to_vec())),
            (
                "CONSOLE_ACCESS_KEY".to_string(),
                ByteString(b"app".to_vec()),
            ),
        ]);

        let value =
            read_compatible_secret_value(&data, "accesskey", "CONSOLE_ACCESS_KEY", "user", "ak")
                .expect("trimmed values should match");

        assert_eq!(value, "app");
    }

    #[test]
    fn access_key_rejects_reserved_characters() {
        let error = validate_user_access_key("app=user")
            .expect_err("reserved characters should be rejected");

        assert!(error.contains("reserved characters"));
    }

    #[test]
    fn access_key_requires_security_baseline_length() {
        let error =
            validate_user_access_key("app").expect_err("short access keys should be rejected");

        assert!(error.contains("at least 8 characters"));
    }

    #[tokio::test]
    async fn duplicate_access_keys_fail_before_any_rustfs_user_request() {
        let kube_service = service_fn(move |request: http::Request<KubeBody>| async move {
            let secret_name = request
                .uri()
                .path()
                .rsplit('/')
                .next()
                .expect("Secret request should include a name");
            let secret_key = match secret_name {
                "user-secret-a" => b"secret-value-a".to_vec(),
                "user-secret-b" => b"secret-value-b".to_vec(),
                _ => panic!("unexpected Secret request: {secret_name}"),
            };
            let secret = Secret {
                metadata: ObjectMeta {
                    name: Some(secret_name.to_string()),
                    namespace: Some("storage".to_string()),
                    resource_version: Some("1".to_string()),
                    ..Default::default()
                },
                data: Some(BTreeMap::from([
                    (
                        "accesskey".to_string(),
                        ByteString(b"shareduser01".to_vec()),
                    ),
                    ("secretkey".to_string(), ByteString(secret_key)),
                ])),
                ..Default::default()
            };
            Ok::<_, Infallible>(
                http::Response::builder()
                    .body(KubeBody::from(
                        serde_json::to_vec(&secret).expect("Secret should serialize"),
                    ))
                    .expect("response should build"),
            )
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let mut colliding_with_invalid_policy =
            provisioning_user("logical-b", "user-secret-b", "readonly");
        colliding_with_invalid_policy.policies.clear();
        let tenant = Tenant {
            metadata: ObjectMeta {
                name: Some("tenant-a".to_string()),
                namespace: Some("storage".to_string()),
                ..Default::default()
            },
            spec: crate::types::v1alpha1::tenant::TenantSpec {
                users: vec![
                    provisioning_user("logical-a", "user-secret-a", "readwrite"),
                    colliding_with_invalid_policy,
                ],
                ..Default::default()
            },
            status: None,
        };
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-07-18T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };

        let request_count = Arc::new(AtomicUsize::new(0));
        let route_count = request_count.clone();
        let router = Router::new().fallback(any(move || {
            let route_count = route_count.clone();
            async move {
                route_count.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let live_policies = BTreeSet::from(["readwrite".to_string()]);

        let credentials_preflight = preflight_user_credentials(&run).await;
        reconcile_users(&mut run, &client, &live_policies, &credentials_preflight).await;

        assert_eq!(request_count.load(Ordering::SeqCst), 0);
        assert_eq!(run.status.users.len(), 2);
        assert!(run.status.users.iter().all(|item| {
            item.state == ProvisioningItemState::Failed.as_str()
                && item.reason == Reason::UserSecretInvalid.as_str()
                && item
                    .message
                    .as_deref()
                    .is_some_and(|message| !message.contains("shareduser01"))
        }));
        server.abort();
    }

    #[tokio::test]
    async fn user_preflight_loads_credentials_without_changing_policy_error_priority() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let service_count = request_count.clone();
        let kube_service = service_fn(move |_request: http::Request<KubeBody>| {
            let service_count = service_count.clone();
            async move {
                service_count.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(KubeBody::empty())
                        .expect("response should build"),
                )
            }
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let tenant = Tenant {
            metadata: ObjectMeta {
                name: Some("tenant-a".to_string()),
                namespace: Some("storage".to_string()),
                ..Default::default()
            },
            spec: crate::types::v1alpha1::tenant::TenantSpec {
                users: vec![ProvisioningUser {
                    name: "invalid-user".to_string(),
                    creds_secret: Some(
                        crate::types::v1alpha1::provisioning::UserCredentialsSecretRef {
                            name: "missing-secret".to_string(),
                        },
                    ),
                    policies: Vec::new(),
                    deletion_policy: Default::default(),
                }],
                ..Default::default()
            },
            status: None,
        };
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-07-18T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };

        let client = RustfsAdminClient::new_with_base_url(
            "http://127.0.0.1:1".to_string(),
            "access",
            "secret",
        );

        let credentials_preflight = preflight_user_credentials(&run).await;
        reconcile_users(&mut run, &client, &BTreeSet::new(), &credentials_preflight).await;

        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert_eq!(run.status.users.len(), 1);
        assert_eq!(
            run.status.users[0].reason,
            Reason::UserPolicyInvalid.as_str()
        );
        assert!(
            run.status.users[0]
                .message
                .as_deref()
                .is_some_and(|message| message.contains("at least one policy"))
        );
    }

    #[test]
    fn user_policy_list_must_not_be_empty() {
        let user = ProvisioningUser {
            name: "app-user".to_string(),
            creds_secret: None,
            policies: Vec::new(),
            deletion_policy: Default::default(),
        };

        let error =
            validate_user_policies(&user).expect_err("empty policy list should be rejected");

        assert!(error.contains("at least one policy"));
    }

    fn provisioning_user(name: &str, secret_name: &str, policy: &str) -> ProvisioningUser {
        ProvisioningUser {
            name: name.to_string(),
            creds_secret: Some(
                crate::types::v1alpha1::provisioning::UserCredentialsSecretRef {
                    name: secret_name.to_string(),
                },
            ),
            policies: vec![policy.to_string()],
            deletion_policy: Default::default(),
        }
    }

    fn provisioning_test_tenant(
        user: ProvisioningUser,
        provisioning: ProvisioningStatus,
    ) -> Tenant {
        Tenant {
            metadata: ObjectMeta {
                name: Some("tenant-a".to_string()),
                namespace: Some("storage".to_string()),
                uid: Some("tenant-uid-a".to_string()),
                resource_version: Some("17".to_string()),
                generation: Some(3),
                ..Default::default()
            },
            spec: crate::types::v1alpha1::tenant::TenantSpec {
                users: vec![user],
                ..Default::default()
            },
            status: Some(crate::types::v1alpha1::status::Status {
                provisioning,
                ..Default::default()
            }),
        }
    }

    fn user_response(policies: &str) -> axum::Json<Value> {
        let refs = policies
            .split(',')
            .filter(|id| !id.is_empty())
            .map(|id| format!("policies/{id}"))
            .collect::<Vec<_>>();
        axum::Json(
            serde_json::json!({"name":"users/appuser01","accessKey":"appuser01","status":"ENABLED","etag":"user-revision","accessEtag":"access-revision","policies":refs,"groupNames":["groups/readers"],"policyStatus":{"state":"AVAILABLE"}}),
        )
    }

    fn user_credentials(resource_version: &str) -> UserCredentials {
        UserCredentials {
            access_key: "appuser01".to_string(),
            secret_key: "super-secret-value".to_string(),
            secret_name: "app-user-secret".to_string(),
            resource_version: Some(resource_version.to_string()),
        }
    }

    fn owned_user_status(
        state: ProvisioningUserOwnershipState,
        secret_resource_version: &str,
    ) -> ProvisioningUserStatus {
        let item = ProvisioningItemStatus::new(
            "app-user",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        let mut item = ProvisioningUserStatus::new(item);
        item.observed_secret_resource_version = Some(secret_resource_version.to_string());
        item.observed_secret_name = Some("app-user-secret".to_string());
        item.last_applied_access_key_hash = Some(access_key_hash("appuser01"));
        item.ownership = Some(ProvisioningUserOwnershipStatus {
            state,
            tenant_uid: "tenant-uid-a".to_string(),
            user_name: "app-user".to_string(),
            access_key_hash: access_key_hash("appuser01"),
            principal_etag: (state == ProvisioningUserOwnershipState::Managed)
                .then(|| "user-revision".to_owned()),
            pending: None,
        });
        item
    }

    #[test]
    fn managed_user_requires_a_confirmed_principal_revision() {
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user.clone(), ProvisioningStatus::default());
        let credentials = user_credentials("5");
        let mut previous = owned_user_status(ProvisioningUserOwnershipState::Managed, "4");
        let current = RustfsUserInfo {
            etag: Some("user-revision".into()),
            ..Default::default()
        };
        assert!(
            matching_user_ownership(
                Some(&previous),
                &tenant,
                &user,
                &credentials,
                Some(&current)
            )
            .is_ok()
        );
        assert!(
            matching_user_ownership(Some(&previous), &tenant, &user, &credentials, None).is_err()
        );
        for invalid in [None, Some(String::new()), Some("different".to_string())] {
            previous.ownership.as_mut().unwrap().principal_etag = invalid;
            assert!(
                matching_user_ownership(
                    Some(&previous),
                    &tenant,
                    &user,
                    &credentials,
                    Some(&current)
                )
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn stale_reconciler_retries_without_returning_overwriting_status() {
        let requests = Arc::new(AtomicUsize::new(0));
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut checkpoint = owned_user_status(ProvisioningUserOwnershipState::PendingCreate, "5");
        checkpoint.state = ProvisioningItemState::Pending.as_str().to_string();
        let mut latest_tenant = tenant.clone();
        latest_tenant.metadata.resource_version = Some("18".to_string());
        let mut persisted_tenant = latest_tenant.clone();
        persisted_tenant.metadata.resource_version = Some("19".to_string());
        persisted_tenant
            .status
            .as_mut()
            .expect("Tenant should have status")
            .provisioning
            .users = vec![checkpoint.clone()];
        let service_requests = requests.clone();
        let kube_service = service_fn(move |request: http::Request<KubeBody>| {
            let service_requests = service_requests.clone();
            let latest_tenant = latest_tenant.clone();
            let persisted_tenant = persisted_tenant.clone();
            async move {
                let attempt = service_requests.fetch_add(1, Ordering::SeqCst);
                let response = match attempt {
                    0 => {
                        assert_eq!(request.method(), http::Method::GET);
                        http::Response::builder()
                            .header("content-type", "application/json")
                            .body(KubeBody::from(
                                serde_json::to_vec(&latest_tenant)
                                    .expect("Tenant response should serialize"),
                            ))
                    }
                    1 => {
                        assert_eq!(request.method(), http::Method::PATCH);
                        http::Response::builder()
                            .header("content-type", "application/json")
                            .body(KubeBody::from(
                                serde_json::to_vec(&persisted_tenant)
                                    .expect("Tenant response should serialize"),
                            ))
                    }
                    2 => {
                        assert_eq!(request.method(), http::Method::GET);
                        http::Response::builder()
                            .header("content-type", "application/json")
                            .body(KubeBody::from(
                                serde_json::to_vec(&persisted_tenant)
                                    .expect("Tenant response should serialize"),
                            ))
                    }
                    _ => panic!("unexpected Kubernetes request {attempt}"),
                };
                Ok::<_, Infallible>(response.expect("response should build"))
            }
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let make_run = || ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-08-02T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };
        let mut winner = make_run();
        let mut loser = make_run();

        persist_user_ownership_checkpoints(&mut winner, std::slice::from_ref(&checkpoint))
            .await
            .expect("first reconciler should persist its checkpoint");
        let error =
            persist_user_ownership_checkpoints(&mut loser, std::slice::from_ref(&checkpoint))
                .await
                .expect_err("stale reconciler should lose the CAS");

        match error {
            CheckpointError::Retry(CheckpointRetry { retry_after, .. }) => {
                assert_eq!(retry_after, CHECKPOINT_CONFLICT_RETRY);
            }
            _ => panic!("stale checkpoint writer should retry"),
        }
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn user_checkpoint_cannot_overwrite_another_controllers_pending_policy() {
        let user = provisioning_user("app-user", "app-user-secret", "tenant-policy");
        let ready = ProvisioningPolicyStatus {
            item: ProvisioningItemStatus::new(
                "tenant-policy",
                ProvisioningItemState::Ready,
                Reason::ProvisioningConfigured.as_str(),
            ),
            pending: None,
        };
        let previous = ProvisioningStatus {
            policies: vec![ready],
            ..Default::default()
        };
        let tenant = provisioning_test_tenant(user, previous.clone());
        // The ConfigMap changed without changing the Tenant generation. A
        // second controller checkpointed its policy before this user's CAS.
        let mut latest = tenant.clone();
        latest.metadata.resource_version = Some("18".to_string());
        let policy = &mut latest.status.as_mut().unwrap().provisioning.policies[0];
        policy.state = ProvisioningItemState::Pending.as_str().into();
        let mut change = test_policy_create();
        change.action = ProvisioningPolicyAction::Update;
        change.etag = Some("original".into());
        let writes = Arc::new(AtomicUsize::new(0));
        let count = writes.clone();
        let app = Router::new().fallback(move |method: http::Method| {
            let count = count.clone();
            async move {
                if method == http::Method::GET {
                    StatusCode::NOT_FOUND
                } else {
                    count.fetch_add(1, Ordering::SeqCst);
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RustfsAdminClient::new_with_base_url(
            format!("http://{}", listener.local_addr().unwrap()),
            "access",
            "secret",
        );
        change.caller_hash = client.operation_caller_hash();
        change.document_hash = hash_document(
            r#"{"Statement":[{"Effect":"Allow","Action":["s3:GetObject"],"Resource":["arn:aws:s3:::example/*"]}]}"#,
        );
        policy.pending = Some(change);
        let ctx = checkpoint_context(latest.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut run = empty_run(&ctx, &tenant);
        run.previous = previous.clone();
        run.status = previous;
        let credentials = UserCredentialsPreflight {
            checks: vec![UserCredentialsCheck::Checked {
                policy_error: None,
                credentials: Ok(user_credentials("1")),
            }],
            duplicate_access_key_hashes: BTreeSet::new(),
        };
        let retry = reconcile_users(
            &mut run,
            &client,
            &BTreeSet::from(["tenant-policy".into()]),
            &credentials,
        )
        .await;
        let stored = Api::<Tenant>::namespaced(ctx.client.clone(), "storage")
            .get("tenant-a")
            .await
            .unwrap();
        assert_eq!(writes.load(Ordering::SeqCst), 0);
        assert_eq!(
            stored.metadata.resource_version,
            latest.metadata.resource_version
        );
        assert_eq!(
            stored.status.unwrap().provisioning,
            latest.status.unwrap().provisioning
        );
        assert_eq!(retry.unwrap().retry_after, CHECKPOINT_CONFLICT_RETRY);
        assert!(run.checkpoint.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn multiple_user_ownership_checkpoints_use_one_cas_patch() {
        let requests = Arc::new(AtomicUsize::new(0));
        let captured_patch = Arc::new(Mutex::new(Value::Null));
        let user = provisioning_user("app-user-a", "app-user-secret-a", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut first = owned_user_status(ProvisioningUserOwnershipState::PendingCreate, "5");
        first.name = "app-user-a".to_string();
        first.state = ProvisioningItemState::Pending.as_str().to_string();
        first
            .ownership
            .as_mut()
            .expect("ownership should exist")
            .user_name = first.name.clone();
        let mut second = first.clone();
        second.name = "app-user-b".to_string();
        second
            .ownership
            .as_mut()
            .expect("ownership should exist")
            .user_name = second.name.clone();

        let mut latest_tenant = tenant.clone();
        latest_tenant.metadata.resource_version = Some("18".to_string());
        let mut persisted_tenant = latest_tenant.clone();
        persisted_tenant.metadata.resource_version = Some("19".to_string());
        persisted_tenant
            .status
            .as_mut()
            .expect("Tenant should have status")
            .provisioning
            .users = vec![first.clone(), second.clone()];

        let service_requests = requests.clone();
        let service_patch = captured_patch.clone();
        let kube_service = service_fn(move |request: http::Request<KubeBody>| {
            let service_requests = service_requests.clone();
            let service_patch = service_patch.clone();
            let latest_tenant = latest_tenant.clone();
            let persisted_tenant = persisted_tenant.clone();
            async move {
                let attempt = service_requests.fetch_add(1, Ordering::SeqCst);
                let response_tenant = match attempt {
                    0 => {
                        assert_eq!(request.method(), http::Method::GET);
                        latest_tenant
                    }
                    1 => {
                        assert_eq!(request.method(), http::Method::PATCH);
                        let body = request
                            .into_body()
                            .collect()
                            .await
                            .expect("status patch body should be readable")
                            .to_bytes();
                        *service_patch.lock().await =
                            serde_json::from_slice(&body).expect("status patch should be JSON");
                        persisted_tenant
                    }
                    _ => panic!("unexpected Kubernetes request {attempt}"),
                };
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .header("content-type", "application/json")
                        .body(KubeBody::from(
                            serde_json::to_vec(&response_tenant)
                                .expect("Tenant response should serialize"),
                        ))
                        .expect("response should build"),
                )
            }
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-08-02T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };
        persist_user_ownership_checkpoints(&mut run, &[first, second])
            .await
            .expect("all checkpoints should be persisted together");

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        let patch = captured_patch.lock().await;
        assert_eq!(patch["metadata"]["resourceVersion"], "18");
        assert_eq!(
            patch["status"]["provisioning"]["users"]
                .as_array()
                .expect("users should be an array")
                .len(),
            2
        );
    }

    #[test]
    fn forbidden_checkpoint_write_is_permanent_but_conflict_retries() {
        let api_error = |code, reason: &str| {
            kube::Error::Api(kube::error::ErrorResponse {
                status: "Failure".to_string(),
                message: reason.to_string(),
                reason: reason.to_string(),
                code,
            })
        };

        assert!(matches!(
            classify_checkpoint_kube_error(api_error(403, "Forbidden")),
            CheckpointError::Permanent { .. }
        ));
        assert!(matches!(
            classify_checkpoint_kube_error(api_error(409, "Conflict")),
            CheckpointError::Retry(CheckpointRetry {
                retry_after: CHECKPOINT_CONFLICT_RETRY,
                ..
            })
        ));
        assert!(matches!(
            classify_checkpoint_kube_error(api_error(503, "ServiceUnavailable")),
            CheckpointError::Retry(CheckpointRetry {
                retry_after: CHECKPOINT_TRANSIENT_RETRY,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn unmanaged_existing_user_fails_before_credentials_or_policy_writes() {
        let kube_requests = Arc::new(AtomicUsize::new(0));
        let kube_request_count = kube_requests.clone();
        let kube_service = service_fn(move |_request: http::Request<KubeBody>| {
            let kube_request_count = kube_request_count.clone();
            async move {
                kube_request_count.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(KubeBody::empty())
                        .expect("response should build"),
                )
            }
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user.clone(), ProvisioningStatus::default());
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-08-02T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };

        let write_requests = Arc::new(AtomicUsize::new(0));
        let add_requests = write_requests.clone();
        let policy_requests = write_requests.clone();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/users/appuser01",
                get(|| async { user_response("") }),
            )
            .route(
                "/rustfs/admin/v5/users",
                post(move || {
                    let add_requests = add_requests.clone();
                    async move {
                        add_requests.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/rustfs/admin/v5/users/appuser01:setAccess",
                post(move || {
                    let policy_requests = policy_requests.clone();
                    async move {
                        policy_requests.fetch_add(1, Ordering::SeqCst);
                        user_response("readwrite")
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let credentials = user_credentials("1");

        let item = reconcile_user(
            &mut run,
            &client,
            &BTreeSet::from(["readwrite".to_string()]),
            &BTreeSet::new(),
            &user,
            &credentials,
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::UserOwnershipConflict.as_str());
        // A retained name and matching Secret metadata have no principal revision.
        for state in [
            ProvisioningItemState::Ready,
            ProvisioningItemState::Retained,
        ] {
            let mut legacy = owned_user_status(ProvisioningUserOwnershipState::Managed, "1");
            legacy.ownership = None;
            legacy.state = state.as_str().into();
            run.previous.users = vec![legacy];
            let untrusted = reconcile_user(
                &mut run,
                &client,
                &BTreeSet::from(["readwrite".to_string()]),
                &BTreeSet::new(),
                &user,
                &credentials,
            )
            .await;
            assert_eq!(untrusted.reason, Reason::UserOwnershipConflict.as_str());
        }
        assert_eq!(write_requests.load(Ordering::SeqCst), 0);
        assert_eq!(kube_requests.load(Ordering::SeqCst), 0);
        let serialized = serde_json::to_string(&item).expect("status should serialize");
        assert!(!serialized.contains(&credentials.access_key));
        assert!(!serialized.contains(&credentials.secret_key));
        server.abort();
    }

    #[tokio::test]
    async fn new_user_persists_pending_ownership_before_external_writes() {
        let sequence = Arc::new(AtomicUsize::new(0));
        let captured_patch = Arc::new(Mutex::new(Value::Null));
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user.clone(), ProvisioningStatus::default());
        let mut latest_tenant = tenant.clone();
        latest_tenant.metadata.resource_version = Some("18".to_string());
        latest_tenant
            .status
            .as_mut()
            .expect("Tenant should have status")
            .current_state = "latest-controller-state".to_string();
        let kube_sequence = sequence.clone();
        let kube_patch = captured_patch.clone();
        let kube_service = service_fn(move |request: http::Request<KubeBody>| {
            let kube_sequence = kube_sequence.clone();
            let mut latest_tenant = latest_tenant.clone();
            let captured_patch = kube_patch.clone();

            async move {
                if request.method() == http::Method::GET {
                    assert!(request.uri().path().ends_with("/tenants/tenant-a"));
                    assert_eq!(kube_sequence.fetch_add(1, Ordering::SeqCst), 1);
                } else {
                    assert_eq!(request.method(), http::Method::PATCH);
                    assert!(request.uri().path().ends_with("/tenants/tenant-a/status"));
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    let patch: Value = serde_json::from_slice(&body).unwrap();
                    latest_tenant.status =
                        Some(serde_json::from_value(patch["status"].clone()).unwrap());
                    match kube_sequence.fetch_add(1, Ordering::SeqCst) {
                        2 => {
                            assert_eq!(patch["metadata"]["resourceVersion"], "18");
                            latest_tenant.metadata.resource_version = Some("19".into());
                            *captured_patch.lock().await = patch;
                        }
                        4 => {
                            assert_eq!(patch["metadata"]["resourceVersion"], "19");
                            latest_tenant.metadata.resource_version = Some("20".into());
                            let ownership =
                                &patch["status"]["provisioning"]["users"][0]["ownership"];
                            assert_eq!(ownership["principalEtag"], "user-revision");
                            let change = &ownership["pending"];
                            assert_eq!(change["action"], "SetAccess");
                            assert_eq!(change["userEtag"], "user-revision");
                            assert_eq!(change["accessEtag"], "access-revision");
                        }
                        other => panic!("unexpected checkpoint at {other}"),
                    }
                }
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .header("content-type", "application/json")
                        .body(KubeBody::from(serde_json::to_vec(&latest_tenant).unwrap()))
                        .unwrap(),
                )
            }
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-08-02T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };

        let get_sequence = sequence.clone();
        let add_sequence = sequence.clone();
        let policy_sequence = sequence.clone();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/users/appuser01",
                get(move || {
                    let get_sequence = get_sequence.clone();
                    async move {
                        if get_sequence.load(Ordering::SeqCst) == 4 {
                            return user_response("").into_response();
                        }
                        assert_eq!(get_sequence.load(Ordering::SeqCst), 0);
                        get_sequence.store(1, Ordering::SeqCst);
                        StatusCode::NOT_FOUND.into_response()
                    }
                }),
            )
            .route(
                "/rustfs/admin/v5/users",
                post(move || {
                    let add_sequence = add_sequence.clone();
                    async move {
                        assert_eq!(add_sequence.load(Ordering::SeqCst), 3);
                        add_sequence.store(4, Ordering::SeqCst);
                        user_response("")
                    }
                }),
            )
            .route(
                "/rustfs/admin/v5/users/appuser01:setAccess",
                post(move || {
                    let policy_sequence = policy_sequence.clone();
                    async move {
                        assert_eq!(policy_sequence.load(Ordering::SeqCst), 5);
                        policy_sequence.store(6, Ordering::SeqCst);
                        user_response("readwrite")
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let credentials = user_credentials("5");

        let item = reconcile_user(
            &mut run,
            &client,
            &BTreeSet::from(["readwrite".to_string()]),
            &BTreeSet::new(),
            &user,
            &credentials,
        )
        .await;

        assert_eq!(sequence.load(Ordering::SeqCst), 6);
        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(
            item.ownership.as_ref().map(|ownership| ownership.state),
            Some(ProvisioningUserOwnershipState::Managed)
        );
        let patch = captured_patch.lock().await;
        assert_eq!(patch["metadata"]["resourceVersion"], "18");
        assert_eq!(patch["status"]["currentState"], "latest-controller-state");
        let checkpoint = &patch["status"]["provisioning"]["users"][0];
        assert_eq!(checkpoint["name"], "app-user");
        assert_eq!(checkpoint["state"], "Pending");
        assert_eq!(checkpoint["ownership"]["state"], "PendingCreate");
        assert!(checkpoint["ownership"].get("principalEtag").is_none());
        let confirmed = item.ownership.as_ref().unwrap();
        assert_eq!(confirmed.principal_etag.as_deref(), Some("user-revision"));
        assert!(confirmed.pending.is_none());
        assert_eq!(checkpoint["ownership"]["tenantUid"], "tenant-uid-a");
        assert_eq!(checkpoint["ownership"]["userName"], "app-user");
        assert_eq!(
            checkpoint["ownership"]["accessKeyHash"],
            access_key_hash("appuser01")
        );
        let serialized_patch = patch.to_string();
        assert!(!serialized_patch.contains(&credentials.access_key));
        assert!(!serialized_patch.contains(&credentials.secret_key));
        server.abort();
    }

    #[tokio::test]
    async fn pruned_checkpoint_response_fails_before_external_user_writes() {
        let kube_requests = Arc::new(AtomicUsize::new(0));
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user.clone(), ProvisioningStatus::default());
        let mut latest_tenant = tenant.clone();
        latest_tenant.metadata.resource_version = Some("18".to_string());
        let mut pruned_tenant = latest_tenant.clone();
        pruned_tenant.metadata.resource_version = Some("19".to_string());
        pruned_tenant
            .status
            .as_mut()
            .expect("Tenant should have status")
            .provisioning
            .users = vec![ProvisioningUserStatus::new(ProvisioningItemStatus::new(
            "app-user",
            ProvisioningItemState::Pending,
            Reason::ProvisioningPending.as_str(),
        ))];
        let service_requests = kube_requests.clone();
        let kube_service = service_fn(move |request: http::Request<KubeBody>| {
            let service_requests = service_requests.clone();
            let latest_tenant = latest_tenant.clone();
            let pruned_tenant = pruned_tenant.clone();
            async move {
                let attempt = service_requests.fetch_add(1, Ordering::SeqCst);
                let response_tenant = match attempt {
                    0 => {
                        assert_eq!(request.method(), http::Method::GET);
                        latest_tenant
                    }
                    1 => {
                        assert_eq!(request.method(), http::Method::PATCH);
                        pruned_tenant
                    }
                    _ => panic!("unexpected Kubernetes request {attempt}"),
                };
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .header("content-type", "application/json")
                        .body(KubeBody::from(
                            serde_json::to_vec(&response_tenant)
                                .expect("Tenant response should serialize"),
                        ))
                        .expect("response should build"),
                )
            }
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-08-02T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };

        let write_requests = Arc::new(AtomicUsize::new(0));
        let add_requests = write_requests.clone();
        let policy_requests = write_requests.clone();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/users/appuser01",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/rustfs/admin/v5/users",
                post(move || {
                    let add_requests = add_requests.clone();
                    async move {
                        add_requests.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/rustfs/admin/v5/users/appuser01:setAccess",
                post(move || {
                    let policy_requests = policy_requests.clone();
                    async move {
                        policy_requests.fetch_add(1, Ordering::SeqCst);
                        user_response("readwrite")
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");

        let item = reconcile_user(
            &mut run,
            &client,
            &BTreeSet::from(["readwrite".to_string()]),
            &BTreeSet::new(),
            &user,
            &user_credentials("5"),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::UserOwnershipCheckpointFailed.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("CRD"))
        );
        assert_eq!(kube_requests.load(Ordering::SeqCst), 2);
        assert_eq!(write_requests.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn checkpoint_response_with_rewritten_state_is_rejected() {
        let requests = Arc::new(AtomicUsize::new(0));
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut checkpoint = owned_user_status(ProvisioningUserOwnershipState::PendingCreate, "5");
        checkpoint.state = ProvisioningItemState::Pending.as_str().to_string();
        let mut latest_tenant = tenant.clone();
        latest_tenant.metadata.resource_version = Some("18".to_string());
        let mut rewritten_tenant = latest_tenant.clone();
        rewritten_tenant.metadata.resource_version = Some("19".to_string());
        let mut rewritten_checkpoint = checkpoint.clone();
        rewritten_checkpoint.state = ProvisioningItemState::Ready.as_str().to_string();
        rewritten_tenant
            .status
            .as_mut()
            .expect("Tenant should have status")
            .provisioning
            .users = vec![rewritten_checkpoint];
        let service_requests = requests.clone();
        let kube_service = service_fn(move |request: http::Request<KubeBody>| {
            let service_requests = service_requests.clone();
            let latest_tenant = latest_tenant.clone();
            let rewritten_tenant = rewritten_tenant.clone();
            async move {
                let attempt = service_requests.fetch_add(1, Ordering::SeqCst);
                let response_tenant = match attempt {
                    0 => {
                        assert_eq!(request.method(), http::Method::GET);
                        latest_tenant
                    }
                    1 => {
                        assert_eq!(request.method(), http::Method::PATCH);
                        rewritten_tenant
                    }
                    _ => panic!("unexpected Kubernetes request {attempt}"),
                };
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .header("content-type", "application/json")
                        .body(KubeBody::from(
                            serde_json::to_vec(&response_tenant)
                                .expect("Tenant response should serialize"),
                        ))
                        .expect("response should build"),
                )
            }
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-08-02T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };

        let error = persist_user_ownership_checkpoints(&mut run, std::slice::from_ref(&checkpoint))
            .await
            .expect_err("rewritten checkpoint state must be rejected");

        assert!(matches!(error, CheckpointError::Permanent { .. }));
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    fn checkpoint_context(tenant: Tenant) -> Context {
        checkpoint_context_with_policy(tenant, None)
    }

    fn checkpoint_context_with_policy(tenant: Tenant, policy: Option<Value>) -> Context {
        let state = Arc::new(Mutex::new(tenant));
        let service = service_fn(move |request: http::Request<KubeBody>| {
            let state = state.clone();
            let policy = policy.clone();
            async move {
                if request.uri().path().ends_with("/configmaps/policy-source") {
                    return Ok::<_, Infallible>(http::Response::new(KubeBody::from(
                        policy.unwrap().to_string().into_bytes(),
                    )));
                }
                let mut tenant = state.lock().await;
                if request.method() == http::Method::PATCH {
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    let patch: Value = serde_json::from_slice(&body).unwrap();
                    let version = tenant.metadata.resource_version.as_ref().unwrap();
                    assert_eq!(&patch["metadata"]["resourceVersion"], version);
                    tenant.metadata.resource_version =
                        Some((version.parse::<u64>().unwrap() + 1).to_string());
                    tenant.status = Some(serde_json::from_value(patch["status"].clone()).unwrap());
                    assert!(!patch.to_string().contains("super-secret-value"));
                } else {
                    assert_eq!(request.method(), http::Method::GET);
                }
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .header("content-type", "application/json")
                        .body(KubeBody::from(serde_json::to_vec(&*tenant).unwrap()))
                        .unwrap(),
                )
            }
        });
        Context::new(Client::new(service, "default"))
    }

    #[tokio::test]
    async fn lost_user_reset_replays_original_request_and_revision() -> std::io::Result<()> {
        type Resets = Arc<Mutex<Vec<Value>>>;
        let resets = Resets::default();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/users/appuser01",
                get(|State(resets): State<Resets>| async move {
                    let mut response = user_response("read");
                    response.0["etag"] = match resets.lock().await.len() {
                        0 => "user-revision",
                        1 | 2 => "rotated-revision",
                        _ => "rotated-again",
                    }.into();
                    response
                }),
            )
            .route(
                "/rustfs/admin/v5/users/appuser01:resetSecret",
                post(|State(resets): State<Resets>, axum::Json(query): axum::Json<Value>| async move {
                    let mut resets = resets.lock().await;
                    resets.push(query);
                    if resets.len() == 1 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    let etag = if resets.len() == 2 { "rotated-revision" } else { "rotated-again" };
                    axum::Json(serde_json::json!({"sessionsRevoked":true,"etag":etag})).into_response()
                }),
            )
            .with_state(resets.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let user = provisioning_user("app-user", "app-user-secret", "read");
        let policies = BTreeSet::from(["read".into()]);
        let mut previous = owned_user_status(ProvisioningUserOwnershipState::Managed, "5");

        for (version, expected, etag) in [
            ("6", ProvisioningItemState::Pending, "user-revision"),
            ("6", ProvisioningItemState::Ready, "rotated-revision"),
            ("7", ProvisioningItemState::Ready, "rotated-again"),
        ] {
            let tenant = provisioning_test_tenant(
                user.clone(),
                ProvisioningStatus {
                    users: vec![previous.clone()],
                    ..Default::default()
                },
            );
            let ctx = checkpoint_context(tenant.clone());
            let mut run = empty_run(&ctx, &tenant);
            run.previous.users.push(previous);
            previous = reconcile_user(
                &mut run,
                &client,
                &policies,
                &BTreeSet::new(),
                &user,
                &user_credentials(version),
            )
            .await;
            assert_eq!(previous.state, expected.as_str());
            let ownership = previous.ownership.as_ref().unwrap();
            assert_eq!(ownership.principal_etag.as_deref(), Some(etag));
            assert_eq!(
                ownership.pending.is_some(),
                expected == ProvisioningItemState::Pending
            );
        }
        let requests = resets.lock().await;
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["etag"], "user-revision");
        assert_eq!(requests[1]["etag"], requests[0]["etag"]);
        assert_eq!(requests[0]["requestId"], requests[1]["requestId"]);
        assert_ne!(requests[1]["requestId"], requests[2]["requestId"]);
        assert_eq!(requests[2]["etag"], "rotated-revision");
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn user_policy_retry_requires_publication_even_when_the_local_binding_matches()
    -> std::io::Result<()> {
        use axum::body::Bytes;

        #[derive(Default)]
        struct Binding {
            direct: String,
            add_calls: usize,
            sets: Vec<Value>,
        }
        type Shared = Arc<Mutex<Binding>>;
        let binding = Shared::default();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/users/appuser01",
                get(|State(binding): State<Shared>| async move {
                    let binding = binding.lock().await;
                    let mut user = user_response(&binding.direct);
                    if !binding.sets.is_empty() {
                        user.0["accessEtag"] = "visible-revision".into();
                    }
                    user
                }),
            )
            .route(
                "/rustfs/admin/v5/users/appuser01:action",
                post(
                    |State(binding): State<Shared>,
                     axum::extract::Path(action): axum::extract::Path<String>,
                     axum::Json(query): axum::Json<Value>| async move {
                        if action == ":resetSecret" {
                            binding.lock().await.add_calls += 1;
                            return axum::Json(
                                serde_json::json!({"sessionsRevoked":true,"etag":"user-revision"}),
                            )
                            .into_response();
                        }
                        assert_eq!(action, ":setAccess");
                        let mut binding = binding.lock().await;
                        let expected_etag = if binding.sets.len() < 3 {
                            "access-revision"
                        } else {
                            "visible-revision"
                        };
                        assert_eq!(query["etag"], expected_etag);
                        assert!(query["requestId"].is_string());
                        assert_eq!(
                            query["policies"],
                            serde_json::json!(["policies/read", "policies/write"])
                        );
                        binding.direct = "read,write".into();
                        binding.sets.push(query);
                        if binding.sets.len() == 1 {
                            // The server committed the mapping but lost the acknowledgement.
                            let lost =
                                Err::<Bytes, _>(std::io::Error::other("lost policy response"));
                            return Body::from_stream(futures::stream::iter([lost]))
                                .into_response();
                        }
                        if binding.sets.len() == 2 {
                            // The local binding is visible, but a peer still has not acknowledged it.
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        let mut user = user_response(&binding.direct);
                        user.0["accessEtag"] = "visible-revision".into();
                        user.into_response()
                    },
                ),
            )
            .with_state(binding.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let mut user = provisioning_user("app-user", "app-user-secret", "read");
        user.policies.push("write".into());
        let policies = BTreeSet::from(["read".into(), "write".into()]);
        let mut previous = owned_user_status(ProvisioningUserOwnershipState::Managed, "5");

        for (drift, version, expected_state, adds, sets) in [
            (None, "5", ProvisioningItemState::Pending, 0, 1),
            (None, "5", ProvisioningItemState::Pending, 0, 2),
            (None, "5", ProvisioningItemState::Ready, 0, 3),
            (Some("write,read"), "5", ProvisioningItemState::Ready, 0, 3),
            (Some("read"), "5", ProvisioningItemState::Ready, 0, 4),
            (
                Some("read,write,extra"),
                "5",
                ProvisioningItemState::Ready,
                0,
                5,
            ),
            (Some("read,other"), "5", ProvisioningItemState::Ready, 0, 6),
            (None, "6", ProvisioningItemState::Ready, 1, 6),
        ] {
            if let Some(direct) = drift {
                binding.lock().await.direct = direct.to_string();
            }
            let tenant = provisioning_test_tenant(
                user.clone(),
                ProvisioningStatus {
                    users: vec![previous.clone()],
                    ..Default::default()
                },
            );
            let ctx = checkpoint_context(tenant.clone());
            let mut run = empty_run(&ctx, &tenant);
            run.previous.users.push(previous);
            previous = reconcile_user(
                &mut run,
                &client,
                &policies,
                &BTreeSet::new(),
                &user,
                &user_credentials(version),
            )
            .await;
            assert_eq!(previous.state, expected_state.as_str());
            let live = binding.lock().await;
            assert_eq!((live.add_calls, live.sets.len()), (adds, sets));
            let pending = previous.ownership.as_ref().unwrap().pending.as_ref();
            if expected_state == ProvisioningItemState::Pending {
                let pending = pending.unwrap();
                assert_eq!(pending.request_id, live.sets[0]["requestId"]);
                assert_eq!(pending.access_etag.as_deref(), Some("access-revision"));
            } else {
                assert!(pending.is_none());
            }
            if sets >= 3 {
                assert_eq!(live.sets[0], live.sets[1]);
                assert_eq!(live.sets[1], live.sets[2]);
            }
            if sets > 3 {
                assert_ne!(live.sets[2]["requestId"], live.sets[3]["requestId"]);
            }
            assert!(matches!(live.direct.as_str(), "read,write" | "write,read"));
        }
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn pending_user_checkpoint_recovers_after_create_before_status_crash() {
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let mut previous_user =
            owned_user_status(ProvisioningUserOwnershipState::PendingCreate, "5");
        let original = RustfsAdminClient::new_with_base_url("http://127.0.0.1", "access", "secret");
        let pending = next_user_change(&original, &user, &user_credentials("5"), None, true)
            .unwrap()
            .unwrap();
        let replay_id = pending.request_id.clone();
        previous_user.ownership.as_mut().unwrap().pending = Some(pending);
        let previous = ProvisioningStatus {
            users: vec![previous_user],
            ..Default::default()
        };
        let tenant = provisioning_test_tenant(user.clone(), previous.clone());
        let ctx = checkpoint_context(tenant.clone());
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous,
            now: "2026-08-02T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };

        let add_requests = Arc::new(AtomicUsize::new(0));
        let policy_requests = Arc::new(AtomicUsize::new(0));
        let add_count = add_requests.clone();
        let policy_count = policy_requests.clone();
        let replays = Arc::new(AtomicUsize::new(0));
        let replay_count = replays.clone();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/users",
                post(move |axum::extract::RawQuery(query): axum::extract::RawQuery| {
                    let replay_id = replay_id.clone();
                    let replay_count = replay_count.clone();
                    async move {
                        assert!(query.unwrap().split('&').any(|part| part == format!("requestId={replay_id}")));
                        replay_count.fetch_add(1, Ordering::SeqCst);
                        user_response("")
                    }
                }),
            )
            .route(
                "/rustfs/admin/v5/users/appuser01",
                get(|| async { user_response("") }),
            )
            .route(
                "/rustfs/admin/v5/users/appuser01:action",
                post(
                    move |axum::extract::Path(action): axum::extract::Path<String>| {
                        let add_count = add_count.clone();
                        let policy_count = policy_count.clone();

                        async move {
                            if action == ":resetSecret" {
                                add_count.fetch_add(1, Ordering::SeqCst);
                                return axum::Json(serde_json::json!({"sessionsRevoked":true,"etag":"user-revision"}));
                            }
                            assert_eq!(action, ":setAccess");

                            policy_count.fetch_add(1, Ordering::SeqCst);
                            user_response("readwrite")
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");

        let policies = BTreeSet::from(["readwrite".to_string()]);
        for invalid in ["missing", "caller", "secret", "request"] {
            let mut old = run.previous.clone();
            let proof = old.users[0].ownership.as_mut().unwrap();
            match invalid {
                "missing" => proof.pending = None,
                "caller" => proof.pending.as_mut().unwrap().caller_hash = "other".into(),
                "secret" => proof.pending.as_mut().unwrap().secret_resource_version = "6".into(),
                _ => proof.pending.as_mut().unwrap().request_id = uuid::Uuid::nil().to_string(),
            }
            let stale = provisioning_test_tenant(user.clone(), old.clone());
            let kube = checkpoint_context(stale.clone());
            let mut blocked = empty_run(&kube, &stale);
            blocked.previous = old;
            let result = reconcile_user(
                &mut blocked,
                &client,
                &policies,
                &BTreeSet::new(),
                &user,
                &user_credentials("5"),
            )
            .await;
            assert_eq!(
                result.reason,
                Reason::UserOwnershipConflict.as_str(),
                "{invalid}"
            );
            assert!(blocked.checkpoint.is_none());
            assert_eq!(policy_requests.load(Ordering::SeqCst), 0);
            assert_eq!(replays.load(Ordering::SeqCst), 0);
        }
        let item = reconcile_user(
            &mut run,
            &client,
            &BTreeSet::from(["readwrite".to_string()]),
            &BTreeSet::new(),
            &user,
            &user_credentials("5"),
        )
        .await;

        assert_eq!(replays.load(Ordering::SeqCst), 1);
        assert_eq!(add_requests.load(Ordering::SeqCst), 0);
        assert_eq!(policy_requests.load(Ordering::SeqCst), 1);
        // The credential was already observed. Only the new policy intent needs a checkpoint.
        let checkpoint = run.checkpoint.as_ref().unwrap();
        assert_eq!(
            checkpoint.tenant.metadata.resource_version.as_deref(),
            Some("18")
        );
        let pending = &checkpoint
            .tenant
            .status
            .as_ref()
            .unwrap()
            .provisioning
            .users[0]
            .ownership
            .as_ref()
            .unwrap()
            .pending;
        assert_eq!(
            pending.as_ref().unwrap().action,
            ProvisioningUserAction::SetAccess
        );
        assert_eq!(
            item.ownership.as_ref().map(|ownership| ownership.state),
            Some(ProvisioningUserOwnershipState::Managed)
        );
        server.abort();
    }

    #[tokio::test]
    async fn retained_managed_user_is_checkpointed_before_readd_and_secret_rotation() {
        let sequence = Arc::new(AtomicUsize::new(0));
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let mut previous_user = owned_user_status(ProvisioningUserOwnershipState::Managed, "4");
        previous_user.state = ProvisioningItemState::Retained.as_str().to_string();
        let previous = ProvisioningStatus {
            users: vec![previous_user],
            ..Default::default()
        };
        let tenant = provisioning_test_tenant(user.clone(), previous.clone());
        let mut latest_tenant = tenant.clone();
        latest_tenant.metadata.resource_version = Some("18".to_string());
        let kube_sequence = sequence.clone();
        let kube_service = service_fn(move |request: http::Request<KubeBody>| {
            let kube_sequence = kube_sequence.clone();
            let mut latest_tenant = latest_tenant.clone();

            async move {
                if request.method() == http::Method::GET {
                    assert!(request.uri().path().ends_with("/tenants/tenant-a"));
                    assert_eq!(kube_sequence.fetch_add(1, Ordering::SeqCst), 1);
                } else {
                    assert_eq!(request.method(), http::Method::PATCH);
                    assert!(request.uri().path().ends_with("/tenants/tenant-a/status"));
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    let patch: Value = serde_json::from_slice(&body).unwrap();
                    latest_tenant.status =
                        Some(serde_json::from_value(patch["status"].clone()).unwrap());
                    match kube_sequence.fetch_add(1, Ordering::SeqCst) {
                        2 => {
                            assert_eq!(patch["metadata"]["resourceVersion"], "18");
                            latest_tenant.metadata.resource_version = Some("19".into());
                            let checkpoint = &patch["status"]["provisioning"]["users"][0];
                            assert_eq!(checkpoint["observedSecretResourceVersion"], "4");
                            assert_eq!(checkpoint["ownership"]["pending"]["action"], "ResetSecret");
                        }
                        4 => {
                            assert_eq!(patch["metadata"]["resourceVersion"], "19");
                            latest_tenant.metadata.resource_version = Some("20".into());
                            let ownership =
                                &patch["status"]["provisioning"]["users"][0]["ownership"];
                            assert_eq!(ownership["principalEtag"], "user-revision");
                            let change = &ownership["pending"];
                            assert_eq!(change["action"], "SetAccess");
                            assert_eq!(change["userEtag"], "user-revision");
                            assert_eq!(change["accessEtag"], "access-revision");
                        }
                        other => panic!("unexpected checkpoint at {other}"),
                    }
                }
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .header("content-type", "application/json")
                        .body(KubeBody::from(serde_json::to_vec(&latest_tenant).unwrap()))
                        .unwrap(),
                )
            }
        });
        let ctx = Context::new(Client::new(kube_service, "default"));
        let mut run = ProvisioningRun {
            ctx: &ctx,
            tenant: &tenant,
            namespace: "storage",
            previous,
            now: "2026-08-02T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        };

        let add_requests = Arc::new(AtomicUsize::new(0));
        let policy_requests = Arc::new(AtomicUsize::new(0));
        let add_count = add_requests.clone();
        let policy_count = policy_requests.clone();
        let get_sequence = sequence.clone();
        let add_sequence = sequence.clone();
        let policy_sequence = sequence.clone();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/users/appuser01",
                get(move || {
                    let get_sequence = get_sequence.clone();
                    async move {
                        if get_sequence.load(Ordering::SeqCst) == 4 {
                            return user_response("");
                        }
                        assert_eq!(get_sequence.load(Ordering::SeqCst), 0);
                        get_sequence.store(1, Ordering::SeqCst);
                        user_response("")
                    }
                }),
            )
            .route(
                "/rustfs/admin/v5/users/appuser01:action",
                post(
                    move |axum::extract::Path(action): axum::extract::Path<String>| {
                        let add_count = add_count.clone();
                        let policy_count = policy_count.clone();
                        let add_sequence = add_sequence.clone();
                        let policy_sequence = policy_sequence.clone();
                        async move {
                            if action == ":resetSecret" {
                                assert_eq!(add_sequence.load(Ordering::SeqCst), 3);
                                add_sequence.store(4, Ordering::SeqCst);
                                add_count.fetch_add(1, Ordering::SeqCst);
                                return axum::Json(serde_json::json!({"sessionsRevoked":true,"etag":"user-revision"}));
                            }
                            assert_eq!(action, ":setAccess");

                            assert_eq!(policy_sequence.load(Ordering::SeqCst), 5);
                            policy_sequence.store(6, Ordering::SeqCst);
                            policy_count.fetch_add(1, Ordering::SeqCst);
                            user_response("readwrite")
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");

        let item = reconcile_user(
            &mut run,
            &client,
            &BTreeSet::from(["readwrite".to_string()]),
            &BTreeSet::new(),
            &user,
            &user_credentials("5"),
        )
        .await;

        assert_eq!(add_requests.load(Ordering::SeqCst), 1);
        assert_eq!(policy_requests.load(Ordering::SeqCst), 1);
        assert_eq!(sequence.load(Ordering::SeqCst), 6);
        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(item.observed_secret_resource_version.as_deref(), Some("5"));
        assert_eq!(
            item.ownership.as_ref().map(|ownership| ownership.state),
            Some(ProvisioningUserOwnershipState::Managed)
        );
        server.abort();
    }

    #[test]
    fn policy_document_hash_uses_compact_json() {
        let normalized = normalize_policy_document(
            r#"{
                "Version": "2012-10-17",
                "Statement": []
            }"#,
        )
        .expect("policy should normalize");

        assert_eq!(normalized, r#"{"Statement":[],"Version":"2012-10-17"}"#);
        assert!(hash_document(&normalized).starts_with("sha256:"));
    }

    #[test]
    fn policy_document_preserves_raw_write_document() {
        let raw = r#"{
            "Version": "2012-10-17",
            "Statement": [
                {
                    "Effect": "Allow",
                    "Action": ["s3:PutObject", "s3:GetObject"],
                    "Resource": "arn:aws:s3:::app-data/*"
                }
            ]
        }"#;

        let document = PolicyDocument::parse(raw).expect("policy should parse");
        let normalized: Value =
            serde_json::from_str(&document.normalized).expect("normalized policy should be JSON");

        assert_eq!(document.raw, raw);
        assert_eq!(
            normalized["Statement"][0]["Action"],
            serde_json::json!(["s3:GetObject", "s3:PutObject"])
        );
    }

    #[test]
    fn pending_policy_requests_bind_the_original_caller_target_payload_and_revision() {
        let tenant = provisioning_test_tenant(
            provisioning_user("app-user", "app-user-secret", "managed"),
            ProvisioningStatus::default(),
        );
        let client = RustfsAdminClient::new_with_base_url("http://127.0.0.1:1", "access", "secret");
        let other = RustfsAdminClient::new_with_base_url("http://127.0.0.1:1", "other", "secret");
        let document = |raw: &str| PolicyDocument {
            raw: raw.into(),
            normalized: normalize_canned_policy_document(raw).unwrap(),
        };
        let desired = document(r#"{"Statement":[{"Action":"s3:GetObject"}]}"#);
        let equivalent = document(r#"{"Statement":[{"Action":["s3:GetObject"]}]}"#);
        assert_eq!(desired.normalized, equivalent.normalized);
        let initial = RustfsPolicySnapshot {
            document: "{}".into(),
            etag: Some("first".into()),
        };
        let pending =
            policy_change(&tenant, &client, "managed", &desired, Some(&initial), None).unwrap();
        let resume = |name: &str,
                      caller: &RustfsAdminClient,
                      doc: &PolicyDocument,
                      live: Option<&RustfsPolicySnapshot>,
                      change: &ProvisioningPolicyChange| {
            policy_change(&tenant, caller, name, doc, live, Some(change))
        };
        assert_eq!(
            resume("managed", &client, &desired, Some(&initial), &pending).as_ref(),
            Some(&pending)
        );
        assert!(resume("managed", &other, &desired, Some(&initial), &pending).is_none());
        assert!(resume("changed", &client, &desired, Some(&initial), &pending).is_none());
        assert!(resume("managed", &client, &equivalent, Some(&initial), &pending).is_none());
        assert!(resume("managed", &client, &desired, None, &pending).is_none());
        let replacement = RustfsPolicySnapshot {
            document: "{}".into(),
            etag: Some("replacement".into()),
        };
        assert!(resume("managed", &client, &desired, Some(&replacement), &pending).is_none());
        let mut changed = pending.clone();
        changed.action = ProvisioningPolicyAction::Create;
        assert!(resume("managed", &client, &desired, Some(&initial), &changed).is_none());
        let mut changed = pending.clone();
        changed.tenant_uid = "other-tenant".into();
        assert!(resume("managed", &client, &desired, Some(&initial), &changed).is_none());
        let mut changed = pending.clone();
        changed.request_id = uuid::Uuid::nil().to_string();
        assert!(resume("managed", &client, &desired, Some(&initial), &changed).is_none());
        let next =
            policy_change(&tenant, &client, "managed", &desired, Some(&initial), None).unwrap();
        assert_ne!(pending.request_id, next.request_id);
    }

    #[derive(Clone, Copy, Debug)]
    enum PolicyRace {
        Created,
        Replaced,
        Deleted,
        ChangedAfterWrite,
        ChangedReceipt,
        MissingRevision,
        MissingReceipt,
        UnpublishedCreate,
        UnpublishedUpdate,
    }

    async fn policy_race(race: PolicyRace) {
        use axum::Json;
        use http::Method;
        use serde_json::json;
        let initial = json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:GetObject"],"Resource":["arn:aws:s3:::app-data/*"]}]});
        let desired = json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:PutObject"],"Resource":["arn:aws:s3:::app-data/*"]}]});
        let other = json!({"Version":"2012-10-17","Statement":[{"Effect":"Deny","Action":["s3:*"],"Resource":["arn:aws:s3:::app-data/*"]}]});
        let absent = matches!(race, PolicyRace::Created | PolicyRace::UnpublishedCreate);
        let publication = matches!(
            race,
            PolicyRace::UnpublishedCreate | PolicyRace::UnpublishedUpdate
        );
        let original_hash =
            hash_document(&normalize_policy_document(&initial.to_string()).unwrap());
        let config =
            json!({"metadata":{"name":"policy-source"},"data":{"policy.json":desired.to_string()}});
        let mut tenant = provisioning_test_tenant(
            provisioning_user("app-user", "app-user-secret", "managed"),
            ProvisioningStatus::default(),
        );
        let spec = ProvisioningPolicy {
            name: "managed".into(),
            document: PolicyDocumentSource {
                config_map_key_ref: ConfigMapKeyReference {
                    name: "policy-source".into(),
                    key: "policy.json".into(),
                },
            },
            ..Default::default()
        };
        tenant.spec.policies.push(spec.clone());
        if !absent {
            let mut previous = ProvisioningItemStatus::new(
                "managed",
                ProvisioningItemState::Ready,
                Reason::ProvisioningConfigured.as_str(),
            );
            previous.last_applied_hash = Some(original_hash.clone());
            previous.last_applied_generation = Some(2);
            tenant
                .status
                .as_mut()
                .unwrap()
                .provisioning
                .policies
                .push(ProvisioningPolicyStatus {
                    item: previous,
                    pending: None,
                });
        }
        let ctx = checkpoint_context_with_policy(tenant.clone(), Some(config.clone()));
        let mut run = empty_run(&ctx, &tenant);
        run.previous = tenant.status.as_ref().unwrap().provisioning.clone();
        let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let reads = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback(
            move |method: Method,
                  uri: http::Uri,
                  headers: http::HeaderMap,
                  body: axum::body::Bytes| {
                let (tx, reads, writes, initial, desired, other) = (
                    tx.clone(),
                    reads.clone(),
                    writes.clone(),
                    initial.clone(),
                    desired.clone(),
                    other.clone(),
                );
                async move {
                    assert!(
                        headers[http::header::AUTHORIZATION]
                            .to_str()
                            .unwrap()
                            .starts_with("AWS4-HMAC-SHA256 Credential=access/")
                    );
                    if method == Method::GET {
                        if uri.path().ends_with("/policies") {
                            return Json(if absent && writes.load(Ordering::SeqCst) == 0 {
                                json!({"policies":[]})
                            } else {
                                json!({"policies":[{"name":"policies/managed"}]})
                            })
                            .into_response();
                        }
                        assert_eq!(uri.path(), "/rustfs/admin/v5/policies/managed");
                        if matches!(race, PolicyRace::MissingRevision) {
                            return Json(json!({"name":"policies/managed","document":initial}))
                                .into_response();
                        }
                        let (etag, document) = if writes.load(Ordering::SeqCst) > 0 {
                            match race {
                                PolicyRace::ChangedAfterWrite => ("written", other),
                                PolicyRace::ChangedReceipt => ("replacement", desired),
                                _ => ("written", desired),
                            }
                        } else if !absent && reads.fetch_add(1, Ordering::SeqCst) == 0 {
                            ("observed", initial)
                        } else {
                            match race {
                                PolicyRace::Created | PolicyRace::Replaced => {
                                    ("replacement", other)
                                }
                                PolicyRace::Deleted => {
                                    return StatusCode::NOT_FOUND.into_response();
                                }
                                _ => ("observed", initial),
                            }
                        };
                        return Json(
                            json!({"name":"policies/managed","document":document,"etag":etag}),
                        )
                        .into_response();
                    }
                    let input: Value = serde_json::from_slice(&body).unwrap();
                    let id = uri
                        .query()
                        .unwrap()
                        .split('&')
                        .find_map(|p| p.strip_prefix("requestId="))
                        .unwrap()
                        .to_owned();
                    tx.send((method.clone(), input["etag"].clone(), id))
                        .unwrap();
                    assert_eq!(input["document"], desired);
                    if matches!(race, PolicyRace::MissingReceipt) {
                        return Json(json!({"name":"policies/managed","builtIn":false}))
                            .into_response();
                    }
                    let attempt = writes.fetch_add(1, Ordering::SeqCst);
                    if publication && attempt < 2 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    if (matches!(race, PolicyRace::Created) && method == Method::POST)
                        || (matches!(race, PolicyRace::Replaced | PolicyRace::Deleted)
                            && method == Method::PATCH
                            && input["etag"] == "observed")
                    {
                        return StatusCode::CONFLICT.into_response();
                    }
                    Json(json!({"name":"policies/managed","etag":"written","builtIn":false}))
                        .into_response()
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RustfsAdminClient::new_with_base_url(
            format!("http://{}", listener.local_addr().unwrap()),
            "access",
            "secret",
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut policies = load_live_policies(&client, &tenant).await.unwrap();
        let result = reconcile_policy(&mut run, &client, &mut policies, &spec)
            .await
            .unwrap();
        let expected = if absent {
            (Method::POST, Value::Null)
        } else {
            (Method::PATCH, json!("observed"))
        };
        if publication {
            assert_eq!(result.state, ProvisioningItemState::Pending.as_str());
            let first = calls.try_recv().unwrap();
            assert_eq!((first.0.clone(), first.1.clone()), expected);
            let mut restored = run
                .checkpoint
                .take()
                .expect("request saved before writing")
                .tenant;
            let saved = &restored.status.as_ref().unwrap().provisioning.policies[0];
            assert_eq!(saved.pending, result.pending);
            assert_eq!(saved.pending.as_ref().unwrap().request_id, first.2);
            for expected in [ProvisioningItemState::Pending, ProvisioningItemState::Ready] {
                let ctx = checkpoint_context_with_policy(restored.clone(), Some(config.clone()));
                let mut resumed = empty_run(&ctx, &restored);
                resumed.previous = restored.status.as_ref().unwrap().provisioning.clone();
                let mut policies = load_live_policies(&client, &restored).await.unwrap();
                assert_eq!(policies["managed"].etag.as_deref(), Some("written"));
                let item = reconcile_policy(&mut resumed, &client, &mut policies, &spec)
                    .await
                    .unwrap();
                assert_eq!(item.state, expected.as_str(), "{race:?}");
                assert_eq!(calls.try_recv().unwrap(), first);
                if expected == ProvisioningItemState::Ready {
                    assert_eq!(item.last_applied_hash, item.desired_hash);
                    assert!(item.pending.is_none());
                } else {
                    assert_eq!(item.pending.as_ref().unwrap().request_id, first.2);
                }
                restored.status.as_mut().unwrap().provisioning.policies = vec![item];
            }
            assert!(calls.try_recv().is_err());
            server.abort();
            return;
        }
        if !matches!(race, PolicyRace::MissingRevision) {
            let (method, etag, _) = calls.try_recv().unwrap();
            assert_eq!((method, etag), expected, "{race:?}");
        }
        assert!(calls.try_recv().is_err());
        assert_ne!(
            result.state,
            ProvisioningItemState::Ready.as_str(),
            "{race:?}"
        );
        if !matches!(race, PolicyRace::MissingReceipt) {
            assert_eq!(result.reason, Reason::PolicyConflict.as_str(), "{race:?}");
        }
        assert_eq!(
            policies
                .get("managed")
                .map(|policy| hash_document(&policy.document)),
            (!absent).then_some(original_hash.clone())
        );
        assert_eq!(result.last_applied_hash, (!absent).then_some(original_hash));
        assert_eq!(result.last_applied_generation, (!absent).then_some(2));
        server.abort();
    }

    #[tokio::test]
    async fn policy_publication_requires_the_original_create_request() {
        policy_race(PolicyRace::UnpublishedCreate).await;
    }

    #[tokio::test]
    async fn policy_publication_requires_the_original_update_request() {
        policy_race(PolicyRace::UnpublishedUpdate).await;
    }

    #[tokio::test]
    async fn policy_create_cannot_replace_a_concurrent_owner() {
        policy_race(PolicyRace::Created).await;
    }

    #[tokio::test]
    async fn policy_update_cannot_refresh_a_concurrent_revision() {
        policy_race(PolicyRace::Replaced).await;
    }

    #[tokio::test]
    async fn policy_update_cannot_recreate_a_deleted_policy() {
        policy_race(PolicyRace::Deleted).await;
    }

    #[tokio::test]
    async fn policy_readback_must_match_both_receipt_and_desired_document() {
        policy_race(PolicyRace::ChangedAfterWrite).await;
        policy_race(PolicyRace::ChangedReceipt).await;
    }

    #[tokio::test]
    async fn policy_write_requires_the_observed_revision_and_a_complete_receipt() {
        policy_race(PolicyRace::MissingRevision).await;
        policy_race(PolicyRace::MissingReceipt).await;
    }

    #[tokio::test]
    async fn a_recreated_user_with_the_same_key_cannot_receive_managed_access_or_credentials() {
        use serde_json::json;
        let writes = Arc::new(AtomicUsize::new(0));
        let observed = writes.clone();
        let app = Router::new().fallback(move |method: http::Method| {
            let observed = observed.clone();
            async move {
                if method != http::Method::GET {
                    observed.fetch_add(1, Ordering::SeqCst);
                }
                let mut user = user_response("");
                user.0["etag"] = json!("recreated");
                user.0["accessEtag"] = json!("replacement-access");
                user
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RustfsAdminClient::new_with_base_url(
            format!("http://{}", listener.local_addr().unwrap()),
            "access",
            "secret",
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let user = provisioning_user("app-user", "app-user-secret", "read");
        let policies = BTreeSet::from(["read".into()]);
        for version in ["5", "6"] {
            let previous = owned_user_status(ProvisioningUserOwnershipState::Managed, "5");
            let tenant = provisioning_test_tenant(
                user.clone(),
                ProvisioningStatus {
                    users: vec![previous.clone()],
                    ..Default::default()
                },
            );
            let ctx = checkpoint_context(tenant.clone());
            let mut run = empty_run(&ctx, &tenant);
            run.previous.users.push(previous.clone());
            let item = reconcile_user(
                &mut run,
                &client,
                &policies,
                &BTreeSet::new(),
                &user,
                &user_credentials(version),
            )
            .await;
            assert_eq!(writes.load(Ordering::SeqCst), 0);
            assert_eq!(item.reason, Reason::UserOwnershipConflict.as_str());
            assert_eq!(item.ownership, previous.ownership);
            assert!(run.checkpoint.is_none());
        }
        server.abort();
    }

    fn test_policy_create() -> ProvisioningPolicyChange {
        ProvisioningPolicyChange {
            action: ProvisioningPolicyAction::Create,
            request_id: uuid::Uuid::new_v4().to_string(),
            policy_name: "tenant-policy".into(),
            tenant_uid: "tenant-uid-a".into(),
            caller_hash: String::new(),
            document_hash: String::new(),
            etag: None,
        }
    }

    #[tokio::test]
    async fn apply_policy_preserves_document_semantics() {
        let raw = r#"{
            "Version": "2012-10-17",
            "Statement": [
                {
                    "Effect": "Deny",
                    "NotAction": ["s3:PutObject", "s3:GetObject"],
                    "NotResource": [
                        "arn:aws:s3:::app-data/public/*",
                        "arn:aws:s3:::app-data/private/*"
                    ]
                }
            ]
        }"#;
        let capture = PolicyApplyCapture::default();
        let route_capture = capture.clone();
        let live_document = raw.to_string();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/policies",
                post(
                    move |State(c): State<PolicyApplyCapture>, req: Request<Body>| async move {
                        let body_bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
                            .await
                            .expect("request body should be readable");
                        *c.body.lock().await =
                            String::from_utf8(body_bytes.to_vec()).expect("body should be UTF-8");

                        axum::Json(serde_json::json!({"name":"policies/tenant-policy","etag":"written","builtIn":false}))
                    },
                ),
            )
            .route(
                "/rustfs/admin/v5/policies/tenant-policy",
                get(move |State(c):State<PolicyApplyCapture>| {
                    let live_document = live_document.clone();
                    async move {
                        if c.body.lock().await.is_empty(){return StatusCode::NOT_FOUND.into_response();}
                        axum::Json(serde_json::json!({"name":"policies/tenant-policy","etag":"written","builtIn":false,"document":serde_json::from_str::<Value>(&live_document).unwrap()})).into_response()
                    }
                }),
            )
            .with_state(route_capture);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let mut live_policies = BTreeMap::new();

        let applied_hash = apply_policy(&client, &mut live_policies, &test_policy_create(), raw)
            .await
            .expect("policy should apply");

        assert_eq!(
            serde_json::from_str::<Value>(&capture.body.lock().await).unwrap()["document"],
            serde_json::from_str::<Value>(raw).unwrap()
        );
        assert_eq!(
            applied_hash,
            hash_document(
                &live_policies
                    .get("tenant-policy")
                    .expect("live policy should be cached")
                    .document
            )
        );
        server.abort();
    }

    #[tokio::test]
    async fn apply_policy_includes_upstream_policy_parse_error() {
        let router = Router::new().route(
            "/rustfs/admin/v5/policies",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    r#"<Error><Code>InvalidRequest</Code><Message>invalid resource: unknown &quot;*&quot;</Message></Error>"#,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let mut live_policies = BTreeMap::new();
        let raw = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"s3:*","Resource":"*"}]}"#;

        let error = apply_policy(&client, &mut live_policies, &test_policy_create(), raw)
            .await
            .expect_err("RustFS policy parse error should fail provisioning");

        assert_eq!(
            format!("failed to apply RustFS policy 'tenant-policy': {error}"),
            r#"failed to apply RustFS policy 'tenant-policy': upstream returned 400 Bad Request: InvalidRequest: invalid resource: unknown "*""#
        );
        server.abort();
    }

    #[tokio::test]
    async fn rotated_user_secret_uses_observed_revision() {
        let capture = UserCredentialCapture::default();
        let route_capture = capture.clone();
        let router = Router::new()
            .route(
                "/rustfs/admin/v5/users/appuser01:resetSecret",
                post(
                    move |State(c): State<UserCredentialCapture>, req: Request<Body>| async move {
                        let body_bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
                            .await
                            .expect("request body should be readable");
                        *c.body.lock().await =
                            String::from_utf8(body_bytes.to_vec()).expect("body should be UTF-8");

                        axum::Json(
                            serde_json::json!({"sessionsRevoked":true,"etag":"user-revision"}),
                        )
                    },
                ),
            )
            .with_state(route_capture);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let mut previous = ProvisioningItemStatus::new(
            "app-user",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        previous.observed_secret_resource_version = Some("1".to_string());
        previous.observed_secret_name = Some("app-user".to_string());
        previous.last_applied_access_key_hash = Some(access_key_hash("appuser01"));
        let previous = ProvisioningUserStatus::new(previous);
        let credentials = UserCredentials {
            access_key: "appuser01".to_string(),
            secret_key: "rotated-secret".to_string(),
            secret_name: "app-user".to_string(),
            resource_version: Some("2".to_string()),
        };

        let change = next_user_change(
            &client,
            &provisioning_user("app-user", "app-user", "read"),
            &credentials,
            Some(&RustfsUserInfo {
                etag: Some("current".into()),
                ..Default::default()
            }),
            user_credentials_need_apply(Some(&previous), &credentials, true),
        )
        .expect("valid request")
        .expect("rotation is required");
        let applied = sync_user_credentials(&client, &credentials, &change)
            .await
            .expect("rotated secret should be applied");
        assert_eq!(applied, "user-revision");
        assert_eq!(
            serde_json::from_str::<Value>(&capture.body.lock().await)
                .expect("request body should be JSON"),
            serde_json::json!({"newSecretKey": "rotated-secret", "etag":"current","requestId":change.request_id})
        );
        server.abort();
    }

    #[test]
    fn unchanged_user_secret_version_skips_credentials_write() {
        let mut previous = ProvisioningItemStatus::new(
            "app-user",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        previous.observed_secret_resource_version = Some("1".to_string());
        previous.observed_secret_name = Some("app-user".to_string());
        previous.last_applied_access_key_hash = Some(access_key_hash("appuser01"));
        let previous = ProvisioningUserStatus::new(previous);
        let credentials = UserCredentials {
            access_key: "appuser01".to_string(),
            secret_key: "unchanged-secret".to_string(),
            secret_name: "app-user".to_string(),
            resource_version: Some("1".to_string()),
        };

        assert!(!user_credentials_need_apply(
            Some(&previous),
            &credentials,
            true
        ));
    }

    #[test]
    fn changed_user_secret_reference_requires_credentials_write() {
        let mut previous = ProvisioningItemStatus::new(
            "app-user",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        previous.observed_secret_resource_version = Some("1".to_string());
        previous.observed_secret_name = Some("app-user".to_string());
        previous.last_applied_access_key_hash = Some(access_key_hash("appuser01"));
        let previous = ProvisioningUserStatus::new(previous);
        let credentials = UserCredentials {
            access_key: "appuser01".to_string(),
            secret_key: "rotated-secret".to_string(),
            secret_name: "rustfs-user-app-user".to_string(),
            resource_version: Some("1".to_string()),
        };

        assert!(user_credentials_need_apply(
            Some(&previous),
            &credentials,
            true
        ));
    }

    #[test]
    fn legacy_user_status_records_secret_identity_with_one_credentials_write() {
        let mut previous = ProvisioningItemStatus::new(
            "app-user",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        previous.observed_secret_resource_version = Some("1".to_string());
        previous.last_applied_access_key_hash = Some(access_key_hash("appuser01"));
        let previous = ProvisioningUserStatus::new(previous);
        let credentials = UserCredentials {
            access_key: "appuser01".to_string(),
            secret_key: "unchanged-secret".to_string(),
            secret_name: "app-user".to_string(),
            resource_version: Some("1".to_string()),
        };

        assert!(user_credentials_need_apply(
            Some(&previous),
            &credentials,
            true
        ));
    }

    #[test]
    fn changed_user_access_key_is_rejected() {
        let mut previous = ProvisioningItemStatus::new(
            "app-user",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        previous.last_applied_access_key_hash = Some(access_key_hash("appuser01"));
        let previous = ProvisioningUserStatus::new(previous);
        let credentials = UserCredentials {
            access_key: "otheruser".to_string(),
            secret_key: "rotated-secret".to_string(),
            secret_name: "app-user".to_string(),
            resource_version: Some("2".to_string()),
        };

        assert!(user_access_key_changed(Some(&previous), &credentials));
    }

    #[test]
    fn policy_document_normalization_preserves_deny_fields() {
        let normalized = normalize_policy_document(
            r#"{
                "ID": "policy-id",
                "Version": "2012-10-17",
                "Statement": [
                    {
                        "Sid": "deny-selected",
                        "Effect": "Deny",
                        "NotAction": ["s3:PutObject", "s3:GetObject"],
                        "NotResource": [
                            "arn:aws:s3:::app-data/public/*",
                            "arn:aws:s3:::app-data/private/*"
                        ],
                        "Condition": {
                            "StringLike": {
                                "s3:prefix": ["private/*"]
                            }
                        },
                        "Principal": "*"
                    }
                ]
            }"#,
        )
        .expect("policy should normalize");
        let normalized: Value =
            serde_json::from_str(&normalized).expect("normalized policy should be JSON");
        let statement = &normalized["Statement"][0];

        assert_eq!(normalized["ID"], "policy-id");
        assert_eq!(statement["Sid"], "deny-selected");
        assert_eq!(
            statement["NotAction"],
            serde_json::json!(["s3:GetObject", "s3:PutObject"])
        );
        assert_eq!(
            statement["NotResource"],
            serde_json::json!([
                "arn:aws:s3:::app-data/private/*",
                "arn:aws:s3:::app-data/public/*"
            ])
        );
        assert_eq!(statement["Principal"], "*");
        assert!(statement["Condition"].is_object());
    }

    #[test]
    fn stale_policy_status_is_ready_when_live_policy_matches_desired() {
        let mut previous = ProvisioningItemStatus::new(
            "app-policy",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        previous.last_applied_hash = Some("sha256:old".to_string());

        let action = policy_reconcile_action(
            Some(&previous),
            Some("sha256:new"),
            "sha256:new",
            Reason::PolicyConflict,
        );

        assert_eq!(
            action,
            PolicyReconcileAction::Ready("RustFS policy matches spec")
        );
    }

    #[test]
    fn stale_policy_status_updates_last_applied_metadata_when_live_matches_desired() {
        let live_document = normalize_policy_document(
            r#"{
                "Version": "2012-10-17",
                "Statement": [
                    {
                        "Effect": "Allow",
                        "Action": ["s3:GetObject"],
                        "Resource": ["arn:aws:s3:::app-data/*"]
                    }
                ]
            }"#,
        )
        .expect("policy should normalize");
        let desired_hash = hash_document(&live_document);
        let mut previous = ProvisioningItemStatus::new(
            "app-policy",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        previous.last_applied_hash = Some("sha256:old".to_string());
        previous.last_applied_generation = Some(7);
        let item = ProvisioningItemStatus::new(
            "app-policy",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );

        let item =
            finalize_policy_item_status(item, Some(&previous), desired_hash.clone(), Some(8));

        assert_eq!(item.desired_hash.as_deref(), Some(desired_hash.as_str()));
        assert_eq!(
            item.last_applied_hash.as_deref(),
            Some(desired_hash.as_str())
        );
        assert_eq!(item.last_applied_generation, Some(8));
    }

    #[test]
    fn rustfs_server_policy_matches_configmap_spec() {
        let spec = r#"{
            "Version": "2012-10-17",
            "Statement": [
                {
                    "Effect": "Allow",
                    "Action": ["s3:ListBucket"],
                    "Resource": ["arn:aws:s3:::rfsd01-data"]
                },
                {
                    "Effect": "Allow",
                    "Action": ["s3:GetObject", "s3:DeleteObject", "s3:PutObject"],
                    "Resource": ["arn:aws:s3:::rfsd01-data/*"]
                }
            ]
        }"#;
        let server = r#"{
            "ID": "",
            "Version": "2012-10-17",
            "Statement": [
                {
                    "Sid": "",
                    "Effect": "Allow",
                    "Action": ["s3:ListBucket"],
                    "Resource": ["arn:aws:s3:::rfsd01-data"],
                    "Condition": {}
                },
                {
                    "Sid": "",
                    "Effect": "Allow",
                    "Action": ["s3:PutObject", "s3:DeleteObject", "s3:GetObject"],
                    "Resource": ["arn:aws:s3:::rfsd01-data/*"],
                    "Condition": {}
                }
            ]
        }"#;

        let spec_normalized = normalize_policy_document(spec).expect("spec should normalize");
        let server_normalized = normalize_policy_document(server).expect("server should normalize");

        assert_eq!(spec_normalized, server_normalized);
        assert_eq!(
            hash_document(&spec_normalized),
            hash_document(&server_normalized)
        );
    }

    #[test]
    fn bucket_name_validation_matches_rustfs_strict_rules() {
        assert!(validate_bucket_name("app-data").is_ok());
        assert!(validate_bucket_name("my.bucket.name").is_ok());

        for invalid in [
            "ab",
            "rustfs",
            "192.168.1.1",
            "MyBucket",
            "my_bucket",
            "my..bucket",
        ] {
            assert!(
                validate_bucket_name(invalid).is_err(),
                "{invalid} should be rejected"
            );
        }
    }

    fn empty_kube_context() -> Context {
        let kube_service = service_fn(|_request: http::Request<KubeBody>| async {
            Ok::<_, Infallible>(
                http::Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(KubeBody::empty())
                    .expect("response should build"),
            )
        });
        Context::new(Client::new(kube_service, "default"))
    }

    fn empty_run<'a>(ctx: &'a Context, tenant: &'a Tenant) -> ProvisioningRun<'a> {
        ProvisioningRun {
            ctx,
            tenant,
            namespace: "storage",
            previous: ProvisioningStatus::default(),
            now: "2026-09-04T00:00:00Z".to_string(),
            status: ProvisioningStatus::default(),
            failures: Vec::new(),
            retry: None,
            checkpoint: None,
        }
    }

    #[test]
    fn canned_anonymous_policies_cover_download_upload_and_public() {
        assert!(
            canned_anonymous_bucket_policy(BucketAnonymousAccess::Private, "app-data").is_none()
        );

        let download = canned_anonymous_bucket_policy(BucketAnonymousAccess::Download, "app-data")
            .expect("download policy");
        assert!(download.contains("s3:GetObject"));
        assert!(download.contains("s3:ListBucket"));
        assert!(!download.contains("s3:PutObject"));
        PolicyDocument::parse(&download).expect("download policy should parse");

        let upload = canned_anonymous_bucket_policy(BucketAnonymousAccess::Upload, "app-data")
            .expect("upload policy");
        assert!(upload.contains("s3:PutObject"));
        assert!(!upload.contains("s3:GetObject"));
        PolicyDocument::parse(&upload).expect("upload policy should parse");

        let public = canned_anonymous_bucket_policy(BucketAnonymousAccess::Public, "logs")
            .expect("public policy");
        assert!(public.contains("s3:GetObject"));
        assert!(public.contains("s3:PutObject"));
        assert!(public.contains("arn:aws:s3:::logs/*"));
        PolicyDocument::parse(&public).expect("public policy should parse");
    }

    #[tokio::test]
    async fn finish_prefers_retry_over_existing_failures() {
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        run.failures.push((
            Reason::BucketCreateFailed,
            "bucket name is invalid".to_string(),
        ));
        run.request_retry("upstream returned 503");

        match run.finish().outcome {
            ProvisioningOutcome::Retry {
                message,
                persist_status,
                retry_after,
            } => {
                assert!(message.contains("503"));
                assert!(persist_status);
                assert_eq!(retry_after, CHECKPOINT_TRANSIENT_RETRY);
            }
            _ => panic!("expected retry, got a different outcome"),
        }
    }

    #[tokio::test]
    async fn finish_retries_pending_items_even_without_request_retry() {
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        run.status
            .buckets
            .push(ProvisioningBucketStatus::new(run.item(
                None::<&ProvisioningItemStatus>,
                "app-data",
                ProvisioningItemState::Pending,
                Reason::ProvisioningPending,
                "failed to create RustFS bucket: upstream returned 503",
            )));

        match run.finish().outcome {
            ProvisioningOutcome::Retry { persist_status, .. } => {
                assert!(persist_status);
            }
            _ => panic!("pending items must requeue even if request_retry was skipped"),
        }
    }

    #[tokio::test]
    async fn client_error_outcome_retries_transient_admin_failures() {
        let (_, _, pending) = client_error_outcome(RustfsClientError::RequestFailed);
        assert!(pending);
        let (_, _, pending) = client_error_outcome(RustfsClientError::TenantTlsNotReady);
        assert!(pending);
        let (reason, _, pending) = client_error_outcome(RustfsClientError::MissingCredsSecret);
        assert!(!pending);
        assert_eq!(reason, Reason::ProvisioningUnsupported);
        let (_, _, pending) = client_error_outcome(RustfsClientError::UnexpectedStatus {
            status: reqwest::StatusCode::BAD_REQUEST,
            detail: None,
        });
        assert!(!pending);
        let (_, _, pending) = client_error_outcome(RustfsClientError::UnexpectedStatus {
            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
            detail: None,
        });
        assert!(pending);
    }

    #[tokio::test]
    async fn new_bucket_applies_issue_object_lock_configuration() {
        let capture = BucketControlCapture::default();
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &object_lock_bucket()).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(item.versioning, Some(BucketVersioningStatus::Enabled));
        assert_eq!(item.object_lock, Some(true));
        assert!(item.object_lock_configuration_desired_hash.is_some());
        assert_eq!(
            item.object_lock_configuration_desired_hash,
            item.object_lock_configuration_last_applied_hash
        );
        assert_eq!(
            capture.create_object_lock_header.lock().await.as_deref(),
            Some("true")
        );
        assert_eq!(
            capture.object_lock.lock().await.as_ref(),
            Some(&AdminObjectLockConfiguration {
                default_retention: Some(AdminObjectLockDefaultRetention {
                    mode: AdminObjectLockRetentionMode::Compliance,
                    period: AdminObjectLockRetentionPeriod::Days(30),
                }),
            })
        );
        let requests = capture.requests.lock().await;
        assert!(!requests.iter().any(|request| request == "PUT versioning="));
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.as_str() == "PUT object-lock=")
                .count(),
            1
        );
        server.abort();
    }

    #[tokio::test]
    async fn existing_bucket_enables_versioning_before_object_lock() {
        let capture = BucketControlCapture {
            existing: true,
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &object_lock_bucket()).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        let message = item.message.as_deref().expect("ready item has a message");
        assert!(message.contains("RustFS bucket already exists"));
        assert!(!message.contains("already existed with object lock enabled"));
        let requests = capture.requests.lock().await;
        let versioning_put = requests
            .iter()
            .position(|request| request == "PUT versioning=")
            .expect("versioning PUT is present");
        let object_lock_put = requests
            .iter()
            .position(|request| request == "PUT object-lock=")
            .expect("Object Lock PUT is present");
        assert!(versioning_put < object_lock_put);
        drop(requests);
        let put_requests = capture.put_requests.lock().await;
        let versioning_request = put_requests
            .iter()
            .find(|request| request.query == "versioning=")
            .expect("versioning PUT is captured");
        assert_signed_content_md5(
            versioning_request,
            "<VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Status>Enabled</Status></VersioningConfiguration>",
            "QQFYoy/mRYV9PGZUfFi0Bw==",
        );
        let object_lock_request = put_requests
            .iter()
            .find(|request| request.query == "object-lock=")
            .expect("Object Lock PUT is captured");
        assert_signed_content_md5(
            object_lock_request,
            "<ObjectLockConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><ObjectLockEnabled>Enabled</ObjectLockEnabled><Rule><DefaultRetention><Mode>COMPLIANCE</Mode><Days>30</Days></DefaultRetention></Rule></ObjectLockConfiguration>",
            "Bf0uwNnf4kZqbmEzi36kOA==",
        );
        server.abort();
    }

    #[tokio::test]
    async fn existing_bucket_can_suspend_versioning_when_object_lock_is_absent() {
        let capture = BucketControlCapture {
            existing: true,
            versioning: Arc::new(Mutex::new(BucketVersioningState::Enabled)),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket: ProvisioningBucket = serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "versioning": false
        }))
        .expect("bucket should deserialize");

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(item.versioning, Some(BucketVersioningStatus::Suspended));
        assert_eq!(
            *capture.versioning.lock().await,
            BucketVersioningState::Suspended
        );
        assert!(
            capture
                .requests
                .lock()
                .await
                .iter()
                .any(|request| request == "GET object-lock=")
        );
        server.abort();
    }

    #[tokio::test]
    async fn versioning_false_keeps_a_never_versioned_bucket_unchanged() {
        let capture = BucketControlCapture {
            existing: true,
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket: ProvisioningBucket = serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "versioning": false
        }))
        .expect("bucket should deserialize");

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(item.versioning, Some(BucketVersioningStatus::Unversioned));
        assert!(
            !capture
                .requests
                .lock()
                .await
                .iter()
                .any(|request| request == "PUT versioning=")
        );
        server.abort();
    }

    #[tokio::test]
    async fn versioning_update_is_verified_after_a_success_response() {
        let capture = BucketControlCapture {
            existing: true,
            ignore_versioning_put: true,
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket: ProvisioningBucket = serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "versioning": true
        }))
        .expect("bucket should deserialize");

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketVersioningApplyFailed.as_str());
        assert_eq!(item.versioning, Some(BucketVersioningStatus::Unversioned));
        server.abort();
    }

    #[tokio::test]
    async fn object_lock_prevents_versioning_suspension() {
        let capture = BucketControlCapture {
            existing: true,
            versioning: Arc::new(Mutex::new(BucketVersioningState::Enabled)),
            object_lock: Arc::new(Mutex::new(Some(
                AdminObjectLockConfiguration::enabled_without_default_retention(),
            ))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket: ProvisioningBucket = serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "versioning": false,
            "objectLock": false
        }))
        .expect("bucket should deserialize");

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketVersioningConflict.as_str());
        assert!(
            !capture
                .requests
                .lock()
                .await
                .iter()
                .any(|request| request == "PUT versioning=")
        );
        server.abort();
    }

    #[tokio::test]
    async fn unowned_object_lock_retention_is_not_overwritten() {
        let capture = BucketControlCapture {
            existing: true,
            versioning: Arc::new(Mutex::new(BucketVersioningState::Enabled)),
            object_lock: Arc::new(Mutex::new(Some(AdminObjectLockConfiguration {
                default_retention: Some(AdminObjectLockDefaultRetention {
                    mode: AdminObjectLockRetentionMode::Governance,
                    period: AdminObjectLockRetentionPeriod::Days(7),
                }),
            }))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &object_lock_bucket()).await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(
            item.reason,
            Reason::BucketObjectLockConfigurationConflict.as_str()
        );
        assert!(
            !capture
                .requests
                .lock()
                .await
                .iter()
                .any(|request| request == "PUT object-lock=")
        );
        server.abort();
    }

    fn sse_s3() -> AdminEncryptionConfiguration {
        AdminEncryptionConfiguration {
            algorithm: AdminEncryptionAlgorithm::Aes256,
            kms_master_key_id: None,
            bucket_key_enabled: false,
        }
    }

    fn encryption_bucket(encryption: serde_json::Value) -> ProvisioningBucket {
        serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "encryption": encryption
        }))
        .expect("encryption bucket should deserialize")
    }

    // base64 of the 32 bytes "0123456789abcdef0123456789abcdef".
    const SSE_S3_TEST_MASTER_KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";

    fn sse_s3_master_key_env(value: Option<&str>, secret_key: Option<&str>) -> EnvVar {
        EnvVar {
            name: "RUSTFS_SSE_S3_MASTER_KEY".to_string(),
            value: value.map(str::to_string),
            value_from: secret_key.map(|key| EnvVarSource {
                secret_key_ref: Some(SecretKeySelector {
                    name: "sse-s3".to_string(),
                    key: key.to_string(),
                    optional: Some(false),
                }),
                ..Default::default()
            }),
        }
    }

    fn sse_s3_tenant() -> Tenant {
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let mut tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        tenant
            .spec
            .env
            .push(sse_s3_master_key_env(Some(SSE_S3_TEST_MASTER_KEY), None));
        tenant
    }

    fn kms_tenant(default_key_id: Option<&str>) -> Tenant {
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let mut tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        tenant.spec.encryption = Some(crate::types::v1alpha1::encryption::EncryptionConfig {
            enabled: true,
            default_key_id: default_key_id.map(str::to_string),
            ..Default::default()
        });
        tenant
    }

    fn sse_kms(key_id: &str) -> AdminEncryptionConfiguration {
        AdminEncryptionConfiguration {
            algorithm: AdminEncryptionAlgorithm::AwsKms,
            kms_master_key_id: Some(key_id.to_string()),
            bucket_key_enabled: false,
        }
    }

    fn sse_s3_secret_kube_context(key: &'static str, value: &'static str) -> Context {
        let kube_service = service_fn(move |request: http::Request<KubeBody>| async move {
            assert_eq!(request.method(), http::Method::GET);
            assert_eq!(
                request.uri().path(),
                "/api/v1/namespaces/storage/secrets/sse-s3"
            );
            let secret = Secret {
                metadata: ObjectMeta {
                    name: Some("sse-s3".to_string()),
                    namespace: Some("storage".to_string()),
                    ..Default::default()
                },
                data: Some(BTreeMap::from([(
                    key.to_string(),
                    ByteString(value.as_bytes().to_vec()),
                )])),
                ..Default::default()
            };
            Ok::<_, Infallible>(
                http::Response::builder()
                    .header("content-type", "application/json")
                    .body(KubeBody::from(
                        serde_json::to_vec(&secret).expect("Secret should serialize"),
                    ))
                    .expect("response should build"),
            )
        });
        Context::new(Client::new(kube_service, "default"))
    }

    async fn encryption_requests(capture: &BucketControlCapture) -> usize {
        capture
            .requests
            .lock()
            .await
            .iter()
            .filter(|request| request.ends_with("encryption="))
            .count()
    }

    fn previous_encryption_owner(hash: String) -> ProvisioningBucketStatus {
        let mut previous = ProvisioningBucketStatus::new(ProvisioningItemStatus::new(
            "secure-bucket",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        ));
        previous.encryption_last_applied_hash = Some(hash);
        previous
    }

    async fn requests_for(capture: &BucketControlCapture, request: &str) -> usize {
        capture
            .requests
            .lock()
            .await
            .iter()
            .filter(|logged| logged.as_str() == request)
            .count()
    }

    #[tokio::test]
    async fn sse_s3_bucket_encryption_is_applied_to_a_new_bucket_and_owned() {
        let capture = BucketControlCapture::default();
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = sse_s3_tenant();
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-S3"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("RustFS bucket encryption was applied"))
        );
        assert_eq!(capture.encryption.lock().await.clone(), Some(sse_s3()));
        let owned = Some(hash_document(&sse_s3().to_xml()));
        assert_eq!(item.encryption_desired_hash, owned);
        assert_eq!(item.encryption_last_applied_hash, owned);
        let put_requests = capture.put_requests.lock().await;
        let put = put_requests
            .iter()
            .find(|request| request.query == "encryption=")
            .expect("encryption PUT is captured");
        assert_eq!(put.body, sse_s3().to_xml());
        assert!(put.content_md5.is_some());
        assert!(put.authorization.as_deref().is_some_and(|authorization| {
            authorization.contains(
                "SignedHeaders=content-md5;content-type;host;x-amz-content-sha256;x-amz-date",
            )
        }));
        server.abort();
    }

    #[tokio::test]
    async fn matching_live_bucket_encryption_is_adopted_without_a_write() {
        let capture = BucketControlCapture {
            existing: true,
            encryption: Arc::new(Mutex::new(Some(sse_s3()))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = sse_s3_tenant();
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-S3"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(
            item.encryption_last_applied_hash,
            Some(hash_document(&sse_s3().to_xml()))
        );
        assert_eq!(requests_for(&capture, "PUT encryption=").await, 0);
        server.abort();
    }

    #[tokio::test]
    async fn omitted_bucket_encryption_makes_no_encryption_calls() {
        let capture = BucketControlCapture {
            existing: true,
            encryption: Arc::new(Mutex::new(Some(sse_s3()))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket: ProvisioningBucket =
            serde_json::from_value(serde_json::json!({"name": "secure-bucket"}))
                .expect("bucket should deserialize");

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert!(
            !capture
                .requests
                .lock()
                .await
                .iter()
                .any(|request| request.ends_with("encryption="))
        );
        assert_eq!(capture.encryption.lock().await.clone(), Some(sse_s3()));
        server.abort();
    }

    #[tokio::test]
    async fn unowned_live_bucket_encryption_is_not_replaced_or_removed() {
        let foreign = AdminEncryptionConfiguration {
            algorithm: AdminEncryptionAlgorithm::AwsKms,
            kms_master_key_id: Some("foreign-key".to_string()),
            bucket_key_enabled: false,
        };
        for spec in [
            serde_json::json!({"mode": "SSE-S3"}),
            serde_json::json!({"state": "Absent"}),
        ] {
            let capture = BucketControlCapture {
                existing: true,
                encryption: Arc::new(Mutex::new(Some(foreign.clone()))),
                ..Default::default()
            };
            let (client, server) = bucket_control_test_client(capture.clone()).await;
            let ctx = empty_kube_context();
            let tenant = sse_s3_tenant();
            let mut run = empty_run(&ctx, &tenant);

            let item = reconcile_bucket(&mut run, &client, &encryption_bucket(spec.clone())).await;

            assert_eq!(item.state, ProvisioningItemState::Failed.as_str(), "{spec}");
            assert_eq!(item.reason, Reason::BucketEncryptionConflict.as_str());
            assert!(
                item.message
                    .as_deref()
                    .is_some_and(|message| message.contains("not owned by this status"))
            );
            assert_eq!(requests_for(&capture, "PUT encryption=").await, 0);
            assert_eq!(requests_for(&capture, "DELETE encryption=").await, 0);
            assert_eq!(
                capture.encryption.lock().await.clone(),
                Some(foreign.clone())
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn owned_bucket_encryption_follows_a_spec_change_to_sse_kms() {
        let capture = BucketControlCapture {
            existing: true,
            encryption: Arc::new(Mutex::new(Some(sse_s3()))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = kms_tenant(Some("rustfs-default-key"));
        let mut run = empty_run(&ctx, &tenant);
        run.previous
            .buckets
            .push(previous_encryption_owner(hash_document(&sse_s3().to_xml())));

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-KMS"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        let applied = AdminEncryptionConfiguration {
            algorithm: AdminEncryptionAlgorithm::AwsKms,
            kms_master_key_id: Some("rustfs-default-key".to_string()),
            bucket_key_enabled: false,
        };
        assert_eq!(
            capture.encryption.lock().await.clone(),
            Some(applied.clone())
        );
        assert_eq!(
            item.encryption_last_applied_hash,
            Some(hash_document(&applied.to_xml()))
        );
        assert_eq!(
            item.encryption_desired_hash,
            item.encryption_last_applied_hash
        );
        drop(run);

        // The default key is not written again on the next pass.
        let mut run = empty_run(&ctx, &tenant);
        run.previous.buckets.push(item.clone());
        let again = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-KMS"})),
        )
        .await;
        assert_eq!(again.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(requests_for(&capture, "PUT encryption=").await, 1);
        server.abort();
    }

    #[tokio::test]
    async fn absent_bucket_encryption_removes_only_an_owned_configuration() {
        let capture = BucketControlCapture {
            existing: true,
            encryption: Arc::new(Mutex::new(Some(sse_s3()))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        run.previous
            .buckets
            .push(previous_encryption_owner(hash_document(&sse_s3().to_xml())));

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"state": "Absent"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.encryption.lock().await.clone(), None);
        assert_eq!(item.encryption_desired_hash, None);
        assert_eq!(item.encryption_last_applied_hash, None);
        assert_eq!(requests_for(&capture, "DELETE encryption=").await, 1);
        server.abort();
    }

    #[tokio::test]
    async fn changed_owned_bucket_encryption_is_a_conflict() {
        let capture = BucketControlCapture {
            existing: true,
            encryption: Arc::new(Mutex::new(Some(AdminEncryptionConfiguration {
                bucket_key_enabled: true,
                ..sse_s3()
            }))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = sse_s3_tenant();
        let mut run = empty_run(&ctx, &tenant);
        run.previous
            .buckets
            .push(previous_encryption_owner(hash_document(&sse_s3().to_xml())));

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-S3"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketEncryptionConflict.as_str());
        assert!(
            item.message.as_deref().is_some_and(
                |message| message.contains("changed since the operator last applied it")
            )
        );
        assert_eq!(
            item.encryption_last_applied_hash,
            Some(hash_document(&sse_s3().to_xml()))
        );
        assert_eq!(requests_for(&capture, "PUT encryption=").await, 0);
        server.abort();
    }

    #[tokio::test]
    async fn sse_kms_bucket_encryption_requires_tenant_kms() {
        let capture = BucketControlCapture {
            existing: true,
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-KMS", "kmsKeyId": "app-key"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketEncryptionApplyFailed.as_str());
        assert!(
            !capture
                .requests
                .lock()
                .await
                .iter()
                .any(|request| request.ends_with("encryption="))
        );
        server.abort();
    }

    #[tokio::test]
    async fn bucket_encryption_update_is_verified_after_a_success_response() {
        let capture = BucketControlCapture {
            existing: true,
            ignore_encryption_put: true,
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = sse_s3_tenant();
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-S3"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketEncryptionApplyFailed.as_str());
        assert_eq!(item.encryption_last_applied_hash, None);
        server.abort();
    }

    #[tokio::test]
    async fn sse_s3_bucket_encryption_requires_an_encryption_provider() {
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let without_provider = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut invalid_key = sse_s3_tenant();
        invalid_key.spec.env = vec![sse_s3_master_key_env(Some("c2hvcnQ="), None)];
        for (tenant, expected) in [
            (
                without_provider,
                "requires spec.encryption.enabled or RUSTFS_SSE_S3_MASTER_KEY",
            ),
            (invalid_key, "must be a base64-encoded 32-byte key"),
        ] {
            let capture = BucketControlCapture {
                existing: true,
                ..Default::default()
            };
            let (client, server) = bucket_control_test_client(capture.clone()).await;
            let ctx = empty_kube_context();
            let mut run = empty_run(&ctx, &tenant);

            let item = reconcile_bucket(
                &mut run,
                &client,
                &encryption_bucket(serde_json::json!({"mode": "SSE-S3"})),
            )
            .await;

            assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
            assert_eq!(item.reason, Reason::BucketEncryptionApplyFailed.as_str());
            assert!(
                item.message
                    .as_deref()
                    .is_some_and(|message| message.contains(expected)),
                "{:?}",
                item.message
            );
            assert_eq!(encryption_requests(&capture).await, 0);
            server.abort();
        }
    }

    #[tokio::test]
    async fn sse_s3_bucket_encryption_accepts_tenant_kms_or_a_secret_master_key() {
        let mut from_secret = sse_s3_tenant();
        from_secret.spec.env = vec![sse_s3_master_key_env(None, Some("master-key"))];
        for (tenant, ctx) in [
            (kms_tenant(None), empty_kube_context()),
            (
                from_secret,
                sse_s3_secret_kube_context("master-key", SSE_S3_TEST_MASTER_KEY),
            ),
        ] {
            let capture = BucketControlCapture {
                existing: true,
                ..Default::default()
            };
            let (client, server) = bucket_control_test_client(capture.clone()).await;
            let mut run = empty_run(&ctx, &tenant);

            let item = reconcile_bucket(
                &mut run,
                &client,
                &encryption_bucket(serde_json::json!({"mode": "SSE-S3"})),
            )
            .await;

            assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
            assert_eq!(capture.encryption.lock().await.clone(), Some(sse_s3()));
            server.abort();
        }
    }

    #[tokio::test]
    async fn sse_s3_master_key_secret_without_the_key_fails_before_any_call() {
        let capture = BucketControlCapture {
            existing: true,
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = sse_s3_secret_kube_context("other-key", SSE_S3_TEST_MASTER_KEY);
        let mut tenant = sse_s3_tenant();
        tenant.spec.env = vec![sse_s3_master_key_env(None, Some("master-key"))];
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-S3"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("has no key 'master-key'"))
        );
        assert_eq!(encryption_requests(&capture).await, 0);
        server.abort();
    }

    #[tokio::test]
    async fn removing_an_explicit_kms_key_applies_the_tenant_default_key() {
        let capture = BucketControlCapture {
            existing: true,
            encryption: Arc::new(Mutex::new(Some(sse_kms("old-explicit-key")))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = kms_tenant(Some("rustfs-default-key"));
        let mut run = empty_run(&ctx, &tenant);
        run.previous
            .buckets
            .push(previous_encryption_owner(hash_document(
                &sse_kms("old-explicit-key").to_xml(),
            )));

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-KMS"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(
            capture.encryption.lock().await.clone(),
            Some(sse_kms("rustfs-default-key"))
        );
        let put_requests = capture.put_requests.lock().await;
        let put = put_requests
            .iter()
            .find(|request| request.query == "encryption=")
            .expect("encryption PUT is captured");
        assert_eq!(put.body, sse_kms("rustfs-default-key").to_xml());
        assert_eq!(
            item.encryption_last_applied_hash,
            Some(hash_document(&sse_kms("rustfs-default-key").to_xml()))
        );
        server.abort();
    }

    #[tokio::test]
    async fn tenant_default_kms_key_change_is_applied_to_an_owned_bucket() {
        let capture = BucketControlCapture {
            existing: true,
            encryption: Arc::new(Mutex::new(Some(sse_kms("old-default-key")))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = kms_tenant(Some("new-default-key"));
        let mut run = empty_run(&ctx, &tenant);
        run.previous
            .buckets
            .push(previous_encryption_owner(hash_document(
                &sse_kms("old-default-key").to_xml(),
            )));

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-KMS"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(
            capture.encryption.lock().await.clone(),
            Some(sse_kms("new-default-key"))
        );
        assert_eq!(requests_for(&capture, "PUT encryption=").await, 1);
        server.abort();
    }

    #[tokio::test]
    async fn external_kms_key_change_is_a_conflict_that_keeps_the_ownership_record() {
        let capture = BucketControlCapture {
            existing: true,
            encryption: Arc::new(Mutex::new(Some(sse_kms("foreign-key")))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = kms_tenant(Some("rustfs-default-key"));
        let owned = hash_document(&sse_kms("rustfs-default-key").to_xml());
        let mut run = empty_run(&ctx, &tenant);
        run.previous
            .buckets
            .push(previous_encryption_owner(owned.clone()));

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-KMS"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketEncryptionConflict.as_str());
        assert_eq!(item.encryption_last_applied_hash, Some(owned));
        assert_eq!(requests_for(&capture, "PUT encryption=").await, 0);
        assert_eq!(
            capture.encryption.lock().await.clone(),
            Some(sse_kms("foreign-key"))
        );
        server.abort();
    }

    #[tokio::test]
    async fn sse_kms_without_a_key_requires_the_tenant_default_key() {
        let capture = BucketControlCapture {
            existing: true,
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let tenant = kms_tenant(None);
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(
            &mut run,
            &client,
            &encryption_bucket(serde_json::json!({"mode": "SSE-KMS"})),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketEncryptionApplyFailed.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("spec.encryption.defaultKeyId"))
        );
        assert_eq!(encryption_requests(&capture).await, 0);
        server.abort();
    }

    #[test]
    fn bucket_encryption_spec_is_validated_before_any_call() {
        let spec = |value: serde_json::Value| -> BucketEncryptionSpec {
            serde_json::from_value(value).expect("encryption spec deserializes")
        };
        assert_eq!(
            bucket_encryption_configuration(&spec(serde_json::json!({"mode": "SSE-S3"}))),
            Ok(Some(sse_s3()))
        );
        assert_eq!(
            bucket_encryption_configuration(&spec(serde_json::json!({"state": "Absent"}))),
            Ok(None)
        );
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"state": "Absent", "mode": "SSE-S3"}),
            serde_json::json!({"mode": "SSE-S3", "kmsKeyId": "app-key"}),
            serde_json::json!({"mode": "SSE-KMS", "kmsKeyId": "app key"}),
            serde_json::json!({"mode": "SSE-KMS", "kmsKeyId": "app<key>"}),
            serde_json::json!({"mode": "SSE-KMS", "kmsKeyId": ""}),
        ] {
            assert!(
                bucket_encryption_configuration(&spec(invalid.clone())).is_err(),
                "{invalid} must be rejected"
            );
        }
        let bucket = encryption_bucket(serde_json::json!({"state": "Absent", "mode": "SSE-S3"}));
        assert!(matches!(
            validate_bucket_configuration(&bucket),
            Err((Reason::BucketEncryptionApplyFailed, _))
        ));
    }

    #[tokio::test]
    async fn matching_live_object_lock_configuration_is_adopted_without_a_write() {
        let live = AdminObjectLockConfiguration {
            default_retention: Some(AdminObjectLockDefaultRetention {
                mode: AdminObjectLockRetentionMode::Compliance,
                period: AdminObjectLockRetentionPeriod::Days(30),
            }),
        };
        let capture = BucketControlCapture {
            existing: true,
            versioning: Arc::new(Mutex::new(BucketVersioningState::Enabled)),
            object_lock: Arc::new(Mutex::new(Some(live))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &object_lock_bucket()).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(
            item.object_lock_configuration_desired_hash,
            item.object_lock_configuration_last_applied_hash
        );
        assert!(
            !capture
                .requests
                .lock()
                .await
                .iter()
                .any(|request| request == "PUT object-lock=")
        );
        server.abort();
    }

    #[tokio::test]
    async fn omitted_object_lock_configuration_leaves_live_retention_unmanaged() {
        let live = AdminObjectLockConfiguration {
            default_retention: Some(AdminObjectLockDefaultRetention {
                mode: AdminObjectLockRetentionMode::Governance,
                period: AdminObjectLockRetentionPeriod::Days(7),
            }),
        };
        let capture = BucketControlCapture {
            existing: true,
            versioning: Arc::new(Mutex::new(BucketVersioningState::Enabled)),
            object_lock: Arc::new(Mutex::new(Some(live.clone()))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket: ProvisioningBucket = serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "objectLock": true
        }))
        .expect("bucket should deserialize");

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.object_lock.lock().await.as_ref(), Some(&live));
        assert!(item.object_lock_configuration_desired_hash.is_none());
        assert!(
            !capture
                .requests
                .lock()
                .await
                .iter()
                .any(|request| request == "PUT object-lock=")
        );
        server.abort();
    }

    #[tokio::test]
    async fn owned_object_lock_default_retention_can_be_removed() {
        let live = AdminObjectLockConfiguration {
            default_retention: Some(AdminObjectLockDefaultRetention {
                mode: AdminObjectLockRetentionMode::Compliance,
                period: AdminObjectLockRetentionPeriod::Days(30),
            }),
        };
        let capture = BucketControlCapture {
            existing: true,
            versioning: Arc::new(Mutex::new(BucketVersioningState::Enabled)),
            object_lock: Arc::new(Mutex::new(Some(live.clone()))),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let mut previous = ProvisioningBucketStatus::new(ProvisioningItemStatus::new(
            "secure-bucket",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        ));
        previous.object_lock_configuration_last_applied_hash = Some(hash_document(&live.to_xml()));
        run.previous.buckets.push(previous);
        let bucket: ProvisioningBucket = serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "objectLock": true,
            "objectLockConfiguration": {
                "state": "Absent"
            }
        }))
        .expect("bucket should deserialize");

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(
            capture.object_lock.lock().await.as_ref(),
            Some(&AdminObjectLockConfiguration::enabled_without_default_retention())
        );
        assert_eq!(
            item.object_lock_configuration_desired_hash,
            item.object_lock_configuration_last_applied_hash
        );
        assert_eq!(
            capture
                .requests
                .lock()
                .await
                .iter()
                .filter(|request| request.as_str() == "PUT object-lock=")
                .count(),
            1
        );
        server.abort();
    }

    #[tokio::test]
    async fn object_lock_update_is_verified_after_a_success_response() {
        let capture = BucketControlCapture {
            existing: true,
            ignore_object_lock_put: true,
            versioning: Arc::new(Mutex::new(BucketVersioningState::Enabled)),
            ..Default::default()
        };
        let (client, server) = bucket_control_test_client(capture).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &object_lock_bucket()).await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketObjectLockApplyFailed.as_str());
        assert_eq!(item.object_lock, Some(false));
        assert!(item.object_lock_configuration_last_applied_hash.is_none());
        server.abort();
    }

    #[test]
    fn object_lock_configuration_requires_explicit_object_lock_enablement() {
        let bucket: ProvisioningBucket = serde_json::from_value(serde_json::json!({
            "name": "secure-bucket",
            "objectLockConfiguration": {
                "mode": "Compliance",
                "days": 30
            }
        }))
        .expect("older CRDs can admit the structurally valid payload");

        let (reason, message) = validate_bucket_configuration(&bucket)
            .expect_err("runtime validation must protect clusters with an older CRD");

        assert_eq!(reason, Reason::BucketObjectLockApplyFailed);
        assert_eq!(message, "objectLockConfiguration requires objectLock: true");
    }

    #[test]
    fn object_lock_configuration_maps_modes_and_enforces_runtime_boundaries() {
        let configuration = |mode, days| {
            serde_json::from_value(serde_json::json!({
                "mode": mode,
                "days": days
            }))
            .expect("Object Lock configuration should deserialize")
        };

        for (mode, expected_mode) in [
            ("Governance", AdminObjectLockRetentionMode::Governance),
            ("Compliance", AdminObjectLockRetentionMode::Compliance),
        ] {
            for days in [1, MAX_BUCKET_OBJECT_LOCK_RETENTION_DAYS as i32] {
                assert_eq!(
                    object_lock_configuration(&configuration(mode, days)).unwrap(),
                    AdminObjectLockConfiguration {
                        default_retention: Some(AdminObjectLockDefaultRetention {
                            mode: expected_mode,
                            period: AdminObjectLockRetentionPeriod::Days(days),
                        }),
                    }
                );
            }
        }
        for days in [0, MAX_BUCKET_OBJECT_LOCK_RETENTION_DAYS as i32 + 1] {
            let error = object_lock_configuration(&configuration("Governance", days))
                .expect_err("out-of-range retention must fail");
            assert!(error.contains("must be between"));
        }
    }

    #[test]
    fn object_lock_reconcile_action_protects_owned_and_unmanaged_configurations() {
        assert_eq!(
            object_lock_configuration_reconcile_action(None, None, "desired", false),
            ObjectLockConfigurationReconcileAction::Apply
        );
        assert_eq!(
            object_lock_configuration_reconcile_action(None, Some("desired"), "desired", false),
            ObjectLockConfigurationReconcileAction::Ready(
                "RustFS bucket Object Lock configuration matches spec"
            )
        );
        assert_eq!(
            object_lock_configuration_reconcile_action(
                Some("owned"),
                Some("owned"),
                "changed",
                false,
            ),
            ObjectLockConfigurationReconcileAction::Apply
        );
        assert_eq!(
            object_lock_configuration_reconcile_action(
                None,
                Some("enabled-without-retention"),
                "desired",
                true,
            ),
            ObjectLockConfigurationReconcileAction::Apply
        );
        assert!(matches!(
            object_lock_configuration_reconcile_action(None, Some("external"), "desired", false,),
            ObjectLockConfigurationReconcileAction::Failed(_)
        ));
        assert!(matches!(
            object_lock_configuration_reconcile_action(
                Some("owned"),
                Some("external-drift"),
                "desired",
                false,
            ),
            ObjectLockConfigurationReconcileAction::Failed(_)
        ));
    }

    #[tokio::test]
    async fn create_bucket_503_marks_pending_and_retries() {
        let router = Router::new().route(
            "/app-data",
            put(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            ..Default::default()
        };

        let item = reconcile_bucket(&mut run, &client, &bucket).await;
        assert_eq!(item.state, ProvisioningItemState::Pending.as_str());
        assert_eq!(item.reason, Reason::ProvisioningPending.as_str());
        run.push_bucket(item);

        match run.finish().outcome {
            ProvisioningOutcome::Retry { persist_status, .. } => assert!(persist_status),
            _ => panic!("transient bucket create must retry"),
        }
        server.abort();
    }

    #[tokio::test]
    async fn existing_bucket_skips_create_bucket() {
        let router = Router::new().route(
            "/app-data",
            head(|| async { StatusCode::OK }).put(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            ..Default::default()
        };

        let item = ensure_bucket(&mut run, &client, &bucket).await;
        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(
            item.message.as_deref(),
            Some("RustFS bucket already exists")
        );
        server.abort();
    }

    #[tokio::test]
    async fn missing_bucket_is_created() {
        let router = Router::new().route(
            "/app-data",
            head(|| async { StatusCode::NOT_FOUND }).put(|| async { StatusCode::OK }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            ..Default::default()
        };

        let item = ensure_bucket(&mut run, &client, &bucket).await;
        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(item.message.as_deref(), Some("RustFS bucket was created"));
        server.abort();
    }

    #[tokio::test]
    async fn create_bucket_400_fails_without_retry() {
        let router = Router::new().route("/app-data", put(|| async { StatusCode::BAD_REQUEST }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            ..Default::default()
        };

        let item = reconcile_bucket(&mut run, &client, &bucket).await;
        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketCreateFailed.as_str());
        run.push_bucket(item);

        match run.finish().outcome {
            ProvisioningOutcome::Failed { reason, .. } => {
                assert_eq!(reason, Reason::BucketCreateFailed);
            }
            _ => panic!("permanent bucket create errors must not retry"),
        }
        server.abort();
    }

    #[tokio::test]
    async fn present_bucket_lifecycle_is_applied_when_live_configuration_is_missing() {
        let capture = LifecycleCapture::default();
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &present_lifecycle_bucket(30)).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.get_count.load(Ordering::SeqCst), 1);
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 1);
        assert_eq!(capture.delete_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            capture.tier_count.load(Ordering::SeqCst),
            0,
            "rules without transitions must not query RustFS tiers"
        );
        assert_eq!(
            item.lifecycle_desired_hash,
            item.lifecycle_last_applied_hash
        );
        assert!(item.lifecycle_desired_hash.is_some());
        let body = capture.put_body.lock().await;
        assert!(body.contains("<ID>expire-logs</ID>"));
        assert!(body.contains("<Prefix>logs/</Prefix>"));
        assert!(body.contains("<Days>30</Days>"));
        server.abort();
    }

    #[tokio::test]
    async fn present_bucket_lifecycle_refuses_to_replace_unmanaged_live_configuration() {
        let capture = LifecycleCapture::default();
        *capture.live.lock().await = Some(
            concat!(
                "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                "<Rule><Expiration><Days>7</Days></Expiration><Filter></Filter>",
                "<ID>external</ID><Status>Enabled</Status></Rule></LifecycleConfiguration>"
            )
            .to_string(),
        );
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &present_lifecycle_bucket(30)).await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketLifecycleConflict.as_str());
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 0);
        assert_eq!(capture.delete_count.load(Ordering::SeqCst), 0);
        assert!(item.lifecycle_desired_hash.is_some());
        assert!(item.lifecycle_last_applied_hash.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn matching_live_bucket_lifecycle_is_adopted_without_write() {
        let bucket = present_lifecycle_bucket(30);
        let live = lifecycle_configuration(bucket.lifecycle.as_ref().expect("lifecycle spec"))
            .expect("valid lifecycle")
            .expect("Present lifecycle")
            .to_xml();
        let capture = LifecycleCapture::default();
        *capture.live.lock().await = Some(live);
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.get_count.load(Ordering::SeqCst), 1);
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            item.lifecycle_desired_hash,
            item.lifecycle_last_applied_hash
        );
        server.abort();
    }

    #[tokio::test]
    async fn transient_bucket_lifecycle_read_preserves_ownership_and_retries() {
        let capture = LifecycleCapture::default();
        capture.get_error_status.store(
            StatusCode::SERVICE_UNAVAILABLE.as_u16() as usize,
            Ordering::SeqCst,
        );
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let mut previous = ProvisioningBucketStatus::new(ProvisioningItemStatus::new(
            "app-data",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        ));
        previous.lifecycle_last_applied_hash = Some("owned-live".to_string());
        run.previous.buckets.push(previous);

        let item = reconcile_bucket(&mut run, &client, &present_lifecycle_bucket(30)).await;

        assert_eq!(item.state, ProvisioningItemState::Pending.as_str());
        assert_eq!(item.reason, Reason::ProvisioningPending.as_str());
        assert_eq!(
            item.lifecycle_last_applied_hash.as_deref(),
            Some("owned-live")
        );
        assert!(run.retry.is_some());
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn oversized_bucket_lifecycle_response_fails_without_write() {
        let capture = LifecycleCapture::default();
        *capture.live.lock().await = Some(format!(
            "<LifecycleConfiguration>{}</LifecycleConfiguration>",
            "x".repeat(4 * 1024 * 1024)
        ));
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item = reconcile_bucket(&mut run, &client, &present_lifecycle_bucket(30)).await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketLifecycleApplyFailed.as_str());
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 0);
        assert!(run.retry.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn absent_bucket_lifecycle_deletes_only_matching_owned_configuration() {
        let live = concat!(
            "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
            "<Rule><Expiration><Days>30</Days></Expiration><Filter><Prefix>logs/</Prefix></Filter>",
            "<ID>expire-logs</ID><Status>Enabled</Status></Rule></LifecycleConfiguration>"
        );
        let live_hash = hash_document(
            &canonicalize_bucket_lifecycle_xml(live).expect("live lifecycle should normalize"),
        );
        let capture = LifecycleCapture::default();
        *capture.live.lock().await = Some(live.to_string());
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let mut previous = ProvisioningBucketStatus::new(ProvisioningItemStatus::new(
            "app-data",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        ));
        previous.lifecycle_desired_hash = Some(live_hash.clone());
        previous.lifecycle_last_applied_hash = Some(live_hash);
        run.previous.buckets.push(previous);

        let item = reconcile_bucket(&mut run, &client, &absent_lifecycle_bucket()).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.delete_count.load(Ordering::SeqCst), 1);
        assert!(item.lifecycle_desired_hash.is_none());
        assert!(item.lifecycle_last_applied_hash.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn omitted_bucket_lifecycle_performs_no_lifecycle_request_and_preserves_ownership() {
        let capture = LifecycleCapture::default();
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let mut previous = ProvisioningBucketStatus::new(ProvisioningItemStatus::new(
            "app-data",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        ));
        previous.lifecycle_desired_hash = Some("old-desired".to_string());
        previous.lifecycle_last_applied_hash = Some("owned-live".to_string());
        run.previous.buckets.push(previous);
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            ..Default::default()
        };

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.get_count.load(Ordering::SeqCst), 0);
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 0);
        assert_eq!(capture.delete_count.load(Ordering::SeqCst), 0);
        assert!(item.lifecycle_desired_hash.is_none());
        assert_eq!(
            item.lifecycle_last_applied_hash.as_deref(),
            Some("owned-live")
        );
        server.abort();
    }

    #[test]
    fn lifecycle_reconcile_action_protects_owned_and_unmanaged_configurations() {
        assert_eq!(
            lifecycle_reconcile_action(None, None, Some("desired")),
            LifecycleReconcileAction::Apply
        );
        assert_eq!(
            lifecycle_reconcile_action(None, Some("desired"), Some("desired")),
            LifecycleReconcileAction::Ready("RustFS bucket lifecycle configuration matches spec")
        );
        assert!(matches!(
            lifecycle_reconcile_action(None, Some("external"), Some("desired")),
            LifecycleReconcileAction::Failed(_)
        ));
        assert_eq!(
            lifecycle_reconcile_action(Some("owned"), Some("owned"), Some("changed")),
            LifecycleReconcileAction::Apply
        );
        assert_eq!(
            lifecycle_reconcile_action(Some("owned"), Some("owned"), None),
            LifecycleReconcileAction::Delete
        );
        assert!(matches!(
            lifecycle_reconcile_action(None, Some("external"), None),
            LifecycleReconcileAction::Failed(_)
        ));

        let mut bucket = present_lifecycle_bucket(30);
        bucket.lifecycle.as_mut().expect("lifecycle").rules[0]
            .filter
            .prefix = "invalid\0prefix".to_string();
        assert!(
            lifecycle_configuration(bucket.lifecycle.as_ref().expect("lifecycle")).is_err(),
            "invalid XML characters must fail before an S3 request"
        );
    }

    #[test]
    fn lifecycle_configuration_validates_empty_and_exact_boundaries() {
        let mut bucket = present_lifecycle_bucket(1);
        let spec = bucket.lifecycle.as_mut().expect("lifecycle");
        let template = spec.rules[0].clone();
        spec.rules = (0..MAX_BUCKET_LIFECYCLE_RULES)
            .map(|index| {
                let mut rule = template.clone();
                rule.id = format!("rule-{index}");
                rule
            })
            .collect();
        assert!(lifecycle_configuration(spec).is_ok());
        let mut overflow = template.clone();
        overflow.id = "overflow".to_string();
        spec.rules.push(overflow);
        assert!(lifecycle_configuration(spec).is_err());

        spec.rules = vec![template.clone()];
        spec.rules[0].id = "x".repeat(MAX_BUCKET_LIFECYCLE_RULE_ID_LENGTH as usize);
        assert!(lifecycle_configuration(spec).is_ok());
        spec.rules[0].id.push('x');
        assert!(lifecycle_configuration(spec).is_err());
        spec.rules[0].id = "界".repeat(86);
        assert!(
            lifecycle_configuration(spec).is_err(),
            "RustFS enforces the lifecycle rule ID limit in UTF-8 bytes"
        );

        spec.rules.clear();
        assert!(lifecycle_configuration(spec).is_err());
        spec.state = BucketLifecycleState::Absent;
        assert_eq!(lifecycle_configuration(spec), Ok(None));
        spec.rules.push(template);
        assert!(lifecycle_configuration(spec).is_err());

        let zero_days = present_lifecycle_bucket(0);
        assert!(lifecycle_configuration(zero_days.lifecycle.as_ref().expect("lifecycle")).is_err());
    }

    #[test]
    fn lifecycle_configuration_validates_transition_fields() {
        let valid = transition_lifecycle_bucket(0, "COLD");
        let configuration = lifecycle_configuration(valid.lifecycle.as_ref().expect("lifecycle"))
            .expect("zero-day transition is valid")
            .expect("Present lifecycle");
        assert_eq!(
            configuration.rules[0].transition,
            Some(AdminLifecycleTransition {
                days: 0,
                storage_class: "COLD".to_string(),
            })
        );

        for (days, storage_class) in [
            (-1, "COLD"),
            (1, ""),
            (1, "cold"),
            (1, "STANDARD"),
            (1, "reduced_redundancy"),
            (1, "BAD\u{0}TIER"),
        ] {
            let bucket = transition_lifecycle_bucket(days, storage_class);
            assert!(
                lifecycle_configuration(bucket.lifecycle.as_ref().expect("lifecycle")).is_err(),
                "transition days={days} storageClass={storage_class:?} must be rejected"
            );
        }

        let mut noncurrent = transition_lifecycle_bucket(1, "COLD");
        let rule = &mut noncurrent.lifecycle.as_mut().expect("lifecycle").rules[0];
        rule.transition = None;
        rule.noncurrent_version_transition = Some(BucketLifecycleNoncurrentVersionTransition {
            noncurrent_days: -1,
            storage_class: "COLD".to_string(),
        });
        assert!(
            lifecycle_configuration(noncurrent.lifecycle.as_ref().expect("lifecycle")).is_err()
        );
        let rule = &mut noncurrent.lifecycle.as_mut().expect("lifecycle").rules[0];
        rule.noncurrent_version_transition = Some(BucketLifecycleNoncurrentVersionTransition {
            noncurrent_days: 0,
            storage_class: "COLD".to_string(),
        });
        assert!(
            lifecycle_configuration(noncurrent.lifecycle.as_ref().expect("lifecycle")).is_ok(),
            "RustFS accepts a zero-day noncurrent transition"
        );
        let rule = &mut noncurrent.lifecycle.as_mut().expect("lifecycle").rules[0];
        rule.noncurrent_version_transition = Some(BucketLifecycleNoncurrentVersionTransition {
            noncurrent_days: 7,
            storage_class: "COLD".to_string(),
        });
        let configuration =
            lifecycle_configuration(noncurrent.lifecycle.as_ref().expect("lifecycle"))
                .expect("noncurrent transition is valid")
                .expect("Present lifecycle");
        assert_eq!(
            configuration.rules[0].noncurrent_version_transition,
            Some(AdminLifecycleNoncurrentVersionTransition {
                noncurrent_days: 7,
                storage_class: "COLD".to_string(),
            })
        );
    }

    #[tokio::test]
    async fn transition_bucket_lifecycle_is_applied_when_live_configuration_is_missing() {
        let capture = LifecycleCapture::default();
        *capture.tiers.lock().await = r#"[{"provider":"s3","name":"COLD"}]"#.to_string();
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item =
            reconcile_bucket(&mut run, &client, &transition_lifecycle_bucket(1, "COLD")).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.tier_count.load(Ordering::SeqCst), 1);
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 1);
        let body = capture.put_body.lock().await;
        assert!(body.contains(
            "<Status>Enabled</Status><Transition><Days>1</Days><StorageClass>COLD</StorageClass></Transition>"
        ));
        server.abort();
    }

    #[tokio::test]
    async fn transition_bucket_lifecycle_waits_for_an_unregistered_tier() {
        let capture = LifecycleCapture::default();
        *capture.tiers.lock().await = r#"[{"provider":"s3","name":"WARM"}]"#.to_string();
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item =
            reconcile_bucket(&mut run, &client, &transition_lifecycle_bucket(1, "COLD")).await;

        assert_eq!(item.state, ProvisioningItemState::Pending.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("COLD"))
        );
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 0);
        assert!(run.retry.is_some(), "a missing tier must requeue");
        assert!(item.lifecycle_last_applied_hash.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn rustfs_shaped_live_transition_lifecycle_is_adopted_without_write() {
        // Shape returned by RustFS GetBucketLifecycleConfiguration for an operator-applied rule.
        let live = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
            "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
            "<Rule><Filter></Filter><ID>to-cold</ID><Status>Enabled</Status>",
            "<Transition><Days>1</Days><StorageClass>COLD</StorageClass></Transition>",
            "</Rule></LifecycleConfiguration>"
        );
        let capture = LifecycleCapture::default();
        *capture.live.lock().await = Some(live.to_string());
        let (client, server) = lifecycle_test_client(capture.clone()).await;
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);

        let item =
            reconcile_bucket(&mut run, &client, &transition_lifecycle_bucket(1, "COLD")).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.put_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            item.lifecycle_desired_hash,
            item.lifecycle_last_applied_hash
        );
        server.abort();
    }

    #[tokio::test]
    async fn anonymous_download_policy_is_applied_when_live_policy_is_missing() {
        let capture = PolicyApplyCapture::default();
        let route_capture = capture.clone();
        let router = Router::new().route(
            "/app-data",
            put({
                let capture = route_capture.clone();
                move |req: Request<Body>| {
                    let capture = capture.clone();
                    async move {
                        if req.uri().query().unwrap_or("").contains("policy") {
                            let body_bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
                                .await
                                .expect("policy body");
                            *capture.body.lock().await =
                                String::from_utf8(body_bytes.to_vec()).expect("utf8");
                        }
                        StatusCode::OK
                    }
                }
            })
            .get(|req: Request<Body>| async move {
                if req.uri().query().unwrap_or("").contains("policy") {
                    (
                        StatusCode::NOT_FOUND,
                        r#"<Error><Code>NoSuchBucketPolicy</Code></Error>"#,
                    )
                } else {
                    (StatusCode::OK, "")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            anonymous: Some(BucketAnonymousAccess::Download),
            ..Default::default()
        };

        let item = reconcile_bucket(&mut run, &client, &bucket).await;
        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert!(item.last_applied_hash.is_some());
        let applied = capture.body.lock().await;
        assert!(applied.contains("s3:GetObject"));
        assert!(!applied.contains("s3:PutObject"));
        server.abort();
    }

    #[tokio::test]
    async fn explicit_private_removes_operator_managed_anonymous_policy() {
        let live_policy = canned_anonymous_bucket_policy(BucketAnonymousAccess::Public, "app-data")
            .expect("public policy");
        let live_hash = hash_document(
            &normalize_policy_document(&live_policy).expect("public policy should normalize"),
        );
        let delete_count = Arc::new(AtomicUsize::new(0));
        let route_delete_count = Arc::clone(&delete_count);
        let route_live_policy = live_policy.clone();
        let router = Router::new().route(
            "/app-data",
            put(|| async { StatusCode::OK })
                .head(|| async { StatusCode::NOT_FOUND })
                .get(move |req: Request<Body>| {
                    let live_policy = route_live_policy.clone();
                    async move {
                        assert_eq!(req.uri().query().unwrap_or(""), "policy=");
                        (StatusCode::OK, live_policy)
                    }
                })
                .delete(move |req: Request<Body>| {
                    let delete_count = Arc::clone(&route_delete_count);
                    async move {
                        assert_eq!(req.uri().query().unwrap_or(""), "policy=");
                        delete_count.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let mut previous = ProvisioningItemStatus::new(
            "app-data",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        previous.last_applied_hash = Some(live_hash.clone());
        run.previous.buckets.push(previous.into());
        let omitted_bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            ..Default::default()
        };

        let omitted_item = reconcile_bucket(&mut run, &client, &omitted_bucket).await;

        assert_eq!(omitted_item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(
            omitted_item.last_applied_hash.as_deref(),
            Some(live_hash.as_str())
        );
        let mut run = empty_run(&ctx, &tenant);
        run.previous.buckets.push(omitted_item);
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            anonymous: Some(BucketAnonymousAccess::Private),
            ..Default::default()
        };

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(delete_count.load(Ordering::SeqCst), 1);
        assert!(item.desired_hash.is_none());
        assert!(item.last_applied_hash.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn explicit_private_preserves_unmanaged_live_policy() {
        let live_policy = canned_anonymous_bucket_policy(BucketAnonymousAccess::Public, "app-data")
            .expect("public policy");
        let delete_count = Arc::new(AtomicUsize::new(0));
        let route_delete_count = Arc::clone(&delete_count);
        let router = Router::new().route(
            "/app-data",
            put(|| async { StatusCode::OK })
                .get(move || {
                    let live_policy = live_policy.clone();
                    async move { (StatusCode::OK, live_policy) }
                })
                .delete(move || {
                    let delete_count = Arc::clone(&route_delete_count);
                    async move {
                        delete_count.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            anonymous: Some(BucketAnonymousAccess::Private),
            ..Default::default()
        };

        let item = reconcile_bucket(&mut run, &client, &bucket).await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketPolicyConflict.as_str());
        assert_eq!(delete_count.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn mixed_anonymous_and_custom_policy_fails_before_rustfs_calls() {
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user, ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let client = RustfsAdminClient::new_with_base_url("http://127.0.0.1:1", "access", "secret");
        let bucket = ProvisioningBucket {
            name: "app-data".to_string(),
            anonymous: Some(BucketAnonymousAccess::Public),
            policy: Some(PolicyDocumentSource {
                config_map_key_ref: ConfigMapKeyReference {
                    name: "bucket-policy".to_string(),
                    key: "policy.json".to_string(),
                },
            }),
            ..Default::default()
        };

        let item = reconcile_bucket(&mut run, &client, &bucket).await;
        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::BucketPolicyConflict.as_str());
    }

    #[tokio::test]
    async fn list_canned_policies_503_is_transient() {
        let router = Router::new().route(
            "/rustfs/admin/v5/policies",
            get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        let client =
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret");
        let tenant = Tenant {
            metadata: ObjectMeta {
                name: Some("tenant-a".to_string()),
                namespace: Some("storage".to_string()),
                ..Default::default()
            },
            spec: crate::types::v1alpha1::tenant::TenantSpec {
                policies: vec![ProvisioningPolicy {
                    name: "app-readwrite".to_string(),
                    document: PolicyDocumentSource {
                        config_map_key_ref: ConfigMapKeyReference {
                            name: "app-policy".to_string(),
                            key: "policy.json".to_string(),
                        },
                    },
                    ..Default::default()
                }],
                ..Default::default()
            },
            status: None,
        };

        let error = load_live_policies(&client, &tenant)
            .await
            .expect_err("503 should fail the live policy load");
        assert!(error.transient);
        assert!(
            error.message.contains("503")
                || error.message.contains("unavailable")
                || error.message.contains("failed to list")
        );
        server.abort();
    }

    #[tokio::test]
    async fn user_stays_pending_when_referenced_policy_is_pending() {
        let ctx = empty_kube_context();
        let user = provisioning_user("app-user", "app-user-secret", "readwrite");
        let tenant = provisioning_test_tenant(user.clone(), ProvisioningStatus::default());
        let mut run = empty_run(&ctx, &tenant);
        let client = RustfsAdminClient::new_with_base_url("http://127.0.0.1:1", "access", "secret");
        let pending = BTreeSet::from(["readwrite".to_string()]);
        let credentials = user_credentials("1");

        let plan = prepare_user_reconcile(
            &mut run,
            &client,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &pending,
            &user,
            &credentials,
        )
        .await;

        let UserReconcilePlan::Complete(item) = plan else {
            panic!("pending referenced policy must not call RustFS");
        };
        assert_eq!(item.state, ProvisioningItemState::Pending.as_str());
        assert_eq!(item.reason, Reason::ProvisioningPending.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("readwrite"))
        );
        run.push_user(*item);

        match run.finish().outcome {
            ProvisioningOutcome::Retry { persist_status, .. } => assert!(persist_status),
            _ => panic!("pending referenced policy must requeue instead of failing the user"),
        }
    }

    #[derive(Clone, Default)]
    struct TierCapture {
        tiers: Arc<Mutex<String>>,
        add_status: Arc<AtomicUsize>,
        edit_status: Arc<AtomicUsize>,
        list_status: Arc<AtomicUsize>,
        adds: Arc<Mutex<Vec<(String, Value)>>>,
        edits: Arc<Mutex<Vec<(String, Value)>>>,
    }

    async fn tier_admin_handler(
        State(capture): State<TierCapture>,
        request: Request<Body>,
    ) -> Response {
        let method = request.method().clone();
        let path = request.uri().path().to_string();
        let query = request.uri().query().unwrap_or("").to_string();
        let body = axum::body::to_bytes(request.into_body(), usize::MAX)
            .await
            .expect("tier request body");
        let json = || serde_json::from_slice::<Value>(&body).expect("tier body is JSON");
        match method {
            axum::http::Method::GET => {
                let status = capture.list_status.load(Ordering::SeqCst);
                if status != 0 {
                    return StatusCode::from_u16(status as u16)
                        .expect("configured test status is valid")
                        .into_response();
                }
                axum::Json(serde_json::json!({"tiers":serde_json::from_str::<Vec<Value>>(&capture.tiers.lock().await).unwrap_or_default()})).into_response()
            }
            axum::http::Method::POST => {
                let added = json();
                capture.adds.lock().await.push((query, added.clone()));
                let status = capture.add_status.load(Ordering::SeqCst);
                if status != 0 {
                    return StatusCode::from_u16(status as u16)
                        .expect("configured test status is valid")
                        .into_response();
                }
                let mut source = added["source"].clone();
                source["name"] = Value::from("COLD");
                source["etag"] = Value::from("revision");
                source["credentialEtag"] = Value::from("credential-1");
                let mut tiers = capture.tiers.lock().await;
                let mut entries = serde_json::from_str::<Vec<Value>>(&tiers).unwrap_or_default();
                entries.push(source);
                *tiers = Value::Array(entries).to_string();
                tier_write_response()
            }
            axum::http::Method::PATCH => {
                assert!(query.contains("updateMask=credentials"));
                capture.edits.lock().await.push((path, json()));
                let status = capture.edit_status.load(Ordering::SeqCst);
                if status != 0 {
                    return StatusCode::from_u16(status as u16).unwrap().into_response();
                }
                tier_write_response()
            }
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        }
    }

    fn tier_write_response() -> Response {
        axum::Json(serde_json::json!({"name":"tiers/COLD","credentialsConfigured":true,"state":"ACTIVE","etag":"revision","credentialEtag":"credential-1"})).into_response()
    }

    async fn tier_test_client(
        capture: TierCapture,
        lifecycle: Option<LifecycleCapture>,
    ) -> (RustfsAdminClient, tokio::task::JoinHandle<()>) {
        let mut router = Router::new()
            .route("/rustfs/admin/v5/tiers", any(tier_admin_handler))
            .route("/rustfs/admin/v5/tiers/:name", any(tier_admin_handler))
            .with_state(capture);
        if let Some(lifecycle) = lifecycle {
            router = router.merge(
                Router::new()
                    .route("/app-data", any(lifecycle_bucket_handler))
                    .with_state(lifecycle),
            );
        }
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test server should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test server should serve")
        });
        (
            RustfsAdminClient::new_with_base_url(format!("http://{addr}"), "access", "secret"),
            server,
        )
    }

    fn cold_tier() -> ProvisioningTier {
        serde_json::from_value(serde_json::json!({
            "name": "COLD",
            "type": "S3",
            "endpoint": "https://gateway.example.com",
            "bucket": "cold",
            "prefix": "tenant-a/",
            "credsSecret": {"name": "cold-tier"}
        }))
        .expect("tier should deserialize")
    }

    fn live_cold_tier(prefix: &str, access_key: &str) -> String {
        serde_json::json!([{"name":"COLD","provider":"s3","endpoint":"https://gateway.example.com","bucket":"cold","prefix":prefix,"region":"","etag":"revision","credentialEtag":if access_key=="tier-access"{"credential-1"}else{"credential-2"}}]).to_string()
    }

    fn tier_credentials(resource_version: &str) -> TierCredentials {
        TierCredentials {
            access_key: "tier-access".to_string(),
            secret_key: "tier-secret".to_string(),
            secret_name: "cold-tier".to_string(),
            resource_version: Some(resource_version.to_string()),
        }
    }

    fn owned_tier_status(resource_version: &str) -> ProvisioningItemStatus {
        let mut item = ProvisioningItemStatus::new(
            "COLD",
            ProvisioningItemState::Ready,
            Reason::ProvisioningConfigured.as_str(),
        );
        let hash = tier_config_hash(&tier_config(&cold_tier()));
        item.desired_hash = Some(hash.clone());
        item.last_applied_hash = Some(hash);
        item.last_applied_generation = Some(2);
        item.observed_secret_resource_version = Some(resource_version.to_string());
        item.observed_secret_name = Some("cold-tier".to_string());
        item.last_applied_access_key_hash = Some(access_key_hash("tier-access"));
        item.last_applied_credential_etag = Some("credential-1".into());
        item
    }

    fn tier_test_tenant(previous: Option<ProvisioningItemStatus>) -> Tenant {
        Tenant {
            metadata: ObjectMeta {
                name: Some("tenant-a".to_string()),
                namespace: Some("storage".to_string()),
                generation: Some(3),
                ..Default::default()
            },
            spec: crate::types::v1alpha1::tenant::TenantSpec {
                tiers: vec![cold_tier()],
                ..Default::default()
            },
            status: Some(crate::types::v1alpha1::status::Status {
                provisioning: ProvisioningStatus {
                    tiers: previous.into_iter().collect(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        }
    }

    fn tier_run<'a>(ctx: &'a Context, tenant: &'a Tenant) -> ProvisioningRun<'a> {
        let mut run = empty_run(ctx, tenant);
        run.previous = tenant
            .status
            .as_ref()
            .map(|status| status.provisioning.clone())
            .unwrap_or_default();
        run
    }

    fn tier_secret_kube_context(resource_version: &'static str) -> Context {
        let kube_service = service_fn(move |request: http::Request<KubeBody>| async move {
            assert_eq!(request.method(), http::Method::GET);
            assert_eq!(
                request.uri().path(),
                "/api/v1/namespaces/storage/secrets/cold-tier"
            );
            let secret = Secret {
                metadata: ObjectMeta {
                    name: Some("cold-tier".to_string()),
                    namespace: Some("storage".to_string()),
                    resource_version: Some(resource_version.to_string()),
                    ..Default::default()
                },
                data: Some(BTreeMap::from([
                    ("accesskey".to_string(), ByteString(b"tier-access".to_vec())),
                    (
                        "secretkey".to_string(),
                        ByteString(b"tier-secret\n".to_vec()),
                    ),
                ])),
                ..Default::default()
            };
            Ok::<_, Infallible>(
                http::Response::builder()
                    .header("content-type", "application/json")
                    .body(KubeBody::from(
                        serde_json::to_vec(&secret).expect("Secret should serialize"),
                    ))
                    .expect("response should build"),
            )
        });
        Context::new(Client::new(kube_service, "default"))
    }

    #[tokio::test]
    async fn missing_tier_is_registered_with_secret_credentials() {
        let capture = TierCapture::default();
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(None);
        let mut run = tier_run(&ctx, &tenant);

        let item = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            None,
            Ok(tier_credentials("5")),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        let adds = capture.adds.lock().await.clone();
        assert_eq!(adds.len(), 1);
        assert!(adds[0].0.contains("tierId=COLD") && adds[0].0.contains("requestId="));
        assert_eq!(
            adds[0].1,
            serde_json::json!({"force":false,"source":{"provider":"s3","endpoint":"https://gateway.example.com","bucket":"cold","prefix":"tenant-a/","region":""},"credentials":{"accessKey":"tier-access","secretKey":"tier-secret"}})
        );
        assert_eq!(
            item.last_applied_credential_etag.as_deref(),
            Some("credential-1")
        );
        assert!(capture.edits.lock().await.is_empty());
        assert_eq!(item.observed_secret_resource_version.as_deref(), Some("5"));
        assert_eq!(item.observed_secret_name.as_deref(), Some("cold-tier"));
        assert_eq!(item.last_applied_hash, item.desired_hash);
        assert_eq!(item.last_applied_generation, Some(3));
        server.abort();
    }

    #[tokio::test]
    async fn owned_tier_with_unchanged_secret_is_not_rewritten() {
        let capture = TierCapture::default();
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(Some(owned_tier_status("5")));
        let mut run = tier_run(&ctx, &tenant);
        let live = parse_live_tier(&live_cold_tier("tenant-a/", "tier-access"));

        let item = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            Some(&live),
            Ok(tier_credentials("5")),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert!(capture.adds.lock().await.is_empty());
        assert!(capture.edits.lock().await.is_empty());
        assert_eq!(item.last_applied_generation, Some(2));
        server.abort();
    }

    #[tokio::test]
    async fn rotated_tier_secret_only_updates_credentials() {
        let capture = TierCapture::default();
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(Some(owned_tier_status("5")));
        let mut run = tier_run(&ctx, &tenant);
        let live = parse_live_tier(&live_cold_tier("tenant-a/", "tier-access"));

        let item = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            Some(&live),
            Ok(tier_credentials("6")),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert!(capture.adds.lock().await.is_empty());
        assert_eq!(
            capture.edits.lock().await.clone(),
            vec![(
                "/rustfs/admin/v5/tiers/COLD".to_string(),
                serde_json::json!({"name":"tiers/COLD","etag":"revision","credentials":{"accessKey": "tier-access", "secretKey": "tier-secret"}})
            )]
        );
        assert_eq!(item.observed_secret_resource_version.as_deref(), Some("6"));
        assert_eq!(item.last_applied_generation, Some(3));
        server.abort();
    }

    #[tokio::test]
    async fn tier_edit_conflict_keeps_the_observed_revision_and_previous_ownership() {
        let capture = TierCapture::default();
        *capture.tiers.lock().await = live_cold_tier("tenant-a/", "tier-access");
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let observed = client.list_tiers().await.unwrap().pop().unwrap();
        *capture.tiers.lock().await =
            live_cold_tier("tenant-a/", "other").replace("revision", "replacement");
        capture.edit_status.store(409, Ordering::SeqCst);
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(Some(owned_tier_status("5")));
        let mut run = tier_run(&ctx, &tenant);
        let item = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            Some(&observed),
            Ok(tier_credentials("6")),
        )
        .await;
        let edits = capture.edits.lock().await;
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].1["etag"], "revision");
        assert!(capture.adds.lock().await.is_empty());
        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.observed_secret_resource_version.as_deref(), Some("5"));
        assert_eq!(
            item.last_applied_credential_etag.as_deref(),
            Some("credential-1")
        );
        assert_eq!(item.last_applied_generation, Some(2));
        server.abort();
    }

    #[tokio::test]
    async fn existing_tier_is_adopted_once_and_out_of_band_access_key_is_corrected() {
        let capture = TierCapture::default();
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(None);
        let mut run = tier_run(&ctx, &tenant);
        let live = parse_live_tier(&live_cold_tier("tenant-a/", "tier-access"));

        let adopted = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            Some(&live),
            Ok(tier_credentials("5")),
        )
        .await;

        assert_eq!(adopted.state, ProvisioningItemState::Ready.as_str());
        assert!(
            adopted
                .message
                .as_deref()
                .is_some_and(|message| message.contains("adopted"))
        );
        assert_eq!(capture.edits.lock().await.len(), 1);

        let tenant = tier_test_tenant(Some(adopted));
        let mut run = tier_run(&ctx, &tenant);
        let changed = parse_live_tier(&live_cold_tier("tenant-a/", "someone-else"));
        let item = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            Some(&changed),
            Ok(tier_credentials("5")),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.edits.lock().await.len(), 2);
        assert!(capture.adds.lock().await.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn live_tier_with_different_settings_fails_without_writes() {
        let capture = TierCapture::default();
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(Some(owned_tier_status("5")));
        let mut run = tier_run(&ctx, &tenant);
        let live = parse_live_tier(&live_cold_tier("other/", "tier-access"));

        let item = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            Some(&live),
            Ok(tier_credentials("6")),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::TierConflict.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("prefix"))
        );
        assert!(capture.adds.lock().await.is_empty());
        assert!(capture.edits.lock().await.is_empty());
        assert_eq!(item.observed_secret_resource_version.as_deref(), Some("5"));
        assert!(run.retry.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn non_empty_remote_prefix_is_a_conflict_unless_forced() {
        let capture = TierCapture::default();
        capture.add_status.store(409, Ordering::SeqCst);
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(None);
        let mut run = tier_run(&ctx, &tenant);

        let item = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            None,
            Ok(tier_credentials("5")),
        )
        .await;

        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::TierConflict.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("force: true"))
        );
        assert!(item.observed_secret_resource_version.is_none());

        capture.add_status.store(0, Ordering::SeqCst);
        let mut forced = cold_tier();
        forced.force = true;
        let item =
            reconcile_tier(&mut run, &client, &forced, None, Ok(tier_credentials("5"))).await;

        assert_eq!(item.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(capture.adds.lock().await[1].1["force"], true);
        server.abort();
    }

    #[tokio::test]
    async fn tier_name_and_secret_errors_fail_before_rustfs_writes() {
        let capture = TierCapture::default();
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(None);
        let mut run = tier_run(&ctx, &tenant);

        let mut lowercase = cold_tier();
        lowercase.name = "cold".to_string();
        let item = reconcile_tier(
            &mut run,
            &client,
            &lowercase,
            None,
            Ok(tier_credentials("5")),
        )
        .await;
        assert_eq!(item.reason, Reason::TierApplyFailed.as_str());
        assert!(
            item.message
                .as_deref()
                .is_some_and(|message| message.contains("uppercase"))
        );

        let item = reconcile_tier(
            &mut run,
            &client,
            &cold_tier(),
            None,
            Err(SpecLoadError {
                reason: Reason::TierSecretInvalid,
                message: "tier Secret 'cold-tier' was not found".to_string(),
                transient: false,
            }),
        )
        .await;
        assert_eq!(item.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(item.reason, Reason::TierSecretInvalid.as_str());
        assert!(capture.adds.lock().await.is_empty());
        assert!(capture.edits.lock().await.is_empty());
        server.abort();
    }

    #[test]
    fn tier_drift_checks_use_per_tier_revision_and_secret_version() {
        let previous = owned_tier_status("5");
        assert!(!tier_credentials_need_apply(
            Some(&previous),
            &tier_credentials("5"),
            Some("credential-1")
        ));
        assert!(tier_credentials_need_apply(
            Some(&previous),
            &tier_credentials("6"),
            Some("credential-1")
        ));
        assert!(tier_credentials_need_apply(
            Some(&previous),
            &tier_credentials("5"),
            Some("credential-2")
        ));
    }

    #[test]
    fn tier_names_follow_rustfs_rules() {
        assert!(validate_tier_name("COLD_1").is_ok());
        assert!(validate_tier_name("STORJ-2").is_ok());
        for name in [
            "",
            "Cold",
            "STANDARD",
            "REDUCED_REDUNDANCY",
            "BAD\u{1}",
            "ÄRCHIV",
            "COLD TIER",
            "COLD/1",
        ] {
            assert!(
                validate_tier_name(name).is_err(),
                "{name:?} must be rejected"
            );
        }
    }

    #[test]
    fn tier_secret_values_are_trimmed_and_required() {
        let data = BTreeMap::from([
            (
                "accesskey".to_string(),
                ByteString(b" 8charkey \n".to_vec()),
            ),
            ("secretkey".to_string(), ByteString(b"  ".to_vec())),
            ("binary".to_string(), ByteString(vec![0xff])),
            ("short".to_string(), ByteString(b" 7-chars\n".to_vec())),
        ]);

        assert_eq!(
            read_tier_secret_value(&data, "accesskey", "cold-tier").as_deref(),
            Ok("8charkey")
        );
        assert!(
            read_tier_secret_value(&data, "short", "cold-tier")
                .is_err_and(|message| message.contains("at least 8 characters"))
        );
        assert!(
            read_tier_secret_value(&data, "secretkey", "cold-tier")
                .is_err_and(|message| message.contains("is empty"))
        );
        assert!(
            read_tier_secret_value(&data, "binary", "cold-tier")
                .is_err_and(|message| message.contains("UTF-8"))
        );
        assert!(
            read_tier_secret_value(&data, "missing", "cold-tier")
                .is_err_and(|message| message.contains("missing 'missing'"))
        );
    }

    #[tokio::test]
    async fn transient_tier_list_failure_keeps_ownership_and_retries() {
        let capture = TierCapture::default();
        capture.list_status.store(503, Ordering::SeqCst);
        let (client, server) = tier_test_client(capture.clone(), None).await;
        let ctx = empty_kube_context();
        let tenant = tier_test_tenant(Some(owned_tier_status("5")));
        let mut run = tier_run(&ctx, &tenant);

        reconcile_tiers(&mut run, &client).await;

        let item = &run.status.tiers[0];
        assert_eq!(item.state, ProvisioningItemState::Pending.as_str());
        assert_eq!(item.observed_secret_resource_version.as_deref(), Some("5"));
        assert!(item.last_applied_hash.is_some());
        assert!(run.retry.is_some());
        server.abort();
    }

    #[tokio::test]
    async fn spec_tier_is_registered_before_a_bucket_lifecycle_references_it() {
        let capture = TierCapture::default();
        *capture.tiers.lock().await = "[]".to_string();
        let lifecycle = LifecycleCapture {
            tiers: capture.tiers.clone(),
            ..Default::default()
        };
        let (client, server) = tier_test_client(capture.clone(), Some(lifecycle.clone())).await;
        let ctx = tier_secret_kube_context("7");
        let tenant = tier_test_tenant(None);
        let mut run = tier_run(&ctx, &tenant);

        reconcile_tiers(&mut run, &client).await;
        let bucket =
            reconcile_bucket(&mut run, &client, &transition_lifecycle_bucket(1, "COLD")).await;

        assert_eq!(
            run.status.tiers[0].state,
            ProvisioningItemState::Ready.as_str()
        );
        assert_eq!(
            run.status.tiers[0]
                .observed_secret_resource_version
                .as_deref(),
            Some("7")
        );
        assert_eq!(
            capture.adds.lock().await[0].1["credentials"]["secretKey"],
            "tier-secret"
        );
        assert_eq!(bucket.state, ProvisioningItemState::Ready.as_str());
        assert_eq!(lifecycle.put_count.load(Ordering::SeqCst), 1);
        assert!(run.retry.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn conflicting_declared_tier_blocks_the_bucket_lifecycle() {
        let capture = TierCapture::default();
        *capture.tiers.lock().await = live_cold_tier("another-tenant/", "tier-access");
        let lifecycle = LifecycleCapture {
            tiers: capture.tiers.clone(),
            ..Default::default()
        };
        let (client, server) = tier_test_client(capture.clone(), Some(lifecycle.clone())).await;
        let ctx = tier_secret_kube_context("7");
        let tenant = tier_test_tenant(None);
        let mut run = tier_run(&ctx, &tenant);

        reconcile_tiers(&mut run, &client).await;
        let bucket =
            reconcile_bucket(&mut run, &client, &transition_lifecycle_bucket(0, "COLD")).await;

        assert_eq!(run.status.tiers[0].reason, Reason::TierConflict.as_str());
        assert!(capture.adds.lock().await.is_empty());
        assert!(capture.edits.lock().await.is_empty());
        assert_eq!(bucket.state, ProvisioningItemState::Failed.as_str());
        assert_eq!(bucket.reason, Reason::BucketLifecycleApplyFailed.as_str());
        assert!(
            bucket
                .message
                .as_deref()
                .is_some_and(|message| message.contains("COLD (Failed: TierConflict)"))
        );
        assert_eq!(lifecycle.put_count.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn pending_declared_tier_keeps_the_bucket_lifecycle_pending() {
        let capture = TierCapture::default();
        capture.list_status.store(503, Ordering::SeqCst);
        let lifecycle = LifecycleCapture {
            tiers: capture.tiers.clone(),
            ..Default::default()
        };
        let (client, server) = tier_test_client(capture.clone(), Some(lifecycle.clone())).await;
        let ctx = tier_secret_kube_context("7");
        let tenant = tier_test_tenant(None);
        let mut run = tier_run(&ctx, &tenant);

        reconcile_tiers(&mut run, &client).await;
        let bucket =
            reconcile_bucket(&mut run, &client, &transition_lifecycle_bucket(1, "COLD")).await;

        assert_eq!(
            run.status.tiers[0].state,
            ProvisioningItemState::Pending.as_str()
        );
        assert_eq!(bucket.state, ProvisioningItemState::Pending.as_str());
        assert_eq!(bucket.reason, Reason::ProvisioningPending.as_str());
        assert_eq!(lifecycle.put_count.load(Ordering::SeqCst), 0);
        assert!(run.retry.is_some());
        server.abort();
    }

    #[tokio::test]
    async fn undeclared_tier_still_only_needs_to_be_registered() {
        let capture = TierCapture::default();
        *capture.tiers.lock().await = r#"[{"provider":"s3","name":"WARM"}]"#.to_string();
        let lifecycle = LifecycleCapture {
            tiers: capture.tiers.clone(),
            ..Default::default()
        };
        let (client, server) = tier_test_client(capture.clone(), Some(lifecycle.clone())).await;
        let ctx = tier_secret_kube_context("7");
        let tenant = tier_test_tenant(None);
        let mut run = tier_run(&ctx, &tenant);

        reconcile_tiers(&mut run, &client).await;
        let bucket =
            reconcile_bucket(&mut run, &client, &transition_lifecycle_bucket(1, "WARM")).await;

        assert_eq!(
            bucket.state,
            ProvisioningItemState::Ready.as_str(),
            "{:?}",
            bucket.message
        );
        assert_eq!(lifecycle.put_count.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn removed_tier_is_retained_with_its_ownership() {
        let ctx = empty_kube_context();
        let mut tenant = tier_test_tenant(Some(owned_tier_status("5")));
        tenant.spec.tiers.clear();
        tenant.spec.buckets = vec![ProvisioningBucket {
            name: "app-data".to_string(),
            ..Default::default()
        }];
        let mut run = tier_run(&ctx, &tenant);

        run.prepare_status(ProvisioningPhase::Ready);

        assert_eq!(run.status.tiers.len(), 1);
        assert_eq!(
            run.status.tiers[0].state,
            ProvisioningItemState::Retained.as_str()
        );
        assert_eq!(
            run.status.tiers[0]
                .observed_secret_resource_version
                .as_deref(),
            Some("5")
        );
        assert!(has_active_spec(&tier_test_tenant(None)));
    }

    fn parse_live_tier(body: &str) -> RustfsTier {
        let tier: Value = serde_json::from_str::<Vec<Value>>(body).expect("tier list")[0].clone();
        RustfsTier {
            config: RustfsTierConfig {
                tier_type: tier["provider"].as_str().expect("type").to_string(),
                name: tier["name"].as_str().expect("name").to_string(),
                endpoint: tier["endpoint"].as_str().expect("endpoint").to_string(),
                bucket: tier["bucket"].as_str().expect("bucket").to_string(),
                prefix: tier["prefix"].as_str().expect("prefix").to_string(),
                region: tier["region"].as_str().expect("region").to_string(),
            },
            etag: Some("revision".into()),
            credential_etag: tier["credentialEtag"].as_str().map(str::to_owned),
        }
    }
}
