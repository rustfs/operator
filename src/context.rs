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

use crate::cluster_dns::ClusterDomain;
use crate::resource_namespaces::ResourceNamespaces;
use crate::types;
use crate::types::v1alpha1::encryption::LocalKmsMasterKeySecretRef;
use crate::types::v1alpha1::tenant::{OidcExtraCaCertSecretRef, RpcSecretRef, Tenant};
use k8s_openapi::NamespaceResourceScope;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Status, StatusCause};
use kube::api::{DeleteParams, ListParams, ObjectList, Patch, PatchParams, PostParams};
use kube::runtime::events::{Event, EventType, Recorder, Reporter};
use kube::{Resource, ResourceExt, api::Api};
use serde::Serialize;
use serde::de::DeserializeOwned;
use snafu::Snafu;
use snafu::futures::TryFutureExt;
use std::fmt::Debug;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use tracing::info;

#[derive(Debug, Snafu)]
#[snafu(display("Kubernetes StatefulSet apply error: {}", source))]
pub(crate) struct StatefulSetApplyError {
    pub(crate) source: Box<kube::Error>,
    pub(crate) causes: Vec<StatusCause>,
}

impl From<kube::Error> for StatefulSetApplyError {
    fn from(source: kube::Error) -> Self {
        Self {
            source: Box::new(source),
            causes: Vec::new(),
        }
    }
}

#[derive(Debug, Snafu)]
pub enum Error {
    #[snafu(display("Kubernetes API error: {}", source))]
    Kube { source: kube::Error },

    #[snafu(display("record event error: {}", source))]
    Record { source: kube::Error },

    #[snafu(transparent)]
    Types { source: types::error::Error },

    #[snafu(display("credential secret '{}' not found", name))]
    CredentialSecretNotFound { name: String },

    #[snafu(display("credential secret '{}' missing required key '{}'", secret_name, key))]
    CredentialSecretMissingKey { secret_name: String, key: String },

    #[snafu(display(
        "credential secret '{}' has invalid data encoding for key '{}'",
        secret_name,
        key
    ))]
    CredentialSecretInvalidEncoding { secret_name: String, key: String },

    #[snafu(display(
        "credential secret '{}' key '{}' must be at least 8 UTF-8 bytes after trimming (got {} bytes)",
        secret_name,
        key,
        length
    ))]
    CredentialSecretTooShort {
        secret_name: String,
        key: String,
        length: usize,
    },

    #[snafu(display("RPC Secret '{}' not found", name))]
    RpcSecretNotFound { name: String },

    #[snafu(display("spec.rpcSecret.{} must not be blank", field))]
    RpcSecretInvalidReference { field: String },

    #[snafu(display("RPC Secret '{}' missing required key '{}'", secret_name, key))]
    RpcSecretMissingKey { secret_name: String, key: String },

    #[snafu(display(
        "RPC Secret '{}' has invalid data encoding for key '{}'",
        secret_name,
        key
    ))]
    RpcSecretInvalidEncoding { secret_name: String, key: String },

    #[snafu(display(
        "RPC Secret '{}' key '{}' must be non-blank, contain no NUL bytes, and must not use the RustFS default credential value",
        secret_name,
        key
    ))]
    RpcSecretInvalidValue { secret_name: String, key: String },

    #[snafu(display("OIDC extra CA Secret '{}' not found", name))]
    OidcExtraCaSecretNotFound { name: String },

    #[snafu(display("spec.oidc.extraCaCertSecretRef.{} must not be blank", field))]
    OidcExtraCaInvalidReference { field: String },

    #[snafu(display(
        "OIDC extra CA Secret '{}' missing required key '{}'",
        secret_name,
        key
    ))]
    OidcExtraCaSecretMissingKey { secret_name: String, key: String },

    #[snafu(display(
        "OIDC extra CA Secret '{}' key '{}' must contain at least one valid PEM certificate",
        secret_name,
        key
    ))]
    OidcExtraCaBundleInvalid { secret_name: String, key: String },

    #[snafu(display("KMS secret '{}' not found", name))]
    KmsSecretNotFound { name: String },

    #[snafu(display("KMS secret '{}' missing required key '{}'", secret_name, key))]
    KmsSecretMissingKey { secret_name: String, key: String },

    #[snafu(display("KMS configuration invalid: {}", message))]
    KmsConfigInvalid { message: String },

    #[snafu(display(
        "Tenant namespace '{}' is not included in discovery.resourceNamespaces; referenced Secrets and ConfigMaps cannot be read",
        namespace
    ))]
    ResourceNamespaceNotAllowed { namespace: String },

    #[snafu(transparent)]
    Serde { source: serde_json::Error },
}

fn local_kms_key_directory(
    local: Option<&types::v1alpha1::encryption::LocalKmsConfig>,
    pools: &[types::v1alpha1::pool::Pool],
) -> String {
    local
        .and_then(|l| l.key_directory.clone())
        .unwrap_or_else(|| {
            let base_path = pools
                .first()
                .and_then(|pool| pool.persistence.path.as_deref());
            types::v1alpha1::persistence::default_local_kms_key_directory(base_path)
        })
}

fn normalize_absolute_path(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }

    let mut normalized = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) => return None,
        }
    }

    Some(normalized)
}

fn local_kms_key_dir_is_on_data_volume(
    key_dir: &str,
    pools: &[types::v1alpha1::pool::Pool],
) -> bool {
    let Some(key_dir) = normalize_absolute_path(key_dir) else {
        return false;
    };

    pools.iter().any(|pool| {
        (0..pool.persistence.volumes_per_server).any(|shard| {
            let mount_path = types::v1alpha1::persistence::data_volume_mount_path(
                pool.persistence.path.as_deref(),
                shard,
            );
            normalize_absolute_path(&mount_path)
                .is_some_and(|mount_path| key_dir != mount_path && key_dir.starts_with(mount_path))
        })
    })
}

fn local_kms_data_volume_hint(pools: &[types::v1alpha1::pool::Pool]) -> String {
    pools
        .first()
        .map(|pool| {
            types::v1alpha1::persistence::default_local_kms_key_directory(
                pool.persistence.path.as_deref(),
            )
        })
        .unwrap_or_else(|| types::v1alpha1::persistence::default_local_kms_key_directory(None))
}

fn local_kms_legacy_path_migration_message(
    key_dir: &str,
    pools: &[types::v1alpha1::pool::Pool],
) -> String {
    let target_dir = local_kms_data_volume_hint(pools);
    format!(
        "Local KMS keyDirectory '{}' is the legacy non-PVC path. Copy existing key files and .master-key.salt into '{}', then set spec.encryption.local.keyDirectory to that PVC-backed subdirectory before rolling RustFS pods.",
        key_dir, target_dir
    )
}

fn reserved_kms_env_var_name(tenant: &Tenant) -> Option<&str> {
    tenant
        .spec
        .env
        .iter()
        .find(|env| env.name.starts_with("RUSTFS_KMS_"))
        .map(|env| env.name.as_str())
}

fn validate_no_reserved_kms_env(tenant: &Tenant) -> Result<(), Error> {
    if let Some(env_name) = reserved_kms_env_var_name(tenant) {
        return Err(Error::KmsConfigInvalid {
            message: format!(
                "spec.env must not set reserved KMS environment variable '{}'. Configure KMS through spec.encryption so the operator can validate persistence, migration, and Secret references.",
                env_name
            ),
        });
    }
    Ok(())
}

/// Validates Local KMS: absolute persistent `keyDirectory` and at most one server replica across pools.
fn validate_local_kms_tenant(
    local: Option<&types::v1alpha1::encryption::LocalKmsConfig>,
    pools: &[types::v1alpha1::pool::Pool],
) -> Result<(), Error> {
    let key_dir = local_kms_key_directory(local, pools);
    if !key_dir.starts_with('/') {
        return Err(Error::KmsConfigInvalid {
            message: format!(
                "Local KMS keyDirectory must be an absolute path (got \"{}\")",
                key_dir
            ),
        });
    }
    if key_dir == types::v1alpha1::persistence::LEGACY_LOCAL_KMS_KEY_DIR {
        return Err(Error::KmsConfigInvalid {
            message: local_kms_legacy_path_migration_message(&key_dir, pools),
        });
    }
    if !local_kms_key_dir_is_on_data_volume(&key_dir, pools) {
        return Err(Error::KmsConfigInvalid {
            message: format!(
                "Local KMS keyDirectory must be in a subdirectory under a RustFS data PVC mount (got \"{}\"). Use the default or a path such as \"{}\".",
                key_dir,
                local_kms_data_volume_hint(pools)
            ),
        });
    }
    let total_servers: i32 = pools.iter().map(|p| p.servers).sum();
    if total_servers > 1 {
        return Err(Error::KmsConfigInvalid {
            message: "Local KMS is only supported when the tenant has a single RustFS server replica (sum of pool servers must be 1). For multiple servers use Vault KMS, or use a single-server pool.".to_string(),
        });
    }
    Ok(())
}

fn validate_local_kms_master_key_ref(
    local: Option<&types::v1alpha1::encryption::LocalKmsConfig>,
) -> Result<Option<&LocalKmsMasterKeySecretRef>, Error> {
    let allow_insecure_dev_defaults = local.is_some_and(|l| l.allow_insecure_dev_defaults);
    let selector = local.and_then(|l| l.master_key_secret_ref.as_ref());

    let Some(selector) = selector else {
        if allow_insecure_dev_defaults {
            return Ok(None);
        }
        return Err(Error::KmsConfigInvalid {
            message: "Local KMS requires spec.encryption.local.masterKeySecretRef unless spec.encryption.local.allowInsecureDevDefaults is true for development-only plaintext key storage".to_string(),
        });
    };

    if selector.name.is_empty() {
        return Err(Error::KmsConfigInvalid {
            message: "Local KMS masterKeySecretRef.name must not be empty".to_string(),
        });
    }
    if selector.key.is_empty() {
        return Err(Error::KmsConfigInvalid {
            message: "Local KMS masterKeySecretRef.key must not be empty".to_string(),
        });
    }
    Ok(Some(selector))
}

fn validate_secret_utf8_non_blank(
    secret: &Secret,
    secret_name: &str,
    key: &str,
) -> Result<(), Error> {
    let Some(value) = secret.data.as_ref().and_then(|data| data.get(key)) else {
        return KmsSecretMissingKeySnafu {
            secret_name: secret_name.to_string(),
            key: key.to_string(),
        }
        .fail();
    };

    let value = std::str::from_utf8(&value.0).map_err(|_| Error::KmsConfigInvalid {
        message: format!(
            "KMS Secret '{}' key '{}' must contain valid UTF-8",
            secret_name, key
        ),
    })?;
    if value.trim().is_empty() {
        return Err(Error::KmsConfigInvalid {
            message: format!(
                "KMS Secret '{}' key '{}' must not be blank",
                secret_name, key
            ),
        });
    }

    Ok(())
}

const RUSTFS_DEFAULT_CREDENTIAL_VALUE: &str = "rustfsadmin";

const CREDENTIAL_SECRET_KEYS: [&str; 2] = ["accesskey", "secretkey"];
const MIN_CREDENTIAL_LENGTH_BYTES: usize = 8;

fn validate_credential_secret_data(secret: &Secret, secret_name: &str) -> Result<(), Error> {
    for key in CREDENTIAL_SECRET_KEYS {
        let Some(value) = secret.data.as_ref().and_then(|data| data.get(key)) else {
            return CredentialSecretMissingKeySnafu {
                secret_name: secret_name.to_string(),
                key: key.to_string(),
            }
            .fail();
        };

        let value =
            std::str::from_utf8(&value.0).map_err(|_| Error::CredentialSecretInvalidEncoding {
                secret_name: secret_name.to_string(),
                key: key.to_string(),
            })?;
        if value.contains('\0') {
            return Err(Error::CredentialSecretInvalidEncoding {
                secret_name: secret_name.to_string(),
                key: key.to_string(),
            });
        }

        let length = value.trim().len();
        if length < MIN_CREDENTIAL_LENGTH_BYTES {
            return CredentialSecretTooShortSnafu {
                secret_name: secret_name.to_string(),
                key: key.to_string(),
                length,
            }
            .fail();
        }
    }

    Ok(())
}

fn validate_rpc_secret_ref(secret_ref: &RpcSecretRef) -> Result<(), Error> {
    for (field, value) in [("name", &secret_ref.name), ("key", &secret_ref.key)] {
        if value.trim().is_empty() {
            return RpcSecretInvalidReferenceSnafu {
                field: field.to_string(),
            }
            .fail();
        }
    }

    Ok(())
}

fn validate_rpc_secret_value(secret: &Secret, secret_name: &str, key: &str) -> Result<(), Error> {
    let Some(value) = secret.data.as_ref().and_then(|data| data.get(key)) else {
        return RpcSecretMissingKeySnafu {
            secret_name: secret_name.to_string(),
            key: key.to_string(),
        }
        .fail();
    };

    let value = std::str::from_utf8(&value.0).map_err(|_| Error::RpcSecretInvalidEncoding {
        secret_name: secret_name.to_string(),
        key: key.to_string(),
    })?;
    let value = value.trim();
    if value.is_empty() || value.contains('\0') || value == RUSTFS_DEFAULT_CREDENTIAL_VALUE {
        return RpcSecretInvalidValueSnafu {
            secret_name: secret_name.to_string(),
            key: key.to_string(),
        }
        .fail();
    }

    Ok(())
}

fn validate_oidc_extra_ca_ref(secret_ref: &OidcExtraCaCertSecretRef) -> Result<(), Error> {
    for (field, value) in [("name", &secret_ref.name), ("key", &secret_ref.key)] {
        if value.trim().is_empty() {
            return Err(Error::OidcExtraCaInvalidReference {
                field: field.to_string(),
            });
        }
    }
    Ok(())
}

fn validate_oidc_extra_ca_bundle(
    secret: &Secret,
    secret_name: &str,
    key: &str,
) -> Result<(), Error> {
    let Some(value) = secret.data.as_ref().and_then(|data| data.get(key)) else {
        return Err(Error::OidcExtraCaSecretMissingKey {
            secret_name: secret_name.to_string(),
            key: key.to_string(),
        });
    };

    let invalid = || Error::OidcExtraCaBundleInvalid {
        secret_name: secret_name.to_string(),
        key: key.to_string(),
    };
    let mut roots = rustls::RootCertStore::empty();
    let mut reader = Cursor::new(&value.0);
    let mut certificates = rustls_pemfile::certs(&mut reader).peekable();
    if certificates.peek().is_none() {
        return Err(invalid());
    }
    for certificate in certificates {
        roots
            .add(certificate.map_err(|_| invalid())?)
            .map_err(|_| invalid())?;
    }

    Ok(())
}

fn status_semantically_equal(
    current: Option<&types::v1alpha1::status::Status>,
    next: &types::v1alpha1::status::Status,
) -> bool {
    let Some(current) = current else {
        return false;
    };

    let mut current = current.clone();
    let mut next = next.clone();
    normalize_status_for_compare(&mut current);
    normalize_status_for_compare(&mut next);
    current == next
}

fn normalize_status_for_compare(status: &mut types::v1alpha1::status::Status) {
    for pool in &mut status.pools {
        pool.last_update_time = None;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SecretValidationKind {
    Credential,
    Rpc,
    OidcExtraCa,
    Kms,
}

pub(crate) fn is_kube_not_found(error: &Error) -> bool {
    matches!(
        error,
        Error::Kube {
            source: kube::Error::Api(response),
        } if response.code == 404
    )
}

pub(crate) fn is_transient_kube_error(error: &Error) -> bool {
    match error {
        Error::Kube { source } => match source {
            kube::Error::Api(response) => {
                response.code == 408 || response.code == 429 || response.code >= 500
            }
            _ => true,
        },
        _ => false,
    }
}

pub(crate) fn map_secret_get_error(
    error: Error,
    name: String,
    kind: SecretValidationKind,
) -> Error {
    if !is_kube_not_found(&error) {
        return error;
    }

    match kind {
        SecretValidationKind::Credential => Error::CredentialSecretNotFound { name },
        SecretValidationKind::Rpc => Error::RpcSecretNotFound { name },
        SecretValidationKind::OidcExtraCa => Error::OidcExtraCaSecretNotFound { name },
        SecretValidationKind::Kms => Error::KmsSecretNotFound { name },
    }
}

pub struct Context {
    pub(crate) client: kube::Client,
    pub(crate) recorder: Recorder,
    cluster_domain: ClusterDomain,
    resource_namespaces: ResourceNamespaces,
}

impl Context {
    pub fn new(client: kube::Client) -> Self {
        Self::new_with_cluster_domain(client, ClusterDomain::default())
    }

    pub(crate) fn new_with_cluster_domain(
        client: kube::Client,
        cluster_domain: ClusterDomain,
    ) -> Self {
        Self::new_with_resource_namespaces(client, cluster_domain, ResourceNamespaces::default())
    }

    pub(crate) fn new_with_resource_namespaces(
        client: kube::Client,
        cluster_domain: ClusterDomain,
        resource_namespaces: ResourceNamespaces,
    ) -> Self {
        let reporter = Reporter {
            controller: "rustfs-operator".into(),
            instance: std::env::var("HOSTNAME").ok(),
        };

        let recorder = Recorder::new(client.clone(), reporter);
        Self {
            client,
            recorder,
            cluster_domain,
            resource_namespaces,
        }
    }

    pub(crate) fn cluster_domain(&self) -> &str {
        self.cluster_domain.as_str()
    }

    /// Reject Tenant references the configured discovery scope cannot read.
    pub(crate) fn validate_resource_reference_scope(&self, tenant: &Tenant) -> Result<(), Error> {
        if !self.resource_namespaces.is_restricted()
            || !tenant.spec.has_secret_or_config_map_references()
        {
            return Ok(());
        }
        let namespace = tenant.namespace()?;
        if self.resource_namespaces.allows(&namespace) {
            return Ok(());
        }
        Err(Error::ResourceNamespaceNotAllowed { namespace })
    }

    /// send event
    #[inline]
    pub async fn record(
        &self,
        resource: &Tenant,
        event_type: EventType,
        reason: &str,
        message: &str,
    ) -> Result<(), Error> {
        self.recorder
            .publish(
                &Event {
                    type_: event_type,
                    reason: reason.to_owned(),
                    note: Some(message.into()),
                    action: "Reconcile".into(),
                    secondary: None,
                },
                &resource.object_ref(&()),
            )
            .context(RecordSnafu)
            .await
    }

    pub async fn update_status(
        &self,
        resource: &Tenant,
        status: crate::types::v1alpha1::status::Status,
    ) -> Result<Tenant, Error> {
        use kube::api::{Patch, PatchParams};

        let namespace = resource.namespace()?;
        let api: Api<Tenant> = Api::namespaced(self.client.clone(), &namespace);
        let name = resource.name();

        // Create a JSON merge patch for the status
        let status_patch = serde_json::json!({
            "status": status
        });

        // Try to patch the status
        match api
            .patch_status(
                &name,
                &PatchParams::default(),
                &Patch::Merge(status_patch.clone()),
            )
            .context(KubeSnafu)
            .await
        {
            Ok(t) => return Ok(t),
            Err(error) => {
                info!(
                    tenant = %name,
                    namespace = %namespace,
                    %error,
                    "status update failed; retrying status patch"
                );
            }
        }

        // Retry with the same patch
        api.patch_status(&name, &PatchParams::default(), &Patch::Merge(status_patch))
            .context(KubeSnafu)
            .await
    }

    pub async fn patch_status_if_changed(
        &self,
        resource: &Tenant,
        status: crate::types::v1alpha1::status::Status,
    ) -> Result<Option<Tenant>, Error> {
        if status_semantically_equal(resource.status.as_ref(), &status) {
            return Ok(None);
        }

        self.update_status(resource, status).await.map(Some)
    }

    pub async fn delete<T>(&self, name: &str, namespace: &str) -> Result<(), Error>
    where
        T: Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + Debug,
        <T as kube::Resource>::DynamicType: Default,
    {
        self.delete_with_params::<T>(name, namespace, &DeleteParams::default())
            .await
    }

    pub async fn delete_with_params<T>(
        &self,
        name: &str,
        namespace: &str,
        params: &DeleteParams,
    ) -> Result<(), Error>
    where
        T: Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + Debug,
        <T as kube::Resource>::DynamicType: Default,
    {
        let api: Api<T> = Api::namespaced(self.client.clone(), namespace);
        api.delete(name, params).context(KubeSnafu).await?;
        Ok(())
    }

    pub async fn get<T>(&self, name: &str, namespace: &str) -> Result<T, Error>
    where
        T: Clone + DeserializeOwned + Debug + Resource<Scope = NamespaceResourceScope>,
        <T as kube::Resource>::DynamicType: Default,
    {
        let api: Api<T> = Api::namespaced(self.client.clone(), namespace);
        api.get(name).context(KubeSnafu).await
    }

    pub async fn create<T>(&self, resource: &T, namespace: &str) -> Result<T, Error>
    where
        T: Clone + Serialize + DeserializeOwned + Debug + Resource<Scope = NamespaceResourceScope>,
        <T as kube::Resource>::DynamicType: Default,
    {
        let api: Api<T> = Api::namespaced(self.client.clone(), namespace);
        api.create(&PostParams::default(), resource)
            .context(KubeSnafu)
            .await
    }

    pub async fn list<T>(&self, namespace: &str) -> Result<ObjectList<T>, Error>
    where
        T: Clone + DeserializeOwned + Debug + Resource<Scope = NamespaceResourceScope>,
        <T as kube::Resource>::DynamicType: Default,
    {
        let api: Api<T> = Api::namespaced(self.client.clone(), namespace);
        api.list(&ListParams::default()).context(KubeSnafu).await
    }

    pub async fn list_with_params<T>(
        &self,
        namespace: &str,
        params: &ListParams,
    ) -> Result<ObjectList<T>, Error>
    where
        T: Clone + DeserializeOwned + Debug + Resource<Scope = NamespaceResourceScope>,
        <T as kube::Resource>::DynamicType: Default,
    {
        let api: Api<T> = Api::namespaced(self.client.clone(), namespace);
        api.list(params).context(KubeSnafu).await
    }

    pub async fn apply<T>(&self, resource: &T, namespace: &str) -> Result<T, Error>
    where
        T: Clone + Serialize + DeserializeOwned + Debug + Resource<Scope = NamespaceResourceScope>,
        <T as kube::Resource>::DynamicType: Default,
    {
        let api: Api<T> = Api::namespaced(self.client.clone(), namespace);
        api.patch(
            &resource.name_any(),
            &PatchParams::apply("rustfs-operator"),
            &Patch::Apply(resource),
        )
        .context(KubeSnafu)
        .await
    }

    /// Preserves structured SSA conflict causes omitted by kube's ErrorResponse.
    pub(crate) async fn apply_statefulset(
        &self,
        resource: &StatefulSet,
        namespace: &str,
        params: &PatchParams,
    ) -> Result<StatefulSet, StatefulSetApplyError> {
        let api: Api<StatefulSet> = Api::namespaced(self.client.clone(), namespace);
        let request = kube::core::Request::new(api.resource_url())
            .patch(&resource.name_any(), params, &Patch::Apply(resource))
            .map_err(kube::Error::BuildRequest)?;
        let response = self
            .client
            .send(request.map(kube::client::Body::from))
            .await?;
        let response_status = response.status();
        let body = response.into_body().collect_bytes().await?;
        if response_status.is_success() {
            return serde_json::from_slice(&body)
                .map_err(kube::Error::SerdeError)
                .map_err(Into::into);
        }

        let error_response = serde_json::from_slice::<kube::core::ErrorResponse>(&body)
            .unwrap_or_else(|_| kube::core::ErrorResponse {
                status: response_status.to_string(),
                message: String::from_utf8_lossy(&body).into_owned(),
                reason: "Failed to parse error data".to_string(),
                code: response_status.as_u16(),
            });
        let causes = if response_status == http::StatusCode::CONFLICT
            && error_response.code == 409
            && error_response.reason == "Conflict"
        {
            serde_json::from_slice::<Status>(&body)
                .ok()
                .and_then(|status| status.details)
                .and_then(|details| details.causes)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Err(StatefulSetApplyError {
            source: Box::new(kube::Error::Api(error_response)),
            causes,
        })
    }

    /// Force-applies a narrow security patch without taking ownership of the full resource.
    pub(crate) async fn force_apply_security_fields<T, P>(
        &self,
        name: &str,
        namespace: &str,
        patch: &P,
    ) -> Result<T, Error>
    where
        T: Clone + DeserializeOwned + Debug + Resource<Scope = NamespaceResourceScope>,
        <T as kube::Resource>::DynamicType: Default,
        P: Serialize + Debug,
    {
        let api: Api<T> = Api::namespaced(self.client.clone(), namespace);
        api.patch(
            name,
            &PatchParams::apply("rustfs-operator-security").force(),
            &Patch::Apply(patch),
        )
        .context(KubeSnafu)
        .await
    }

    /// Validates that a credential Secret exists and contains required keys.
    ///
    /// This function only validates the Secret structure when `spec.credsSecret` is configured.
    /// It does NOT extract credential values - that's handled by Kubernetes at pod startup
    /// via `secretKeyRef` in the StatefulSet environment variables.
    ///
    /// # Validation Rules
    /// - Secret must exist in the same namespace as the Tenant
    /// - Secret must contain both `accesskey` and `secretkey` keys
    /// - Both keys must be valid UTF-8 strings without NUL bytes
    /// - Both keys must be at least 8 UTF-8 bytes after trimming
    ///
    /// # Returns
    /// - `Ok(())` if Secret is valid or not configured
    /// - `Err(...)` if Secret is configured but invalid (not found, missing keys, invalid encoding, too short)
    ///
    /// # Note
    /// If no credentials are provided via Secret or environment variables, RustFS will use
    /// its built-in defaults (`rustfsadmin`/`rustfsadmin`).
    /// **This is acceptable for development but should be changed for production.**
    pub async fn validate_credential_secret(&self, tenant: &Tenant) -> Result<(), Error> {
        // Only validate if credsSecret is configured
        if let Some(ref cfg) = tenant.spec.creds_secret
            && !cfg.name.is_empty()
        {
            let secret: Secret = match self.get(&cfg.name, &tenant.namespace()?).await {
                Ok(secret) => secret,
                Err(error) => {
                    return Err(map_secret_get_error(
                        error,
                        cfg.name.clone(),
                        SecretValidationKind::Credential,
                    ));
                }
            };

            validate_credential_secret_data(&secret, &cfg.name)?;
        }

        Ok(())
    }

    /// Validates the dedicated internode RPC authentication Secret when configured.
    ///
    /// RustFS trims `RUSTFS_RPC_SECRET` and rejects blank values and its public default
    /// credential value; process environments also cannot represent NUL bytes. Validate
    /// those rules before rendering StatefulSets so an invalid Secret cannot start a
    /// rollout that leaves Pods unable to authenticate to each other.
    pub async fn validate_rpc_secret(&self, tenant: &Tenant) -> Result<(), Error> {
        let Some(secret_ref) = tenant.spec.rpc_secret.as_ref() else {
            return Ok(());
        };

        validate_rpc_secret_ref(secret_ref)?;

        let secret: Secret = match self.get(&secret_ref.name, &tenant.namespace()?).await {
            Ok(secret) => secret,
            Err(error) => {
                return Err(map_secret_get_error(
                    error,
                    secret_ref.name.clone(),
                    SecretValidationKind::Rpc,
                ));
            }
        };

        validate_rpc_secret_value(&secret, &secret_ref.name, &secret_ref.key)
    }

    /// Validates the optional OIDC extra root CA bundle before applying workloads.
    pub async fn validate_oidc_extra_ca_secret(&self, tenant: &Tenant) -> Result<(), Error> {
        let Some(secret_ref) = tenant
            .spec
            .oidc
            .as_ref()
            .and_then(|oidc| oidc.extra_ca_cert_secret_ref.as_ref())
        else {
            return Ok(());
        };

        validate_oidc_extra_ca_ref(secret_ref)?;

        let secret: Secret = match self.get(&secret_ref.name, &tenant.namespace()?).await {
            Ok(secret) => secret,
            Err(error) => {
                return Err(map_secret_get_error(
                    error,
                    secret_ref.name.clone(),
                    SecretValidationKind::OidcExtraCa,
                ));
            }
        };

        validate_oidc_extra_ca_bundle(&secret, &secret_ref.name, &secret_ref.key)
    }

    /// Validates encryption configuration and the KMS Secret.
    ///
    /// Checks:
    /// 1. Local KMS: absolute key directory, single replica, and a local master key Secret
    ///    unless explicit development-only insecure defaults are enabled.
    /// 2. Vault endpoint is non-empty when backend is Vault.
    /// 3. KMS Secret exists and contains the correct keys for the auth type.
    pub async fn validate_kms_secret(&self, tenant: &Tenant) -> Result<(), Error> {
        use crate::types::v1alpha1::encryption::KmsBackendType;

        validate_no_reserved_kms_env(tenant)?;

        let Some(ref enc) = tenant.spec.encryption else {
            return Ok(());
        };
        if !enc.enabled {
            return Ok(());
        }

        if enc.backend == KmsBackendType::Local {
            validate_local_kms_tenant(enc.local.as_ref(), &tenant.spec.pools)?;
            if let Some(selector) = validate_local_kms_master_key_ref(enc.local.as_ref())? {
                let secret: Secret = match self.get(&selector.name, &tenant.namespace()?).await {
                    Ok(secret) => secret,
                    Err(error) => {
                        return Err(map_secret_get_error(
                            error,
                            selector.name.clone(),
                            SecretValidationKind::Kms,
                        ));
                    }
                };
                validate_secret_utf8_non_blank(&secret, &selector.name, &selector.key)?;
            }
            return Ok(());
        } else if enc.backend == KmsBackendType::Vault {
            // Vault: non-empty endpoint and `kmsSecret` with `vault-token` (RustFS `build_vault_kms_config`).
            let endpoint_empty = enc
                .vault
                .as_ref()
                .map(|v| v.endpoint.is_empty())
                .unwrap_or(true);
            if endpoint_empty {
                return Err(Error::KmsConfigInvalid {
                    message: "Vault endpoint must not be empty".to_string(),
                });
            }
            let secret_missing = enc
                .kms_secret
                .as_ref()
                .map(|s| s.name.is_empty())
                .unwrap_or(true);
            if secret_missing {
                return Err(Error::KmsConfigInvalid {
                    message:
                        "Vault backend requires kmsSecret referencing a Secret with key vault-token"
                            .to_string(),
                });
            }

            let Some(secret_ref) = enc.kms_secret.as_ref() else {
                return Err(Error::KmsConfigInvalid {
                    message:
                        "Vault backend requires kmsSecret referencing a Secret with key vault-token"
                            .to_string(),
                });
            };
            let secret: Secret = match self.get(&secret_ref.name, &tenant.namespace()?).await {
                Ok(secret) => secret,
                Err(error) => {
                    return Err(map_secret_get_error(
                        error,
                        secret_ref.name.clone(),
                        SecretValidationKind::Kms,
                    ));
                }
            };

            let has_token = secret
                .data
                .as_ref()
                .is_some_and(|d| d.contains_key("vault-token"));
            if !has_token {
                return KmsSecretMissingKeySnafu {
                    secret_name: secret_ref.name.clone(),
                    key: "vault-token".to_string(),
                }
                .fail();
            }
        }

        Ok(())
    }

    /// Gets the status of a StatefulSet including rollout progress
    ///
    /// # Returns
    /// The StatefulSet status with replica counts and revision information
    pub async fn get_statefulset_status(
        &self,
        name: &str,
        namespace: &str,
    ) -> Result<k8s_openapi::api::apps::v1::StatefulSetStatus, Error> {
        let ss: k8s_openapi::api::apps::v1::StatefulSet = self.get(name, namespace).await?;

        ss.status.ok_or_else(|| Error::Types {
            source: types::error::Error::InternalError {
                msg: format!("StatefulSet {} has no status", name),
            },
        })
    }

    /// Checks if a StatefulSet rollout is complete
    ///
    /// A rollout is considered complete when:
    /// - observedGeneration matches metadata.generation (controller has seen latest spec)
    /// - replicas == readyReplicas (all pods are ready)
    /// - currentRevision == updateRevision (all pods are on the new revision)
    /// - updatedReplicas == replicas (all pods have been updated)
    ///
    /// # Returns
    /// - `Ok(true)` if rollout is complete
    /// - `Ok(false)` if rollout is still in progress
    /// - `Err` if there's an error fetching the StatefulSet
    pub async fn is_rollout_complete(&self, name: &str, namespace: &str) -> Result<bool, Error> {
        let ss: k8s_openapi::api::apps::v1::StatefulSet = self.get(name, namespace).await?;

        let metadata = &ss.metadata;
        let spec = ss.spec.as_ref().ok_or_else(|| Error::Types {
            source: types::error::Error::InternalError {
                msg: format!("StatefulSet {} missing spec", name),
            },
        })?;

        let status = ss.status.as_ref().ok_or_else(|| Error::Types {
            source: types::error::Error::InternalError {
                msg: format!("StatefulSet {} missing status", name),
            },
        })?;

        let desired_replicas = spec.replicas.unwrap_or(1);

        // Check if controller has observed the latest generation
        let generation_current = metadata.generation.is_some()
            && status.observed_generation.is_some()
            && metadata.generation == status.observed_generation;

        // Check if all replicas are ready
        let replicas_ready = status.replicas == desired_replicas
            && status.ready_replicas.unwrap_or(0) == desired_replicas
            && status.updated_replicas.unwrap_or(0) == desired_replicas;

        // Check if all pods are on the same revision
        let revisions_match = status.current_revision.is_some()
            && status.update_revision.is_some()
            && status.current_revision == status.update_revision;

        Ok(generation_current && replicas_ready && revisions_match)
    }

    /// Gets the current and update revision of a StatefulSet
    ///
    /// # Returns
    /// A tuple of (current_revision, update_revision)
    /// Returns None for either value if not available
    pub async fn get_statefulset_revisions(
        &self,
        name: &str,
        namespace: &str,
    ) -> Result<(Option<String>, Option<String>), Error> {
        let status = self.get_statefulset_status(name, namespace).await?;

        Ok((status.current_revision, status.update_revision))
    }
}

#[cfg(test)]
mod credential_secret_validation_tests {
    use super::{Error, validate_credential_secret_data};
    use k8s_openapi::ByteString;
    use k8s_openapi::api::core::v1::Secret;
    use std::collections::BTreeMap;

    #[test]
    fn credential_secret_accepts_valid_values() {
        let secret = Secret {
            data: Some(BTreeMap::from([
                ("accesskey".to_string(), ByteString(b" access01 ".to_vec())),
                ("secretkey".to_string(), ByteString(b" secret01 ".to_vec())),
            ])),
            ..Default::default()
        };

        assert!(validate_credential_secret_data(&secret, "creds").is_ok());
    }

    #[test]
    fn credential_secret_requires_data() {
        for data in [None, Some(BTreeMap::new())] {
            let secret = Secret {
                data,
                ..Default::default()
            };

            let err = validate_credential_secret_data(&secret, "creds").unwrap_err();
            assert!(matches!(
                err,
                Error::CredentialSecretMissingKey { secret_name, key }
                    if secret_name == "creds" && key == "accesskey"
            ));
        }
    }

    #[test]
    fn credential_secret_requires_both_keys() {
        let valid_value = ByteString(b"valid-key".to_vec());
        for (data, missing_key) in [
            (
                BTreeMap::from([("secretkey".to_string(), valid_value.clone())]),
                "accesskey",
            ),
            (
                BTreeMap::from([("accesskey".to_string(), valid_value.clone())]),
                "secretkey",
            ),
        ] {
            let secret = Secret {
                data: Some(data),
                ..Default::default()
            };

            let err = validate_credential_secret_data(&secret, "creds").unwrap_err();
            assert!(matches!(
                err,
                Error::CredentialSecretMissingKey { secret_name, key }
                    if secret_name == "creds" && key == missing_key
            ));
        }
    }

    #[test]
    fn credential_secret_values_must_be_environment_safe_utf8() {
        let valid_value = ByteString(b"valid-key".to_vec());
        for (access_key, secret_key, invalid_key) in [
            (ByteString(vec![0xff]), valid_value.clone(), "accesskey"),
            (valid_value.clone(), ByteString(vec![0xff]), "secretkey"),
            (
                ByteString(b"valid\0key".to_vec()),
                valid_value.clone(),
                "accesskey",
            ),
            (
                valid_value.clone(),
                ByteString(b"valid\0key".to_vec()),
                "secretkey",
            ),
        ] {
            let secret = Secret {
                data: Some(BTreeMap::from([
                    ("accesskey".to_string(), access_key),
                    ("secretkey".to_string(), secret_key),
                ])),
                ..Default::default()
            };

            let err = validate_credential_secret_data(&secret, "creds").unwrap_err();
            assert!(matches!(
                err,
                Error::CredentialSecretInvalidEncoding { secret_name, key }
                    if secret_name == "creds" && key == invalid_key
            ));
        }
    }

    #[test]
    fn credential_secret_values_must_be_at_least_eight_bytes() {
        let valid_value = ByteString(b"valid-key".to_vec());
        for (access_key, secret_key, invalid_key, expected_length) in [
            (ByteString(Vec::new()), valid_value.clone(), "accesskey", 0),
            (valid_value.clone(), ByteString(Vec::new()), "secretkey", 0),
            (
                ByteString(b"short".to_vec()),
                valid_value.clone(),
                "accesskey",
                5,
            ),
            (
                ByteString(b"        ".to_vec()),
                valid_value.clone(),
                "accesskey",
                0,
            ),
            (
                ByteString(b" short ".to_vec()),
                valid_value.clone(),
                "accesskey",
                5,
            ),
            (
                valid_value.clone(),
                ByteString(b" short ".to_vec()),
                "secretkey",
                5,
            ),
        ] {
            let secret = Secret {
                data: Some(BTreeMap::from([
                    ("accesskey".to_string(), access_key),
                    ("secretkey".to_string(), secret_key),
                ])),
                ..Default::default()
            };

            let err = validate_credential_secret_data(&secret, "creds").unwrap_err();
            assert!(matches!(
                err,
                Error::CredentialSecretTooShort {
                    secret_name,
                    key,
                    length,
                } if secret_name == "creds"
                    && key == invalid_key
                    && length == expected_length
            ));
        }
    }

    #[test]
    fn credential_secret_length_is_measured_in_trimmed_utf8_bytes() {
        let secret = Secret {
            data: Some(BTreeMap::from([
                (
                    "accesskey".to_string(),
                    ByteString(" \u{1f510}\u{1f510} ".as_bytes().to_vec()),
                ),
                ("secretkey".to_string(), ByteString(b"secret01".to_vec())),
            ])),
            ..Default::default()
        };

        assert!(validate_credential_secret_data(&secret, "creds").is_ok());
    }
}

#[cfg(test)]
mod validate_local_kms_tests {
    use super::Error;
    use super::{SecretValidationKind, map_secret_get_error};
    use super::{
        validate_local_kms_master_key_ref, validate_local_kms_tenant, validate_no_reserved_kms_env,
        validate_oidc_extra_ca_bundle, validate_oidc_extra_ca_ref, validate_rpc_secret_ref,
        validate_rpc_secret_value, validate_secret_utf8_non_blank,
    };
    use crate::types::v1alpha1::encryption::{LocalKmsConfig, LocalKmsMasterKeySecretRef};
    use crate::types::v1alpha1::persistence::PersistenceConfig;
    use crate::types::v1alpha1::pool::Pool;
    use crate::types::v1alpha1::tenant::{OidcExtraCaCertSecretRef, RpcSecretRef};
    use k8s_openapi::ByteString;
    use k8s_openapi::api::core::v1 as corev1;
    use std::collections::BTreeMap;

    fn pool(servers: i32) -> Pool {
        pool_with_path(servers, None)
    }

    fn pool_with_path(servers: i32, path: Option<&str>) -> Pool {
        Pool {
            name: "p".to_string(),
            servers,
            persistence: PersistenceConfig {
                volumes_per_server: 4,
                path: path.map(ToOwned::to_owned),
                ..Default::default()
            },
            security_context: None,
            container_security_context: None,
            scheduling: Default::default(),
        }
    }

    fn api_error(code: u16, reason: &str) -> Error {
        Error::Kube {
            source: kube::Error::Api(kube::error::ErrorResponse {
                status: "Failure".to_string(),
                message: reason.to_string(),
                reason: reason.to_string(),
                code,
            }),
        }
    }

    fn master_key_selector() -> LocalKmsMasterKeySecretRef {
        LocalKmsMasterKeySecretRef {
            name: "local-kms-master-key".to_string(),
            key: "local-master-key".to_string(),
        }
    }

    #[test]
    fn credential_secret_get_maps_only_404_to_not_found() {
        let err = map_secret_get_error(
            api_error(404, "NotFound"),
            "creds".to_string(),
            SecretValidationKind::Credential,
        );

        assert!(matches!(err, Error::CredentialSecretNotFound { name } if name == "creds"));
    }

    #[test]
    fn credential_secret_get_preserves_forbidden_as_kube_error() {
        let err = map_secret_get_error(
            api_error(403, "Forbidden"),
            "creds".to_string(),
            SecretValidationKind::Credential,
        );

        assert!(
            matches!(err, Error::Kube { source: kube::Error::Api(response) } if response.code == 403)
        );
    }

    #[test]
    fn kms_secret_get_maps_only_404_to_not_found() {
        let err = map_secret_get_error(
            api_error(404, "NotFound"),
            "kms".to_string(),
            SecretValidationKind::Kms,
        );

        assert!(matches!(err, Error::KmsSecretNotFound { name } if name == "kms"));
    }

    #[test]
    fn rpc_secret_get_maps_only_404_to_not_found() {
        let err = map_secret_get_error(
            api_error(404, "NotFound"),
            "rpc-auth".to_string(),
            SecretValidationKind::Rpc,
        );

        assert!(matches!(err, Error::RpcSecretNotFound { name } if name == "rpc-auth"));
    }

    #[test]
    fn oidc_extra_ca_secret_get_maps_only_404_to_not_found() {
        let err = map_secret_get_error(
            api_error(404, "NotFound"),
            "oidc-extra-ca".to_string(),
            SecretValidationKind::OidcExtraCa,
        );

        assert!(
            matches!(err, Error::OidcExtraCaSecretNotFound { name } if name == "oidc-extra-ca")
        );
    }

    #[test]
    fn rpc_secret_ref_rejects_blank_name_and_key() {
        for secret_ref in [
            RpcSecretRef {
                name: "  ".to_string(),
                key: "rpc-secret".to_string(),
            },
            RpcSecretRef {
                name: "rpc-auth".to_string(),
                key: "\n".to_string(),
            },
        ] {
            let err = validate_rpc_secret_ref(&secret_ref).unwrap_err();
            assert!(matches!(err, Error::RpcSecretInvalidReference { .. }));
        }
    }

    #[test]
    fn rpc_secret_value_must_exist_and_be_valid_utf8() {
        let mut data = BTreeMap::new();
        data.insert("invalid".to_string(), ByteString(vec![0xff]));
        let secret = corev1::Secret {
            data: Some(data),
            ..Default::default()
        };

        let missing = validate_rpc_secret_value(&secret, "rpc-auth", "missing").unwrap_err();
        assert!(matches!(missing, Error::RpcSecretMissingKey { key, .. } if key == "missing"));

        let invalid = validate_rpc_secret_value(&secret, "rpc-auth", "invalid").unwrap_err();
        assert!(matches!(invalid, Error::RpcSecretInvalidEncoding { key, .. } if key == "invalid"));
    }

    #[test]
    fn rpc_secret_value_rejects_values_rustfs_cannot_use() {
        for value in [
            b"   \n".as_slice(),
            b" rustfsadmin ".as_slice(),
            b"valid\0secret".as_slice(),
        ] {
            let mut data = BTreeMap::new();
            data.insert("rpc-secret".to_string(), ByteString(value.to_vec()));
            let secret = corev1::Secret {
                data: Some(data),
                ..Default::default()
            };

            let err = validate_rpc_secret_value(&secret, "rpc-auth", "rpc-secret").unwrap_err();
            assert!(matches!(err, Error::RpcSecretInvalidValue { .. }));
        }
    }

    #[test]
    fn rpc_secret_value_accepts_non_default_non_blank_utf8() {
        let mut data = BTreeMap::new();
        data.insert(
            "rpc-secret".to_string(),
            ByteString(b"dedicated-rpc-secret".to_vec()),
        );
        let secret = corev1::Secret {
            data: Some(data),
            ..Default::default()
        };

        validate_rpc_secret_value(&secret, "rpc-auth", "rpc-secret").unwrap();
    }

    #[test]
    fn oidc_extra_ca_ref_rejects_blank_name_and_key() {
        for secret_ref in [
            OidcExtraCaCertSecretRef {
                name: "  ".to_string(),
                key: "ca.crt".to_string(),
            },
            OidcExtraCaCertSecretRef {
                name: "oidc-extra-ca".to_string(),
                key: "\n".to_string(),
            },
        ] {
            let err = validate_oidc_extra_ca_ref(&secret_ref).unwrap_err();
            assert!(matches!(err, Error::OidcExtraCaInvalidReference { .. }));
        }
    }

    #[test]
    fn oidc_extra_ca_bundle_requires_selected_secret_key() {
        let secret = corev1::Secret::default();

        let err = validate_oidc_extra_ca_bundle(&secret, "oidc-extra-ca", "ca.crt")
            .expect_err("missing CA key must fail validation");

        assert!(matches!(
            err,
            Error::OidcExtraCaSecretMissingKey { secret_name, key }
                if secret_name == "oidc-extra-ca" && key == "ca.crt"
        ));
    }

    #[test]
    fn oidc_extra_ca_bundle_rejects_empty_and_malformed_certificates() {
        for value in [
            b"not a certificate".to_vec(),
            b"-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydA==\n-----END CERTIFICATE-----\n".to_vec(),
        ] {
            let secret = corev1::Secret {
                data: Some(BTreeMap::from([("ca.crt".to_string(), ByteString(value))])),
                ..Default::default()
            };

            let err = validate_oidc_extra_ca_bundle(&secret, "oidc-extra-ca", "ca.crt")
                .expect_err("invalid CA bundle must fail validation");
            assert!(matches!(err, Error::OidcExtraCaBundleInvalid { .. }));
        }
    }

    #[test]
    fn oidc_extra_ca_bundle_accepts_multiple_pem_certificates() {
        let certificate_a = rcgen::generate_simple_self_signed(vec!["a.example".to_string()])
            .expect("first CA certificate should generate");
        let certificate_b = rcgen::generate_simple_self_signed(vec!["b.example".to_string()])
            .expect("second CA certificate should generate");
        let bundle = format!("{}{}", certificate_a.cert.pem(), certificate_b.cert.pem());
        let secret = corev1::Secret {
            data: Some(BTreeMap::from([(
                "bundle.pem".to_string(),
                ByteString(bundle.into_bytes()),
            )])),
            ..Default::default()
        };

        validate_oidc_extra_ca_bundle(&secret, "oidc-extra-ca", "bundle.pem")
            .expect("valid CA bundle should pass validation");
    }

    #[test]
    fn local_kms_default_key_dir_ok_single_replica() {
        validate_local_kms_tenant(None, &[pool(1)]).unwrap();
    }

    #[test]
    fn local_kms_accepts_key_dir_on_data_volume() {
        let local = LocalKmsConfig {
            key_directory: Some("/data/rustfs0/kms".to_string()),
            ..Default::default()
        };
        validate_local_kms_tenant(Some(&local), &[pool(1)]).unwrap();
    }

    #[test]
    fn local_kms_accepts_key_dir_on_custom_data_volume() {
        let local = LocalKmsConfig {
            key_directory: Some("/mnt/rustfs/rustfs0/kms".to_string()),
            ..Default::default()
        };
        validate_local_kms_tenant(Some(&local), &[pool_with_path(1, Some("/mnt/rustfs"))]).unwrap();
    }

    #[test]
    fn local_kms_rejects_relative_key_dir() {
        let local = LocalKmsConfig {
            key_directory: Some("data/kms".to_string()),
            ..Default::default()
        };
        let err = validate_local_kms_tenant(Some(&local), &[pool(1)]).unwrap_err();
        assert!(matches!(err, Error::KmsConfigInvalid { .. }));
    }

    #[test]
    fn local_kms_rejects_key_dir_outside_data_volume() {
        let local = LocalKmsConfig {
            key_directory: Some("/opt/rustfs-kms".to_string()),
            ..Default::default()
        };
        let err = validate_local_kms_tenant(Some(&local), &[pool(1)]).unwrap_err();
        assert!(
            matches!(err, Error::KmsConfigInvalid { message } if message.contains("data PVC mount"))
        );
    }

    #[test]
    fn local_kms_rejects_legacy_key_dir_with_migration_guidance() {
        let local = LocalKmsConfig {
            key_directory: Some("/data/kms-keys".to_string()),
            ..Default::default()
        };
        let err = validate_local_kms_tenant(Some(&local), &[pool(1)]).unwrap_err();
        assert!(matches!(err, Error::KmsConfigInvalid { message }
                if message.contains("legacy non-PVC path")
                    && message.contains("/data/rustfs0/.kms-keys")
                    && message.contains(".master-key.salt")
                    && message.contains("spec.encryption.local.keyDirectory")));
    }

    #[test]
    fn local_kms_rejects_data_volume_root() {
        let local = LocalKmsConfig {
            key_directory: Some("/data/rustfs0".to_string()),
            ..Default::default()
        };
        let err = validate_local_kms_tenant(Some(&local), &[pool(1)]).unwrap_err();
        assert!(
            matches!(err, Error::KmsConfigInvalid { message } if message.contains("subdirectory"))
        );
    }

    #[test]
    fn local_kms_rejects_prefix_match_outside_data_volume() {
        let local = LocalKmsConfig {
            key_directory: Some("/data/rustfs01/kms".to_string()),
            ..Default::default()
        };
        let err = validate_local_kms_tenant(Some(&local), &[pool(1)]).unwrap_err();
        assert!(
            matches!(err, Error::KmsConfigInvalid { message } if message.contains("data PVC mount"))
        );
    }

    #[test]
    fn local_kms_rejects_multi_pool_multi_replica() {
        let local = LocalKmsConfig::default();
        let err = validate_local_kms_tenant(Some(&local), &[pool(2), pool(2)]).unwrap_err();
        assert!(matches!(err, Error::KmsConfigInvalid { .. }));
    }

    #[test]
    fn local_kms_requires_master_key_secret_ref_by_default() {
        let local = LocalKmsConfig::default();
        let err = validate_local_kms_master_key_ref(Some(&local)).unwrap_err();
        assert!(matches!(err, Error::KmsConfigInvalid { message }
                if message.contains("masterKeySecretRef")));
    }

    #[test]
    fn local_kms_allows_explicit_insecure_dev_defaults_without_master_key() {
        let local = LocalKmsConfig {
            allow_insecure_dev_defaults: true,
            ..Default::default()
        };

        let selector = validate_local_kms_master_key_ref(Some(&local)).unwrap();

        assert!(selector.is_none());
    }

    #[test]
    fn local_kms_rejects_empty_master_key_secret_ref_name() {
        let local = LocalKmsConfig {
            master_key_secret_ref: Some(LocalKmsMasterKeySecretRef {
                name: String::new(),
                ..master_key_selector()
            }),
            ..Default::default()
        };

        let err = validate_local_kms_master_key_ref(Some(&local)).unwrap_err();

        assert!(matches!(err, Error::KmsConfigInvalid { message }
                if message.contains("name must not be empty")));
    }

    #[test]
    fn local_kms_secret_key_must_be_utf8_and_non_blank() {
        let mut data = BTreeMap::new();
        data.insert("blank".to_string(), ByteString(b"   \n".to_vec()));
        data.insert("invalid".to_string(), ByteString(vec![0xff]));
        let secret = corev1::Secret {
            data: Some(data),
            ..Default::default()
        };

        let missing =
            validate_secret_utf8_non_blank(&secret, "local-kms-master-key", "missing").unwrap_err();
        assert!(matches!(missing, Error::KmsSecretMissingKey { key, .. } if key == "missing"));

        let invalid =
            validate_secret_utf8_non_blank(&secret, "local-kms-master-key", "invalid").unwrap_err();
        assert!(matches!(invalid, Error::KmsConfigInvalid { message }
                if message.contains("valid UTF-8")));

        let blank =
            validate_secret_utf8_non_blank(&secret, "local-kms-master-key", "blank").unwrap_err();
        assert!(matches!(blank, Error::KmsConfigInvalid { message }
                if message.contains("must not be blank")));
    }

    #[test]
    fn local_kms_secret_key_accepts_non_empty_data() {
        let mut data = BTreeMap::new();
        data.insert(
            "local-master-key".to_string(),
            ByteString(b"test-master-key".to_vec()),
        );
        let secret = corev1::Secret {
            data: Some(data),
            ..Default::default()
        };

        validate_secret_utf8_non_blank(&secret, "local-kms-master-key", "local-master-key")
            .unwrap();
    }

    #[test]
    fn reserved_kms_env_is_rejected_without_encryption_spec() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.encryption = None;
        tenant.spec.env = vec![corev1::EnvVar {
            name: "RUSTFS_KMS_ENABLE".to_string(),
            value: Some("true".to_string()),
            ..Default::default()
        }];

        let err = validate_no_reserved_kms_env(&tenant).unwrap_err();
        assert!(matches!(err, Error::KmsConfigInvalid { message }
                if message.contains("RUSTFS_KMS_ENABLE")
                    && message.contains("spec.encryption")));
    }

    #[test]
    fn reserved_kms_env_rejects_unmodelled_rustfs_kms_vars() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.env = vec![corev1::EnvVar {
            name: "RUSTFS_KMS_LOCAL_MASTER_KEY".to_string(),
            value: Some("secret".to_string()),
            ..Default::default()
        }];

        let err = validate_no_reserved_kms_env(&tenant).unwrap_err();
        assert!(matches!(err, Error::KmsConfigInvalid { message }
                if message.contains("RUSTFS_KMS_LOCAL_MASTER_KEY")));
    }
}

#[cfg(test)]
mod transient_kube_error_tests {
    use super::{Error, is_transient_kube_error};

    fn api_error(code: u16) -> Error {
        Error::Kube {
            source: kube::Error::Api(kube::error::ErrorResponse {
                status: "Failure".to_string(),
                message: format!("code {code}"),
                reason: "Error".to_string(),
                code,
            }),
        }
    }

    #[test]
    fn kube_api_5xx_429_and_408_are_transient() {
        assert!(is_transient_kube_error(&api_error(408)));
        assert!(is_transient_kube_error(&api_error(429)));
        assert!(is_transient_kube_error(&api_error(500)));
        assert!(is_transient_kube_error(&api_error(503)));
    }

    #[test]
    fn kube_api_404_and_4xx_semantic_errors_are_permanent() {
        assert!(!is_transient_kube_error(&api_error(400)));
        assert!(!is_transient_kube_error(&api_error(403)));
        assert!(!is_transient_kube_error(&api_error(404)));
        assert!(!is_transient_kube_error(&api_error(409)));
        assert!(!is_transient_kube_error(&Error::CredentialSecretNotFound {
            name: "creds".to_string(),
        }));
    }
}

#[cfg(test)]
mod resource_namespace_scope_tests {
    use super::Context;
    use crate::cluster_dns::ClusterDomain;
    use crate::resource_namespaces::ResourceNamespaces;
    use k8s_openapi::api::core::v1 as corev1;
    use kube::{Client, client::Body};
    use std::convert::Infallible;
    use tower::service_fn;

    fn unused_client() -> Client {
        Client::new(
            service_fn(|_request: http::Request<Body>| async {
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .status(http::StatusCode::OK)
                        .body(Body::empty())
                        .expect("mock response builds"),
                )
            }),
            "default",
        )
    }

    fn scoped_context(namespaces: &str) -> Context {
        Context::new_with_resource_namespaces(
            unused_client(),
            ClusterDomain::default(),
            ResourceNamespaces::parse(namespaces).expect("test namespaces parse"),
        )
    }

    #[tokio::test]
    async fn cluster_wide_default_allows_references_in_any_namespace() {
        let ctx = Context::new(unused_client());
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.creds_secret = Some(corev1::LocalObjectReference {
            name: "credentials".to_string(),
        });

        assert!(ctx.validate_resource_reference_scope(&tenant).is_ok());
    }

    #[tokio::test]
    async fn scoped_discovery_rejects_secret_and_config_map_references_outside_scope() {
        let ctx = scoped_context("rustfs-system,rustfs-tenants");

        let mut secret_tenant = crate::tests::create_test_tenant(None, None);
        secret_tenant.spec.creds_secret = Some(corev1::LocalObjectReference {
            name: "credentials".to_string(),
        });
        let error = ctx
            .validate_resource_reference_scope(&secret_tenant)
            .unwrap_err();
        assert!(matches!(
            error,
            super::Error::ResourceNamespaceNotAllowed { namespace } if namespace == "default"
        ));

        let mut config_map_tenant = crate::tests::create_test_tenant(None, None);
        config_map_tenant.spec.env.push(corev1::EnvVar {
            name: "RUSTFS_REGION".to_string(),
            value_from: Some(corev1::EnvVarSource {
                config_map_key_ref: Some(corev1::ConfigMapKeySelector {
                    name: "runtime-settings".to_string(),
                    key: "region".to_string(),
                    optional: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(matches!(
            ctx.validate_resource_reference_scope(&config_map_tenant)
                .unwrap_err(),
            super::Error::ResourceNamespaceNotAllowed { namespace } if namespace == "default"
        ));

        let mut volume_tenant = crate::tests::create_test_tenant(None, None);
        volume_tenant.spec.additional_volumes = serde_json::from_value(serde_json::json!([
            {
                "name": "projected-volume",
                "projected": {
                    "sources": [
                        { "secret": { "name": "volume-secret" } },
                        { "configMap": { "name": "volume-config" } }
                    ]
                }
            }
        ]))
        .expect("additional volumes should deserialize");
        assert!(matches!(
            ctx.validate_resource_reference_scope(&volume_tenant)
                .unwrap_err(),
            super::Error::ResourceNamespaceNotAllowed { namespace } if namespace == "default"
        ));

        let mut csi_tenant = crate::tests::create_test_tenant(None, None);
        csi_tenant.spec.additional_volumes = serde_json::from_value(serde_json::json!([
            {
                "name": "csi-volume",
                "csi": {
                    "driver": "secrets-store.csi.k8s.io",
                    "nodePublishSecretRef": { "name": "csi-node-secret" }
                }
            }
        ]))
        .expect("additional CSI volume should deserialize");
        assert!(matches!(
            ctx.validate_resource_reference_scope(&csi_tenant)
                .unwrap_err(),
            super::Error::ResourceNamespaceNotAllowed { namespace } if namespace == "default"
        ));
        csi_tenant.metadata.namespace = Some("rustfs-tenants".to_string());
        assert!(ctx.validate_resource_reference_scope(&csi_tenant).is_ok());

        let mut allowed_tenant = crate::tests::create_test_tenant(None, None);
        allowed_tenant.metadata.namespace = Some("rustfs-tenants".to_string());
        allowed_tenant.spec.creds_secret = Some(corev1::LocalObjectReference {
            name: "credentials".to_string(),
        });
        assert!(
            ctx.validate_resource_reference_scope(&allowed_tenant)
                .is_ok()
        );

        let unreferenced_tenant = crate::tests::create_test_tenant(None, None);
        assert!(
            ctx.validate_resource_reference_scope(&unreferenced_tenant)
                .is_ok()
        );
    }
}
