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

use super::{Error, patch_status_and_record, patch_status_error};
use crate::cluster_dns;
use crate::context::{self, Context};
use crate::status::{StatusBuilder, StatusError};
use crate::types::v1alpha1::status::Reason;
use crate::types::v1alpha1::status::certificate::{
    CertificateObjectRef, SecretStatusRef, TlsCertificateStatus, TlsServerCertificateStatus,
};
use crate::types::v1alpha1::tenant::{RUSTFS_TENANT_LABEL, Tenant};
use crate::types::v1alpha1::tls::{
    CaTrustSource, CertManagerIssuerRef, CertManagerTlsConfig, SecretKeyReference,
    TlsCertificateConfig, TlsConfig, TlsMode, TlsPlan, TlsRotationStrategy,
    TlsServerCertificateMount,
};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams};
use kube::core::{ApiResource, DynamicObject, GroupVersionKind};
use rustls::pki_types::{DnsName, ServerName};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Cursor;

const TLS_CERT_KEY: &str = "tls.crt";
const TLS_KEY_KEY: &str = "tls.key";
const CA_CERT_KEY: &str = "ca.crt";
const KUBERNETES_TLS_SECRET_TYPE: &str = "kubernetes.io/tls";
const CERT_MANAGER_V1_SECRET_TYPE: &str = "cert-manager.io/v1";
const CERT_MANAGER_V1ALPHA2_SECRET_TYPE: &str = "cert-manager.io/v1alpha2";
const CERT_MANAGER_GROUP: &str = "cert-manager.io";
const CERT_MANAGER_VERSION: &str = "v1";
const CERT_MANAGER_CERTIFICATE_KIND: &str = "Certificate";
const CERT_MANAGER_CERTIFICATE_PLURAL: &str = "certificates";
const CERT_MANAGER_CERTIFICATE_CRD: &str = "certificates.cert-manager.io";
const CERT_MANAGER_ISSUER_KIND: &str = "Issuer";
const CERT_MANAGER_ISSUER_PLURAL: &str = "issuers";
const CERT_MANAGER_CLUSTER_ISSUER_KIND: &str = "ClusterIssuer";
const CERT_MANAGER_CLUSTER_ISSUER_PLURAL: &str = "clusterissuers";
const STATUS_MESSAGE_LIMIT: usize = 256;
// etcd's default 1.5 MiB request limit is the hard upper envelope for Kubernetes objects. Keep
// explicit space for the etcd key, protobuf transaction envelope, admission defaults, and other
// server-side metadata that are not represented by the JSON payload serialized here.
const ETCD_DEFAULT_MAX_REQUEST_BYTES: u64 = 3 * 1024 * 1024 / 2;
const KUBERNETES_OBJECT_PROTOCOL_MARGIN_BYTES: u64 = 64 * 1024;
const MAX_KUBERNETES_OBJECT_JSON_BYTES: u64 =
    ETCD_DEFAULT_MAX_REQUEST_BYTES - KUBERNETES_OBJECT_PROTOCOL_MARGIN_BYTES;
// These are allocation caps, not substitutes for the complete-object checks below.
const MAX_CERTIFICATE_SAN_BYTES: u64 = MAX_KUBERNETES_OBJECT_JSON_BYTES;
const MAX_TLS_STATUS_SAN_BYTES: u64 = 512 * 1024;
const TLS_STATUS_FIXED_ESTIMATE_BYTES: u64 = 16 * 1024;
const TLS_STATUS_PER_CERTIFICATE_ESTIMATE_BYTES: u64 = 2 * 1024;
// A String plus BTreeSet/Vec bookkeeping is conservatively budgeted at 64 bytes independent of
// the string payload, which is limited separately by serialized byte budgets.
const SAN_NAME_CONTAINER_OVERHEAD_BYTES: u64 = 64;
const MAX_TLS_STATUS_SAN_NAME_COPIES: u64 =
    MAX_TLS_STATUS_SAN_BYTES / SAN_NAME_CONTAINER_OVERHEAD_BYTES;
const MAX_TLS_SAN_NAMES_PER_LIST: u64 = MAX_TLS_STATUS_SAN_NAME_COPIES;
const MAX_TLS_SAN_COVERAGE_LOOKUPS: u64 = MAX_TLS_STATUS_SAN_NAME_COPIES * 2;
const MAX_TLS_CERTIFICATE_ENTRIES: u64 = 64;
const MAX_TLS_SECRET_MATERIAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TLS_CERTIFICATE_DER_BYTES: u64 = 8 * 1024 * 1024;
// Concrete-name verification is delegated to webpki, which may scan the complete certificate SAN
// extension for each name. This is a single reconcile-wide budget, not a per-certificate limit.
const MAX_TLS_SAN_VERIFICATION_SCAN_BYTES: u64 = 16 * 1024 * 1024;
const STATUS_DNS_NAMES_FIELD_OVERHEAD_BYTES: u64 = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CertManagerPrerequisite {
    CertificateCrd,
    Issuer,
    ClusterIssuer,
}

#[derive(Debug, PartialEq)]
struct TlsValidationFailure {
    reason: Reason,
    message: String,
}

#[derive(Debug, PartialEq)]
struct ServerCaMaterial {
    key: String,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
struct CertManagerCertificateObservation {
    name: String,
    observed_generation: Option<i64>,
    ready: bool,
    reason: Option<String>,
    message: Option<String>,
}

#[derive(Clone, Debug)]
struct TlsCertificateEntry {
    name: String,
    default: bool,
    hosts: Vec<String>,
    cert_manager: CertManagerTlsConfig,
    legacy: bool,
}

#[derive(Clone, Debug)]
struct ObservedTlsCertificate {
    entry: TlsCertificateEntry,
    secret_name: String,
    secret_resource_version: Option<String>,
    cert_bytes: Vec<u8>,
    ca_bytes: Option<Vec<u8>>,
    certificate_ref: Option<CertificateObjectRef>,
    san_dns_names: Vec<String>,
}

#[derive(Debug, Default)]
struct TlsCertificateRuntimeBudget {
    secret_material_bytes: u64,
    der_bytes: u64,
    verification_scan_bytes: u64,
}

impl TlsCertificateRuntimeBudget {
    fn charge_secret_material(&mut self, bytes: usize) -> Result<(), TlsValidationFailure> {
        self.secret_material_bytes = checked_resource_add(
            self.secret_material_bytes,
            bytes,
            "PEM/secret-material byte",
        )?;
        if self.secret_material_bytes > MAX_TLS_SECRET_MATERIAL_BYTES {
            return Err(resource_budget_failure(format!(
                "TLS reconciliation loaded {} PEM/secret-material bytes, exceeding the reconcile-wide budget of {MAX_TLS_SECRET_MATERIAL_BYTES}",
                self.secret_material_bytes
            )));
        }
        Ok(())
    }

    fn charge_der(&mut self, der_bytes: usize) -> Result<u64, TlsValidationFailure> {
        let der_bytes = u64::try_from(der_bytes).map_err(|_| {
            resource_budget_failure(
                "TLS certificate DER length overflowed its resource budget".to_string(),
            )
        })?;
        self.der_bytes = self.der_bytes.checked_add(der_bytes).ok_or_else(|| {
            resource_budget_failure(
                "TLS certificate DER byte count overflowed its resource budget".to_string(),
            )
        })?;
        if self.der_bytes > MAX_TLS_CERTIFICATE_DER_BYTES {
            return Err(resource_budget_failure(format!(
                "TLS reconciliation parsed {} certificate DER bytes, exceeding the reconcile-wide budget of {MAX_TLS_CERTIFICATE_DER_BYTES}",
                self.der_bytes
            )));
        }
        Ok(der_bytes)
    }

    fn charge_scan(
        &mut self,
        der_bytes: u64,
        concrete_names: u64,
    ) -> Result<(), TlsValidationFailure> {
        // valid_dns_names performs one complete SAN traversal before webpki performs one traversal
        // for every concrete reference name.
        let scans = concrete_names.checked_add(1).ok_or_else(|| {
            resource_budget_failure(
                "TLS SAN verification scan count overflowed its resource budget".to_string(),
            )
        })?;
        let scan_bytes = der_bytes.checked_mul(scans).ok_or_else(|| {
            resource_budget_failure(
                "TLS SAN verification work calculation overflowed its resource budget".to_string(),
            )
        })?;
        self.verification_scan_bytes = self
            .verification_scan_bytes
            .checked_add(scan_bytes)
            .ok_or_else(|| {
                resource_budget_failure(
                    "TLS SAN verification work calculation overflowed its resource budget"
                        .to_string(),
                )
            })?;
        if self.verification_scan_bytes > MAX_TLS_SAN_VERIFICATION_SCAN_BYTES {
            return Err(resource_budget_failure(format!(
                "TLS SAN validation may scan {} certificate DER bytes, exceeding the reconcile-wide verification budget of {MAX_TLS_SAN_VERIFICATION_SCAN_BYTES}",
                self.verification_scan_bytes
            )));
        }
        Ok(())
    }
}

fn checked_resource_add(
    current: u64,
    bytes: usize,
    label: &str,
) -> Result<u64, TlsValidationFailure> {
    let bytes = u64::try_from(bytes).map_err(|_| {
        resource_budget_failure(format!("TLS {label} count overflowed its resource budget"))
    })?;
    current.checked_add(bytes).ok_or_else(|| {
        resource_budget_failure(format!("TLS {label} count overflowed its resource budget"))
    })
}

fn resource_budget_failure(message: String) -> TlsValidationFailure {
    TlsValidationFailure {
        reason: Reason::CertificateInvalid,
        message,
    }
}

impl CertManagerCertificateObservation {
    fn status_ref(&self) -> CertificateObjectRef {
        CertificateObjectRef {
            api_version: format!("{CERT_MANAGER_GROUP}/{CERT_MANAGER_VERSION}"),
            kind: CERT_MANAGER_CERTIFICATE_KIND.to_string(),
            name: self.name.clone(),
            observed_generation: self.observed_generation,
            ready: Some(self.ready),
            reason: self.reason.clone(),
        }
    }
}

pub(super) async fn reconcile_tls(
    ctx: &Context,
    tenant: &Tenant,
    namespace: &str,
) -> Result<TlsPlan, Error> {
    let Some(config) = tenant.spec.tls.as_ref() else {
        return Ok(TlsPlan::disabled());
    };
    if !config.is_enabled() {
        if config.is_mtls_enabled() {
            return tls_blocked(
                ctx,
                tenant,
                config,
                Reason::CertificateInvalid,
                "spec.tls.mode must not be disabled when mTLS is enabled".to_string(),
            )
            .await;
        }
        return Ok(TlsPlan::disabled());
    }

    if !config.mount_path.starts_with('/') {
        return tls_blocked(
            ctx,
            tenant,
            config,
            Reason::CertificateInvalid,
            format!(
                "spec.tls.mountPath must be an absolute path (got '{}')",
                config.mount_path
            ),
        )
        .await;
    }

    if config.rotation_strategy == TlsRotationStrategy::HotReload {
        return tls_blocked(
            ctx,
            tenant,
            config,
            Reason::TlsHotReloadUnsupported,
            "TLS hot reload is not supported until RustFS clean-directory reload support is implemented; use rotationStrategy=Rollout".to_string(),
        )
        .await;
    }

    match config.mode {
        TlsMode::Disabled => Ok(TlsPlan::disabled()),
        TlsMode::External => {
            tls_blocked(
                ctx,
                tenant,
                config,
                Reason::CertificateSecretNotFound,
                "spec.tls.mode=external is reserved for the external TLS Secret API and is not wired in this phase".to_string(),
            )
            .await
        }
        TlsMode::CertManager => reconcile_cert_manager_tls(ctx, tenant, namespace, config).await,
    }
}

async fn reconcile_cert_manager_tls(
    ctx: &Context,
    tenant: &Tenant,
    namespace: &str,
    config: &TlsConfig,
) -> Result<TlsPlan, Error> {
    let entries = match certificate_entries(config) {
        Ok(entries) => entries,
        Err(failure) => return tls_validation_blocked(ctx, tenant, config, failure).await,
    };

    let cluster_domain = ctx.cluster_domain();
    let san_budget = match san_budget::validate(tenant, namespace, cluster_domain, config, &entries)
    {
        Ok(budget) => budget,
        Err(failure) => return tls_validation_blocked(ctx, tenant, config, failure).await,
    };
    let mut runtime_budget = TlsCertificateRuntimeBudget::default();

    if entries
        .iter()
        .any(|entry| entry.cert_manager.manage_certificate)
        && let Err(error) = ensure_cert_manager_certificate_crd(ctx).await
    {
        return cert_manager_prerequisite_failed(
            ctx,
            tenant,
            config,
            CertManagerPrerequisite::CertificateCrd,
            error,
            format!(
                "cert-manager Certificate CRD '{}' is not installed",
                CERT_MANAGER_CERTIFICATE_CRD
            ),
        )
        .await;
    }

    let mut observed = Vec::with_capacity(entries.len());
    let mut desired_managed_certificate_names = BTreeSet::new();
    for entry in entries {
        let cert_manager = &entry.cert_manager;
        let Some(secret_name) = cert_manager
            .secret_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(ToString::to_string)
        else {
            return tls_blocked(
                ctx,
                tenant,
                config,
                Reason::CertificateSecretNotFound,
                format!(
                    "spec.tls certificate '{}' requires certManager.secretName",
                    entry.name
                ),
            )
            .await;
        };

        let mut certificate_ref = None;
        if cert_manager.manage_certificate {
            let Some(issuer_ref) = cert_manager.issuer_ref.as_ref() else {
                return tls_blocked(
                    ctx,
                    tenant,
                    config,
                    Reason::CertManagerIssuerNotFound,
                    format!(
                        "spec.tls certificate '{}' requires certManager.issuerRef when manageCertificate=true",
                        entry.name
                    ),
                )
                .await;
            };
            let certificate_name = certificate_name(tenant, &entry);
            desired_managed_certificate_names.insert(certificate_name.clone());

            if let Err(failure) =
                validate_managed_certificate_san_config(&san_budget, config, &entry)
            {
                return tls_validation_blocked(ctx, tenant, config, failure).await;
            }

            if let Err(error) = ensure_cert_manager_issuer(ctx, namespace, issuer_ref).await {
                return cert_manager_prerequisite_failed(
                    ctx,
                    tenant,
                    config,
                    issuer_prerequisite(issuer_ref),
                    error,
                    format!(
                        "cert-manager {} '{}' was not found",
                        issuer_ref.kind, issuer_ref.name
                    ),
                )
                .await;
            }

            let desired_certificate = build_cert_manager_certificate_with_mtls(
                &san_budget,
                cert_manager,
                &entry.hosts,
                include_generated_dns_names(&entry),
                entry.default && config.is_mtls_enabled(),
                CertManagerCertificateNames {
                    secret: &secret_name,
                    certificate: &certificate_name,
                },
            );
            if let Err(failure) =
                san_budget::validate_certificate_object(&desired_certificate, &certificate_name)
            {
                return tls_validation_blocked(ctx, tenant, config, failure).await;
            }
            let observed_certificate = match apply_cert_manager_certificate(
                ctx,
                namespace,
                &certificate_name,
                &desired_certificate,
            )
            .await
            {
                Ok(certificate) => certificate,
                Err(error) if context::is_kube_not_found(&error) => {
                    return tls_blocked(
                        ctx,
                        tenant,
                        config,
                        Reason::CertManagerCrdMissing,
                        format!(
                            "cert-manager Certificate API was not found while applying '{}'",
                            certificate_name
                        ),
                    )
                    .await;
                }
                Err(error) => {
                    return tls_blocked(
                        ctx,
                        tenant,
                        config,
                        Reason::CertManagerCertificateApplyFailed,
                        format!(
                            "failed to apply cert-manager Certificate '{}': {}",
                            certificate_name,
                            sanitize_status_message(&error.to_string())
                        ),
                    )
                    .await;
                }
            };
            let observation = observe_cert_manager_certificate(&observed_certificate);
            certificate_ref = Some(observation.status_ref());
            if !observation.ready {
                return tls_pending_with_certificate_ref(
                    ctx,
                    tenant,
                    config,
                    Reason::CertManagerCertificateNotReady,
                    certificate_not_ready_message(&certificate_name, &observation),
                    certificate_ref.clone(),
                )
                .await;
            }
        }

        let secret = get_server_secret_or_tls_error(
            ctx,
            tenant,
            config,
            namespace,
            &secret_name,
            cert_manager.manage_certificate,
            certificate_ref.clone(),
        )
        .await?;

        if let Err(failure) = validate_tls_secret_type(
            &secret,
            &secret_name,
            cert_manager
                .secret_type
                .as_deref()
                .filter(|secret_type| !secret_type.is_empty()),
        ) {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }

        let cert_bytes = require_secret_key(
            ctx,
            tenant,
            config,
            &secret,
            &secret_name,
            TLS_CERT_KEY,
            Reason::CertificateSecretMissingKey,
        )
        .await?;
        if let Err(failure) = runtime_budget.charge_secret_material(cert_bytes.len()) {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }
        let key_bytes = match require_secret_key_bytes(
            &secret,
            &secret_name,
            TLS_KEY_KEY,
            Reason::CertificateSecretMissingKey,
        ) {
            Ok(bytes) => bytes,
            Err(failure) => return tls_validation_blocked(ctx, tenant, config, failure).await,
        };
        if let Err(failure) = runtime_budget.charge_secret_material(key_bytes.len()) {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }

        let ca_bytes = entry
            .default
            .then(|| secret_bytes(&secret, CA_CERT_KEY))
            .flatten()
            .map(ToOwned::to_owned);
        if let Some(bytes) = ca_bytes.as_deref()
            && let Err(failure) = runtime_budget.charge_secret_material(bytes.len())
        {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }
        let secret_resource_version = secret.metadata.resource_version.clone();

        let san_dns_names = san_validation_dns_names(&san_budget, config, &entry);
        if let Err(failure) = validate_configured_tls_secret_san_match(
            config,
            &secret_name,
            &cert_bytes,
            &san_dns_names,
            &mut runtime_budget,
        ) {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }
        if entry.default
            && !config.require_san_match
            && let Some(name) = management_tls_dns_name(&san_budget)
            && let Err(failure) = validate_tls_secret_san_match_with_budget(
                &secret_name,
                &cert_bytes,
                &[name],
                &mut runtime_budget,
            )
        {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }

        observed.push(ObservedTlsCertificate {
            entry,
            secret_name,
            secret_resource_version,
            cert_bytes,
            ca_bytes,
            certificate_ref,
            san_dns_names,
        });
    }

    let Some(default_certificate) = observed
        .iter()
        .find(|certificate| certificate.entry.default)
    else {
        return tls_blocked(
            ctx,
            tenant,
            config,
            Reason::CertificateInvalid,
            "spec.tls.certificates must contain exactly one default=true certificate".to_string(),
        )
        .await;
    };

    let ca_trust = config.ca_trust();
    let trust_system_ca = ca_trust.trust_system_ca || ca_trust.source == CaTrustSource::SystemCa;
    let mut server_ca_key = None;
    let mut explicit_ca = None;
    let mut explicit_ca_secret = None;
    let mut explicit_ca_bytes: Option<Vec<u8>> = None;

    match ca_trust.source {
        CaTrustSource::CertificateSecretCa => match certificate_ca_material(
            default_certificate.ca_bytes.as_deref(),
            &default_certificate.secret_name,
            config.is_internode_https_enabled(),
            trust_system_ca,
            &mut runtime_budget,
        ) {
            Ok(Some(material)) => {
                server_ca_key = Some(material.key);
                explicit_ca_bytes = Some(material.bytes);
            }
            Ok(None) => {}
            Err(failure) => return tls_validation_blocked(ctx, tenant, config, failure).await,
        },
        CaTrustSource::SecretRef => {
            let Some(ca_secret_ref) = ca_trust.ca_secret_ref.clone() else {
                return tls_blocked(
                    ctx,
                    tenant,
                    config,
                    Reason::CaBundleMissing,
                    "spec.tls.caTrust.caSecretRef or the default certificate certManager.caTrust.caSecretRef is required when caTrust.source=SecretRef".to_string(),
                )
                .await;
            };
            let ca_secret = get_secret_or_tls_blocked(
                ctx,
                tenant,
                config,
                namespace,
                &ca_secret_ref.name,
                Reason::CaBundleMissing,
                format!("CA Secret '{}' was not found", ca_secret_ref.name),
            )
            .await?;
            let ca_bytes = require_secret_key(
                ctx,
                tenant,
                config,
                &ca_secret,
                &ca_secret_ref.name,
                &ca_secret_ref.key,
                Reason::CaBundleMissing,
            )
            .await?;
            if let Err(failure) = runtime_budget.charge_secret_material(ca_bytes.len()) {
                return tls_validation_blocked(ctx, tenant, config, failure).await;
            }
            if let Err(failure) = validate_ca_bundle_bytes(
                &ca_secret_ref.name,
                &ca_secret_ref.key,
                ca_bytes.as_slice(),
                &mut runtime_budget,
            ) {
                return tls_validation_blocked(ctx, tenant, config, failure).await;
            }
            explicit_ca_bytes = Some(ca_bytes);
            explicit_ca = Some(ca_secret_ref);
            explicit_ca_secret = Some(ca_secret);
        }
        CaTrustSource::SystemCa => {}
    }

    let mut client_ca = None;
    let mut client_ca_secret = None;
    let mut client_ca_bytes: Option<Vec<u8>> = None;
    if let Some(client_ca_secret_ref) = ca_trust.client_ca_secret_ref.clone() {
        let ca_secret = get_secret_or_tls_blocked(
            ctx,
            tenant,
            config,
            namespace,
            &client_ca_secret_ref.name,
            Reason::CaBundleMissing,
            format!(
                "Client CA Secret '{}' was not found",
                client_ca_secret_ref.name
            ),
        )
        .await?;
        let bytes = require_secret_key(
            ctx,
            tenant,
            config,
            &ca_secret,
            &client_ca_secret_ref.name,
            &client_ca_secret_ref.key,
            Reason::CaBundleMissing,
        )
        .await?;
        if let Err(failure) = runtime_budget.charge_secret_material(bytes.len()) {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }
        if let Err(failure) = validate_ca_bundle_bytes(
            &client_ca_secret_ref.name,
            &client_ca_secret_ref.key,
            bytes.as_slice(),
            &mut runtime_budget,
        ) {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }
        if let Err(failure) = validate_default_certificate_client_auth(
            &default_certificate.secret_name,
            &default_certificate.cert_bytes,
            &client_ca_secret_ref.name,
            &client_ca_secret_ref.key,
            bytes.as_slice(),
            !config.require_san_match,
            &mut runtime_budget,
        ) {
            return tls_validation_blocked(ctx, tenant, config, failure).await;
        }
        client_ca_bytes = Some(bytes);
        client_ca = Some(client_ca_secret_ref);
        client_ca_secret = Some(ca_secret);
    }

    if let Err(error) = cleanup_stale_cert_manager_certificates(
        ctx,
        tenant,
        namespace,
        &desired_managed_certificate_names,
    )
    .await
    {
        return tls_blocked(
            ctx,
            tenant,
            config,
            Reason::CertManagerCertificateApplyFailed,
            format!(
                "failed to clean up stale cert-manager Certificates: {}",
                sanitize_status_message(&error.to_string())
            ),
        )
        .await;
    }

    let hash = tls_hash(
        config,
        &observed,
        explicit_ca.as_ref(),
        explicit_ca_bytes.as_deref(),
        client_ca.as_ref(),
        client_ca_bytes.as_deref(),
        trust_system_ca,
    );
    let status = cert_manager_tls_status(
        config,
        &observed,
        explicit_ca.as_ref().zip(explicit_ca_secret.as_ref()),
        client_ca.as_ref().zip(client_ca_secret.as_ref()),
        &hash,
    );
    if let Err(failure) = san_budget::validate_tenant_tls_status(tenant, &status) {
        return tls_validation_blocked(ctx, tenant, config, failure).await;
    }
    let server_certificates = observed
        .iter()
        .map(|certificate| TlsServerCertificateMount {
            secret_name: certificate.secret_name.clone(),
            domains: rustfs_certificate_domains(certificate),
            ca_key: certificate
                .entry
                .default
                .then(|| server_ca_key.clone())
                .flatten(),
        })
        .collect();

    Ok(TlsPlan::rollout_certificates(
        config.mount_path.clone(),
        hash,
        server_certificates,
        explicit_ca,
        client_ca,
        config.is_internode_https_enabled(),
        trust_system_ca,
        ca_trust.trust_leaf_certificate_as_ca,
        Some(status),
    ))
}

async fn get_server_secret_or_tls_error(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    namespace: &str,
    secret_name: &str,
    managed_certificate: bool,
    certificate_ref: Option<CertificateObjectRef>,
) -> Result<Secret, Error> {
    match ctx.get::<Secret>(secret_name, namespace).await {
        Ok(secret) => Ok(secret),
        Err(error) if context::is_kube_not_found(&error) => {
            let reason = secret_missing_reason(managed_certificate);
            let message = if managed_certificate {
                format!(
                    "TLS Secret '{}' has not been created by cert-manager yet",
                    secret_name
                )
            } else {
                format!("TLS Secret '{}' was not found", secret_name)
            };
            if managed_certificate {
                tls_pending_with_certificate_ref(
                    ctx,
                    tenant,
                    config,
                    reason,
                    message,
                    certificate_ref,
                )
                .await
            } else {
                tls_blocked(ctx, tenant, config, reason, message).await
            }
        }
        Err(error) => {
            let status_error = StatusError::from_context_error(&error);
            patch_status_error(ctx, tenant, &status_error).await;
            Err(error.into())
        }
    }
}

fn certificate_entries(
    config: &TlsConfig,
) -> Result<Vec<TlsCertificateEntry>, TlsValidationFailure> {
    let entries = if config.certificates.is_empty() {
        let Some(cert_manager) = config.cert_manager.clone() else {
            return Err(TlsValidationFailure {
                reason: Reason::CertificateSecretNotFound,
                message: "spec.tls.certManager.secretName or spec.tls.certificates is required for certManager TLS mode".to_string(),
            });
        };
        vec![TlsCertificateEntry {
            name: "default".to_string(),
            default: true,
            hosts: Vec::new(),
            cert_manager,
            legacy: true,
        }]
    } else {
        config.certificates.iter().map(certificate_entry).collect()
    };

    validate_certificate_entries(entries, config.is_mtls_enabled())
}

fn certificate_entry(config: &TlsCertificateConfig) -> TlsCertificateEntry {
    TlsCertificateEntry {
        name: config.name.clone(),
        default: config.default,
        hosts: config.hosts.clone(),
        cert_manager: config.cert_manager.clone(),
        legacy: false,
    }
}

fn validate_certificate_entries(
    entries: Vec<TlsCertificateEntry>,
    mtls_enabled: bool,
) -> Result<Vec<TlsCertificateEntry>, TlsValidationFailure> {
    if entries.is_empty() {
        return Err(TlsValidationFailure {
            reason: Reason::CertificateSecretNotFound,
            message: "spec.tls.certificates must contain at least one certificate".to_string(),
        });
    }

    let mut names = BTreeSet::new();
    let mut hosts = BTreeSet::new();
    let mut default_count = 0;
    for entry in &entries {
        validate_certificate_entry_name(&entry.name)?;
        if !names.insert(entry.name.clone()) {
            return Err(TlsValidationFailure {
                reason: Reason::CertificateInvalid,
                message: format!(
                    "spec.tls.certificates contains duplicate name '{}'",
                    entry.name
                ),
            });
        }
        if entry.default {
            default_count += 1;
            if mtls_enabled
                && !entry.cert_manager.usages.is_empty()
                && !entry
                    .cert_manager
                    .usages
                    .iter()
                    .any(|usage| usage.eq_ignore_ascii_case("client auth"))
            {
                return Err(TlsValidationFailure {
                    reason: Reason::CertificateInvalid,
                    message: format!(
                        "spec.tls certificate '{}' must include 'client auth' in certManager.usages when mTLS is enabled",
                        entry.name
                    ),
                });
            }
        } else if entry.hosts.is_empty() {
            return Err(TlsValidationFailure {
                reason: Reason::CertificateInvalid,
                message: format!(
                    "spec.tls certificate '{}' must set hosts unless default=true",
                    entry.name
                ),
            });
        }
        if !entry.default && entry.cert_manager.ca_trust.is_some() {
            return Err(TlsValidationFailure {
                reason: Reason::CertificateInvalid,
                message: format!(
                    "spec.tls certificate '{}' must not set certManager.caTrust; CA trust is process-wide and must be configured with spec.tls.caTrust or the default certificate",
                    entry.name
                ),
            });
        }
        for host in &entry.hosts {
            validate_rustfs_sni_host(host)?;
            if !hosts.insert(host.clone()) {
                return Err(TlsValidationFailure {
                    reason: Reason::CertificateInvalid,
                    message: format!("spec.tls.certificates contains duplicate host '{}'", host),
                });
            }
        }
    }

    if default_count != 1 {
        return Err(TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: "spec.tls.certificates must contain exactly one default=true certificate"
                .to_string(),
        });
    }

    Ok(entries)
}

fn validate_certificate_entry_name(name: &str) -> Result<(), TlsValidationFailure> {
    let valid = !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric);
    if valid {
        return Ok(());
    }
    Err(TlsValidationFailure {
        reason: Reason::CertificateInvalid,
        message: format!(
            "spec.tls certificate name '{}' must be a DNS label (lowercase alphanumeric or '-', 1-63 chars)",
            name
        ),
    })
}

fn validate_rustfs_sni_host(host: &str) -> Result<(), TlsValidationFailure> {
    let valid_path = !host.is_empty()
        && host != "."
        && host != ".."
        && !host.starts_with('.')
        && !host.contains('/')
        && !host.contains('\\')
        && !host.contains('*');
    if valid_path && DnsName::try_from(host).is_ok() {
        return Ok(());
    }
    Err(TlsValidationFailure {
        reason: Reason::CertificateInvalid,
        message: format!(
            "spec.tls certificate host '{}' must be a concrete DNS name usable as a RustFS SNI directory",
            host
        ),
    })
}

async fn ensure_cert_manager_certificate_crd(ctx: &Context) -> Result<(), context::Error> {
    let api: Api<CustomResourceDefinition> = Api::all(ctx.client.clone());
    api.get(CERT_MANAGER_CERTIFICATE_CRD)
        .await
        .map(|_| ())
        .map_err(|source| context::Error::Kube { source })
}

async fn ensure_cert_manager_issuer(
    ctx: &Context,
    namespace: &str,
    issuer_ref: &CertManagerIssuerRef,
) -> Result<(), context::Error> {
    let resource = issuer_api_resource(issuer_ref);
    if issuer_is_cluster_scoped(issuer_ref) {
        let api: Api<DynamicObject> = Api::all_with(ctx.client.clone(), &resource);
        api.get(&issuer_ref.name)
            .await
            .map(|_| ())
            .map_err(|source| context::Error::Kube { source })
    } else {
        let api: Api<DynamicObject> =
            Api::namespaced_with(ctx.client.clone(), namespace, &resource);
        api.get(&issuer_ref.name)
            .await
            .map(|_| ())
            .map_err(|source| context::Error::Kube { source })
    }
}

async fn apply_cert_manager_certificate(
    ctx: &Context,
    namespace: &str,
    certificate_name: &str,
    certificate: &DynamicObject,
) -> Result<DynamicObject, context::Error> {
    let resource = certificate_api_resource();
    let api: Api<DynamicObject> = Api::namespaced_with(ctx.client.clone(), namespace, &resource);
    api.patch(
        certificate_name,
        &PatchParams::apply("rustfs-operator"),
        &Patch::Apply(certificate),
    )
    .await
    .map_err(|source| context::Error::Kube { source })
}

async fn cleanup_stale_cert_manager_certificates(
    ctx: &Context,
    tenant: &Tenant,
    namespace: &str,
    desired_names: &BTreeSet<String>,
) -> Result<(), context::Error> {
    let resource = certificate_api_resource();
    let api: Api<DynamicObject> = Api::namespaced_with(ctx.client.clone(), namespace, &resource);
    let selector = format!("rustfs.tenant={}", tenant.name());
    let certificates = match api.list(&ListParams::default().labels(&selector)).await {
        Ok(certificates) => certificates,
        Err(source) => {
            let error = context::Error::Kube { source };
            if desired_names.is_empty() && context::is_kube_not_found(&error) {
                return Ok(());
            }
            return Err(error);
        }
    };

    for name in stale_cert_manager_certificate_names(tenant, &certificates.items, desired_names) {
        if let Err(source) = api.delete(name, &DeleteParams::default()).await {
            let error = context::Error::Kube { source };
            if !context::is_kube_not_found(&error) {
                return Err(error);
            }
        }
    }

    Ok(())
}

fn stale_cert_manager_certificate_names<'a>(
    tenant: &Tenant,
    certificates: &'a [DynamicObject],
    desired_names: &BTreeSet<String>,
) -> Vec<&'a str> {
    certificates
        .iter()
        .filter_map(|certificate| {
            let name = certificate.metadata.name.as_deref()?;
            if desired_names.contains(name)
                || !cert_manager_certificate_owned_by_tenant(certificate, tenant)
            {
                return None;
            }
            Some(name)
        })
        .collect()
}

fn cert_manager_certificate_owned_by_tenant(certificate: &DynamicObject, tenant: &Tenant) -> bool {
    let tenant_uid = tenant.metadata.uid.as_deref().unwrap_or("");
    certificate
        .metadata
        .owner_references
        .as_ref()
        .is_some_and(|refs| {
            refs.iter().any(|owner| {
                owner.kind == "Tenant"
                    && owner.name == tenant.name()
                    && (tenant_uid.is_empty() || owner.uid == tenant_uid)
            })
        })
}

async fn cert_manager_prerequisite_failed<T>(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    prerequisite: CertManagerPrerequisite,
    error: context::Error,
    missing_message: String,
) -> Result<T, Error> {
    if context::is_kube_not_found(&error) {
        return tls_blocked(
            ctx,
            tenant,
            config,
            missing_cert_manager_prerequisite_reason(prerequisite),
            missing_message,
        )
        .await;
    }

    let status_error = StatusError::from_context_error(&error);
    patch_status_error(ctx, tenant, &status_error).await;
    Err(error.into())
}

struct CertManagerCertificateNames<'a> {
    secret: &'a str,
    certificate: &'a str,
}

#[cfg(test)]
fn build_cert_manager_certificate(
    san_budget: &ValidatedTlsSanBudget<'_>,
    cert_manager: &CertManagerTlsConfig,
    hosts: &[String],
    include_generated_dns_names: bool,
    names: CertManagerCertificateNames<'_>,
) -> DynamicObject {
    build_cert_manager_certificate_with_mtls(
        san_budget,
        cert_manager,
        hosts,
        include_generated_dns_names,
        false,
        names,
    )
}

fn build_cert_manager_certificate_with_mtls(
    san_budget: &ValidatedTlsSanBudget<'_>,
    cert_manager: &CertManagerTlsConfig,
    hosts: &[String],
    include_generated_dns_names: bool,
    include_client_auth: bool,
    names: CertManagerCertificateNames<'_>,
) -> DynamicObject {
    let tenant = san_budget.tenant();
    let namespace = san_budget.namespace();
    let mut spec = Map::new();
    spec.insert("secretName".to_string(), json!(names.secret));
    if let Some(issuer_ref) = cert_manager.issuer_ref.as_ref() {
        spec.insert("issuerRef".to_string(), issuer_ref_value(issuer_ref));
    }
    if let Some(common_name) = cert_manager
        .common_name
        .as_deref()
        .filter(|common_name| !common_name.is_empty())
    {
        spec.insert("commonName".to_string(), json!(common_name));
    }
    spec.insert(
        "dnsNames".to_string(),
        json!(certificate_dns_names(
            san_budget,
            cert_manager,
            hosts,
            include_generated_dns_names,
        )),
    );
    spec.insert(
        "usages".to_string(),
        json!(certificate_usages(cert_manager, include_client_auth)),
    );
    if let Some(duration) = cert_manager
        .duration
        .as_deref()
        .filter(|duration| !duration.is_empty())
    {
        spec.insert("duration".to_string(), json!(duration));
    }
    if let Some(renew_before) = cert_manager
        .renew_before
        .as_deref()
        .filter(|renew_before| !renew_before.is_empty())
    {
        spec.insert("renewBefore".to_string(), json!(renew_before));
    }
    if let Some(private_key) = cert_manager.private_key.as_ref() {
        spec.insert("privateKey".to_string(), json!(private_key));
    }
    let mut secret_labels = tenant.common_labels();
    secret_labels.remove(RUSTFS_TENANT_LABEL);
    spec.insert(
        "secretTemplate".to_string(),
        json!({ "labels": secret_labels }),
    );

    let resource = certificate_api_resource();
    let mut certificate = DynamicObject::new(names.certificate, &resource)
        .within(namespace)
        .data(json!({ "spec": Value::Object(spec) }));
    certificate.metadata.labels = Some(tenant.common_labels());
    certificate.metadata.owner_references = Some(vec![tenant.new_owner_ref()]);
    certificate
}

fn observe_cert_manager_certificate(
    certificate: &DynamicObject,
) -> CertManagerCertificateObservation {
    let ready_condition = certificate
        .data
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .and_then(|conditions| {
            conditions.iter().find(|condition| {
                condition
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|type_| type_ == "Ready")
            })
        });
    let observed_generation = ready_condition
        .and_then(|condition| condition.get("observedGeneration"))
        .and_then(Value::as_i64)
        .or_else(|| {
            certificate
                .data
                .pointer("/status/observedGeneration")
                .and_then(Value::as_i64)
        });
    let condition_ready = ready_condition
        .and_then(|condition| condition.get("status"))
        .and_then(Value::as_str)
        .is_some_and(|status| status == "True");
    let generation_current =
        observed_generation_matches(certificate.metadata.generation, observed_generation);
    let ready = condition_ready && generation_current;
    let reason = if condition_ready && !generation_current {
        Some(Reason::ObservedGenerationStale.as_str().to_string())
    } else {
        ready_condition
            .and_then(|condition| condition.get("reason"))
            .and_then(Value::as_str)
            .map(sanitize_status_message)
    };
    let message = if condition_ready && !generation_current {
        Some(format!(
            "Certificate observedGeneration {} is older than metadata.generation {}",
            observed_generation
                .map(|generation| generation.to_string())
                .unwrap_or_else(|| "<missing>".to_string()),
            certificate
                .metadata
                .generation
                .map(|generation| generation.to_string())
                .unwrap_or_else(|| "<missing>".to_string())
        ))
    } else {
        ready_condition
            .and_then(|condition| condition.get("message"))
            .and_then(Value::as_str)
            .map(sanitize_status_message)
    };

    CertManagerCertificateObservation {
        name: certificate
            .metadata
            .name
            .clone()
            .unwrap_or_else(|| "<unknown>".to_string()),
        observed_generation,
        ready,
        reason,
        message,
    }
}

fn certificate_not_ready_message(
    certificate_name: &str,
    observation: &CertManagerCertificateObservation,
) -> String {
    let detail = observation
        .message
        .as_deref()
        .or(observation.reason.as_deref())
        .unwrap_or("Ready condition is not True");
    format!(
        "cert-manager Certificate '{}' is not Ready: {}",
        certificate_name, detail
    )
}

fn observed_generation_matches(generation: Option<i64>, observed_generation: Option<i64>) -> bool {
    match (generation, observed_generation) {
        (Some(generation), Some(observed_generation)) => observed_generation >= generation,
        (Some(_), None) => false,
        _ => true,
    }
}

#[cfg(test)]
fn tls_reason_for_certificate_observation(
    observation: &CertManagerCertificateObservation,
) -> Reason {
    if observation.ready {
        Reason::TlsConfigured
    } else {
        Reason::CertManagerCertificateNotReady
    }
}

fn secret_missing_reason(managed_certificate: bool) -> Reason {
    if managed_certificate {
        Reason::CertificateSecretPending
    } else {
        Reason::CertificateSecretNotFound
    }
}

fn missing_cert_manager_prerequisite_reason(prerequisite: CertManagerPrerequisite) -> Reason {
    match prerequisite {
        CertManagerPrerequisite::CertificateCrd => Reason::CertManagerCrdMissing,
        CertManagerPrerequisite::Issuer | CertManagerPrerequisite::ClusterIssuer => {
            Reason::CertManagerIssuerNotFound
        }
    }
}

fn certificate_name(tenant: &Tenant, entry: &TlsCertificateEntry) -> String {
    entry
        .cert_manager
        .certificate_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if entry.legacy {
                format!("{}-server-tls", tenant.name())
            } else {
                format!("{}-{}-tls", tenant.name(), entry.name)
            }
        })
}

fn issuer_ref_value(issuer_ref: &CertManagerIssuerRef) -> Value {
    json!({
        "group": if issuer_ref.group.is_empty() { CERT_MANAGER_GROUP } else { issuer_ref.group.as_str() },
        "kind": if issuer_ref.kind.is_empty() { CERT_MANAGER_ISSUER_KIND } else { issuer_ref.kind.as_str() },
        "name": issuer_ref.name,
    })
}

fn certificate_dns_names(
    san_budget: &ValidatedTlsSanBudget<'_>,
    cert_manager: &CertManagerTlsConfig,
    hosts: &[String],
    include_generated_dns_names: bool,
) -> Vec<String> {
    let mut names = BTreeSet::new();
    names.extend(hosts.iter().filter(|name| !name.is_empty()).cloned());
    names.extend(
        cert_manager
            .dns_names
            .iter()
            .filter(|name| !name.is_empty())
            .cloned(),
    );
    if include_generated_dns_names {
        names.extend(generated_dns_names(san_budget));
    }
    names.into_iter().collect()
}

fn include_generated_dns_names(entry: &TlsCertificateEntry) -> bool {
    entry
        .cert_manager
        .include_generated_dns_names
        .unwrap_or(entry.default || entry.legacy)
}

mod san_budget {
    use super::*;

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    struct SanListEstimate {
        names: u64,
        encoded_item_bytes: u64,
    }

    impl SanListEstimate {
        fn add_name(&mut self, name: &str) -> Result<(), TlsValidationFailure> {
            let encoded = serde_json::to_string(name).map_err(|_| overflow_failure())?;
            self.names = checked_add(self.names, 1)?;
            self.encoded_item_bytes = checked_add(
                self.encoded_item_bytes,
                checked_add(to_u64(encoded.len())?, 1)?,
            )?;
            Ok(())
        }

        fn add_ascii_batch(
            &mut self,
            count: u64,
            total_name_bytes: u64,
        ) -> Result<(), TlsValidationFailure> {
            self.names = checked_add(self.names, count)?;
            let quotes_and_commas = checked_multiply(count, 3)?;
            self.encoded_item_bytes = checked_add(
                self.encoded_item_bytes,
                checked_add(total_name_bytes, quotes_and_commas)?,
            )?;
            Ok(())
        }

        fn merge(&mut self, other: Self) -> Result<(), TlsValidationFailure> {
            self.names = checked_add(self.names, other.names)?;
            self.encoded_item_bytes =
                checked_add(self.encoded_item_bytes, other.encoded_item_bytes)?;
            Ok(())
        }

        fn array_bytes(self) -> Result<u64, TlsValidationFailure> {
            checked_add(self.encoded_item_bytes, 2)
        }
    }

    /// Proof that every `servers`-driven SAN expansion for this Tenant, namespace, and cluster
    /// domain fits the Certificate, status, allocation, and comparison budgets. The private proof
    /// field prevents callers outside this module from constructing a token without validation.
    #[derive(Debug)]
    pub(super) struct ValidatedTlsSanBudget<'a> {
        tenant: &'a Tenant,
        namespace: &'a str,
        cluster_domain: &'a str,
        _proof: Proof,
    }

    #[derive(Debug)]
    struct Proof;

    impl<'a> ValidatedTlsSanBudget<'a> {
        pub(super) fn tenant(&self) -> &'a Tenant {
            self.tenant
        }

        pub(super) fn namespace(&self) -> &'a str {
            self.namespace
        }

        pub(super) fn cluster_domain(&self) -> &'a str {
            self.cluster_domain
        }
    }

    pub(super) fn validate<'a>(
        tenant: &'a Tenant,
        namespace: &'a str,
        cluster_domain: &'a str,
        config: &TlsConfig,
        entries: &[TlsCertificateEntry],
    ) -> Result<ValidatedTlsSanBudget<'a>, TlsValidationFailure> {
        if config.mode != TlsMode::CertManager {
            return Ok(token(tenant, namespace, cluster_domain));
        }
        let entry_count = to_u64(entries.len())?;
        if entry_count > MAX_TLS_CERTIFICATE_ENTRIES {
            return Err(budget_failure(format!(
                "spec.tls contains {entry_count} certificate entries, exceeding the reconcile-wide limit of {MAX_TLS_CERTIFICATE_ENTRIES}"
            )));
        }

        let generated = generated_names_estimate(tenant, namespace, cluster_domain)?;
        let required = required_names_estimate(tenant, namespace, cluster_domain)?;
        let mut status_bytes = 0_u64;
        let mut status_name_copies = 0_u64;
        let mut coverage_lookups = 0_u64;

        for entry in entries {
            let custom = custom_names_estimate(entry)?;
            let status_hosts = status_hosts_estimate(entry)?;
            let include_generated = include_generated_dns_names(entry);

            if entry.cert_manager.manage_certificate {
                let mut certificate = custom;
                if include_generated {
                    certificate.merge(generated)?;
                }
                validate_list(
                    &format!("cert-manager Certificate '{}' dnsNames", entry.name),
                    certificate,
                    MAX_CERTIFICATE_SAN_BYTES,
                )?;
            }

            let mut status = custom;
            if config.is_internode_https_enabled() && entry.default {
                status.merge(required)?;
            } else if include_generated {
                status.merge(generated)?;
            }
            if entry.default
                && (config.is_internode_https_enabled() || !include_generated)
                && tenant.spec.uses_management_endpoint()
            {
                status.add_name(&tenant.management_service_fqdn(namespace, cluster_domain))?;
            }
            validate_list(
                &format!("TLS status for certificate '{}'", entry.name),
                status,
                MAX_TLS_STATUS_SAN_BYTES,
            )?;
            add_status_copy(&mut status_bytes, &mut status_name_copies, status)?;
            // certificates[].hosts is serialized independently from certificates[].dnsNames.
            // Hosts are also part of dnsNames, so both copies must be charged to the status budget.
            add_status_copy(&mut status_bytes, &mut status_name_copies, status_hosts)?;
            if entry.default {
                // The default certificate SAN list is retained both in certificates[] and in the
                // compatibility top-level status.dnsNames field.
                add_status_copy(&mut status_bytes, &mut status_name_copies, status)?;
            }

            if entry.cert_manager.manage_certificate
                && entry.default
                && !include_generated
                && (config.is_internode_https_enabled() || tenant.spec.uses_management_endpoint())
            {
                coverage_lookups = checked_add(coverage_lookups, custom.names)?;
                if config.is_internode_https_enabled() {
                    coverage_lookups = checked_add(coverage_lookups, required.names)?;
                }
                if tenant.spec.uses_management_endpoint() {
                    coverage_lookups = checked_add(coverage_lookups, 1)?;
                }
            }
            if config.require_san_match {
                coverage_lookups = checked_add(coverage_lookups, status.names)?;
            }
        }

        if status_bytes > MAX_TLS_STATUS_SAN_BYTES {
            return Err(budget_failure(format!(
                "spec.tls would serialize at least {status_bytes} bytes of DNS SAN lists into Tenant status, exceeding the {MAX_TLS_STATUS_SAN_BYTES}-byte TLS status budget derived from etcd's {ETCD_DEFAULT_MAX_REQUEST_BYTES}-byte request limit"
            )));
        }
        if status_name_copies > MAX_TLS_STATUS_SAN_NAME_COPIES {
            return Err(budget_failure(format!(
                "spec.tls would retain {status_name_copies} DNS SAN name copies in Tenant status, exceeding the allocation budget of {MAX_TLS_STATUS_SAN_NAME_COPIES}"
            )));
        }
        if coverage_lookups > MAX_TLS_SAN_COVERAGE_LOOKUPS {
            return Err(budget_failure(format!(
                "spec.tls requires {coverage_lookups} DNS SAN coverage operations, exceeding the comparison budget of {MAX_TLS_SAN_COVERAGE_LOOKUPS}"
            )));
        }
        validate_projected_tenant_status_size(tenant, config, entry_count, status_bytes)?;

        Ok(token(tenant, namespace, cluster_domain))
    }

    pub(super) fn validate_certificate_object(
        certificate: &DynamicObject,
        name: &str,
    ) -> Result<(), TlsValidationFailure> {
        validate_complete_object_size(certificate, &format!("cert-manager Certificate '{name}'"))
    }

    pub(super) fn validate_tenant_tls_status(
        tenant: &Tenant,
        tls_status: &TlsCertificateStatus,
    ) -> Result<(), TlsValidationFailure> {
        let mut candidate = tenant.clone();
        let status = candidate.status.get_or_insert_default();
        status.certificates.tls = Some(tls_status.clone());
        validate_complete_object_size(&candidate, "Tenant with reconciled TLS status")
    }

    fn token<'a>(
        tenant: &'a Tenant,
        namespace: &'a str,
        cluster_domain: &'a str,
    ) -> ValidatedTlsSanBudget<'a> {
        ValidatedTlsSanBudget {
            tenant,
            namespace,
            cluster_domain,
            _proof: Proof,
        }
    }

    fn validate_list(
        label: &str,
        estimate: SanListEstimate,
        max_bytes: u64,
    ) -> Result<(), TlsValidationFailure> {
        if estimate.names > MAX_TLS_SAN_NAMES_PER_LIST {
            return Err(budget_failure(format!(
                "{label} would contain {} names, exceeding the per-list allocation budget of {MAX_TLS_SAN_NAMES_PER_LIST}",
                estimate.names
            )));
        }
        let bytes = estimate.array_bytes()?;
        if bytes > max_bytes {
            return Err(budget_failure(format!(
                "{label} would serialize to at least {bytes} bytes, exceeding its {max_bytes}-byte budget derived from etcd's {ETCD_DEFAULT_MAX_REQUEST_BYTES}-byte request limit"
            )));
        }
        Ok(())
    }

    fn add_status_copy(
        total_bytes: &mut u64,
        total_names: &mut u64,
        estimate: SanListEstimate,
    ) -> Result<(), TlsValidationFailure> {
        if estimate.names == 0 {
            return Ok(());
        }
        *total_bytes = checked_add(
            *total_bytes,
            checked_add(
                estimate.array_bytes()?,
                STATUS_DNS_NAMES_FIELD_OVERHEAD_BYTES,
            )?,
        )?;
        *total_names = checked_add(*total_names, estimate.names)?;
        Ok(())
    }

    fn validate_projected_tenant_status_size(
        tenant: &Tenant,
        config: &TlsConfig,
        entry_count: u64,
        status_san_bytes: u64,
    ) -> Result<(), TlsValidationFailure> {
        let mut tenant_without_tls = tenant.clone();
        if let Some(status) = tenant_without_tls.status.as_mut() {
            status.certificates.tls = None;
        }
        let base_bytes = serialized_len(&tenant_without_tls)?;
        let config_bytes = serialized_len(config)?;
        // The ready status repeats only a subset of TLS config, but charge two complete config
        // copies so arbitrary user strings are never hidden behind a fixed "rest of object"
        // allowance. Per-certificate and fixed allowances cover observed resourceVersions,
        // Certificate condition metadata, timestamps, hashes, JSON field names, and future small
        // status additions. The protocol margin is checked separately for the complete object.
        let repeated_config_bytes = checked_multiply(config_bytes, 2)?;
        let certificate_metadata_bytes =
            checked_multiply(entry_count, TLS_STATUS_PER_CERTIFICATE_ESTIMATE_BYTES)?;
        let projected_status_bytes = checked_add(
            checked_add(status_san_bytes, repeated_config_bytes)?,
            checked_add(TLS_STATUS_FIXED_ESTIMATE_BYTES, certificate_metadata_bytes)?,
        )?;
        let projected_object_bytes = checked_add(base_bytes, projected_status_bytes)?;
        validate_object_bytes(projected_object_bytes, "Tenant with projected TLS status")
    }

    fn validate_complete_object_size<T: serde::Serialize>(
        value: &T,
        label: &str,
    ) -> Result<(), TlsValidationFailure> {
        validate_object_bytes(serialized_len(value)?, label)
    }

    fn serialized_len<T: serde::Serialize>(value: &T) -> Result<u64, TlsValidationFailure> {
        let bytes = serde_json::to_vec(value).map_err(|error| {
            budget_failure(format!(
                "failed to serialize Kubernetes object while calculating the TLS resource budget: {error}"
            ))
        })?;
        to_u64(bytes.len())
    }

    fn validate_object_bytes(bytes: u64, label: &str) -> Result<(), TlsValidationFailure> {
        let with_protocol_margin = checked_add(bytes, KUBERNETES_OBJECT_PROTOCOL_MARGIN_BYTES)?;
        if with_protocol_margin > ETCD_DEFAULT_MAX_REQUEST_BYTES {
            return Err(budget_failure(format!(
                "{label} would serialize to at least {bytes} JSON bytes before the {KUBERNETES_OBJECT_PROTOCOL_MARGIN_BYTES}-byte Kubernetes/etcd protocol margin, exceeding the conservative {MAX_KUBERNETES_OBJECT_JSON_BYTES}-byte object budget"
            )));
        }
        Ok(())
    }

    fn custom_names_estimate(
        entry: &TlsCertificateEntry,
    ) -> Result<SanListEstimate, TlsValidationFailure> {
        let mut estimate = SanListEstimate::default();
        for name in entry
            .hosts
            .iter()
            .chain(entry.cert_manager.dns_names.iter())
            .filter(|name| !name.is_empty())
        {
            estimate.add_name(name)?;
        }
        Ok(estimate)
    }

    fn status_hosts_estimate(
        entry: &TlsCertificateEntry,
    ) -> Result<SanListEstimate, TlsValidationFailure> {
        let mut estimate = SanListEstimate::default();
        for name in &entry.hosts {
            estimate.add_name(name)?;
        }
        Ok(estimate)
    }

    fn generated_names_estimate(
        tenant: &Tenant,
        namespace: &str,
        cluster_domain: &str,
    ) -> Result<SanListEstimate, TlsValidationFailure> {
        let tenant_name = tenant.name();
        let io_service = format!("{tenant_name}-io");
        let headless_service = tenant.headless_service_name();
        let mut estimate = SanListEstimate::default();
        for name in [
            format!("{io_service}.{namespace}.svc"),
            cluster_dns::service_fqdn(&io_service, namespace, cluster_domain),
            format!("{headless_service}.{namespace}.svc"),
            cluster_dns::service_fqdn(&headless_service, namespace, cluster_domain),
        ] {
            estimate.add_name(&name)?;
        }
        if tenant.spec.uses_management_endpoint() {
            estimate.add_name(&tenant.management_service_fqdn(namespace, cluster_domain))?;
        }
        add_pod_names(&mut estimate, tenant, namespace, cluster_domain, false)?;
        Ok(estimate)
    }

    fn required_names_estimate(
        tenant: &Tenant,
        namespace: &str,
        cluster_domain: &str,
    ) -> Result<SanListEstimate, TlsValidationFailure> {
        let headless_service = tenant.headless_service_name();
        let mut estimate = SanListEstimate::default();
        estimate.add_name(&cluster_dns::service_fqdn(
            &headless_service,
            namespace,
            cluster_domain,
        ))?;
        add_pod_names(&mut estimate, tenant, namespace, cluster_domain, true)?;
        Ok(estimate)
    }

    fn add_pod_names(
        estimate: &mut SanListEstimate,
        tenant: &Tenant,
        namespace: &str,
        cluster_domain: &str,
        skip_single_node_single_disk: bool,
    ) -> Result<(), TlsValidationFailure> {
        let tenant_name = tenant.name();
        let suffix = format!(
            ".{}.{namespace}.svc.{cluster_domain}",
            tenant.headless_service_name()
        );
        for pool in &tenant.spec.pools {
            if pool.servers <= 0 {
                return Err(budget_failure(format!(
                    "spec.tls cannot expand DNS SANs for pool '{}' with servers={}; servers must be greater than 0",
                    pool.name, pool.servers
                )));
            }
            if skip_single_node_single_disk
                && tenant.spec.pools.len() == 1
                && pool.is_single_node_single_disk()
            {
                continue;
            }

            let count = pool.servers as u64;
            let prefix = format!("{tenant_name}-{}-", pool.name);
            let fixed_name_bytes = checked_add(to_u64(prefix.len())?, to_u64(suffix.len())?)?;
            let total_name_bytes = checked_add(
                checked_multiply(count, fixed_name_bytes)?,
                ordinal_digit_sum(count)?,
            )?;
            estimate.add_ascii_batch(count, total_name_bytes)?;
        }
        Ok(())
    }

    fn ordinal_digit_sum(count: u64) -> Result<u64, TlsValidationFailure> {
        let mut remaining = count;
        let mut range = 10_u64;
        let mut digits = 1_u64;
        let mut total = 0_u64;
        while remaining > 0 {
            let in_range = remaining.min(range);
            total = checked_add(total, checked_multiply(in_range, digits)?)?;
            remaining -= in_range;
            if remaining == 0 {
                break;
            }
            // 0..=9 contains ten one-digit ordinals. Every subsequent decimal band contains
            // 9 * 10^(digits - 1) ordinals (90 two-digit, 900 three-digit, ...).
            range = if digits == 1 {
                90
            } else {
                checked_multiply(range, 10)?
            };
            digits = checked_add(digits, 1)?;
        }
        Ok(total)
    }

    fn to_u64(value: usize) -> Result<u64, TlsValidationFailure> {
        u64::try_from(value).map_err(|_| overflow_failure())
    }

    fn checked_add(left: u64, right: u64) -> Result<u64, TlsValidationFailure> {
        left.checked_add(right).ok_or_else(overflow_failure)
    }

    fn checked_multiply(left: u64, right: u64) -> Result<u64, TlsValidationFailure> {
        left.checked_mul(right).ok_or_else(overflow_failure)
    }

    fn overflow_failure() -> TlsValidationFailure {
        budget_failure(
            "spec.tls DNS SAN resource calculation overflowed before expansion".to_string(),
        )
    }

    fn budget_failure(message: String) -> TlsValidationFailure {
        TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn ordinal_digit_sum_matches_generated_ordinals() {
            assert_eq!(ordinal_digit_sum(1), Ok(1));
            assert_eq!(ordinal_digit_sum(10), Ok(10));
            assert_eq!(ordinal_digit_sum(11), Ok(12));
            assert_eq!(ordinal_digit_sum(100), Ok(190));
            assert_eq!(ordinal_digit_sum(101), Ok(193));
            assert_eq!(ordinal_digit_sum(1000), Ok(2890));
            let expected_8192 = (0_u64..8192)
                .map(|ordinal| ordinal.to_string().len() as u64)
                .sum::<u64>();
            assert_eq!(ordinal_digit_sum(8192), Ok(expected_8192));
        }

        #[test]
        fn ordinal_digit_sum_rejects_arithmetic_overflow() {
            let failure = ordinal_digit_sum(u64::MAX)
                .expect_err("unrepresentable aggregate name length must fail closed");
            assert!(failure.message.contains("overflowed before expansion"));
        }

        #[test]
        fn generated_name_estimate_conservatively_covers_serialized_output() {
            use crate::types::v1alpha1::tenant::AdminApiEndpoint;

            let mut tenant = crate::tests::create_test_tenant(None, None);
            tenant.metadata.name = Some("tenant-a".to_string());
            tenant.spec.admin_api_endpoint = Some(AdminApiEndpoint::Management);
            for servers in [101, 1000, 8192] {
                tenant.spec.pools[0].servers = servers;
                let budget = token(&tenant, "storage", cluster_dns::DEFAULT_CLUSTER_DOMAIN);
                let estimate = generated_names_estimate(
                    &tenant,
                    "storage",
                    cluster_dns::DEFAULT_CLUSTER_DOMAIN,
                )
                .expect("estimate should succeed");
                let generated = super::super::generated_dns_names(&budget);
                assert!(
                    generated
                        .iter()
                        .any(|name| name == "tenant-a-console.storage.svc.cluster.local")
                );
                let serialized = serde_json::to_vec(&generated).expect("SAN list should serialize");

                assert_eq!(estimate.names, generated.len() as u64);
                assert!(
                    estimate.array_bytes().expect("byte estimate") >= serialized.len() as u64,
                    "servers={servers} must use a conservative serialized-byte estimate"
                );
            }
        }

        #[test]
        fn projected_tenant_budget_counts_existing_non_tls_object_bytes() {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            let config = TlsConfig {
                mode: TlsMode::CertManager,
                require_san_match: false,
                ..Default::default()
            };
            tenant.spec.tls = Some(config.clone());
            let current_bytes = serde_json::to_vec(&tenant)
                .expect("Tenant should serialize")
                .len();
            let padding = MAX_KUBERNETES_OBJECT_JSON_BYTES as usize - current_bytes - 8 * 1024;
            tenant.metadata.annotations = Some(std::collections::BTreeMap::from([(
                "budget.test/padding".to_string(),
                "x".repeat(padding),
            )]));
            let entries = vec![TlsCertificateEntry {
                name: "default".to_string(),
                default: true,
                hosts: Vec::new(),
                cert_manager: CertManagerTlsConfig::default(),
                legacy: false,
            }];

            let failure = validate(
                &tenant,
                "storage",
                cluster_dns::DEFAULT_CLUSTER_DOMAIN,
                &config,
                &entries,
            )
            .expect_err("projected status must account for the existing complete Tenant object");

            assert!(failure.message.contains("projected TLS status"));
            assert!(failure.message.contains("protocol margin"));
        }

        #[test]
        fn complete_certificate_budget_counts_non_san_fields() {
            let mut certificate = DynamicObject::new(
                "tenant-a-server-tls",
                &super::super::certificate_api_resource(),
            )
            .data(json!({
                "spec": {
                    "secretName": "tenant-a-server-tls",
                    "commonName": "x".repeat(MAX_KUBERNETES_OBJECT_JSON_BYTES as usize),
                    "dnsNames": []
                }
            }));
            certificate.metadata.namespace = Some("storage".to_string());

            let failure = validate_certificate_object(&certificate, "tenant-a-server-tls")
                .expect_err("non-SAN Certificate fields must count toward the complete object");

            assert!(failure.message.contains("cert-manager Certificate"));
            assert!(failure.message.contains("object budget"));
        }

        #[test]
        fn certificate_entry_count_is_bounded_before_expansion() {
            let tenant = crate::tests::create_test_tenant(None, None);
            let config = TlsConfig {
                mode: TlsMode::CertManager,
                require_san_match: false,
                ..Default::default()
            };
            let entries = (0..=MAX_TLS_CERTIFICATE_ENTRIES)
                .map(|index| TlsCertificateEntry {
                    name: format!("certificate-{index}"),
                    default: index == 0,
                    hosts: vec![format!("host-{index}.example.com")],
                    cert_manager: CertManagerTlsConfig {
                        include_generated_dns_names: Some(false),
                        ..Default::default()
                    },
                    legacy: false,
                })
                .collect::<Vec<_>>();

            let failure = validate(
                &tenant,
                "storage",
                cluster_dns::DEFAULT_CLUSTER_DOMAIN,
                &config,
                &entries,
            )
            .expect_err("certificate entry count must be bounded before SAN expansion");

            assert!(failure.message.contains("certificate entries"));
        }

        #[test]
        fn status_budget_counts_hosts_and_all_default_dns_name_copies() {
            let entry = TlsCertificateEntry {
                name: "default".to_string(),
                default: true,
                hosts: vec!["api.example.com".to_string(), "雪.example.com".to_string()],
                cert_manager: CertManagerTlsConfig {
                    dns_names: vec!["console.example.com".to_string()],
                    ..Default::default()
                },
                legacy: false,
            };
            let status = custom_names_estimate(&entry).expect("status estimate should succeed");
            let hosts = status_hosts_estimate(&entry).expect("host estimate should succeed");
            let mut estimated_bytes = 0_u64;
            let mut estimated_names = 0_u64;
            add_status_copy(&mut estimated_bytes, &mut estimated_names, status)
                .expect("certificate dnsNames should fit");
            add_status_copy(&mut estimated_bytes, &mut estimated_names, hosts)
                .expect("certificate hosts should fit");
            add_status_copy(&mut estimated_bytes, &mut estimated_names, status)
                .expect("top-level default dnsNames should fit");

            let dns_names = entry
                .hosts
                .iter()
                .chain(entry.cert_manager.dns_names.iter())
                .cloned()
                .collect::<Vec<_>>();
            let actual_list_bytes = serde_json::to_vec(&dns_names)
                .expect("dnsNames should serialize")
                .len() as u64
                * 2
                + serde_json::to_vec(&entry.hosts)
                    .expect("hosts should serialize")
                    .len() as u64;
            let actual_name_copies = dns_names.len() as u64 * 2 + entry.hosts.len() as u64;

            assert!(estimated_bytes >= actual_list_bytes);
            assert!(estimated_names >= actual_name_copies);
        }

        #[test]
        fn byte_budgets_leave_explicit_etcd_object_margins() {
            assert_eq!(ETCD_DEFAULT_MAX_REQUEST_BYTES, 1_572_864);
            assert_eq!(KUBERNETES_OBJECT_PROTOCOL_MARGIN_BYTES, 65_536);
            assert_eq!(MAX_CERTIFICATE_SAN_BYTES, 1_507_328);
            assert_eq!(MAX_TLS_STATUS_SAN_BYTES, 524_288);
        }
    }
}

use san_budget::ValidatedTlsSanBudget;

fn validate_managed_certificate_san_config(
    san_budget: &ValidatedTlsSanBudget<'_>,
    config: &TlsConfig,
    entry: &TlsCertificateEntry,
) -> Result<(), TlsValidationFailure> {
    if !entry.default || include_generated_dns_names(entry) {
        return Ok(());
    }

    let management_name = management_tls_dns_name(san_budget);
    if !config.is_internode_https_enabled() && management_name.is_none() {
        return Ok(());
    }
    let configured_names =
        certificate_dns_names(san_budget, &entry.cert_manager, &entry.hosts, false)
            .into_iter()
            .collect::<BTreeSet<_>>();
    let configured_coverage = DnsSanCoverage::from_names(
        configured_names.iter().map(String::as_str),
        "configured TLS DNS names",
    )?;
    if let Some(name) = management_name
        && !configured_coverage.covers(&name)
    {
        return Err(TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: format!(
                "spec.tls certificate '{}' must cover management DNS name '{}' when adminApiEndpoint=management",
                entry.name, name
            ),
        });
    }
    if !config.is_internode_https_enabled() {
        return Ok(());
    }
    let generated_names = required_tls_dns_names(san_budget);
    let missing_name = generated_names
        .iter()
        .find(|name| !configured_coverage.covers(name));

    let Some(missing_name) = missing_name else {
        return Ok(());
    };

    Err(TlsValidationFailure {
        reason: Reason::CertificateInvalid,
        message: format!(
            "spec.tls certificate '{}' cannot set certManager.includeGeneratedDnsNames=false while enableInternodeHttps=true unless certManager.dnsNames or hosts explicitly cover generated peer DNS names such as '{}'",
            entry.name, missing_name
        ),
    })
}

fn san_validation_dns_names(
    san_budget: &ValidatedTlsSanBudget<'_>,
    config: &TlsConfig,
    entry: &TlsCertificateEntry,
) -> Vec<String> {
    let mut names = BTreeSet::new();
    names.extend(entry.hosts.iter().filter(|name| !name.is_empty()).cloned());
    names.extend(
        entry
            .cert_manager
            .dns_names
            .iter()
            .filter(|name| !name.is_empty())
            .cloned(),
    );
    if entry.default && config.is_internode_https_enabled() {
        names.extend(required_tls_dns_names(san_budget));
    } else if include_generated_dns_names(entry) {
        names.extend(generated_dns_names(san_budget));
    }
    if entry.default {
        names.extend(management_tls_dns_name(san_budget));
    }
    names.into_iter().collect()
}

fn management_tls_dns_name(san_budget: &ValidatedTlsSanBudget<'_>) -> Option<String> {
    let tenant = san_budget.tenant();
    tenant.spec.uses_management_endpoint().then(|| {
        tenant.management_service_fqdn(san_budget.namespace(), san_budget.cluster_domain())
    })
}

fn required_tls_dns_names(san_budget: &ValidatedTlsSanBudget<'_>) -> Vec<String> {
    let tenant = san_budget.tenant();
    let namespace = san_budget.namespace();
    let cluster_domain = san_budget.cluster_domain();
    let mut names = BTreeSet::new();
    let tenant_name = tenant.name();
    let headless_service = tenant.headless_service_name();
    names.insert(cluster_dns::service_fqdn(
        &headless_service,
        namespace,
        cluster_domain,
    ));
    for pool in &tenant.spec.pools {
        if tenant.spec.pools.len() == 1 && pool.is_single_node_single_disk() {
            continue;
        }
        for ordinal in 0..pool.servers.max(0) {
            let pod_name = format!("{tenant_name}-{}-{ordinal}", pool.name);
            names.insert(cluster_dns::pod_fqdn(
                &pod_name,
                &headless_service,
                namespace,
                cluster_domain,
            ));
        }
    }
    names.into_iter().collect()
}

fn generated_dns_names(san_budget: &ValidatedTlsSanBudget<'_>) -> Vec<String> {
    let tenant = san_budget.tenant();
    let namespace = san_budget.namespace();
    let cluster_domain = san_budget.cluster_domain();
    let mut names = BTreeSet::new();
    let tenant_name = tenant.name();
    let io_service = format!("{tenant_name}-io");
    let headless_service = tenant.headless_service_name();
    names.extend(management_tls_dns_name(san_budget));
    names.insert(format!("{io_service}.{namespace}.svc"));
    names.insert(cluster_dns::service_fqdn(
        &io_service,
        namespace,
        cluster_domain,
    ));
    names.insert(format!("{headless_service}.{namespace}.svc"));
    names.insert(cluster_dns::service_fqdn(
        &headless_service,
        namespace,
        cluster_domain,
    ));
    for pool in &tenant.spec.pools {
        for ordinal in 0..pool.servers.max(0) {
            let pod_name = format!("{tenant_name}-{}-{ordinal}", pool.name);
            names.insert(cluster_dns::pod_fqdn(
                &pod_name,
                &headless_service,
                namespace,
                cluster_domain,
            ));
        }
    }
    names.into_iter().collect()
}

#[derive(Debug)]
struct DnsSanCoverage {
    exact: BTreeSet<String>,
    wildcards: BTreeSet<String>,
}

impl DnsSanCoverage {
    fn from_names<'a>(
        names: impl IntoIterator<Item = &'a str>,
        label: &str,
    ) -> Result<Self, TlsValidationFailure> {
        let mut exact = BTreeSet::new();
        let mut wildcards = BTreeSet::new();
        let mut count = 0_u64;
        for name in names {
            count = count.checked_add(1).ok_or_else(|| TlsValidationFailure {
                reason: Reason::CertificateInvalid,
                message: format!("{label} count overflowed the TLS SAN comparison budget"),
            })?;
            if count > MAX_TLS_SAN_NAMES_PER_LIST {
                return Err(TlsValidationFailure {
                    reason: Reason::CertificateInvalid,
                    message: format!(
                        "{label} contains more than {MAX_TLS_SAN_NAMES_PER_LIST} names, exceeding the TLS SAN comparison allocation budget"
                    ),
                });
            }
            let normalized = name.to_ascii_lowercase();
            if is_dns_wildcard_pattern(&normalized) {
                wildcards.insert(normalized);
            } else {
                exact.insert(normalized);
            }
        }
        Ok(Self { exact, wildcards })
    }

    fn covers(&self, dns_name: &str) -> bool {
        let normalized = dns_name.to_ascii_lowercase();
        if is_dns_wildcard_pattern(&normalized) {
            return self.wildcards.contains(&normalized);
        }
        if self.exact.contains(&normalized) {
            return true;
        }
        let Some((_, suffix)) = normalized.split_once('.') else {
            return false;
        };
        self.wildcards.contains(&format!("*.{suffix}"))
    }
}

fn is_dns_wildcard_pattern(name: &str) -> bool {
    name.starts_with("*.")
}

fn rustfs_certificate_domains(certificate: &ObservedTlsCertificate) -> Vec<Option<String>> {
    let mut domains = Vec::new();
    if certificate.entry.default {
        domains.push(None);
    }
    domains.extend(certificate.entry.hosts.iter().cloned().map(Some));
    domains
}

fn certificate_usages(
    cert_manager: &CertManagerTlsConfig,
    include_client_auth: bool,
) -> Vec<String> {
    if cert_manager.usages.is_empty() {
        if include_client_auth {
            vec!["server auth".to_string(), "client auth".to_string()]
        } else {
            vec!["server auth".to_string()]
        }
    } else {
        cert_manager.usages.clone()
    }
}

fn issuer_prerequisite(issuer_ref: &CertManagerIssuerRef) -> CertManagerPrerequisite {
    if issuer_is_cluster_scoped(issuer_ref) {
        CertManagerPrerequisite::ClusterIssuer
    } else {
        CertManagerPrerequisite::Issuer
    }
}

fn issuer_is_cluster_scoped(issuer_ref: &CertManagerIssuerRef) -> bool {
    issuer_ref.kind == CERT_MANAGER_CLUSTER_ISSUER_KIND
}

fn certificate_api_resource() -> ApiResource {
    ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk(
            CERT_MANAGER_GROUP,
            CERT_MANAGER_VERSION,
            CERT_MANAGER_CERTIFICATE_KIND,
        ),
        CERT_MANAGER_CERTIFICATE_PLURAL,
    )
}

fn issuer_api_resource(issuer_ref: &CertManagerIssuerRef) -> ApiResource {
    if issuer_is_cluster_scoped(issuer_ref) {
        ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk(
                CERT_MANAGER_GROUP,
                CERT_MANAGER_VERSION,
                CERT_MANAGER_CLUSTER_ISSUER_KIND,
            ),
            CERT_MANAGER_CLUSTER_ISSUER_PLURAL,
        )
    } else {
        ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk(
                CERT_MANAGER_GROUP,
                CERT_MANAGER_VERSION,
                CERT_MANAGER_ISSUER_KIND,
            ),
            CERT_MANAGER_ISSUER_PLURAL,
        )
    }
}

fn sanitize_status_message(message: &str) -> String {
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let truncated = chars
        .by_ref()
        .take(STATUS_MESSAGE_LIMIT)
        .collect::<String>();
    if chars.next().is_some() {
        format!("{}...", truncated)
    } else {
        truncated
    }
}

async fn get_secret_or_tls_blocked(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    namespace: &str,
    secret_name: &str,
    missing_reason: Reason,
    missing_message: String,
) -> Result<Secret, Error> {
    match ctx.get::<Secret>(secret_name, namespace).await {
        Ok(secret) => Ok(secret),
        Err(error) if context::is_kube_not_found(&error) => {
            tls_blocked(ctx, tenant, config, missing_reason, missing_message).await
        }
        Err(error) => {
            let status_error = StatusError::from_context_error(&error);
            patch_status_error(ctx, tenant, &status_error).await;
            Err(error.into())
        }
    }
}

async fn require_secret_key(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    secret: &Secret,
    secret_name: &str,
    key: &str,
    missing_reason: Reason,
) -> Result<Vec<u8>, Error> {
    match require_secret_key_bytes(secret, secret_name, key, missing_reason) {
        Ok(bytes) => Ok(bytes.to_vec()),
        Err(failure) => tls_validation_blocked(ctx, tenant, config, failure).await,
    }
}

fn require_secret_key_bytes<'a>(
    secret: &'a Secret,
    secret_name: &str,
    key: &str,
    missing_reason: Reason,
) -> Result<&'a [u8], TlsValidationFailure> {
    secret_bytes(secret, key).ok_or_else(|| TlsValidationFailure {
        reason: missing_reason,
        message: format!(
            "TLS Secret '{}' is missing required key '{}'",
            secret_name, key
        ),
    })
}

fn validate_tls_secret_type(
    secret: &Secret,
    secret_name: &str,
    expected_type: Option<&str>,
) -> Result<(), TlsValidationFailure> {
    let actual_type = secret.type_.as_deref().unwrap_or("");
    if let Some(expected_type) = expected_type {
        if actual_type == expected_type {
            return Ok(());
        }
        return Err(TlsValidationFailure {
            reason: Reason::CertificateSecretInvalidType,
            message: format!(
                "TLS Secret '{}' has type '{}', expected '{}'",
                secret_name, actual_type, expected_type
            ),
        });
    }

    if supported_tls_secret_type(actual_type) {
        return Ok(());
    }

    Err(TlsValidationFailure {
        reason: Reason::CertificateSecretInvalidType,
        message: format!(
            "TLS Secret '{}' has type '{}', expected one of: {}, {}, {}",
            secret_name,
            actual_type,
            KUBERNETES_TLS_SECRET_TYPE,
            CERT_MANAGER_V1_SECRET_TYPE,
            CERT_MANAGER_V1ALPHA2_SECRET_TYPE
        ),
    })
}

fn supported_tls_secret_type(secret_type: &str) -> bool {
    matches!(
        secret_type,
        KUBERNETES_TLS_SECRET_TYPE
            | CERT_MANAGER_V1_SECRET_TYPE
            | CERT_MANAGER_V1ALPHA2_SECRET_TYPE
    )
}

fn validate_tls_secret_san_match_with_budget(
    secret_name: &str,
    cert_bytes: &[u8],
    expected_dns_names: &[String],
    runtime_budget: &mut TlsCertificateRuntimeBudget,
) -> Result<(), TlsValidationFailure> {
    if expected_dns_names.is_empty() {
        return Ok(());
    }
    if expected_dns_names.len() as u64 > MAX_TLS_SAN_COVERAGE_LOOKUPS {
        return Err(TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: format!(
                "TLS SAN validation requires {} DNS name lookups, exceeding the comparison budget of {MAX_TLS_SAN_COVERAGE_LOOKUPS}",
                expected_dns_names.len()
            ),
        });
    }

    let mut cursor = Cursor::new(cert_bytes);
    let mut certs = rustls_pemfile::certs(&mut cursor);
    let cert_der = certs
        .next()
        .transpose()
        .map_err(|_| TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: format!(
                "TLS certificate in Secret '{}' key '{}' must contain a valid PEM certificate",
                secret_name, TLS_CERT_KEY
            ),
        })?
        .ok_or_else(|| TlsValidationFailure {
        reason: Reason::CertificateInvalid,
        message: format!(
            "TLS certificate in Secret '{}' key '{}' must contain at least one valid PEM certificate",
            secret_name, TLS_CERT_KEY
        ),
    })?;
    let leaf_der_bytes = runtime_budget.charge_der(cert_der.as_ref().len())?;
    // Validate the remaining PEM certificate blocks without retaining the chain in memory.
    for certificate in certs {
        let certificate = certificate.map_err(|_| TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: format!(
                "TLS certificate in Secret '{}' key '{}' must contain a valid PEM certificate",
                secret_name, TLS_CERT_KEY
            ),
        })?;
        runtime_budget.charge_der(certificate.as_ref().len())?;
    }
    let cert = webpki::EndEntityCert::try_from(&cert_der).map_err(|_| TlsValidationFailure {
        reason: Reason::CertificateInvalid,
        message: format!(
            "TLS certificate in Secret '{}' key '{}' must be a valid X.509 end-entity certificate",
            secret_name, TLS_CERT_KEY
        ),
    })?;
    let concrete_expected_count = expected_dns_names
        .iter()
        .filter(|name| !is_dns_wildcard_pattern(name))
        .count() as u64;
    runtime_budget.charge_scan(leaf_der_bytes, concrete_expected_count)?;

    let mut presented_count = 0_u64;
    let mut presented_wildcards = BTreeSet::new();
    for presented in cert.valid_dns_names() {
        presented_count = presented_count.checked_add(1).ok_or_else(|| {
            TlsValidationFailure {
                reason: Reason::CertificateInvalid,
                message: format!(
                    "TLS certificate in Secret '{secret_name}' SAN count overflowed the comparison budget"
                ),
            }
        })?;
        if presented_count > MAX_TLS_SAN_NAMES_PER_LIST {
            return Err(TlsValidationFailure {
                reason: Reason::CertificateInvalid,
                message: format!(
                    "TLS certificate in Secret '{secret_name}' contains more than {MAX_TLS_SAN_NAMES_PER_LIST} DNS names, exceeding the TLS SAN comparison allocation budget"
                ),
            });
        }
        if is_dns_wildcard_pattern(presented) {
            presented_wildcards.insert(presented.to_ascii_lowercase());
        }
    }

    let mut missing_count = 0_u64;
    let mut missing_examples = Vec::new();
    for dns_name in expected_dns_names {
        let covered = if is_dns_wildcard_pattern(dns_name) {
            presented_wildcards.contains(&dns_name.to_ascii_lowercase())
        } else {
            let server_name =
                ServerName::try_from(dns_name.as_str()).map_err(|_| TlsValidationFailure {
                    reason: Reason::CertificateSanMismatch,
                    message: format!("required TLS DNS name '{dns_name}' is invalid"),
                })?;
            cert.verify_is_valid_for_subject_name(&server_name).is_ok()
        };
        if !covered {
            missing_count += 1;
            if missing_examples.len() < 3 {
                missing_examples.push(dns_name.as_str());
            }
        }
    }

    if missing_count == 0 {
        Ok(())
    } else {
        let omitted = missing_count.saturating_sub(missing_examples.len() as u64);
        let detail = if omitted == 0 {
            missing_examples.join(", ")
        } else {
            format!("{} (and {omitted} more)", missing_examples.join(", "))
        };
        Err(TlsValidationFailure {
            reason: Reason::CertificateSanMismatch,
            message: format!(
                "TLS certificate in Secret '{}' key '{}' does not cover required DNS names: {}",
                secret_name, TLS_CERT_KEY, detail
            ),
        })
    }
}

fn validate_configured_tls_secret_san_match(
    config: &TlsConfig,
    secret_name: &str,
    cert_bytes: &[u8],
    expected_dns_names: &[String],
    runtime_budget: &mut TlsCertificateRuntimeBudget,
) -> Result<(), TlsValidationFailure> {
    if !config.require_san_match {
        return Ok(());
    }

    validate_tls_secret_san_match_with_budget(
        secret_name,
        cert_bytes,
        expected_dns_names,
        runtime_budget,
    )
}

#[cfg(test)]
fn validate_tls_secret_san_match(
    secret_name: &str,
    cert_bytes: &[u8],
    expected_dns_names: &[String],
) -> Result<(), TlsValidationFailure> {
    let mut runtime_budget = TlsCertificateRuntimeBudget::default();
    runtime_budget.charge_secret_material(cert_bytes.len())?;
    validate_tls_secret_san_match_with_budget(
        secret_name,
        cert_bytes,
        expected_dns_names,
        &mut runtime_budget,
    )
}

fn certificate_ca_material(
    ca_bytes: Option<&[u8]>,
    secret_name: &str,
    enable_internode_https: bool,
    trust_system_ca: bool,
    runtime_budget: &mut TlsCertificateRuntimeBudget,
) -> Result<Option<ServerCaMaterial>, TlsValidationFailure> {
    if let Some(ca_bytes) = ca_bytes {
        validate_ca_bundle_bytes(secret_name, CA_CERT_KEY, ca_bytes, runtime_budget)?;
        return Ok(Some(ServerCaMaterial {
            key: CA_CERT_KEY.to_string(),
            bytes: ca_bytes.to_vec(),
        }));
    }

    if enable_internode_https && !trust_system_ca {
        return Err(TlsValidationFailure {
            reason: Reason::CaBundleMissing,
            message: format!(
                "TLS Secret '{}' is missing '{}' while spec.tls.enableInternodeHttps=true and trustSystemCa is false",
                secret_name, CA_CERT_KEY
            ),
        });
    }

    Ok(None)
}

#[cfg(test)]
fn certificate_secret_ca_material(
    secret: &Secret,
    secret_name: &str,
    enable_internode_https: bool,
    trust_system_ca: bool,
) -> Result<Option<ServerCaMaterial>, TlsValidationFailure> {
    let mut runtime_budget = TlsCertificateRuntimeBudget::default();
    certificate_ca_material(
        secret_bytes(secret, CA_CERT_KEY),
        secret_name,
        enable_internode_https,
        trust_system_ca,
        &mut runtime_budget,
    )
}

fn validate_ca_bundle_bytes(
    secret_name: &str,
    key: &str,
    bytes: &[u8],
    runtime_budget: &mut TlsCertificateRuntimeBudget,
) -> Result<(), TlsValidationFailure> {
    let mut cursor = Cursor::new(bytes);
    let mut parsed = rustls_pemfile::certs(&mut cursor);
    let Some(first) = parsed.next() else {
        return Err(invalid_ca_bundle(secret_name, key));
    };
    let first = first.map_err(|_| invalid_ca_bundle(secret_name, key))?;
    runtime_budget.charge_der(first.as_ref().len())?;
    for certificate in parsed {
        let certificate = certificate.map_err(|_| invalid_ca_bundle(secret_name, key))?;
        runtime_budget.charge_der(certificate.as_ref().len())?;
    }
    Ok(())
}

fn invalid_ca_bundle(secret_name: &str, key: &str) -> TlsValidationFailure {
    TlsValidationFailure {
        reason: Reason::CaBundleInvalid,
        message: format!(
            "CA bundle in Secret '{}' key '{}' must contain at least one valid PEM certificate",
            secret_name, key
        ),
    }
}

fn validate_default_certificate_client_auth(
    secret_name: &str,
    cert_bytes: &[u8],
    client_ca_secret_name: &str,
    client_ca_key: &str,
    client_ca_bytes: &[u8],
    charge_der_budget: bool,
    runtime_budget: &mut TlsCertificateRuntimeBudget,
) -> Result<(), TlsValidationFailure> {
    let mut cert_cursor = Cursor::new(cert_bytes);
    let mut certificates = Vec::new();
    for cert in rustls_pemfile::certs(&mut cert_cursor) {
        let cert = cert.map_err(|_| TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: format!(
                "TLS certificate in Secret '{}' key '{}' must contain a valid PEM certificate",
                secret_name, TLS_CERT_KEY
            ),
        })?;
        if charge_der_budget {
            runtime_budget.charge_der(cert.as_ref().len())?;
        }
        certificates.push(cert);
    }
    let Some(leaf_der) = certificates.first() else {
        return Err(TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: format!(
                "TLS certificate in Secret '{}' key '{}' must contain at least one valid PEM certificate",
                secret_name, TLS_CERT_KEY
            ),
        });
    };
    let end_entity =
        webpki::EndEntityCert::try_from(leaf_der).map_err(|_| TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: format!(
                "TLS certificate in Secret '{}' key '{}' must be a valid X.509 end-entity certificate",
                secret_name, TLS_CERT_KEY
            ),
        })?;

    let mut ca_cursor = Cursor::new(client_ca_bytes);
    let mut ca_certificates = Vec::new();
    for cert in rustls_pemfile::certs(&mut ca_cursor) {
        let cert = cert.map_err(|_| invalid_ca_bundle(client_ca_secret_name, client_ca_key))?;
        ca_certificates.push(cert);
    }
    if ca_certificates.is_empty() {
        return Err(invalid_ca_bundle(client_ca_secret_name, client_ca_key));
    }
    let trust_anchors = ca_certificates
        .iter()
        .map(webpki::anchor_from_trusted_cert)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| TlsValidationFailure {
            reason: Reason::CaBundleInvalid,
            message: format!(
                "CA bundle in Secret '{}' key '{}' contains an invalid trust anchor: {}",
                client_ca_secret_name, client_ca_key, error
            ),
        })?;

    end_entity
        .verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            &trust_anchors,
            &certificates[1..],
            rustls::pki_types::UnixTime::now(),
            webpki::KeyUsage::client_auth(),
            None,
            None,
        )
        .map_err(|error| TlsValidationFailure {
            reason: Reason::CertificateInvalid,
            message: format!(
                "TLS certificate in Secret '{}' key '{}' cannot authenticate as an mTLS client against CA bundle in Secret '{}' key '{}': {}",
                secret_name, TLS_CERT_KEY, client_ca_secret_name, client_ca_key, error
            ),
        })?;

    Ok(())
}

async fn tls_validation_blocked<T>(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    failure: TlsValidationFailure,
) -> Result<T, Error> {
    tls_blocked(ctx, tenant, config, failure.reason, failure.message).await
}

async fn tls_blocked<T>(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    reason: Reason,
    message: String,
) -> Result<T, Error> {
    patch_tls_error(ctx, tenant, config, reason, &message, true).await?;
    Err(Error::TlsBlocked {
        reason: reason.as_str().to_string(),
        message,
    })
}

async fn tls_pending_with_certificate_ref<T>(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    reason: Reason,
    message: String,
    certificate_ref: Option<CertificateObjectRef>,
) -> Result<T, Error> {
    patch_tls_error_with_certificate_ref(
        ctx,
        tenant,
        config,
        reason,
        &message,
        false,
        certificate_ref,
    )
    .await?;
    Err(Error::TlsPending {
        reason: reason.as_str().to_string(),
        message,
    })
}

async fn patch_tls_error(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    reason: Reason,
    message: &str,
    blocked: bool,
) -> Result<(), Error> {
    patch_tls_error_with_certificate_ref(ctx, tenant, config, reason, message, blocked, None).await
}

async fn patch_tls_error_with_certificate_ref(
    ctx: &Context,
    tenant: &Tenant,
    config: &TlsConfig,
    reason: Reason,
    message: &str,
    blocked: bool,
    certificate_ref: Option<CertificateObjectRef>,
) -> Result<(), Error> {
    let status_error = if blocked {
        StatusError::tls_blocked(reason, message.to_string())
    } else {
        StatusError::tls_reconciling(reason, message.to_string())
    };
    let mut builder = StatusBuilder::from_tenant(tenant);
    builder.set_tls_status(error_tls_status_with_certificate_ref(
        config,
        reason,
        message,
        certificate_ref,
    ));
    builder.mark_error(&status_error);
    let status = builder.build();
    patch_status_and_record(
        ctx,
        tenant,
        status,
        status_error.condition_type,
        status_error.reason,
        status_error.event_type,
        &status_error.safe_message,
    )
    .await
}

fn cert_manager_tls_status(
    config: &TlsConfig,
    certificates: &[ObservedTlsCertificate],
    explicit_ca: Option<(&SecretKeyReference, &Secret)>,
    client_ca: Option<(&SecretKeyReference, &Secret)>,
    hash: &str,
) -> TlsCertificateStatus {
    let ca_trust = config.ca_trust();
    let Some(default_certificate) = certificates
        .iter()
        .find(|certificate| certificate.entry.default)
        .or_else(|| certificates.first())
    else {
        return TlsCertificateStatus {
            mode: tls_mode_name(config.mode).to_string(),
            ready: false,
            rotation_strategy: Some(rotation_strategy_name(config.rotation_strategy).to_string()),
            mount_path: Some(config.mount_path.clone()),
            trust_source: Some(ca_trust_source_name(ca_trust.source).to_string()),
            last_error_reason: Some(Reason::CertificateInvalid.as_str().to_string()),
            last_error_message: Some("no TLS server certificates were observed".to_string()),
            ..Default::default()
        };
    };
    let server_secret_ref = SecretStatusRef {
        name: default_certificate.secret_name.clone(),
        key: None,
        resource_version: default_certificate.secret_resource_version.clone(),
    };
    TlsCertificateStatus {
        mode: tls_mode_name(config.mode).to_string(),
        ready: true,
        managed_certificate: Some(default_certificate.entry.cert_manager.manage_certificate),
        rotation_strategy: Some(rotation_strategy_name(config.rotation_strategy).to_string()),
        mount_path: Some(config.mount_path.clone()),
        certificate_ref: default_certificate.certificate_ref.clone(),
        server_secret_ref: Some(server_secret_ref.clone()),
        certificates: certificates
            .iter()
            .map(tls_server_certificate_status)
            .collect(),
        ca_secret_ref: ca_status_ref(default_certificate, explicit_ca),
        client_ca_secret_ref: client_ca.map(|(secret_ref, ca_secret)| SecretStatusRef {
            name: secret_ref.name.clone(),
            key: Some(secret_ref.key.clone()),
            resource_version: ca_secret.metadata.resource_version.clone(),
        }),
        observed_hash: Some(hash.to_string()),
        dns_names: default_certificate.san_dns_names.clone(),
        trust_source: Some(ca_trust_source_name(ca_trust.source).to_string()),
        last_validated_time: Some(
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        ),
        ..Default::default()
    }
}

fn tls_server_certificate_status(
    certificate: &ObservedTlsCertificate,
) -> TlsServerCertificateStatus {
    TlsServerCertificateStatus {
        name: certificate.entry.name.clone(),
        default: certificate.entry.default,
        hosts: certificate.entry.hosts.clone(),
        managed_certificate: Some(certificate.entry.cert_manager.manage_certificate),
        certificate_ref: certificate.certificate_ref.clone(),
        server_secret_ref: SecretStatusRef {
            name: certificate.secret_name.clone(),
            key: None,
            resource_version: certificate.secret_resource_version.clone(),
        },
        dns_names: certificate.san_dns_names.clone(),
    }
}

fn ca_status_ref(
    default_certificate: &ObservedTlsCertificate,
    explicit_ca: Option<(&SecretKeyReference, &Secret)>,
) -> Option<SecretStatusRef> {
    if let Some((secret_ref, ca_secret)) = explicit_ca {
        return Some(SecretStatusRef {
            name: secret_ref.name.clone(),
            key: Some(secret_ref.key.clone()),
            resource_version: ca_secret.metadata.resource_version.clone(),
        });
    }
    default_certificate
        .ca_bytes
        .as_ref()
        .map(|_| SecretStatusRef {
            name: default_certificate.secret_name.clone(),
            key: Some(CA_CERT_KEY.to_string()),
            resource_version: default_certificate.secret_resource_version.clone(),
        })
}

#[cfg(test)]
fn error_tls_status(config: &TlsConfig, reason: Reason, message: &str) -> TlsCertificateStatus {
    error_tls_status_with_certificate_ref(config, reason, message, None)
}

fn error_tls_status_with_certificate_ref(
    config: &TlsConfig,
    reason: Reason,
    message: &str,
    certificate_ref: Option<CertificateObjectRef>,
) -> TlsCertificateStatus {
    TlsCertificateStatus {
        mode: tls_mode_name(config.mode).to_string(),
        ready: false,
        managed_certificate: config
            .cert_manager
            .as_ref()
            .map(|cert_manager| cert_manager.manage_certificate),
        rotation_strategy: Some(rotation_strategy_name(config.rotation_strategy).to_string()),
        mount_path: Some(config.mount_path.clone()),
        certificate_ref,
        trust_source: Some(ca_trust_source_name(config.ca_trust().source).to_string()),
        last_error_reason: Some(reason.as_str().to_string()),
        last_error_message: Some(message.to_string()),
        ..Default::default()
    }
}

fn tls_hash(
    config: &TlsConfig,
    certificates: &[ObservedTlsCertificate],
    explicit_ca: Option<&SecretKeyReference>,
    explicit_ca_bytes: Option<&[u8]>,
    client_ca: Option<&SecretKeyReference>,
    client_ca_bytes: Option<&[u8]>,
    trust_system_ca: bool,
) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, "mountPath", &config.mount_path);
    hash_str(
        &mut hasher,
        "rotationStrategy",
        rotation_strategy_name(config.rotation_strategy),
    );
    hash_str(
        &mut hasher,
        "enableInternodeHttps",
        if config.is_internode_https_enabled() {
            "true"
        } else {
            "false"
        },
    );
    hash_str(
        &mut hasher,
        "trustSystemCa",
        if trust_system_ca { "true" } else { "false" },
    );
    for certificate in certificates {
        hash_str(&mut hasher, "certificate.name", &certificate.entry.name);
        hash_str(
            &mut hasher,
            "certificate.default",
            if certificate.entry.default {
                "true"
            } else {
                "false"
            },
        );
        for host in &certificate.entry.hosts {
            hash_str(&mut hasher, "certificate.host", host);
        }
        hash_str(&mut hasher, "serverSecret.name", &certificate.secret_name);
        hash_str(
            &mut hasher,
            "serverSecret.resourceVersion",
            certificate.secret_resource_version.as_deref().unwrap_or(""),
        );
        hash_bytes(&mut hasher, "tls.crt", Some(&certificate.cert_bytes));
        if certificate.entry.default {
            hash_bytes(
                &mut hasher,
                "secret.ca.crt",
                certificate.ca_bytes.as_deref(),
            );
        }
    }
    if let Some(secret_ref) = explicit_ca {
        hash_str(&mut hasher, "explicitCa.name", &secret_ref.name);
        hash_str(&mut hasher, "explicitCa.key", &secret_ref.key);
    }
    hash_bytes(&mut hasher, "explicitCa.bytes", explicit_ca_bytes);
    if let Some(secret_ref) = client_ca {
        hash_str(&mut hasher, "clientCa.name", &secret_ref.name);
        hash_str(&mut hasher, "clientCa.key", &secret_ref.key);
    }
    hash_bytes(&mut hasher, "clientCa.bytes", client_ca_bytes);
    format!("sha256:{:x}", hasher.finalize())
}

fn hash_str(hasher: &mut Sha256, label: &str, value: &str) {
    hasher.update(label.as_bytes());
    hasher.update([0]);
    hasher.update(value.len().to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update([0]);
}

fn hash_bytes(hasher: &mut Sha256, label: &str, value: Option<&[u8]>) {
    hasher.update(label.as_bytes());
    hasher.update([0]);
    match value {
        Some(bytes) => {
            hasher.update(bytes.len().to_le_bytes());
            hasher.update(bytes);
        }
        None => hasher.update(0usize.to_le_bytes()),
    }
    hasher.update([0]);
}

fn secret_bytes<'a>(secret: &'a Secret, key: &str) -> Option<&'a [u8]> {
    secret
        .data
        .as_ref()?
        .get(key)
        .map(|bytes| bytes.0.as_slice())
}

const fn tls_mode_name(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Disabled => "Disabled",
        TlsMode::External => "External",
        TlsMode::CertManager => "CertManager",
    }
}

const fn rotation_strategy_name(strategy: TlsRotationStrategy) -> &'static str {
    match strategy {
        TlsRotationStrategy::Rollout => "Rollout",
        TlsRotationStrategy::HotReload => "HotReload",
    }
}

const fn ca_trust_source_name(source: CaTrustSource) -> &'static str {
    match source {
        CaTrustSource::CertificateSecretCa => "CertificateSecretCa",
        CaTrustSource::SecretRef => "SecretRef",
        CaTrustSource::SystemCa => "SystemCa",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::v1alpha1::tls::{
        CaTrustConfig, CertManagerPrivateKeyConfig, CertManagerTlsConfig, TlsCertificateConfig,
    };
    use http::{Method, Request, Response, StatusCode};
    use k8s_openapi::ByteString;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use kube::{Client, CustomResourceExt, client::Body};
    use std::collections::BTreeMap;
    use std::convert::Infallible;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::service_fn;

    const PUBLIC_CERT_PEM: &[u8] = b"-----BEGIN CERTIFICATE-----\nMIIDCTCCAfGgAwIBAgIUD4D7ObFcJ5PEZwq2t/cmrTbzcU0wDQYJKoZIhvcNAQEL\nBQAwFDESMBAGA1UEAwwJbG9jYWxob3N0MB4XDTI1MTExMDA3NDQwNVoXDTI2MTEx\nMDA3NDQwNVowFDESMBAGA1UEAwwJbG9jYWxob3N0MIIBIjANBgkqhkiG9w0BAQEF\nAAOCAQ8AMIIBCgKCAQEAsnrreaQGztdaTppY7p1ExoDU7FpYjk8MalWs9xIioHTe\ndpDlZmEWak0Q80qTvc+x6GT8VD/pLYqg6B2mot8I+Uv44GUmpPD/+WDxVbjvwL2b\nfvcNGEniqKJUOy2za98WcmI8EoILwbmYy7cZslf6b3D0xuDsmovYJgtjNeziV6ie\nLQfbWWXhAipYhUwaBAdUSQS+BWPPdYFG4LEE/8+BqmYdGU7ujIFlqSU89ZMfpZS4\npVRoEy16fs5O0UkbP1l63Q0qBLrLXjWw874dV8wC2p9iuVwofpDZRGhfYFaviZHb\nMHdUBRUughU4vvTknAGwMzbrIH+eTp7aKrGKWb7ozQIDAQABo1MwUTAdBgNVHQ4E\nFgQUGSE2L3XLbuxlA1Q0iX65aVGKzl4wHwYDVR0jBBgwFoAUGSE2L3XLbuxlA1Q0\niX65aVGKzl4wDwYDVR0TAQH/BAUwAwEB/zANBgkqhkiG9w0BAQsFAAOCAQEAGHwM\nSYFN1/9ZlriVaJEpSvGlfeDvN5ipXqf0s1Ykux9rsTYchn7tcA6zhWqZUimwy/jO\nI7jLfBNa3r5HT1uX3/RlMs6dMIO4h3vkSWjQ3QaGiuXh6U+erbkaeETtrw9b40ta\nDsj2rruE3Z11JV0y5fGcvXjXMFV7XsFQjNXF5TlXu4OUvfMeo9h4IbPmNQtq+g+t\nnx0ZBloqo+punQVjHjovoQUWlrOOL5ZRZl1vLqqhHfw54a9weCXY8XJNnxWN0l0C\nKzht0TgbidDlWKBsk/CMTY8zpYrfVyPhnjNCeFGFG0DzrsehCgpEiEZ6vlylei7c\nRfKUdp4DXmUZBDzeQw==\n-----END CERTIFICATE-----\n";
    const CERT_WITH_PEER_SANS_PEM: &[u8] = br#"-----BEGIN CERTIFICATE-----
MIIDoDCCAoigAwIBAgIUeB45TQucDL0Dm5Jn7CyeIWTRkQUwDQYJKoZIhvcNAQEL
BQAwEzERMA8GA1UEAwwIdGVuYW50LWEwHhcNMjYwNTEzMDkyODA4WhcNMjYwNTE0
MDkyODA4WjATMREwDwYDVQQDDAh0ZW5hbnQtYTCCASIwDQYJKoZIhvcNAQEBBQAD
ggEPADCCAQoCggEBAKPvXLnfHwjzz1EsnINmuJfBGcUf6dFgw+seTNXbBDEfQ/+R
tpmTa1TO5Eqo9utDk7TZx9GTGr1vFArOP8MBEJ0qdx5YCvoWVoexVc1FhsFSe9Mv
+EGpV9RGniIfMmkVj8BHR+rmTopRoHEYnsDL9wm9D47GNbSuHuMHG4qlkLY4270a
QDMaTGgaH0iLN63ISl6mf/ca55kWqrcCmERNvpfA7EywYm8wwyPf8fURjfg+nKGL
CJ2roZrpXJnUhQmAMF0RDx+Q02RAgkJXClO59Qk9vm7QpnIKwglUPuYK/LJ3bSA7
4COHbYZxDatBedyBZFDlUZw0kNnQo5+JJSPfKAUCAwEAAaOB6zCB6DAdBgNVHQ4E
FgQUUGaN5hB6CJ9Ds0s9zlG1R/YhiQ4wHwYDVR0jBBgwFoAUUGaN5hB6CJ9Ds0s9
zlG1R/YhiQ4wDwYDVR0TAQH/BAUwAwEB/zCBlAYDVR0RBIGMMIGJggh0ZW5hbnQt
YYIJbG9jYWxob3N0gjh0ZW5hbnQtYS1wcmltYXJ5LTAudGVuYW50LWEtaGwuc3Rv
cmFnZS5zdmMuY2x1c3Rlci5sb2NhbII4dGVuYW50LWEtcHJpbWFyeS0xLnRlbmFu
dC1hLWhsLnN0b3JhZ2Uuc3ZjLmNsdXN0ZXIubG9jYWwwDQYJKoZIhvcNAQELBQAD
ggEBAAqx762x484bIVcdQXE1dO6GhFPS8OoZWBxFAURnfep8H9lwVgcoXLgglpjM
dfD9EaPNjXpixDX/SK6nI/rCVnbHXFk1nEBpWBHC+XBPIj/J3nUeuhEGJPjif0KX
wjIUfC3RADGlA7AdgLeFJ21FOwtmjdxUsD2aZ1gqOm3flsyBxuIFozZEi1ZTlBes
90l8P6bqksl/3t9ssTdIF5O/mtKJqy8fBXsE2yazKO6dl1Mt7Zn4Lw6OQraaxNWT
S2+cuFyHX+xgTPNxiG9zUDrgtXds/63ePISjIADAUvsmI97k96E6jdcgB9MmWdJj
84SYe6DQkgSslVKrEZIaVd/q8t8=
-----END CERTIFICATE-----
"#;

    fn kube_response(status: StatusCode, body: Value) -> Response<Body> {
        Response::builder()
            .status(status)
            .body(Body::from(
                serde_json::to_vec(&body).expect("response should serialize"),
            ))
            .expect("response should build")
    }

    #[test]
    fn tenant_crd_schema_types_cert_manager_private_key() {
        let crd = serde_json::to_value(Tenant::crd()).expect("tenant CRD serializes to JSON");
        let private_key_schema = crd
            .pointer("/spec/versions/0/schema/openAPIV3Schema/properties/spec/properties/tls/properties/certManager/properties/privateKey")
            .expect("spec.tls.certManager.privateKey schema exists");
        let properties = private_key_schema
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("privateKey schema has typed properties");

        assert_eq!(
            private_key_schema.pointer("/type").and_then(Value::as_str),
            Some("object")
        );
        assert_eq!(
            properties
                .get("algorithm")
                .and_then(|schema| schema.pointer("/type"))
                .and_then(Value::as_str),
            Some("string")
        );
        assert_eq!(
            properties
                .get("encoding")
                .and_then(|schema| schema.pointer("/type"))
                .and_then(Value::as_str),
            Some("string")
        );
        assert_eq!(
            properties
                .get("rotationPolicy")
                .and_then(|schema| schema.pointer("/type"))
                .and_then(Value::as_str),
            Some("string")
        );
        assert_eq!(
            properties
                .get("size")
                .and_then(|schema| schema.pointer("/type"))
                .and_then(Value::as_str),
            Some("integer")
        );
    }

    #[test]
    fn tls_san_budget_allows_external_secret_without_expansion() {
        let tenant = tenant_with_pool_servers(&[i32::MAX]);
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            require_san_match: false,
            ..Default::default()
        };
        let entries = vec![tls_budget_entry(false, Some(false))];

        let budget = san_budget::validate(
            &tenant,
            "storage",
            cluster_dns::DEFAULT_CLUSTER_DOMAIN,
            &config,
            &entries,
        )
        .expect("zero-expansion external Secret should not inherit a topology limit");

        assert_eq!(budget.tenant().name(), tenant.name());
    }

    #[test]
    fn tls_san_budget_rejects_oversized_status_before_expansion() {
        let mut tenant = tenant_with_pool_servers(&[800]);
        tenant.metadata.name = Some("tenant-long".to_string());
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            require_san_match: false,
            ..Default::default()
        };
        let entries = vec![tls_budget_entry(false, None)];
        let namespace = "n".repeat(63);
        let cluster_domain = format!("{}a", "a.".repeat(119));

        let failure = san_budget::validate(&tenant, &namespace, &cluster_domain, &config, &entries)
            .expect_err("duplicated default status SAN bytes must be bounded before expansion");

        assert!(failure.message.contains("Tenant status"));
        assert!(failure.message.contains("derived from etcd"));
    }

    #[test]
    fn tls_san_budget_rejects_oversized_managed_certificate_status_before_expansion() {
        let mut tenant = tenant_with_pool_servers(&[4000]);
        tenant.metadata.name = Some("tenant-long".to_string());
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            require_san_match: false,
            ..Default::default()
        };
        let entries = vec![tls_budget_entry(true, None)];
        let namespace = "n".repeat(63);
        let cluster_domain = format!("{}a", "a.".repeat(119));

        let failure = san_budget::validate(&tenant, &namespace, &cluster_domain, &config, &entries)
            .expect_err("oversized managed certificate status must fail before expansion");

        assert!(failure.message.contains("TLS status"));
        assert!(failure.message.contains("derived from etcd"));
    }

    #[test]
    fn reconcile_wide_certificate_runtime_budget_accumulates_across_certificates() {
        let mut budget = TlsCertificateRuntimeBudget::default();
        let der_bytes = 1024_usize;
        let concrete_names = MAX_TLS_SAN_VERIFICATION_SCAN_BYTES / 2 / der_bytes as u64;

        let first_der = budget
            .charge_der(der_bytes)
            .expect("one certificate should fit the reconcile-wide DER budget");
        budget
            .charge_scan(first_der, concrete_names)
            .expect("one certificate should fit the reconcile-wide scan budget");
        let second_der = budget
            .charge_der(der_bytes)
            .expect("a second small certificate should fit the DER budget");
        let failure = budget
            .charge_scan(second_der, concrete_names)
            .expect_err("the second certificate must consume the same shared scan budget");

        assert!(
            failure
                .message
                .contains("reconcile-wide verification budget")
        );
    }

    #[test]
    fn reconcile_wide_secret_material_budget_includes_private_keys() {
        let mut budget = TlsCertificateRuntimeBudget::default();
        let certificate_bytes = MAX_TLS_SECRET_MATERIAL_BYTES as usize / 2;
        let private_key_bytes = MAX_TLS_SECRET_MATERIAL_BYTES as usize - certificate_bytes;

        budget
            .charge_secret_material(certificate_bytes)
            .expect("certificate PEM should fit half the shared budget");
        budget
            .charge_secret_material(private_key_bytes)
            .expect("private-key PEM should consume the rest of the shared budget");
        let failure = budget
            .charge_secret_material(1)
            .expect_err("secret material from another certificate must exceed the shared budget");

        assert!(failure.message.contains("reconcile-wide budget"));
        assert!(failure.message.contains("secret-material"));
    }

    #[test]
    fn reconcile_wide_der_budget_is_cumulative_across_parsed_bundles() {
        let mut budget = TlsCertificateRuntimeBudget::default();

        budget
            .charge_der(MAX_TLS_CERTIFICATE_DER_BYTES as usize)
            .expect("the exact DER budget should be accepted");
        let failure = budget
            .charge_der(1)
            .expect_err("additional parsed DER bytes must exceed the shared budget");

        assert!(failure.message.contains("reconcile-wide budget"));
    }

    #[test]
    fn dns_san_coverage_indexes_exact_and_single_label_wildcards() {
        let coverage =
            DnsSanCoverage::from_names(["API.EXAMPLE.COM", "*.storage.example.com"], "test SANs")
                .expect("small SAN set should index");

        assert!(coverage.covers("api.example.com"));
        assert!(coverage.covers("pod.storage.example.com"));
        assert!(coverage.covers("*.storage.example.com"));
        assert!(!coverage.covers("nested.pod.storage.example.com"));
        assert!(!coverage.covers("storage.example.com"));
    }

    #[test]
    fn dns_san_coverage_rejects_oversized_configured_set() {
        let names = (0..=MAX_TLS_SAN_NAMES_PER_LIST)
            .map(|index| format!("name-{index}.example.com"))
            .collect::<Vec<_>>();

        let failure = DnsSanCoverage::from_names(
            names.iter().map(String::as_str),
            "presented certificate SANs",
        )
        .expect_err("presented SAN index allocation must be bounded");

        assert!(failure.message.contains("comparison allocation budget"));
    }

    #[test]
    fn default_secret_type_rejects_unconventional_server_secret() {
        let secret = tls_secret("server-tls", "7", Some("Opaque"), true, true, None);

        let error = validate_tls_secret_type(&secret, "server-tls", None);

        assert_validation_reason(error, Reason::CertificateSecretInvalidType);
    }

    #[test]
    fn default_secret_type_accepts_kubernetes_and_cert_manager_tls_types() {
        for secret_type in [
            "kubernetes.io/tls",
            "cert-manager.io/v1",
            "cert-manager.io/v1alpha2",
        ] {
            let secret = tls_secret("server-tls", "7", Some(secret_type), true, true, None);

            assert!(validate_tls_secret_type(&secret, "server-tls", None).is_ok());
        }
    }

    #[test]
    fn explicit_secret_type_rejects_supported_but_wrong_type() {
        let secret = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            true,
            true,
            None,
        );

        let error = validate_tls_secret_type(&secret, "server-tls", Some("cert-manager.io/v1"));

        assert_validation_reason(error, Reason::CertificateSecretInvalidType);
    }

    #[test]
    fn missing_server_tls_key_maps_to_certificate_secret_missing_key() {
        let secret = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            false,
            true,
            None,
        );

        let error = require_secret_key_bytes(
            &secret,
            "server-tls",
            TLS_KEY_KEY,
            Reason::CertificateSecretMissingKey,
        );

        assert_validation_reason(error, Reason::CertificateSecretMissingKey);
    }

    #[test]
    fn missing_ca_key_maps_to_ca_bundle_missing() {
        let secret = tls_secret("server-ca", "7", Some("Opaque"), false, true, None);

        let error =
            require_secret_key_bytes(&secret, "server-ca", CA_CERT_KEY, Reason::CaBundleMissing);

        assert_validation_reason(error, Reason::CaBundleMissing);
    }

    #[test]
    fn internode_https_allows_system_ca_without_secret_ca_bundle() {
        let secret = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            true,
            true,
            None,
        );

        let ca = certificate_secret_ca_material(&secret, "server-tls", true, true);

        assert!(ca.is_ok());
        assert!(matches!(ca, Ok(None)));
    }

    #[test]
    fn internode_https_requires_ca_bundle_without_system_ca() {
        let secret = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            true,
            true,
            None,
        );

        let error = certificate_secret_ca_material(&secret, "server-tls", true, false);

        assert_validation_reason(error, Reason::CaBundleMissing);
    }

    #[test]
    fn invalid_ca_bundle_maps_to_ca_bundle_invalid() {
        let secret = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            true,
            true,
            Some(b"not a pem certificate"),
        );

        let error = certificate_secret_ca_material(&secret, "server-tls", false, false);

        assert_validation_reason(error, Reason::CaBundleInvalid);
    }

    #[test]
    fn hot_reload_remains_explicitly_unsupported_in_tls_status() {
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            rotation_strategy: TlsRotationStrategy::HotReload,
            ..Default::default()
        };

        let status = error_tls_status(
            &config,
            Reason::TlsHotReloadUnsupported,
            "hot reload unsupported",
        );

        assert!(!status.ready);
        assert_eq!(
            status.last_error_reason.as_deref(),
            Some("TlsHotReloadUnsupported")
        );
        assert_eq!(status.rotation_strategy.as_deref(), Some("HotReload"));
    }

    #[test]
    fn tls_hash_uses_resource_version_public_cert_and_ca_not_private_key() {
        let config = TlsConfig::default();
        let first = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            true,
            true,
            Some(PUBLIC_CERT_PEM),
        );
        let changed_private_key = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            true,
            false,
            Some(PUBLIC_CERT_PEM),
        );
        let changed_resource_version = tls_secret(
            "server-tls",
            "8",
            Some("kubernetes.io/tls"),
            true,
            false,
            Some(PUBLIC_CERT_PEM),
        );
        let changed_ca = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            true,
            true,
            Some(b"-----BEGIN CERTIFICATE-----\ninvalid\n-----END CERTIFICATE-----\n"),
        );

        let baseline_certs = vec![observed_tls_certificate(
            "default",
            true,
            vec![],
            "server-tls",
            first,
            CertManagerTlsConfig::default(),
            vec![],
        )];
        let private_key_certs = vec![observed_tls_certificate(
            "default",
            true,
            vec![],
            "server-tls",
            changed_private_key,
            CertManagerTlsConfig::default(),
            vec![],
        )];
        let resource_version_certs = vec![observed_tls_certificate(
            "default",
            true,
            vec![],
            "server-tls",
            changed_resource_version,
            CertManagerTlsConfig::default(),
            vec![],
        )];
        let ca_certs = vec![observed_tls_certificate(
            "default",
            true,
            vec![],
            "server-tls",
            changed_ca,
            CertManagerTlsConfig::default(),
            vec![],
        )];

        let baseline = tls_hash(&config, &baseline_certs, None, None, None, None, false);
        let private_key_changed =
            tls_hash(&config, &private_key_certs, None, None, None, None, false);
        let resource_version_changed = tls_hash(
            &config,
            &resource_version_certs,
            None,
            None,
            None,
            None,
            false,
        );
        let ca_changed = tls_hash(&config, &ca_certs, None, None, None, None, false);

        assert_eq!(baseline, private_key_changed);
        assert_ne!(baseline, resource_version_changed);
        assert_ne!(baseline, ca_changed);
    }

    #[test]
    fn require_san_match_accepts_certificate_covering_required_peer_dns_names() {
        let expected_dns_names = vec![
            "tenant-a-primary-0.tenant-a-hl.storage.svc.cluster.local".to_string(),
            "tenant-a-primary-1.tenant-a-hl.storage.svc.cluster.local".to_string(),
            "localhost".to_string(),
        ];

        assert_eq!(
            validate_tls_secret_san_match(
                "server-tls",
                CERT_WITH_PEER_SANS_PEM,
                &expected_dns_names
            ),
            Ok(())
        );
    }

    #[test]
    fn require_san_match_preserves_webpki_absolute_dns_name_semantics() {
        assert_eq!(
            validate_tls_secret_san_match(
                "server-tls",
                CERT_WITH_PEER_SANS_PEM,
                &["localhost.".to_string()],
            ),
            Ok(())
        );
    }

    #[test]
    fn require_san_match_bounds_scans_across_non_dns_sans() {
        let ip_sans = (0..1024)
            .map(|index| format!("10.{}.{}.1", index / 256, index % 256))
            .collect::<Vec<_>>();
        let certificate = rcgen::generate_simple_self_signed(ip_sans)
            .expect("IP subjectAltNames should generate a certificate");
        let expected_dns_names = (0..4096)
            .map(|index| format!("peer-{index}.example.com"))
            .collect::<Vec<_>>();

        let failure = validate_tls_secret_san_match(
            "server-tls",
            certificate.cert.pem().as_bytes(),
            &expected_dns_names,
        )
        .expect_err("non-DNS GeneralNames must be included in the scan-work budget");

        assert_eq!(failure.reason, Reason::CertificateInvalid);
        assert!(failure.message.contains("certificate DER bytes"));
        assert!(failure.message.contains("verification budget"));
    }

    #[test]
    fn require_san_match_rejects_certificate_missing_required_peer_dns_names() {
        let expected_dns_names = vec![
            "tenant-a-primary-0.tenant-a-hl.storage.svc.cluster.local".to_string(),
            "tenant-a-primary-2.tenant-a-hl.storage.svc.cluster.local".to_string(),
        ];

        let failure = validate_tls_secret_san_match(
            "server-tls",
            CERT_WITH_PEER_SANS_PEM,
            &expected_dns_names,
        )
        .expect_err("missing peer DNS should fail SAN validation");

        assert_eq!(failure.reason, Reason::CertificateSanMismatch);
        assert!(
            failure
                .message
                .contains("tenant-a-primary-2.tenant-a-hl.storage.svc.cluster.local"),
            "message should name missing peer DNS: {}",
            failure.message
        );
        assert!(
            !failure.message.contains("BEGIN CERTIFICATE"),
            "SAN mismatch message must not expose certificate material: {}",
            failure.message
        );
    }

    #[tokio::test]
    async fn require_san_match_blocks_public_tls_during_reconcile_without_internode_https() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.tls = Some(TlsConfig {
            mode: TlsMode::CertManager,
            enable_internode_https: false,
            require_san_match: true,
            cert_manager: Some(CertManagerTlsConfig {
                secret_name: Some("server-tls".to_string()),
                dns_names: vec!["s3.example.com".to_string()],
                include_generated_dns_names: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        });

        let mut server_secret = tls_secret(
            "server-tls",
            "7",
            Some(KUBERNETES_TLS_SECRET_TYPE),
            true,
            true,
            None,
        );
        server_secret.metadata.namespace = Some("default".to_string());
        server_secret
            .data
            .as_mut()
            .expect("test TLS Secret should contain data")
            .insert(
                TLS_CERT_KEY.to_string(),
                ByteString(CERT_WITH_PEER_SANS_PEM.to_vec()),
            );

        let request_count = Arc::new(AtomicUsize::new(0));
        let service = service_fn({
            let request_count = Arc::clone(&request_count);
            let server_secret = server_secret.clone();
            let tenant = tenant.clone();
            move |request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                let server_secret = server_secret.clone();
                let tenant = tenant.clone();
                async move {
                    let response = match request_number {
                        0 => {
                            assert_eq!(request.method(), Method::GET);
                            assert_eq!(
                                request.uri().path(),
                                "/api/v1/namespaces/default/secrets/server-tls"
                            );
                            kube_response(
                                StatusCode::OK,
                                serde_json::to_value(server_secret)
                                    .expect("Secret should serialize"),
                            )
                        }
                        1 => {
                            assert_eq!(request.method(), Method::PATCH);
                            assert_eq!(
                                request.uri().path(),
                                "/apis/rustfs.com/v1alpha1/namespaces/default/tenants/test-tenant/status"
                            );
                            let patch: Value = serde_json::from_slice(
                                &request
                                    .into_body()
                                    .collect_bytes()
                                    .await
                                    .expect("status patch body should be readable"),
                            )
                            .expect("status patch should be JSON");
                            assert_eq!(patch["status"]["currentState"], "Blocked");
                            assert_eq!(
                                patch["status"]["certificates"]["tls"]["lastErrorReason"],
                                Reason::CertificateSanMismatch.as_str()
                            );
                            assert!(
                                patch["status"]["certificates"]["tls"]["lastErrorMessage"]
                                    .as_str()
                                    .is_some_and(|message| message.contains("s3.example.com"))
                            );
                            kube_response(
                                StatusCode::OK,
                                serde_json::to_value(tenant).expect("Tenant should serialize"),
                            )
                        }
                        2 => {
                            assert_eq!(request.method(), Method::POST);
                            assert!(request.uri().path().contains("/events"));
                            kube_response(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                serde_json::json!({
                                    "apiVersion": "v1",
                                    "kind": "Status",
                                    "status": "Failure",
                                    "reason": "InternalError",
                                    "code": 500
                                }),
                            )
                        }
                        _ => panic!("unexpected Kubernetes request: {request:?}"),
                    };
                    Ok::<_, Infallible>(response)
                }
            }
        });
        let ctx = Context::new(Client::new(service, "default"));

        let error = reconcile_tls(&ctx, &tenant, "default")
            .await
            .expect_err("public TLS SAN mismatch must block reconcile without internode HTTPS");

        assert!(matches!(
            error,
            Error::TlsBlocked { reason, message }
                if reason == Reason::CertificateSanMismatch.as_str()
                    && message.contains("s3.example.com")
        ));
        assert_eq!(request_count.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn tls_status_records_explicit_ca_and_client_ca_resource_versions() {
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            cert_manager: Some(CertManagerTlsConfig {
                secret_name: Some("server-tls".to_string()),
                ca_trust: Some(CaTrustConfig {
                    source: CaTrustSource::SecretRef,
                    ca_secret_ref: Some(secret_ref("server-ca", "ca.crt")),
                    client_ca_secret_ref: Some(secret_ref("client-ca", "client_ca.crt")),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let server = tls_secret(
            "server-tls",
            "7",
            Some("kubernetes.io/tls"),
            true,
            true,
            None,
        );
        let ca = tls_secret(
            "server-ca",
            "11",
            Some("Opaque"),
            false,
            false,
            Some(PUBLIC_CERT_PEM),
        );
        let client_ca = tls_secret(
            "client-ca",
            "13",
            Some("Opaque"),
            false,
            false,
            Some(PUBLIC_CERT_PEM),
        );

        let observed = vec![observed_tls_certificate(
            "default",
            true,
            vec![],
            "server-tls",
            server,
            config.cert_manager.as_ref().unwrap().clone(),
            vec![],
        )];
        let status = cert_manager_tls_status(
            &config,
            &observed,
            Some((&secret_ref("server-ca", "ca.crt"), &ca)),
            Some((&secret_ref("client-ca", "client_ca.crt"), &client_ca)),
            "sha256:test",
        );

        assert_eq!(
            status
                .ca_secret_ref
                .as_ref()
                .and_then(|secret| secret.resource_version.as_deref()),
            Some("11")
        );
        assert_eq!(
            status
                .client_ca_secret_ref
                .as_ref()
                .and_then(|secret| secret.resource_version.as_deref()),
            Some("13")
        );
    }

    #[test]
    fn managed_certificate_manifest_renders_spec_owner_and_generated_dns() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        tenant.metadata.namespace = Some("storage".to_string());
        tenant.spec.pools[0].servers = 2;
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            cert_manager: Some(CertManagerTlsConfig {
                manage_certificate: true,
                certificate_name: Some("tenant-a-server".to_string()),
                secret_name: Some("tenant-a-server-tls".to_string()),
                issuer_ref: Some(CertManagerIssuerRef {
                    group: "cert-manager.io".to_string(),
                    kind: "Issuer".to_string(),
                    name: "rustfs-issuer".to_string(),
                }),
                common_name: Some("tenant-a-io.storage.svc".to_string()),
                dns_names: vec!["custom.storage.svc".to_string()],
                duration: Some("2160h".to_string()),
                renew_before: Some("360h".to_string()),
                private_key: Some(CertManagerPrivateKeyConfig {
                    algorithm: Some("RSA".to_string()),
                    size: Some(2048),
                    ..Default::default()
                }),
                usages: vec!["server auth".to_string(), "client auth".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let Some(cert_manager) = config.cert_manager.as_ref() else {
            panic!("test config must include cert-manager settings");
        };
        let san_budget =
            validated_test_san_budget(&tenant, "storage", cluster_dns::DEFAULT_CLUSTER_DOMAIN);

        let certificate = build_cert_manager_certificate(
            &san_budget,
            cert_manager,
            &[],
            true,
            CertManagerCertificateNames {
                secret: "tenant-a-server-tls",
                certificate: "tenant-a-server",
            },
        );
        let dns_names = certificate
            .data
            .pointer("/spec/dnsNames")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            });

        assert_eq!(
            certificate.metadata.name.as_deref(),
            Some("tenant-a-server")
        );
        assert_eq!(certificate.metadata.namespace.as_deref(), Some("storage"));
        assert_eq!(
            certificate
                .metadata
                .owner_references
                .as_ref()
                .and_then(|owners| owners.first())
                .map(|owner| (owner.kind.as_str(), owner.name.as_str(), owner.controller)),
            Some(("Tenant", "tenant-a", Some(true)))
        );
        assert_eq!(
            certificate.data.pointer("/spec/secretName"),
            Some(&serde_json::json!("tenant-a-server-tls"))
        );
        assert_eq!(
            certificate
                .data
                .pointer("/spec/secretTemplate/labels/rustfs.tenant"),
            None
        );
        assert_eq!(
            certificate
                .data
                .pointer("/spec/secretTemplate/labels/app.kubernetes.io~1managed-by"),
            Some(&serde_json::json!("rustfs-operator"))
        );
        assert_eq!(
            certificate.data.pointer("/spec/issuerRef/name"),
            Some(&serde_json::json!("rustfs-issuer"))
        );
        assert_eq!(
            certificate.data.pointer("/spec/duration"),
            Some(&serde_json::json!("2160h"))
        );
        assert_eq!(
            certificate.data.pointer("/spec/renewBefore"),
            Some(&serde_json::json!("360h"))
        );
        assert_eq!(
            certificate.data.pointer("/spec/privateKey/algorithm"),
            Some(&serde_json::json!("RSA"))
        );
        assert_eq!(
            dns_names,
            Some(vec![
                "custom.storage.svc".to_string(),
                "tenant-a-hl.storage.svc".to_string(),
                "tenant-a-hl.storage.svc.cluster.local".to_string(),
                "tenant-a-io.storage.svc".to_string(),
                "tenant-a-io.storage.svc.cluster.local".to_string(),
                "tenant-a-pool-0-0.tenant-a-hl.storage.svc.cluster.local".to_string(),
                "tenant-a-pool-0-1.tenant-a-hl.storage.svc.cluster.local".to_string(),
            ])
        );
    }

    #[test]
    fn managed_certificate_manifest_uses_custom_cluster_domain_for_generated_dns() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("prod-rustfs".to_string());
        tenant.metadata.namespace = Some("mse".to_string());
        tenant.spec.pools[0].name = "mse-nvme-500".to_string();
        tenant.spec.pools[0].servers = 3;
        let san_budget = validated_test_san_budget(&tenant, "mse", "k8s.mse.cloud");

        let certificate = build_cert_manager_certificate(
            &san_budget,
            &CertManagerTlsConfig::default(),
            &[],
            true,
            CertManagerCertificateNames {
                secret: "prod-rustfs-private-certificate-secret",
                certificate: "prod-rustfs-private-certificate",
            },
        );
        let dns_names = certificate
            .data
            .pointer("/spec/dnsNames")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .expect("dnsNames should render");

        assert!(dns_names.contains(&"prod-rustfs-io.mse.svc".to_string()));
        assert!(dns_names.contains(&"prod-rustfs-io.mse.svc.k8s.mse.cloud".to_string()));
        assert!(dns_names.contains(&"prod-rustfs-hl.mse.svc.k8s.mse.cloud".to_string()));
        assert!(dns_names.contains(
            &"prod-rustfs-mse-nvme-500-2.prod-rustfs-hl.mse.svc.k8s.mse.cloud".to_string()
        ));
        assert!(
            !dns_names
                .iter()
                .any(|name| name.ends_with(".svc.cluster.local"))
        );
    }

    #[test]
    fn managed_certificate_manifest_defaults_to_server_and_client_auth_when_mtls_enabled() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        tenant.metadata.namespace = Some("storage".to_string());
        let san_budget =
            validated_test_san_budget(&tenant, "storage", cluster_dns::DEFAULT_CLUSTER_DOMAIN);

        let certificate = build_cert_manager_certificate_with_mtls(
            &san_budget,
            &CertManagerTlsConfig::default(),
            &[],
            true,
            true,
            CertManagerCertificateNames {
                secret: "tenant-a-tls",
                certificate: "tenant-a-tls",
            },
        );

        assert_eq!(
            certificate.data.pointer("/spec/usages"),
            Some(&serde_json::json!(["server auth", "client auth"]))
        );
    }

    #[test]
    fn managed_certificate_manifest_includes_sni_hosts() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        let cert_manager = CertManagerTlsConfig {
            secret_name: Some("tenant-a-public-tls".to_string()),
            dns_names: vec!["custom.example.com".to_string()],
            include_generated_dns_names: Some(false),
            ..Default::default()
        };
        let san_budget =
            validated_test_san_budget(&tenant, "storage", cluster_dns::DEFAULT_CLUSTER_DOMAIN);

        let certificate = build_cert_manager_certificate(
            &san_budget,
            &cert_manager,
            &["s3.example.com".to_string()],
            false,
            CertManagerCertificateNames {
                secret: "tenant-a-public-tls",
                certificate: "tenant-a-public-tls",
            },
        );
        let dns_names = certificate
            .data
            .pointer("/spec/dnsNames")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            });

        assert_eq!(
            dns_names,
            Some(vec![
                "custom.example.com".to_string(),
                "s3.example.com".to_string()
            ])
        );
    }

    #[test]
    fn cert_manager_certificate_ownership_requires_current_tenant_owner_ref() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        tenant.metadata.uid = Some("uid-a".to_string());

        let mut owned = DynamicObject::new("tenant-a-server", &certificate_api_resource());
        owned.metadata.owner_references = Some(vec![tenant.new_owner_ref()]);
        assert!(cert_manager_certificate_owned_by_tenant(&owned, &tenant));

        let mut wrong_uid = owned.clone();
        wrong_uid
            .metadata
            .owner_references
            .as_mut()
            .expect("owner ref should exist")[0]
            .uid = "uid-b".to_string();
        assert!(!cert_manager_certificate_owned_by_tenant(
            &wrong_uid, &tenant
        ));

        let mut unowned = owned;
        unowned.metadata.owner_references = None;
        assert!(!cert_manager_certificate_owned_by_tenant(&unowned, &tenant));
    }

    #[test]
    fn stale_cert_manager_certificate_cleanup_only_selects_owned_stale_certs() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        tenant.metadata.uid = Some("uid-a".to_string());

        let mut desired_names = BTreeSet::new();
        desired_names.insert("tenant-a-internal-tls".to_string());

        let desired = owned_certificate(&tenant, "tenant-a-internal-tls");
        let stale = owned_certificate(&tenant, "tenant-a-old-tls");
        let mut wrong_uid = owned_certificate(&tenant, "tenant-a-other-uid-tls");
        wrong_uid
            .metadata
            .owner_references
            .as_mut()
            .expect("owner ref should exist")[0]
            .uid = "uid-b".to_string();
        let mut unowned = owned_certificate(&tenant, "tenant-a-unowned-tls");
        unowned.metadata.owner_references = None;
        let mut nameless = owned_certificate(&tenant, "tenant-a-nameless-tls");
        nameless.metadata.name = None;
        let certificates = vec![desired, stale, wrong_uid, unowned, nameless];

        let stale_names =
            stale_cert_manager_certificate_names(&tenant, &certificates, &desired_names)
                .into_iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();

        assert_eq!(stale_names, vec!["tenant-a-old-tls".to_string()]);
    }

    #[test]
    fn non_default_certificate_omits_generated_dns_by_default() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        tenant.metadata.namespace = Some("storage".to_string());
        tenant.spec.pools[0].servers = 2;
        let entry = TlsCertificateEntry {
            name: "public".to_string(),
            default: false,
            hosts: vec!["s3.example.com".to_string()],
            cert_manager: CertManagerTlsConfig::default(),
            legacy: false,
        };
        let san_budget =
            validated_test_san_budget(&tenant, "storage", cluster_dns::DEFAULT_CLUSTER_DOMAIN);

        let certificate = build_cert_manager_certificate(
            &san_budget,
            &entry.cert_manager,
            &entry.hosts,
            include_generated_dns_names(&entry),
            CertManagerCertificateNames {
                secret: "tenant-a-public-tls",
                certificate: "tenant-a-public-tls",
            },
        );
        let dns_names = certificate
            .data
            .pointer("/spec/dnsNames")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            });

        assert_eq!(dns_names, Some(vec!["s3.example.com".to_string()]));
    }

    #[test]
    fn non_default_certificate_can_explicitly_include_generated_dns() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        tenant.metadata.namespace = Some("storage".to_string());
        tenant.spec.pools[0].servers = 1;
        let entry = TlsCertificateEntry {
            name: "public".to_string(),
            default: false,
            hosts: vec!["s3.example.com".to_string()],
            cert_manager: CertManagerTlsConfig {
                include_generated_dns_names: Some(true),
                ..Default::default()
            },
            legacy: false,
        };
        let san_budget =
            validated_test_san_budget(&tenant, "storage", cluster_dns::DEFAULT_CLUSTER_DOMAIN);

        let certificate = build_cert_manager_certificate(
            &san_budget,
            &entry.cert_manager,
            &entry.hosts,
            include_generated_dns_names(&entry),
            CertManagerCertificateNames {
                secret: "tenant-a-public-tls",
                certificate: "tenant-a-public-tls",
            },
        );
        let dns_names = certificate
            .data
            .pointer("/spec/dnsNames")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .expect("dnsNames should render");

        assert!(dns_names.contains(&"s3.example.com".to_string()));
        assert!(dns_names.contains(&"tenant-a-io.storage.svc".to_string()));
        assert!(dns_names.contains(&"tenant-a-hl.storage.svc.cluster.local".to_string()));
    }

    #[test]
    fn san_validation_dns_names_follow_certificate_generation_and_internode_requirements() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        tenant.metadata.namespace = Some("storage".to_string());
        tenant.spec.pools[0].servers = 1;
        let config = TlsConfig {
            enable_internode_https: true,
            ..Default::default()
        };
        let san_budget =
            validated_test_san_budget(&tenant, "storage", cluster_dns::DEFAULT_CLUSTER_DOMAIN);
        let generated_pod_dns = generated_dns_names(&san_budget)
            .into_iter()
            .find(|name| name.contains("-0."))
            .expect("generated names should include a pod DNS name");

        let default_entry = TlsCertificateEntry {
            name: "internal".to_string(),
            default: true,
            hosts: Vec::new(),
            cert_manager: CertManagerTlsConfig {
                include_generated_dns_names: Some(false),
                ..Default::default()
            },
            legacy: false,
        };
        let names = san_validation_dns_names(&san_budget, &config, &default_entry);
        assert!(names.contains(&generated_pod_dns));

        let non_default_entry = TlsCertificateEntry {
            name: "public".to_string(),
            default: false,
            hosts: vec!["s3.example.com".to_string()],
            cert_manager: CertManagerTlsConfig {
                include_generated_dns_names: Some(true),
                ..Default::default()
            },
            legacy: false,
        };
        let names = san_validation_dns_names(&san_budget, &config, &non_default_entry);
        assert!(names.contains(&"s3.example.com".to_string()));
        assert!(names.contains(&generated_pod_dns));

        let public_default = TlsCertificateEntry {
            cert_manager: CertManagerTlsConfig::default(),
            ..non_default_entry
        };
        let names = san_validation_dns_names(&san_budget, &config, &public_default);
        assert_eq!(names, vec!["s3.example.com".to_string()]);
    }

    #[test]
    fn managed_default_certificate_rejects_missing_internode_dns_when_generated_dns_disabled() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("tenant-a".to_string());
        tenant.metadata.namespace = Some("storage".to_string());
        tenant.spec.pools[0].servers = 1;
        let config = TlsConfig {
            enable_internode_https: true,
            ..Default::default()
        };
        let mut entry = TlsCertificateEntry {
            name: "internal".to_string(),
            default: true,
            hosts: Vec::new(),
            cert_manager: CertManagerTlsConfig {
                manage_certificate: true,
                include_generated_dns_names: Some(false),
                ..Default::default()
            },
            legacy: false,
        };
        let san_budget =
            validated_test_san_budget(&tenant, "storage", cluster_dns::DEFAULT_CLUSTER_DOMAIN);

        let failure = validate_managed_certificate_san_config(&san_budget, &config, &entry)
            .expect_err("managed internode cert must cover generated peer DNS names");

        assert_eq!(failure.reason, Reason::CertificateInvalid);
        assert!(
            failure
                .message
                .contains("includeGeneratedDnsNames=false while enableInternodeHttps=true"),
            "{}",
            failure.message
        );

        entry.cert_manager.dns_names = generated_dns_names(&san_budget);
        assert_eq!(
            validate_managed_certificate_san_config(&san_budget, &config, &entry),
            Ok(())
        );
    }

    #[test]
    fn managed_default_certificate_accepts_issue_152_headless_wildcard_dns() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("prod-rustfs".to_string());
        tenant.metadata.namespace = Some("mse".to_string());
        tenant.spec.pools[0].name = "mse-nvme-500".to_string();
        tenant.spec.pools[0].servers = 3;
        let config = TlsConfig {
            enable_internode_https: true,
            ..Default::default()
        };
        let entry = TlsCertificateEntry {
            name: "private".to_string(),
            default: true,
            hosts: Vec::new(),
            cert_manager: CertManagerTlsConfig {
                manage_certificate: true,
                include_generated_dns_names: Some(false),
                dns_names: vec![
                    "prod-rustfs-hl.mse.svc.k8s.mse.cloud".to_string(),
                    "*.prod-rustfs-hl.mse.svc.k8s.mse.cloud".to_string(),
                ],
                ..Default::default()
            },
            legacy: false,
        };
        let san_budget = validated_test_san_budget(&tenant, "mse", "k8s.mse.cloud");

        assert_eq!(
            validate_managed_certificate_san_config(&san_budget, &config, &entry),
            Ok(())
        );

        let expected_dns_names = san_validation_dns_names(&san_budget, &config, &entry);
        assert!(
            expected_dns_names
                .iter()
                .any(|name| is_dns_wildcard_pattern(name)),
            "SAN validation must retain configured wildcard names"
        );

        let certificate = rcgen::generate_simple_self_signed(entry.cert_manager.dns_names.clone())
            .expect("issue #152 DNS names should generate a certificate");
        assert_eq!(
            validate_tls_secret_san_match(
                "prod-rustfs-private-certificate-secret",
                certificate.cert.pem().as_bytes(),
                &expected_dns_names,
            ),
            Ok(())
        );

        let concrete_certificate = rcgen::generate_simple_self_signed(
            expected_dns_names
                .iter()
                .filter(|name| !is_dns_wildcard_pattern(name))
                .cloned()
                .collect::<Vec<_>>(),
        )
        .expect("concrete issue #152 DNS names should generate a certificate");
        let failure = validate_tls_secret_san_match(
            "prod-rustfs-private-certificate-secret",
            concrete_certificate.cert.pem().as_bytes(),
            &expected_dns_names,
        )
        .expect_err("certificate missing configured wildcard SAN should fail validation");
        assert!(
            failure
                .message
                .contains("*.prod-rustfs-hl.mse.svc.k8s.mse.cloud")
        );
    }

    #[test]
    fn multi_certificate_entries_validate_default_and_hosts() {
        let valid = TlsConfig {
            mode: TlsMode::CertManager,
            certificates: vec![
                TlsCertificateConfig {
                    name: "internal".to_string(),
                    default: true,
                    hosts: vec![],
                    cert_manager: CertManagerTlsConfig {
                        secret_name: Some("internal-tls".to_string()),
                        ..Default::default()
                    },
                },
                TlsCertificateConfig {
                    name: "public".to_string(),
                    default: false,
                    hosts: vec!["s3.example.com".to_string()],
                    cert_manager: CertManagerTlsConfig {
                        secret_name: Some("public-tls".to_string()),
                        ..Default::default()
                    },
                },
            ],
            ..Default::default()
        };

        let entries = certificate_entries(&valid).expect("valid multi-cert config should pass");

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "internal");
        assert!(entries[0].default);
        assert_eq!(entries[1].hosts, vec!["s3.example.com".to_string()]);

        let ip_host = TlsConfig {
            mode: TlsMode::CertManager,
            certificates: vec![
                TlsCertificateConfig {
                    name: "internal".to_string(),
                    default: true,
                    hosts: vec![],
                    cert_manager: CertManagerTlsConfig::default(),
                },
                TlsCertificateConfig {
                    name: "public".to_string(),
                    default: false,
                    hosts: vec!["127.0.0.1".to_string()],
                    cert_manager: CertManagerTlsConfig::default(),
                },
            ],
            ..Default::default()
        };
        let failure = certificate_entries(&ip_host).expect_err("SNI host should reject IP values");

        assert_eq!(failure.reason, Reason::CertificateInvalid);
        assert!(failure.message.contains("concrete DNS name"));

        let missing_host = TlsConfig {
            certificates: vec![
                TlsCertificateConfig {
                    name: "internal".to_string(),
                    default: true,
                    hosts: vec![],
                    cert_manager: CertManagerTlsConfig::default(),
                },
                TlsCertificateConfig {
                    name: "public".to_string(),
                    default: false,
                    hosts: vec![],
                    cert_manager: CertManagerTlsConfig::default(),
                },
            ],
            ..valid
        };
        let failure =
            certificate_entries(&missing_host).expect_err("non-default cert requires hosts");

        assert_eq!(failure.reason, Reason::CertificateInvalid);
        assert!(failure.message.contains("must set hosts"));

        let non_default_ca_trust = TlsConfig {
            certificates: vec![
                TlsCertificateConfig {
                    name: "internal".to_string(),
                    default: true,
                    hosts: vec![],
                    cert_manager: CertManagerTlsConfig::default(),
                },
                TlsCertificateConfig {
                    name: "public".to_string(),
                    default: false,
                    hosts: vec!["s3.example.com".to_string()],
                    cert_manager: CertManagerTlsConfig {
                        ca_trust: Some(CaTrustConfig::default()),
                        ..Default::default()
                    },
                },
            ],
            ..Default::default()
        };
        let failure = certificate_entries(&non_default_ca_trust)
            .expect_err("non-default cert must not accept process-wide CA trust");

        assert_eq!(failure.reason, Reason::CertificateInvalid);
        assert!(failure.message.contains("must not set certManager.caTrust"));
    }

    #[test]
    fn multi_certificate_status_keeps_default_fields_and_lists_all_certs() {
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            certificates: vec![
                TlsCertificateConfig {
                    name: "internal".to_string(),
                    default: true,
                    hosts: vec![],
                    cert_manager: CertManagerTlsConfig {
                        secret_name: Some("internal-tls".to_string()),
                        ..Default::default()
                    },
                },
                TlsCertificateConfig {
                    name: "public".to_string(),
                    default: false,
                    hosts: vec!["s3.example.com".to_string()],
                    cert_manager: CertManagerTlsConfig {
                        secret_name: Some("public-tls".to_string()),
                        ..Default::default()
                    },
                },
            ],
            ..Default::default()
        };
        let observed = vec![
            observed_tls_certificate(
                "internal",
                true,
                vec![],
                "internal-tls",
                tls_secret(
                    "internal-tls",
                    "7",
                    Some("kubernetes.io/tls"),
                    true,
                    true,
                    Some(PUBLIC_CERT_PEM),
                ),
                config.certificates[0].cert_manager.clone(),
                vec!["tenant-a-io.storage.svc"],
            ),
            observed_tls_certificate(
                "public",
                false,
                vec!["s3.example.com"],
                "public-tls",
                tls_secret(
                    "public-tls",
                    "9",
                    Some("kubernetes.io/tls"),
                    true,
                    true,
                    None,
                ),
                config.certificates[1].cert_manager.clone(),
                vec!["s3.example.com"],
            ),
        ];

        let status = cert_manager_tls_status(&config, &observed, None, None, "sha256:multi");

        assert_eq!(
            status
                .server_secret_ref
                .as_ref()
                .map(|secret| secret.name.as_str()),
            Some("internal-tls")
        );
        assert_eq!(status.certificates.len(), 2);
        assert!(status.certificates[0].default);
        assert_eq!(status.certificates[1].hosts, vec!["s3.example.com"]);
        assert_eq!(
            status.certificates[1]
                .server_secret_ref
                .resource_version
                .as_deref(),
            Some("9")
        );
    }

    #[test]
    fn certificate_observation_requires_ready_condition_for_current_generation() {
        let ready = certificate_object(
            "tenant-a-server",
            Some(3),
            serde_json::json!({
                "status": {
                    "observedGeneration": 3,
                    "conditions": [{"type": "Ready", "status": "True", "reason": "Ready", "message": "Certificate is up to date"}]
                }
            }),
        );
        let stale = certificate_object(
            "tenant-a-server",
            Some(4),
            serde_json::json!({
                "status": {
                    "observedGeneration": 3,
                    "conditions": [{"type": "Ready", "status": "True", "reason": "Ready", "message": "Old revision"}]
                }
            }),
        );

        let ready_observation = observe_cert_manager_certificate(&ready);
        let stale_observation = observe_cert_manager_certificate(&stale);

        assert!(ready_observation.ready);
        assert_eq!(ready_observation.observed_generation, Some(3));
        assert_eq!(ready_observation.reason.as_deref(), Some("Ready"));
        assert!(!stale_observation.ready);
        assert_eq!(stale_observation.observed_generation, Some(3));
        assert_eq!(
            stale_observation.reason.as_deref(),
            Some("ObservedGenerationStale")
        );
    }

    #[test]
    fn certificate_observation_uses_ready_condition_observed_generation() {
        let ready = certificate_object(
            "tenant-a-server",
            Some(3),
            serde_json::json!({
                "status": {
                    "conditions": [{
                        "type": "Ready",
                        "status": "True",
                        "observedGeneration": 3,
                        "reason": "Ready",
                        "message": "Certificate is up to date"
                    }]
                }
            }),
        );

        let observation = observe_cert_manager_certificate(&ready);

        assert!(observation.ready);
        assert_eq!(observation.observed_generation, Some(3));
        assert_eq!(observation.reason.as_deref(), Some("Ready"));
    }

    #[test]
    fn certificate_observation_marks_stale_ready_condition_observed_generation() {
        let stale = certificate_object(
            "tenant-a-server",
            Some(4),
            serde_json::json!({
                "status": {
                    "conditions": [{
                        "type": "Ready",
                        "status": "True",
                        "observedGeneration": 3,
                        "reason": "Ready",
                        "message": "Old revision"
                    }]
                }
            }),
        );

        let observation = observe_cert_manager_certificate(&stale);

        assert!(!observation.ready);
        assert_eq!(observation.observed_generation, Some(3));
        assert_eq!(
            observation.reason.as_deref(),
            Some("ObservedGenerationStale")
        );
    }

    #[test]
    fn pending_certificate_and_managed_secret_missing_map_to_reconciling_reasons() {
        let pending = certificate_object(
            "tenant-a-server",
            Some(3),
            serde_json::json!({
                "status": {
                    "observedGeneration": 3,
                    "conditions": [{"type": "Ready", "status": "False", "reason": "DoesNotExist", "message": "Secret is not available\nretrying"}]
                }
            }),
        );

        let observation = observe_cert_manager_certificate(&pending);

        assert!(!observation.ready);
        assert_eq!(
            tls_reason_for_certificate_observation(&observation),
            Reason::CertManagerCertificateNotReady
        );
        assert_eq!(
            observation.message.as_deref(),
            Some("Secret is not available retrying")
        );
        assert_eq!(
            secret_missing_reason(true),
            Reason::CertificateSecretPending
        );
        assert_eq!(
            secret_missing_reason(false),
            Reason::CertificateSecretNotFound
        );
    }

    #[test]
    fn cert_manager_prerequisite_missing_resources_map_to_stable_reasons() {
        assert_eq!(
            missing_cert_manager_prerequisite_reason(CertManagerPrerequisite::CertificateCrd),
            Reason::CertManagerCrdMissing
        );
        assert_eq!(
            missing_cert_manager_prerequisite_reason(CertManagerPrerequisite::Issuer),
            Reason::CertManagerIssuerNotFound
        );
        assert_eq!(
            missing_cert_manager_prerequisite_reason(CertManagerPrerequisite::ClusterIssuer),
            Reason::CertManagerIssuerNotFound
        );
    }

    fn assert_validation_reason<T>(result: Result<T, TlsValidationFailure>, reason: Reason) {
        assert!(
            matches!(result, Err(TlsValidationFailure { reason: actual, .. }) if actual == reason)
        );
    }

    fn secret_ref(name: &str, key: &str) -> SecretKeyReference {
        SecretKeyReference {
            name: name.to_string(),
            key: key.to_string(),
        }
    }

    fn tenant_with_pool_servers(servers: &[i32]) -> Tenant {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let template = tenant.spec.pools[0].clone();
        tenant.spec.pools = servers
            .iter()
            .enumerate()
            .map(|(index, servers)| {
                let mut pool = template.clone();
                pool.name = format!("pool-{index}");
                pool.servers = *servers;
                pool
            })
            .collect();
        tenant
    }

    fn tls_budget_entry(
        manage_certificate: bool,
        include_generated_dns_names: Option<bool>,
    ) -> TlsCertificateEntry {
        TlsCertificateEntry {
            name: "default".to_string(),
            default: true,
            hosts: Vec::new(),
            cert_manager: CertManagerTlsConfig {
                manage_certificate,
                include_generated_dns_names,
                ..Default::default()
            },
            legacy: false,
        }
    }

    fn validated_test_san_budget<'a>(
        tenant: &'a Tenant,
        namespace: &'a str,
        cluster_domain: &'a str,
    ) -> ValidatedTlsSanBudget<'a> {
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            require_san_match: false,
            ..Default::default()
        };
        let entries = vec![tls_budget_entry(false, None)];
        san_budget::validate(tenant, namespace, cluster_domain, &config, &entries)
            .expect("test SAN expansion should fit the production budget")
    }

    fn observed_tls_certificate(
        name: &str,
        default: bool,
        hosts: Vec<&str>,
        secret_name: &str,
        secret: Secret,
        cert_manager: CertManagerTlsConfig,
        san_dns_names: Vec<&str>,
    ) -> ObservedTlsCertificate {
        let secret_resource_version = secret.metadata.resource_version.clone();
        let cert_bytes = secret_bytes(&secret, TLS_CERT_KEY)
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        let ca_bytes = secret_bytes(&secret, CA_CERT_KEY).map(ToOwned::to_owned);
        ObservedTlsCertificate {
            entry: TlsCertificateEntry {
                name: name.to_string(),
                default,
                hosts: hosts.into_iter().map(ToString::to_string).collect(),
                cert_manager,
                legacy: false,
            },
            secret_name: secret_name.to_string(),
            secret_resource_version,
            cert_bytes,
            ca_bytes,
            certificate_ref: None,
            san_dns_names: san_dns_names.into_iter().map(ToString::to_string).collect(),
        }
    }

    fn certificate_object(name: &str, generation: Option<i64>, data: Value) -> DynamicObject {
        let mut object = DynamicObject::new(name, &certificate_api_resource()).data(data);
        object.metadata.generation = generation;
        object
    }

    fn owned_certificate(tenant: &Tenant, name: &str) -> DynamicObject {
        let mut object = DynamicObject::new(name, &certificate_api_resource());
        object.metadata.owner_references = Some(vec![tenant.new_owner_ref()]);
        object
    }

    fn tls_secret(
        name: &str,
        resource_version: &str,
        type_: Option<&str>,
        include_tls_keys: bool,
        first_key: bool,
        ca: Option<&[u8]>,
    ) -> Secret {
        let mut data = BTreeMap::new();
        if include_tls_keys {
            data.insert(
                TLS_CERT_KEY.to_string(),
                ByteString(PUBLIC_CERT_PEM.to_vec()),
            );
            data.insert(
                TLS_KEY_KEY.to_string(),
                ByteString(
                    if first_key {
                        b"private-a"
                    } else {
                        b"private-b"
                    }
                    .to_vec(),
                ),
            );
        }
        if let Some(ca) = ca {
            data.insert(CA_CERT_KEY.to_string(), ByteString(ca.to_vec()));
        }

        Secret {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                resource_version: Some(resource_version.to_string()),
                ..Default::default()
            },
            type_: type_.map(ToString::to_string),
            data: Some(data),
            ..Default::default()
        }
    }

    fn generate_test_ca_and_leaf(
        common_name: &str,
        dns_names: Vec<String>,
        include_client_auth_eku: bool,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        use rcgen::{
            BasicConstraints, CertificateParams, DistinguishedName, DnType,
            ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
        };

        let ca_key = KeyPair::generate().expect("CA key should generate");
        let mut ca_params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, common_name);
        ca_params.distinguished_name = dn;
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::CrlSign,
        ];
        let ca_cert = ca_params
            .self_signed(&ca_key)
            .expect("CA cert should generate");

        let leaf_key = KeyPair::generate().expect("leaf key should generate");
        let mut leaf_params =
            CertificateParams::new(dns_names).expect("leaf params should construct");
        leaf_params.is_ca = IsCa::NoCa;
        leaf_params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        leaf_params.extended_key_usages = if include_client_auth_eku {
            vec![
                ExtendedKeyUsagePurpose::ServerAuth,
                ExtendedKeyUsagePurpose::ClientAuth,
            ]
        } else {
            vec![ExtendedKeyUsagePurpose::ServerAuth]
        };
        let leaf_cert = leaf_params
            .signed_by(&leaf_key, &ca_cert, &ca_key)
            .expect("leaf cert should sign");

        (
            ca_cert.pem().into_bytes(),
            leaf_cert.pem().into_bytes(),
            leaf_key.serialize_pem().into_bytes(),
        )
    }

    #[test]
    fn certificate_entries_rejects_default_cert_missing_client_auth_usage_when_mtls_enabled() {
        let config = TlsConfig {
            mode: TlsMode::CertManager,
            ca_trust: Some(CaTrustConfig {
                client_ca_secret_ref: Some(secret_ref("client-ca", "ca.crt")),
                ..Default::default()
            }),
            cert_manager: Some(CertManagerTlsConfig {
                secret_name: Some("server-tls".to_string()),
                usages: vec!["server auth".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };

        let failure = certificate_entries(&config)
            .expect_err("explicit server-auth-only usages must fail when mTLS is enabled");
        assert_eq!(failure.reason, Reason::CertificateInvalid);
        assert!(failure.message.contains("client auth"));
    }

    #[test]
    fn validate_default_certificate_client_auth_checks_eku_and_issuer_chain() {
        let (ca_pem, valid_leaf_pem, _) =
            generate_test_ca_and_leaf("rustfs-ca-a", vec!["localhost".to_string()], true);
        let (_, server_only_leaf_pem, _) =
            generate_test_ca_and_leaf("rustfs-ca-a", vec!["localhost".to_string()], false);
        let (other_ca_pem, _, _) =
            generate_test_ca_and_leaf("rustfs-ca-b", vec!["localhost".to_string()], true);

        let mut budget = TlsCertificateRuntimeBudget::default();
        validate_default_certificate_client_auth(
            "server-tls",
            &valid_leaf_pem,
            "server-tls",
            CA_CERT_KEY,
            &ca_pem,
            true,
            &mut budget,
        )
        .expect("certificate with clientAuth EKU and matching CA should pass");

        let eku_failure = validate_default_certificate_client_auth(
            "server-tls",
            &server_only_leaf_pem,
            "server-tls",
            CA_CERT_KEY,
            &ca_pem,
            true,
            &mut budget,
        )
        .expect_err("serverAuth-only certificate should fail client auth verification");
        assert_eq!(eku_failure.reason, Reason::CertificateInvalid);

        let untrusted_failure = validate_default_certificate_client_auth(
            "server-tls",
            &valid_leaf_pem,
            "client-ca",
            CA_CERT_KEY,
            &other_ca_pem,
            true,
            &mut budget,
        )
        .expect_err("untrusted client CA should fail client auth verification");
        assert_eq!(untrusted_failure.reason, Reason::CertificateInvalid);
    }

    #[tokio::test]
    async fn reconcile_tls_blocks_disabled_mode_when_mtls_is_enabled() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.tls = Some(TlsConfig {
            mode: TlsMode::Disabled,
            ca_trust: Some(CaTrustConfig {
                client_ca_secret_ref: Some(secret_ref("client-ca", "ca.crt")),
                ..Default::default()
            }),
            ..Default::default()
        });

        let request_count = Arc::new(AtomicUsize::new(0));
        let service = service_fn({
            let request_count = Arc::clone(&request_count);
            let tenant = tenant.clone();
            move |request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                let tenant = tenant.clone();
                async move {
                    let response = match request_number {
                        0 => {
                            assert_eq!(request.method(), Method::PATCH);
                            kube_response(
                                StatusCode::OK,
                                serde_json::to_value(tenant).expect("Tenant should serialize"),
                            )
                        }
                        1 => {
                            assert_eq!(request.method(), Method::POST);
                            kube_response(StatusCode::OK, serde_json::json!({}))
                        }
                        _ => panic!("unexpected Kubernetes request: {request:?}"),
                    };
                    Ok::<_, Infallible>(response)
                }
            }
        });
        let ctx = Context::new(Client::new(service, "default"));

        let error = reconcile_tls(&ctx, &tenant, "default")
            .await
            .expect_err("disabled mode with clientCaSecretRef must block reconcile");
        assert!(matches!(
            error,
            Error::TlsBlocked { reason, message }
                if reason == Reason::CertificateInvalid.as_str()
                    && message.contains("spec.tls.mode must not be disabled")
        ));
    }
}
