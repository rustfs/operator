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

use crate::types::v1alpha1::encryption::EncryptionConfig;
use crate::types::v1alpha1::k8s;
use crate::types::v1alpha1::logging::LoggingConfig;
use crate::types::v1alpha1::network::NetworkConfig;
use crate::types::v1alpha1::pool::{Pool, validate_pool_collection};
use crate::types::v1alpha1::pool_lifecycle::PoolLifecycleSpec;
use crate::types::v1alpha1::provisioning::{
    ProvisioningBucket, ProvisioningPolicy, ProvisioningTier, ProvisioningUser,
};
use crate::types::v1alpha1::security_context::PodSecurityContextOverride;
use crate::types::v1alpha1::tls::TlsConfig;
use crate::types::{self, error::NoNamespaceSnafu};
use k8s_openapi::api::core::v1 as corev1;
use k8s_openapi::apimachinery::pkg::apis::meta::v1 as metav1;
use kube::{CustomResource, KubeSchema, Resource, ResourceExt};
use serde::{Deserialize, Serialize};
use snafu::OptionExt;
use std::collections::{BTreeMap, BTreeSet};

// Submodules for resource factory methods
mod helper;
mod rbac;
mod services;
mod workloads;

pub use workloads::RUNTIME_DEFAULT_IMAGE_ACK_ANNOTATION;
pub(crate) use workloads::pod_annotation_owners;
pub(crate) use workloads::uses_unpartitioned_rolling_update;

pub(crate) const MAX_TENANT_POOLS: u32 = 32;
pub(crate) const MAX_TENANT_POLICIES: u32 = 256;
pub(crate) const MAX_TENANT_USERS: u32 = 256;
pub(crate) const MAX_TENANT_BUCKETS: u32 = 1024;
pub(crate) const MAX_TENANT_TIERS: u32 = 64;
pub(crate) const RUSTFS_TENANT_LABEL: &str = "rustfs.tenant";

/// Reference to one key in a namespaced Kubernetes Secret.
#[derive(Deserialize, Serialize, Clone, Debug, KubeSchema, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RpcSecretRef {
    #[schemars(length(min = 1))]
    pub name: String,

    #[schemars(length(min = 1))]
    pub key: String,
}

fn default_oidc_extra_ca_key() -> String {
    "ca.crt".to_string()
}

/// Reference to a PEM CA bundle used for outbound OIDC HTTPS connections.
#[derive(Deserialize, Serialize, Clone, Debug, KubeSchema, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OidcExtraCaCertSecretRef {
    #[schemars(length(min = 1))]
    pub name: String,

    #[serde(default = "default_oidc_extra_ca_key")]
    #[schemars(length(min = 1))]
    pub key: String,
}

/// OpenID Connect transport configuration.
#[derive(Deserialize, Serialize, Clone, Debug, KubeSchema, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OidcConfig {
    /// Secret key containing one or more PEM CA certificates for outbound OIDC HTTPS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_ca_cert_secret_ref: Option<OidcExtraCaCertSecretRef>,
}

/// Timing overrides for the RustFS readiness probe.
///
/// The operator selects the probe handler according to the Tenant TLS configuration.
#[derive(Deserialize, Serialize, Clone, Debug, KubeSchema, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessProbeConfig {
    /// Seconds before readiness checks begin. Defaults to 0.
    #[schemars(range(min = 0))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_delay_seconds: Option<i32>,

    /// Timeout for each readiness check, in seconds. Defaults to 5.
    #[schemars(range(min = 1))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<i32>,

    /// Interval between readiness checks, in seconds. Defaults to 10.
    #[schemars(range(min = 1))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_seconds: Option<i32>,

    /// Consecutive failures required to report NotReady. Defaults to 3.
    #[schemars(range(min = 1))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_threshold: Option<i32>,

    /// Consecutive successes required to report Ready. Defaults to 1.
    #[schemars(range(min = 1))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_threshold: Option<i32>,
}

impl ReadinessProbeConfig {
    fn validate(&self) -> Result<(), String> {
        for (field, value, minimum) in [
            ("initialDelaySeconds", self.initial_delay_seconds, 0),
            ("timeoutSeconds", self.timeout_seconds, 1),
            ("periodSeconds", self.period_seconds, 1),
            ("failureThreshold", self.failure_threshold, 1),
            ("successThreshold", self.success_threshold, 1),
        ] {
            if value.is_some_and(|value| value < minimum) {
                return Err(format!(
                    "spec.readinessProbe.{field} must be at least {minimum}"
                ));
            }
        }
        Ok(())
    }

    fn apply_to(&self, probe: &mut corev1::Probe) {
        probe.initial_delay_seconds = Some(self.initial_delay_seconds.unwrap_or(0));
        probe.timeout_seconds = Some(self.timeout_seconds.unwrap_or(5));
        probe.period_seconds = Some(self.period_seconds.unwrap_or(10));
        probe.failure_threshold = Some(self.failure_threshold.unwrap_or(3));
        probe.success_threshold = Some(self.success_threshold.unwrap_or(1));
    }
}

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, KubeSchema, Default)]
#[kube(
    group = "rustfs.com",
    version = "v1alpha1",
    kind = "Tenant",
    namespaced,
    status = "crate::types::v1alpha1::status::Status",
    shortname = "tenant",
    plural = "tenants",
    singular = "tenant",
    printcolumn = r#"{"name":"State", "type":"string", "jsonPath":".status.currentState"}"#,
    printcolumn = r#"{"name":"Age", "type":"date", "jsonPath":".metadata.creationTimestamp"}"#,
    crates(serde_json = "k8s_openapi::serde_json")
)]
#[serde(rename_all = "camelCase")]
pub struct TenantSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler: Option<String>,

    #[schemars(
        length(min = 1, max = MAX_TENANT_POOLS),
        extend("x-kubernetes-list-type" = "map", "x-kubernetes-list-map-keys" = ["name"])
    )]
    pub pools: Vec<Pool>,

    /// Explicit lifecycle requests for pool decommissioning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_lifecycle: Option<PoolLifecycleSpec>,

    #[serde(
        default = "helper::get_rustfs_image",
        skip_serializing_if = "Option::is_none"
    )]
    pub image: Option<String>,

    #[serde(
        default = "helper::get_rustfs_mount_path",
        skip_serializing_if = "Option::is_none"
    )]
    pub mount_path: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_pull_secret: Option<corev1::LocalObjectReference>,

    /// Annotations for the Pod template of every pool. The operator reserves
    /// `operator.rustfs.com/tls-hash` for certificate rotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_annotations: Option<BTreeMap<String, String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_management_policy: Option<k8s::PodManagementPolicy>,

    /// Controls how the operator handles Pods when the node hosting them is down (NotReady/Unknown).
    ///
    /// Typical use-case: a StatefulSet Pod gets stuck in Terminating when the node goes down.
    /// Setting this to `ForceDelete` allows the operator to force delete the Pod object so the
    /// StatefulSet controller can recreate it elsewhere.
    /// Force deletion requires the Node object to be deleted or marked with an effective
    /// `node.kubernetes.io/out-of-service` taint that the target Pod does not tolerate.
    /// Before using force policies, operators must confirm the node is powered off or
    /// otherwise isolated; deleting the Node object is treated as that operational assertion.
    ///
    /// Values: DoNothing | Delete | ForceDelete | DeleteStatefulSetPod | DeleteDeploymentPod | DeleteBothStatefulSetAndDeploymentPod
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_deletion_policy_when_node_is_down: Option<k8s::PodDeletionPolicyWhenNodeIsDown>,

    /// Disables the PodDisruptionBudgets the operator creates for each pool.
    ///
    /// By default every pool that can lose a server without losing write quorum gets a
    /// PodDisruptionBudget named after its StatefulSet, with `minAvailable` derived from the
    /// erasure layout reported by RustFS. Setting this to `true` deletes those budgets;
    /// PodDisruptionBudgets created outside the operator are left untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_pod_disruption_budget: Option<bool>,

    /// Additional RustFS container environment variables.
    ///
    /// `RUSTFS_KMS_*` is reserved; configure KMS through `spec.encryption`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<corev1::EnvVar>,

    /// Additional Kubernetes volumes added to every RustFS Pod.
    ///
    /// These volumes are mounted only when referenced by `additionalVolumeMounts`.
    #[schemars(
        extend("x-kubernetes-list-type" = "map", "x-kubernetes-list-map-keys" = ["name"])
    )]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_volumes: Vec<corev1::Volume>,

    /// Additional volume mounts added to the RustFS container in every Pool.
    #[schemars(
        extend("x-kubernetes-list-type" = "map", "x-kubernetes-list-map-keys" = ["mountPath"])
    )]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_volume_mounts: Vec<corev1::VolumeMount>,

    /// Tenant Service IP family policy and RustFS listen addresses.
    /// When omitted, generated Services inherit the cluster default and RustFS listens on IPv4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkConfig>,

    /// Pod `hostUsers` for generated RustFS workloads.
    ///
    /// `false` isolates the user namespace and satisfies OpenShift `restricted-v3`.
    /// When omitted, an OpenShift-style empty security-context pair also renders `hostUsers: false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_users: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsConfig>,

    /// OpenID Connect transport settings for RustFS workloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc: Option<OidcConfig>,

    /// Readiness timing for every RustFS Pod. Omitted fields use operator defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_probe: Option<ReadinessProbeConfig>,

    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // pub request_auto_cert: Option<bool>,
    //
    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // pub cert_expiry_alert_threshold: Option<i32>,
    //
    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // pub liveness: Option<corev1::Probe>,
    //
    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // pub startup: Option<corev1::Probe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<corev1::Lifecycle>,

    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // features: Option<corev1::Lifecycle>,

    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // cert_config: Option<corev1::Lifecycle>,

    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // kes: Option<corev1::Lifecycle>,

    // #[serde(default, skip_serializing_if = "Option::is_none")]
    // prometheus_operator: Option<corev1::Lifecycle>,

    // #[serde(default, skip_serializing_if = "Vec::is_empty")]
    // prometheus_operator_scrape_metrics_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_account_name: Option<String>,

    /// Deprecated compatibility field. The operator never grants Kubernetes API permissions to
    /// Tenant workloads. Configure a custom ServiceAccount and manage any required RBAC explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_service_account_rbac: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_class_name: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_pull_policy: Option<k8s::ImagePullPolicy>,

    /// Logging configuration for RustFS
    ///
    /// Controls how RustFS outputs logs. Defaults to stdout (cloud-native best practice).
    /// Can also configure emptyDir (temporary) or persistent (PVC-backed) logging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<LoggingConfig>,

    // // #[serde(default, skip_serializing_if = "Option::is_none")]
    // // pub side_cars: Option<SideCars>,
    /// Optional reference to a Secret containing RustFS credentials.
    /// The Secret must contain 'accesskey' and 'secretkey' keys. Both values must be valid
    /// UTF-8 without NUL bytes and at least 8 UTF-8 bytes after trimming.
    /// If not specified, credentials can be provided via environment variables in 'env'.
    /// Priority: Secret credentials > Environment variables > RustFS built-in defaults.
    /// For production use, always configure credentials via Secret or environment variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creds_secret: Option<corev1::LocalObjectReference>,

    /// Optional Secret key selector for RustFS internode RPC authentication.
    ///
    /// When configured, the operator maps this key to `RUSTFS_RPC_SECRET` for every
    /// RustFS Pod. Keep it stable while rotating `credsSecret`. When omitted, the
    /// operator does not set `RUSTFS_RPC_SECRET`; RustFS resolves it from its own
    /// credential configuration. Secret updates enqueue every Tenant that references
    /// the Secret, so one externally managed Secret can be shared by multiple Tenants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_secret: Option<RpcSecretRef>,

    /// Canned policies that should be applied to the RustFS tenant.
    #[schemars(
        length(max = MAX_TENANT_POLICIES),
        extend("x-kubernetes-list-type" = "map", "x-kubernetes-list-map-keys" = ["name"])
    )]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<ProvisioningPolicy>,

    /// Regular users that should exist in the RustFS tenant.
    #[schemars(
        length(max = MAX_TENANT_USERS),
        extend("x-kubernetes-list-type" = "map", "x-kubernetes-list-map-keys" = ["name"])
    )]
    #[x_kube(validation = Rule::new("self.all(x, has(x.policies) && x.policies.size() > 0)").message("user policies must contain at least one policy"))]
    #[x_kube(validation = Rule::new("self.all(x, self.exists_one(y, (has(x.credsSecret) ? x.credsSecret.name : x.name) == (has(y.credsSecret) ? y.credsSecret.name : y.name)))").message("user credential Secret references must be unique"))]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<ProvisioningUser>,

    /// Buckets that should exist in the RustFS tenant.
    #[schemars(
        length(max = MAX_TENANT_BUCKETS),
        extend("x-kubernetes-list-type" = "map", "x-kubernetes-list-map-keys" = ["name"])
    )]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buckets: Vec<ProvisioningBucket>,

    /// Remote storage tiers that bucket lifecycle transitions can reference by name.
    /// Tiers are reconciled before buckets.
    #[schemars(
        length(max = MAX_TENANT_TIERS),
        extend("x-kubernetes-list-type" = "map", "x-kubernetes-list-map-keys" = ["name"])
    )]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ProvisioningTier>,

    /// Encryption / KMS configuration for server-side encryption.
    /// When enabled, the operator injects KMS environment variables and mounts
    /// secrets into RustFS pods so the in-process `rustfs-kms` library is configured.
    #[x_kube(validation = Rule::new("!self.enabled || self.backend != 'local' || (has(self.local) && (has(self.local.masterKeySecretRef) || (has(self.local.allowInsecureDevDefaults) && self.local.allowInsecureDevDefaults == true)))").message("Local KMS requires local.masterKeySecretRef unless local.allowInsecureDevDefaults is true"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<EncryptionConfig>,

    /// Pod SecurityContext overrides for every Pool in this Tenant.
    /// Non-empty values merge by field over operator defaults, with Pool-level values taking
    /// precedence. Setting this and `containerSecurityContext` to explicit empty objects resets
    /// the defaults and delegates unspecified values to platform admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_context: Option<PodSecurityContextOverride>,

    /// RustFS container SecurityContext overrides for every Pool in this Tenant.
    /// Non-empty values merge by field over operator defaults, with Pool-level values taking
    /// precedence. Setting this and `securityContext` to explicit empty objects resets the
    /// defaults and delegates unspecified values to platform admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_security_context: Option<corev1::SecurityContext>,
}

impl TenantSpec {
    /// Returns Secret names whose lifecycle requires Tenant reconciliation.
    pub(crate) fn referenced_secret_names(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        {
            let mut insert = |name: &str| {
                if !name.is_empty() {
                    names.insert(name.to_string());
                }
            };

            if let Some(secret) = &self.image_pull_secret {
                insert(&secret.name);
            }
            for env in &self.env {
                if let Some(secret) = env
                    .value_from
                    .as_ref()
                    .and_then(|source| source.secret_key_ref.as_ref())
                {
                    insert(&secret.name);
                }
            }
            for volume in &self.additional_volumes {
                if let Some(name) = volume
                    .secret
                    .as_ref()
                    .and_then(|source| source.secret_name.as_deref())
                {
                    insert(name);
                }
                if let Some(secret) = volume
                    .csi
                    .as_ref()
                    .and_then(|csi| csi.node_publish_secret_ref.as_ref())
                {
                    insert(&secret.name);
                }
                if let Some(projected) = &volume.projected {
                    for source in projected.sources.iter().flatten() {
                        if let Some(secret) = &source.secret {
                            insert(&secret.name);
                        }
                    }
                }
            }
            if let Some(secret) = &self.creds_secret {
                insert(&secret.name);
            }
            if let Some(secret) = &self.rpc_secret {
                insert(&secret.name);
            }
            if let Some(secret) = self
                .oidc
                .as_ref()
                .and_then(|oidc| oidc.extra_ca_cert_secret_ref.as_ref())
            {
                insert(&secret.name);
            }
            for user in &self.users {
                insert(user.credentials_secret_name());
            }
            for tier in &self.tiers {
                insert(&tier.creds_secret.name);
            }
        }

        if let Some(tls) = &self.tls {
            names.extend(tls.referenced_secret_names());
        }
        if let Some(encryption) = &self.encryption {
            names.extend(encryption.referenced_secret_names());
        }
        names
    }

    /// Returns ConfigMap names used by policies and environment values.
    pub(crate) fn referenced_config_map_names(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let mut insert = |name: &str| {
            if !name.is_empty() {
                names.insert(name.to_string());
            }
        };

        for policy in &self.policies {
            insert(&policy.document.config_map_key_ref.name);
        }
        for bucket in &self.buckets {
            if let Some(source) = bucket.policy.as_ref() {
                insert(&source.config_map_key_ref.name);
            }
        }
        for env in &self.env {
            if let Some(config_map) = env
                .value_from
                .as_ref()
                .and_then(|source| source.config_map_key_ref.as_ref())
            {
                insert(&config_map.name);
            }
        }
        for volume in &self.additional_volumes {
            if let Some(config_map) = &volume.config_map {
                insert(&config_map.name);
            }
            if let Some(projected) = &volume.projected {
                for source in projected.sources.iter().flatten() {
                    if let Some(config_map) = &source.config_map {
                        insert(&config_map.name);
                    }
                }
            }
        }
        names
    }

    pub(crate) fn has_secret_or_config_map_references(&self) -> bool {
        !self.referenced_secret_names().is_empty() || !self.referenced_config_map_names().is_empty()
    }
}

impl Tenant {
    pub fn namespace(&self) -> Result<String, types::error::Error> {
        ResourceExt::namespace(self).context(NoNamespaceSnafu)
    }

    pub fn name(&self) -> String {
        ResourceExt::name_any(self)
    }

    /// Validate the tenant name conforms to DNS-1035 label rules.
    /// Kubernetes Services derived from the tenant name (e.g. `{name}-io`)
    /// require DNS-1035 compliance: lowercase alphanumeric or '-',
    /// must start with a letter, end with an alphanumeric, max 63 chars.
    pub fn validate_name(&self) -> Result<(), types::error::Error> {
        validate_dns1035_label(&self.name())
    }

    pub fn validate_pools(&self) -> Result<(), types::error::Error> {
        validate_pool_collection(&self.name(), &self.spec.pools).map_err(|message| {
            types::error::Error::InvalidPoolSpec {
                name: self.name(),
                message,
            }
        })
    }

    pub(crate) fn validate_readiness_probe(&self) -> Result<(), types::error::Error> {
        if let Some(config) = &self.spec.readiness_probe {
            config
                .validate()
                .map_err(|message| types::error::Error::InvalidReadinessProbe {
                    name: self.name(),
                    message,
                })?;
        }
        Ok(())
    }

    /// a new owner reference for tenant
    pub fn new_owner_ref(&self) -> metav1::OwnerReference {
        metav1::OwnerReference {
            api_version: Self::api_version(&()).to_string(),
            kind: Self::kind(&()).to_string(),
            name: self.name(),
            uid: self.meta().uid.clone().unwrap_or_default(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        }
    }

    pub(crate) fn headless_service_name(&self) -> String {
        format!("{}-hl", self.name())
    }

    pub fn service_account_name(&self) -> String {
        self.spec
            .service_account_name
            .clone()
            .unwrap_or_else(|| format!("{}-sa", self.name()))
    }

    /// Returns common labels that should be applied to all Tenant-owned resources.
    /// These labels follow Kubernetes recommended label conventions.
    pub(crate) fn common_labels(&self) -> std::collections::BTreeMap<String, String> {
        [
            ("app.kubernetes.io/name".to_owned(), "rustfs".to_owned()),
            ("app.kubernetes.io/instance".to_owned(), self.name()),
            (
                "app.kubernetes.io/managed-by".to_owned(),
                "rustfs-operator".to_owned(),
            ),
            (RUSTFS_TENANT_LABEL.to_owned(), self.name()),
        ]
        .into_iter()
        .collect()
    }

    /// Returns labels for pool-specific resources (StatefulSets, PVCs).
    /// Includes common labels plus pool-specific labels.
    pub(crate) fn pool_labels(&self, pool: &Pool) -> std::collections::BTreeMap<String, String> {
        let mut labels = self.common_labels();
        labels.insert("rustfs.pool".to_owned(), pool.name.clone());
        labels.insert(
            "app.kubernetes.io/component".to_owned(),
            "storage".to_owned(),
        );
        labels
    }

    /// Returns selector labels for Services and StatefulSets.
    /// These should be a stable subset of the full labels.
    pub(crate) fn selector_labels(&self) -> std::collections::BTreeMap<String, String> {
        [(RUSTFS_TENANT_LABEL.to_owned(), self.name())]
            .into_iter()
            .collect()
    }

    /// Returns selector labels for pool-specific resources.
    pub(crate) fn pool_selector_labels(
        &self,
        pool: &Pool,
    ) -> std::collections::BTreeMap<String, String> {
        let mut labels = self.selector_labels();
        labels.insert("rustfs.pool".to_owned(), pool.name.clone());
        labels
    }

    /// Build pool status from a StatefulSet.
    /// This method extracts replica counts, revisions, and determines the pool state
    /// based on the StatefulSet's status.
    pub(crate) fn build_pool_status(
        &self,
        pool_name: &str,
        ss: &k8s_openapi::api::apps::v1::StatefulSet,
    ) -> crate::types::v1alpha1::status::pool::Pool {
        use crate::types::v1alpha1::status::pool::PoolState;

        let ss_name = format!("{}-{}", self.name(), pool_name);
        let status = ss.status.as_ref();

        // Extract replica counts
        let replicas = status.map(|s| s.replicas);
        let ready_replicas = status.and_then(|s| s.ready_replicas);
        let current_replicas = status.and_then(|s| s.current_replicas);
        let updated_replicas = status.and_then(|s| s.updated_replicas);

        // Extract revisions
        let current_revision = status.and_then(|s| s.current_revision.clone());
        let update_revision = status.and_then(|s| s.update_revision.clone());

        // Determine pool state based on StatefulSet status. Kubernetes StatefulSet
        // status is authoritative only after the controller has observed the latest
        // generation; revision mismatch also means a rollout is still in progress.
        let state = if let Some(status) = status {
            let desired = ss
                .spec
                .as_ref()
                .and_then(|spec| spec.replicas)
                .unwrap_or(status.replicas);
            let ready = status.ready_replicas.unwrap_or(0);
            let updated = status.updated_replicas.unwrap_or(0);
            let current = status.current_replicas.unwrap_or(0);
            let observed_current = match (status.observed_generation, ss.metadata.generation) {
                (Some(observed), Some(generation)) => observed >= generation,
                (Some(_), None) | (None, None) => true,
                (None, Some(_)) => false,
            };
            let revisions_match = match (&status.current_revision, &status.update_revision) {
                (Some(current_revision), Some(update_revision)) => {
                    current_revision == update_revision
                }
                (None, None) => true,
                _ => false,
            };

            if desired == 0 {
                PoolState::NotCreated
            } else if !observed_current
                || !revisions_match
                || updated < desired
                || current < desired
            {
                PoolState::Updating
            } else if ready == desired && updated == desired {
                PoolState::RolloutComplete
            } else if ready < desired {
                PoolState::Degraded
            } else {
                PoolState::Initialized
            }
        } else {
            PoolState::NotCreated
        };

        // Get current time for last_update_time
        let last_update_time =
            Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));

        crate::types::v1alpha1::status::pool::Pool {
            name: Some(pool_name.to_string()),
            ss_name,
            state: state.clone(),
            lifecycle_state: Some(crate::types::v1alpha1::status::pool::PoolLifecycleState::Active),
            workload_state: Some(state),
            decommission: None,
            replicas,
            ready_replicas,
            current_replicas,
            updated_replicas,
            current_revision,
            update_revision,
            last_update_time,
        }
    }
}

/// Validate a name conforms to DNS-1035 label rules:
/// `[a-z]([-a-z0-9]*[a-z0-9])?`, max 63 characters.
pub fn validate_dns1035_label(name: &str) -> Result<(), types::error::Error> {
    if name.is_empty() {
        return Err(types::error::Error::InvalidTenantName {
            name: name.to_string(),
            reason: "name must not be empty".to_string(),
        });
    }

    // Longest derived DNS label is "{name}-console" (+8). RFC 1123 labels max 63 chars ⇒ |name| ≤ 55.
    if name.len() > 55 {
        return Err(types::error::Error::InvalidTenantName {
            name: name.to_string(),
            reason: format!(
                "name must be at most 55 characters (longest derived name is {{name}}-console), got {}",
                name.len()
            ),
        });
    }

    let bytes = name.as_bytes();

    if !bytes[0].is_ascii_lowercase() {
        return Err(types::error::Error::InvalidTenantName {
            name: name.to_string(),
            reason: "must start with a lowercase letter (a-z), not a digit or symbol".to_string(),
        });
    }

    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return Err(types::error::Error::InvalidTenantName {
            name: name.to_string(),
            reason: "must end with a lowercase alphanumeric character (a-z, 0-9)".to_string(),
        });
    }

    for &b in bytes {
        if !b.is_ascii_lowercase() && !b.is_ascii_digit() && b != b'-' {
            return Err(types::error::Error::InvalidTenantName {
                name: name.to_string(),
                reason: format!(
                    "contains invalid character '{}'; only lowercase alphanumeric and '-' are allowed",
                    b as char
                ),
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{OidcConfig, OidcExtraCaCertSecretRef, ReadinessProbeConfig, Tenant, TenantSpec};
    use crate::types::v1alpha1::status::pool::PoolState;
    use k8s_openapi::api::apps::v1::{StatefulSet, StatefulSetSpec, StatefulSetStatus};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use kube::CustomResourceExt;
    use std::collections::BTreeSet;

    #[test]
    fn readiness_probe_preserves_omitted_fields_and_camel_case_names() {
        let legacy: TenantSpec = serde_json::from_value(serde_json::json!({ "pools": [] }))
            .expect("existing Tenant specs should deserialize");
        assert!(legacy.readiness_probe.is_none());

        let config = serde_json::json!({ "timeoutSeconds": 8 });
        let spec: TenantSpec = serde_json::from_value(serde_json::json!({
            "pools": [],
            "readinessProbe": config,
        }))
        .expect("readiness timing should deserialize");
        assert_eq!(
            spec.readiness_probe,
            Some(ReadinessProbeConfig {
                timeout_seconds: Some(8),
                ..Default::default()
            })
        );
        let value = serde_json::to_value(spec).expect("Tenant spec should serialize");
        assert_eq!(value["readinessProbe"], config);
    }

    #[test]
    fn readiness_probe_validation_accepts_boundaries_and_rejects_invalid_values() {
        for (field, minimum) in [
            ("initialDelaySeconds", 0),
            ("timeoutSeconds", 1),
            ("periodSeconds", 1),
            ("failureThreshold", 1),
            ("successThreshold", 1),
        ] {
            for value in [minimum, i32::MAX] {
                let config: ReadinessProbeConfig =
                    serde_json::from_value(serde_json::json!({ field: value }))
                        .expect("readiness timing should deserialize");
                assert!(config.validate().is_ok(), "{field} should accept {value}");
            }
            let config: ReadinessProbeConfig =
                serde_json::from_value(serde_json::json!({ field: minimum - 1 }))
                    .expect("invalid timing should reach runtime validation");
            let error = config.validate().expect_err("invalid timing must fail");
            assert!(error.contains(&format!("spec.readinessProbe.{field}")));
        }
        assert!(ReadinessProbeConfig::default().validate().is_ok());
    }

    #[test]
    fn readiness_probe_crd_exposes_only_optional_timing_fields_with_bounds() {
        let crd = serde_json::to_value(Tenant::crd()).expect("Tenant CRD should serialize");
        let schema = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"]["readinessProbe"];
        assert_eq!(
            schema["properties"].as_object().map(|fields| fields.len()),
            Some(5)
        );
        assert!(schema.get("required").is_none());
        for (field, minimum) in [
            ("initialDelaySeconds", 0),
            ("timeoutSeconds", 1),
            ("periodSeconds", 1),
            ("failureThreshold", 1),
            ("successThreshold", 1),
        ] {
            assert_eq!(
                schema["properties"][field]["minimum"].as_f64(),
                Some(f64::from(minimum))
            );
            assert_eq!(schema["properties"][field]["format"], "int32");
        }
    }

    #[test]
    fn oidc_extra_ca_secret_ref_defaults_to_ca_crt() {
        let config: OidcConfig = serde_json::from_value(serde_json::json!({
            "extraCaCertSecretRef": { "name": "oidc-extra-ca" }
        }))
        .expect("OIDC configuration should deserialize");

        assert_eq!(
            config.extra_ca_cert_secret_ref,
            Some(OidcExtraCaCertSecretRef {
                name: "oidc-extra-ca".to_string(),
                key: "ca.crt".to_string(),
            })
        );
    }

    #[test]
    fn referenced_secret_names_cover_all_tenant_secret_sources() {
        let spec: TenantSpec = serde_json::from_value(serde_json::json!({
            "pools": [],
            "imagePullSecret": { "name": "image-pull" },
            "env": [{
                "name": "OIDC_CLIENT_SECRET",
                "valueFrom": {
                    "secretKeyRef": { "name": "env-secret", "key": "client-secret" }
                }
            }],
            "credsSecret": { "name": "admin-creds" },
            "rpcSecret": { "name": "rpc-auth", "key": "rpc-secret" },
            "oidc": {
                "extraCaCertSecretRef": { "name": "oidc-extra-ca" }
            },
            "users": [
                { "name": "legacy-user", "policies": ["readwrite"] },
                {
                    "name": "explicit-user",
                    "credsSecret": { "name": "explicit-user-creds" },
                    "policies": ["readwrite"]
                }
            ],
            "tiers": [{
                "name": "COLD",
                "type": "S3",
                "endpoint": "https://s3.example.com",
                "bucket": "cold",
                "credsSecret": { "name": "cold-tier-creds" }
            }],
            "tls": {
                "certManager": {
                    "secretName": "default-tls",
                    "caTrust": {
                        "caSecretRef": { "name": "default-ca", "key": "ca.crt" }
                    }
                },
                "certificates": [{
                    "name": "public",
                    "certManager": {
                        "secretName": "public-tls",
                        "caTrust": {
                            "clientCaSecretRef": {
                                "name": "public-client-ca",
                                "key": "ca.crt"
                            }
                        }
                    }
                }],
                "caTrust": {
                    "caSecretRef": { "name": "tenant-ca", "key": "ca.crt" }
                }
            },
            "encryption": {
                "kmsSecret": { "name": "vault-token" },
                "local": {
                    "masterKeySecretRef": { "name": "local-master-key", "key": "key" }
                }
            }
        }))
        .expect("TenantSpec should deserialize");

        assert_eq!(
            spec.referenced_secret_names(),
            BTreeSet::from([
                "admin-creds".to_string(),
                "cold-tier-creds".to_string(),
                "default-ca".to_string(),
                "default-tls".to_string(),
                "env-secret".to_string(),
                "explicit-user-creds".to_string(),
                "image-pull".to_string(),
                "legacy-user".to_string(),
                "local-master-key".to_string(),
                "oidc-extra-ca".to_string(),
                "public-client-ca".to_string(),
                "public-tls".to_string(),
                "rpc-auth".to_string(),
                "tenant-ca".to_string(),
                "vault-token".to_string(),
            ])
        );
    }

    #[test]
    fn referenced_config_map_names_cover_policy_bucket_and_env_sources() {
        let spec: TenantSpec = serde_json::from_value(serde_json::json!({
            "pools": [],
            "policies": [{
                "name": "readwrite",
                "document": {
                    "configMapKeyRef": { "name": "policy-document", "key": "policy.json" }
                }
            }],
            "buckets": [{
                "name": "app-data",
                "policy": {
                    "configMapKeyRef": { "name": "bucket-policy", "key": "policy.json" }
                }
            }],
            "env": [{
                "name": "RUSTFS_REGION",
                "valueFrom": {
                    "configMapKeyRef": { "name": "runtime-settings", "key": "region" }
                }
            }]
        }))
        .expect("TenantSpec should deserialize");

        assert_eq!(
            spec.referenced_config_map_names(),
            BTreeSet::from([
                "bucket-policy".to_string(),
                "policy-document".to_string(),
                "runtime-settings".to_string(),
            ])
        );
        assert!(spec.has_secret_or_config_map_references());
        let empty = TenantSpec::default();
        assert!(!empty.has_secret_or_config_map_references());
    }

    #[test]
    fn referenced_names_cover_additional_volume_secret_and_config_map_sources() {
        let spec: TenantSpec = serde_json::from_value(serde_json::json!({
            "pools": [],
            "additionalVolumes": [
                { "name": "secret-volume", "secret": { "secretName": "volume-secret" } },
                { "name": "config-volume", "configMap": { "name": "volume-config" } },
                {
                    "name": "csi-volume",
                    "csi": {
                        "driver": "secrets-store.csi.k8s.io",
                        "nodePublishSecretRef": { "name": "csi-node-secret" }
                    }
                },
                {
                    "name": "projected-volume",
                    "projected": {
                        "sources": [
                            { "secret": { "name": "projected-secret" } },
                            { "configMap": { "name": "projected-config" } }
                        ]
                    }
                }
            ]
        }))
        .expect("TenantSpec should deserialize");

        assert_eq!(
            spec.referenced_secret_names(),
            BTreeSet::from([
                "csi-node-secret".to_string(),
                "projected-secret".to_string(),
                "volume-secret".to_string(),
            ])
        );
        assert_eq!(
            spec.referenced_config_map_names(),
            BTreeSet::from(["projected-config".to_string(), "volume-config".to_string(),])
        );
        assert!(spec.has_secret_or_config_map_references());
    }

    fn statefulset_with_status(
        generation: i64,
        observed_generation: i64,
        replicas: i32,
        ready_replicas: i32,
        updated_replicas: i32,
        current_revision: &str,
        update_revision: &str,
    ) -> StatefulSet {
        StatefulSet {
            metadata: ObjectMeta {
                name: Some("test-tenant-pool-0".to_string()),
                generation: Some(generation),
                ..Default::default()
            },
            spec: Some(StatefulSetSpec {
                replicas: Some(replicas),
                ..Default::default()
            }),
            status: Some(StatefulSetStatus {
                observed_generation: Some(observed_generation),
                replicas,
                ready_replicas: Some(ready_replicas),
                updated_replicas: Some(updated_replicas),
                current_replicas: Some(replicas),
                current_revision: Some(current_revision.to_string()),
                update_revision: Some(update_revision.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn pool_status_treats_stale_statefulset_observation_as_updating() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let ss = statefulset_with_status(2, 1, 4, 4, 4, "rev-a", "rev-a");

        let pool_status = tenant.build_pool_status("pool-0", &ss);

        assert_eq!(pool_status.state, PoolState::Updating);
    }

    #[test]
    fn pool_status_requires_current_and_update_revisions_to_match() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let ss = statefulset_with_status(2, 2, 4, 4, 4, "rev-a", "rev-b");

        let pool_status = tenant.build_pool_status("pool-0", &ss);

        assert_eq!(pool_status.state, PoolState::Updating);
    }

    // Test 1: Default behavior - no custom SA
    #[test]
    fn test_service_account_name_default() {
        let tenant = crate::tests::create_test_tenant(None, None);

        let sa_name = tenant.service_account_name();

        assert_eq!(
            sa_name, "test-tenant-sa",
            "Default service account name should be {{tenant-name}}-sa"
        );
    }

    // Test 2: Custom SA specified
    #[test]
    fn test_service_account_name_custom() {
        let tenant = crate::tests::create_test_tenant(Some("my-custom-sa".to_string()), None);

        let sa_name = tenant.service_account_name();

        assert_eq!(
            sa_name, "my-custom-sa",
            "Should return custom service account name when specified"
        );
    }

    // Test 3: Edge case - empty string for custom SA (treated as-is)
    #[test]
    fn test_service_account_name_empty_string() {
        let tenant = crate::tests::create_test_tenant(Some("".to_string()), None);

        let sa_name = tenant.service_account_name();

        // Empty string should be returned as-is, not converted to default
        assert_eq!(
            sa_name, "",
            "Empty string should be returned as-is, not converted to default"
        );
    }

    // Test 4: Common labels include Kubernetes recommended labels
    #[test]
    fn test_common_labels() {
        let tenant = crate::tests::create_test_tenant(None, None);

        let labels = tenant.common_labels();

        // Verify Kubernetes recommended labels
        assert_eq!(
            labels.get("app.kubernetes.io/name"),
            Some(&"rustfs".to_string())
        );
        assert_eq!(
            labels.get("app.kubernetes.io/instance"),
            Some(&"test-tenant".to_string())
        );
        assert_eq!(
            labels.get("app.kubernetes.io/managed-by"),
            Some(&"rustfs-operator".to_string())
        );
        assert_eq!(
            labels.get("rustfs.tenant"),
            Some(&"test-tenant".to_string())
        );
        assert_eq!(labels.len(), 4, "Should have exactly 4 common labels");
    }

    // Test 5: Pool labels include common labels plus pool-specific labels
    #[test]
    fn test_pool_labels() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let labels = tenant.pool_labels(pool);

        // Should include all common labels
        assert_eq!(
            labels.get("app.kubernetes.io/name"),
            Some(&"rustfs".to_string())
        );
        assert_eq!(
            labels.get("rustfs.tenant"),
            Some(&"test-tenant".to_string())
        );

        // Plus pool-specific labels
        assert_eq!(labels.get("rustfs.pool"), Some(&"pool-0".to_string()));
        assert_eq!(
            labels.get("app.kubernetes.io/component"),
            Some(&"storage".to_string())
        );

        assert_eq!(
            labels.len(),
            6,
            "Should have 4 common + 2 pool-specific labels"
        );
    }

    // Test 6: Selector labels are stable subset
    #[test]
    fn test_selector_labels() {
        let tenant = crate::tests::create_test_tenant(None, None);

        let labels = tenant.selector_labels();

        assert_eq!(
            labels.get("rustfs.tenant"),
            Some(&"test-tenant".to_string())
        );
        assert_eq!(
            labels.len(),
            1,
            "Selector should only have tenant label for stability"
        );
    }

    // Test 7: Pool selector labels include pool
    #[test]
    fn test_pool_selector_labels() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let labels = tenant.pool_selector_labels(pool);

        assert_eq!(
            labels.get("rustfs.tenant"),
            Some(&"test-tenant".to_string())
        );
        assert_eq!(labels.get("rustfs.pool"), Some(&"pool-0".to_string()));
        assert_eq!(
            labels.len(),
            2,
            "Pool selector should have tenant + pool labels"
        );
    }

    // Test 8: DNS-1035 validation - valid names
    #[test]
    fn test_validate_dns1035_valid_names() {
        use super::validate_dns1035_label;

        assert!(validate_dns1035_label("my-tenant").is_ok());
        assert!(validate_dns1035_label("a").is_ok());
        assert!(validate_dns1035_label("abc-123").is_ok());
        assert!(validate_dns1035_label("example-tenant").is_ok());
        assert!(validate_dns1035_label("a1").is_ok());
    }

    // Test 9: DNS-1035 validation - name starting with digit rejected
    #[test]
    fn test_validate_dns1035_digit_start() {
        use super::validate_dns1035_label;

        let err = validate_dns1035_label("111").unwrap_err();
        assert!(
            err.to_string()
                .contains("must start with a lowercase letter"),
            "Error should mention starting with a letter, got: {}",
            err
        );
    }

    // Test 10: DNS-1035 validation - empty name rejected
    #[test]
    fn test_validate_dns1035_empty() {
        use super::validate_dns1035_label;

        let err = validate_dns1035_label("").unwrap_err();
        assert!(err.to_string().contains("must not be empty"));
    }

    // Test 11: DNS-1035 validation - uppercase rejected
    #[test]
    fn test_validate_dns1035_uppercase() {
        use super::validate_dns1035_label;

        let err = validate_dns1035_label("MyTenant").unwrap_err();
        assert!(
            err.to_string()
                .contains("must start with a lowercase letter")
        );
    }

    // Test 12: DNS-1035 validation - trailing hyphen rejected
    #[test]
    fn test_validate_dns1035_trailing_hyphen() {
        use super::validate_dns1035_label;

        let err = validate_dns1035_label("my-tenant-").unwrap_err();
        assert!(err.to_string().contains("must end with"));
    }

    // Test 13: DNS-1035 validation - too long rejected
    #[test]
    fn test_validate_dns1035_too_long() {
        use super::validate_dns1035_label;

        let long_name = format!("a{}", "b".repeat(55));
        let err = validate_dns1035_label(&long_name).unwrap_err();
        assert!(err.to_string().contains("at most 55 characters"));
    }

    // Test 14: DNS-1035 validation - underscore rejected
    #[test]
    fn test_validate_dns1035_underscore() {
        use super::validate_dns1035_label;

        let err = validate_dns1035_label("my_tenant").unwrap_err();
        assert!(err.to_string().contains("invalid character"));
    }
}
